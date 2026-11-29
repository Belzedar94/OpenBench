//! Lease / heartbeat / submit latency end to end over HTTP.
//!
//! ```text
//! cargo run --release -p av2-server --example api_bench -- [--requests 2000] [--clients 16]
//!     [--secs 10] [--fsync-delay-ms 10] [--hash-iterations 600000]
//! ```
//!
//! A fresh store and the pipeline writer with the API on a local port;
//! `--requests` positions (a seeded random walk from the start position)
//! are queued through `api/request`; then `--clients` workers, each with its
//! own machine name, loop lease -> heartbeat -> submit for `--secs` seconds.
//! Every call is timed from the client (ureq, keep-alive).  Accounts come
//! from a Django-shaped SQLite file whose hash has `--hash-iterations`
//! (production: 600,000), so the first call of each worker pays PBKDF2 and
//! the others the 5-minute cache.

use av2_compat::http::{HttpTransport, Request, Transport};
use av2_server::api::{self, ApiState, django};
use av2_server::pipeline::PipelineRules;
use av2_server::{Service, ServiceConfig};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn arg(name: &str, default: f64) -> f64 {
    let v: Vec<String> = std::env::args().collect();
    v.iter().position(|a| a == name).and_then(|i| v.get(i + 1)).and_then(|s| s.parse().ok()).unwrap_or(default)
}

fn walk_fens(n: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    while out.len() < n {
        let mut fen = av2_chess::start_fen();
        for _ in 0..(1 + next() % 12) {
            let moves = av2_chess::legal_moves(&fen).unwrap_or_default();
            if moves.is_empty() || av2_chess::terminal_status(&fen).ok().flatten().is_some() {
                break;
            }
            fen = av2_chess::apply_move(&fen, &moves[(next() % moves.len() as u64) as usize]).unwrap();
            if av2_chess::terminal_status(&fen).ok().flatten().is_none() && seen.insert(fen.clone()) {
                out.push(fen.clone());
                if out.len() == n {
                    break;
                }
            }
        }
    }
    out
}

fn quantiles(mut v: Vec<f64>) -> String {
    if v.is_empty() {
        return "n=0".into();
    }
    v.sort_by(f64::total_cmp);
    let q = |p: f64| v[((v.len() as f64 - 1.0) * p).round() as usize] * 1e3;
    let mean = v.iter().sum::<f64>() / v.len() as f64 * 1e3;
    format!("n={} mean={mean:.2}ms p50={:.2}ms p90={:.2}ms p99={:.2}ms max={:.2}ms", v.len(), q(0.5), q(0.9), q(0.99), q(1.0))
}

fn main() {
    let requests = arg("--requests", 2000.0) as usize;
    let clients = arg("--clients", 16.0) as usize;
    let secs = arg("--secs", 10.0);
    let iterations = arg("--hash-iterations", 600_000.0) as u32;
    let dir = tempfile::tempdir().unwrap();
    let cfg = av2_store::Config { fsync_delay: Duration::from_secs_f64(arg("--fsync-delay-ms", 0.0) / 1e3), ..Default::default() };
    let store = av2_store::Store::create(&dir.path().join("db"), cfg).unwrap();
    let mut rules = PipelineRules::with_defaults(av2_model::PosId(0));
    let (queue, stale) = api::install_publisher(&mut rules);
    let svc: Arc<api::Svc> =
        Service::start(store, rules, ServiceConfig { max_batch: 256, metrics_addr: None, ..ServiceConfig::default() }).unwrap();
    let mut st = ApiState::new(svc.clone(), queue);
    let accounts = dir.path().join("accounts.sqlite3").to_string_lossy().into_owned();
    django::create_test_database(&accounts, &[("bench", "bench-pw", true, false)]).unwrap();
    {
        // The production iteration count for the bench account.
        let c = rusqlite_open(&accounts);
        c(&django::make_password("bench-pw", "benchsalt", iterations));
    }
    st.accounts = Arc::new(django::DjangoAccounts::open(&accounts, "bench-secret".into()).unwrap());
    api::start_flusher(svc.clone(), stale);
    let st = Arc::new(st);
    let addr = api::start(st.clone(), "127.0.0.1:0", 4).unwrap();
    let base = format!("http://{addr}");
    eprintln!("api on {base}; seeding {requests} requests");
    let fens = walk_fens(requests);
    let t0 = Instant::now();
    let mut seed_lat = Vec::new();
    let mut t = HttpTransport::new(&base, 0.0, Duration::from_secs(60));
    for fen in &fens {
        let s = Instant::now();
        let r = t
            .send(&Request::post(
                "/atomicdb/api/request",
                vec![
                    ("fen".into(), fen.clone()),
                    ("username".into(), "bench".into()),
                    ("password".into(), "bench-pw".into()),
                    ("priority".into(), "normal".into()),
                ],
            ))
            .unwrap();
        assert_eq!(r.status, 200, "{}", r.text());
        seed_lat.push(s.elapsed().as_secs_f64());
    }
    eprintln!("seeded in {:.1}s; api/request {}", t0.elapsed().as_secs_f64(), quantiles(seed_lat));
    let stop = Arc::new(AtomicBool::new(false));
    let handles: Vec<_> = (0..clients)
        .map(|c| {
            let (base, stop) = (base.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut t = HttpTransport::new(&base, 0.0, Duration::from_secs(60));
                let machine = format!("bench-pc{c}-atomicdb");
                let auth = |extra: Vec<(&str, String)>| {
                    let mut f: Vec<(String, String)> = vec![
                        ("username".into(), "bench".into()),
                        ("password".into(), "bench-pw".into()),
                        ("machine".into(), machine.clone()),
                        ("threads".into(), "8".into()),
                        ("hash".into(), "256".into()),
                        ("worker_build".into(), "2026112501".into()),
                    ];
                    f.extend(extra.into_iter().map(|(k, v)| (k.to_string(), v)));
                    f
                };
                let (mut lease, mut beat, mut submit) = (Vec::new(), Vec::new(), Vec::new());
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    let s = Instant::now();
                    let r = t.send(&Request::post("/atomicdb/api/lease", auth(vec![("lease_session", format!("s{n}"))]))).unwrap();
                    lease.push(s.elapsed().as_secs_f64());
                    let body: serde_json::Value = serde_json::from_str(&r.text()).unwrap();
                    let Some(task) = body["tasks"].as_array().and_then(|a| a.first()).cloned() else { break };
                    let (id, token) = (task["id"].as_u64().unwrap().to_string(), task["lease_token"].as_str().unwrap().to_string());
                    let s = Instant::now();
                    let r = t
                        .send(&Request::post(
                            "/atomicdb/api/heartbeat",
                            auth(vec![("task_id", id.clone()), ("lease_token", token.clone()), ("nps", "1000000".into())]),
                        ))
                        .unwrap();
                    beat.push(s.elapsed().as_secs_f64());
                    assert_eq!(r.status, 200, "{}", r.text());
                    let lines = r#"[{"move": "e2e4", "eval_cp": 12, "mate": null, "pv": ["e2e4", "e7e5", "g1f3"], "raw": "info depth 30 seldepth 40 multipv 1 score cp 12 nodes 128000000 nps 1000000 time 128000 pv e2e4 e7e5 g1f3"}]"#;
                    let s = Instant::now();
                    let r = t
                        .send(&Request::post(
                            "/atomicdb/api/submit",
                            auth(vec![
                                ("task_id", id),
                                ("lease_token", token),
                                ("lines", lines.into()),
                                ("nodes", "128000000".into()),
                                ("elapsed", "128.0".into()),
                            ]),
                        ))
                        .unwrap();
                    submit.push(s.elapsed().as_secs_f64());
                    assert_eq!(r.status, 200, "{}", r.text());
                }
                (lease, beat, submit)
            })
        })
        .collect();
    let started = Instant::now();
    std::thread::sleep(Duration::from_secs_f64(secs));
    stop.store(true, Ordering::Relaxed);
    let (mut lease, mut beat, mut submit) = (Vec::new(), Vec::new(), Vec::new());
    for h in handles {
        let (l, b, s) = h.join().unwrap();
        lease.extend(l);
        beat.extend(b);
        submit.extend(s);
    }
    let el = started.elapsed().as_secs_f64();
    println!(
        "clients={clients} fsync_delay_ms={} cycles/s={:.0}\n  lease     {}\n  heartbeat {}\n  submit    {}",
        arg("--fsync-delay-ms", 0.0),
        submit.len() as f64 / el,
        quantiles(lease),
        quantiles(beat),
        quantiles(submit)
    );
    for fam in ["lease", "heartbeat", "submit", "request"] {
        let h = st.metrics.family(fam).unwrap();
        println!(
            "  server-side {fam:<9} n={} mean={:.2}ms p50<={:.1}ms p99<={:.1}ms",
            h.count(),
            h.sum() / h.count().max(1) as f64 * 1e3,
            h.quantile_bound(0.5) * 1e3,
            h.quantile_bound(0.99) * 1e3
        );
    }
    let w = &st.metrics.writer_wait;
    println!(
        "  writer wait n={} mean={:.2}ms p99<={:.1}ms",
        w.count(),
        w.sum() / w.count().max(1) as f64 * 1e3,
        w.quantile_bound(0.99) * 1e3
    );
    for l in svc.metrics_text().lines().filter(|l| l.starts_with("av2_batch_inputs_sum") || l.starts_with("av2_batch_inputs_count")) {
        println!("  {l}");
    }
}

/// A closure that rewrites the bench account's hash.
fn rusqlite_open(path: &str) -> impl Fn(&str) + '_ {
    move |hash: &str| {
        let c = rusqlite::Connection::open(path).unwrap();
        c.execute("UPDATE auth_user SET password = ?1 WHERE username = 'bench'", [hash]).unwrap();
    }
}
