//! The HTTP layer end to end: a real store, the pipeline writer, the API on a
//! local port, Django-shaped accounts, and `av2-compat`'s worker scenarios
//! (the ones v1 passes, `tests/golden/v1-shapes/worker-scenarios-*.jsonl`).

#![cfg(feature = "api")]

use av2_compat::http::{HttpTransport, Request, Transport};
use av2_compat::scenarios::{self, Settings};
use av2_server::api::{self, ApiState, django};
use av2_server::pipeline::PipelineRules;
use av2_server::{Service, ServiceConfig};
use std::sync::Arc;
use std::time::Duration;

const USER: &str = "scenario_worker";
const PASSWORD: &str = "scenario-pw";
/// An account on the trusted list (`my_queue_reports_the_account_cap`).
const TRUSTED_USER: &str = "trusted_scripter";
/// The bytes of the test's reference engine binary.
const REFERENCE: &[u8] = b"a reference engine";

struct Server {
    db: std::path::PathBuf,
    base: String,
    /// Dropped first: stops the server, which holds the service.
    _api: api::Running,
    svc: Arc<api::Svc>,
    /// Dropped last, once nothing maps the store (Windows cannot delete a
    /// mapped file: a leftover store used to stay in %TEMP%).
    _dir: tempfile::TempDir,
}

/// A small store: no preallocated segments, room for a few thousand
/// positions (the default reserves about 340 MB per test).
fn small_store() -> av2_store::Config {
    av2_store::Config { seg_bytes: 1 << 20, prealloc: false, initial_positions: 4096, shard_bits: 4, ..av2_store::Config::default() }
}

fn server(gate: bool) -> Server {
    server_with(gate, |_, _| {})
}

fn server_with(gate: bool, customize: impl FnOnce(&mut ApiState, &std::path::Path)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let store = av2_store::Store::create(&dir.path().join("db"), small_store()).unwrap();
    let mut rules = PipelineRules::with_defaults(av2_model::PosId(0));
    rules.improve_distance = true; // as in production
    let (queue, stale) = api::install_publisher(&mut rules);
    // The writer's own people tables, as `main.rs` hands them to the API.
    let people = rules.people.clone();
    let svc: Arc<api::Svc> =
        Service::start(store, rules, ServiceConfig { max_batch: 256, metrics_addr: None, ..ServiceConfig::default() }).unwrap();
    let mut st = ApiState::new(svc.clone(), queue);
    st.people = Some(people);
    let accounts = dir.path().join("accounts.sqlite3").to_string_lossy().into_owned();
    django::create_test_database(
        &accounts,
        &[(USER, PASSWORD, true, false), ("disabled", "pw", false, false), (TRUSTED_USER, PASSWORD, true, false)],
    )
    .unwrap();
    st.accounts = Arc::new(django::DjangoAccounts::open(&accounts, "test-secret".into()).unwrap());
    let engines = dir.path().join("engines");
    std::fs::create_dir_all(&engines).unwrap();
    std::fs::write(engines.join("Atomic-Stockfish-test"), REFERENCE).unwrap();
    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, if gate { r#"{"mode": "enforce"}"# } else { "{}" }).unwrap();
    st.gate = av2_queue::gate::GateFiles::new(&policy, &engines);
    customize(&mut st, dir.path());
    api::start_flusher(svc.clone(), stale);
    let api = api::start_stoppable(Arc::new(st), "127.0.0.1:0", 2).unwrap();
    Server { base: format!("http://{}", api.addr), db: dir.path().join("db"), _api: api, svc, _dir: dir }
}

fn settings(gate: bool) -> Settings {
    Settings {
        username: USER.into(),
        password: PASSWORD.into(),
        machine_prefix: "v2test".into(),
        worker_build: 2026112501,
        gate_enforced: gate,
        decision_d8: true,
        engine_sha: if gate { hex::encode(<sha2::Sha256 as sha2::Digest>::digest(REFERENCE)) } else { String::new() },
    }
}

fn run(gate: bool) {
    let s = server(gate);
    let mut transport = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    let mut transcript = Vec::new();
    let verdicts = scenarios::run_all(&mut transport, &settings(gate), &[], &mut transcript);
    let mut failed = Vec::new();
    for v in &verdicts {
        eprintln!(
            "{:<24} {} {}",
            v.scenario,
            if v.skipped {
                "skip"
            } else if v.passed {
                "pass"
            } else {
                "FAIL"
            },
            v.message
        );
        if !v.passed {
            failed.push(v.scenario);
        }
    }
    if !failed.is_empty() {
        for step in &transcript {
            eprintln!("{} / {}: {} {} -> {} {}", step.scenario, step.step, step.method, step.path, step.status, step.body);
        }
    }
    assert!(failed.is_empty(), "failed scenarios: {failed:?}");
    drop(s.svc);
}

#[test]
fn worker_scenarios_gate_off() {
    run(false);
}

#[test]
fn worker_scenarios_gate_on() {
    run(true);
}

#[test]
fn headers_csrf_and_unknown_urls() {
    let s = server(false);
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    let r = t.send(&Request::get("/atomicdb/api/query")).unwrap();
    assert_eq!(r.status, 400);
    assert_eq!(r.text(), r#"{"error": "invalid fen"}"#);
    assert_eq!(r.headers.get("content-type").map(String::as_str), Some("application/json"));
    assert_eq!(r.headers.get("x-frame-options").map(String::as_str), Some("DENY"));
    assert_eq!(r.headers.get("cross-origin-opener-policy").map(String::as_str), Some("same-origin"));
    let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    let q = Request {
        method: "GET".into(),
        path: "/atomicdb/api/query".into(),
        query: vec![("fen".into(), start.into())],
        ..Request::default()
    };
    let r = t.send(&q).unwrap();
    assert_eq!((r.status, r.text()), (404, r#"{"error": "unknown position"}"#.to_string()));
    let r = t.send(&Request::post("/atomicdb/api/query", vec![("fen".into(), start.into())])).unwrap();
    assert_eq!(r.status, 403);
    assert!(r.headers.get("content-type").unwrap().starts_with("text/html"));
    let r = t.send(&Request::get("/atomicdb/api/nothing-here")).unwrap();
    assert_eq!(r.status, 404);
    let r = t.send(&Request::get("/atomicdb/api/my-queue/")).unwrap();
    assert_eq!((r.status, r.text()), (401, r#"{"error": "login required"}"#.to_string()));
    let r = t
        .send(&Request::post("/atomicdb/api/my-queue", vec![("username".into(), USER.into()), ("password".into(), PASSWORD.into())]))
        .unwrap();
    assert_eq!(
        (r.status, r.text()),
        (
            200,
            format!(
                r#"{{"account": "{USER}", "tasks": [], "total_own": 0, "total_backed": 0, "page": 1, "total_pages": 0, "max_queue_tasks": 10000, "starts_last_10_min": 0}}"#
            )
        )
    );
    let r = t.send(&Request::get("/atomicdb/api/map/v1?weight=x")).unwrap();
    assert_eq!(r.status, 400);
    assert_eq!(
        r.text(),
        r#"{"error":{"code":"invalid_weight","message":"weight must be frontier, explored or compute"},"schema":"atomicdb.map.error.v1"}"#
    );
    // A seeded request, then the same FEN through api/query.
    let form = vec![("fen".into(), start.into()), ("priority".into(), "normal".into())];
    let r = t.send(&Request::post("/atomicdb/api/request", form)).unwrap();
    assert_eq!(r.status, 200, "{}", r.text());
    let body = r.text();
    assert!(body.starts_with(r#"{"status": "queued", "ahead": 0, "key": ""#), "{body}");
    assert!(body.contains(r#""seeded": true"#), "{body}");
    let r = t.send(&q).unwrap();
    assert_eq!(r.status, 200, "{}", r.text());
}

/// `my-queue`'s `max_queue_tasks` is the cap the writer applies to this
/// account at the time of the call: the trusted cap for an account on the
/// writer's trusted list, the ordinary cap otherwise, and a trust change is
/// seen by the next call.
#[test]
fn my_queue_reports_the_account_cap() {
    let mut people = None;
    let s = server_with(false, |st, _| {
        let p = st.people.clone().unwrap();
        p.write().unwrap().trusted.insert(TRUSTED_USER.to_string());
        people = Some(p);
    });
    let people = people.unwrap();
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    let cap_of = |t: &mut HttpTransport, user: &str| -> serde_json::Value {
        let form = vec![("username".into(), user.into()), ("password".into(), PASSWORD.into())];
        let r = t.send(&Request::post("/atomicdb/api/my-queue/", form)).unwrap();
        assert_eq!(r.status, 200, "{}", r.text());
        let v: serde_json::Value = serde_json::from_str(&r.text()).unwrap();
        assert_eq!(v["account"], user);
        v["max_queue_tasks"].clone()
    };
    assert_eq!(cap_of(&mut t, USER), serde_json::json!(av2_queue::consts::REQUEST_QUEUE_MAX));
    assert_eq!(cap_of(&mut t, TRUSTED_USER), serde_json::json!(av2_queue::consts::TRUSTED_REQUEST_QUEUE_MAX));
    assert_eq!((av2_queue::consts::REQUEST_QUEUE_MAX, av2_queue::consts::TRUSTED_REQUEST_QUEUE_MAX), (10_000, 50_000));
    // Trust removed (the operator's `trust-remove`): the next call says so.
    people.write().unwrap().trusted.remove(TRUSTED_USER);
    assert_eq!(cap_of(&mut t, TRUSTED_USER), serde_json::json!(av2_queue::consts::REQUEST_QUEUE_MAX));
}

/// Your own waiting request asked again: a script's is low, so it can be the
/// first of the low ones and still wait behind the normal ones.  The answer
/// says so, and `priority=normal` moves it (math_god, 29-Dec-2026).
#[test]
fn asking_again_says_why_a_low_request_stays() {
    let s = server(false);
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    let mut ask = |fen: &str, normal: bool| -> serde_json::Value {
        let mut form = vec![("fen".into(), fen.into()), ("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
        if normal {
            form.push(("priority".into(), "normal".into()));
        }
        let r = t.send(&Request::post("/atomicdb/api/request", form)).unwrap();
        assert_eq!(r.status, 200, "{}", r.text());
        serde_json::from_str(&r.text()).unwrap()
    };
    let (other, low) =
        ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1");
    assert_eq!(ask(other, true)["status"], "queued");
    assert_eq!(ask(low, false)["status"], "queued");
    let again = ask(low, false);
    assert_eq!((&again["status"], &again["priority"]), (&"already-requested".into(), &"low".into()));
    assert!(again["reason"].as_str().unwrap().contains("send priority=normal"), "{again}");
    let lifted = ask(low, true);
    assert_eq!((&lifted["status"], &lifted["priority"], lifted.get("reason")), (&"moved-to-front".into(), &"normal".into(), None));
    let first = ask(low, true);
    assert_eq!(
        (&first["status"], &first["reason"]),
        (&"already-requested".into(), &"it is already the first of your waiting requests".into())
    );
}

/// `my-queue`'s places come from a shared merge kept `PLACES_TTL` (v1's 20 s
/// cache): a request made after that merge has no place (`ahead` null) until
/// the next one, instead of a merge of the service order on every call.
#[test]
fn my_queue_places_are_cached() {
    let s = server(false);
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    let request = |t: &mut HttpTransport, fen: &str| {
        let form = vec![("fen".into(), fen.into()), ("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
        let r = t.send(&Request::post("/atomicdb/api/request", form)).unwrap();
        assert!(r.status == 200 && r.text().contains(r#""status": "queued""#), "{}", r.text());
    };
    let rows_when = |t: &mut HttpTransport, n: usize| -> Vec<serde_json::Value> {
        for _ in 0..100 {
            let form = vec![("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
            let r = t.send(&Request::post("/atomicdb/api/my-queue/", form)).unwrap();
            let v: serde_json::Value = serde_json::from_str(&r.text()).unwrap();
            if v["total_own"].as_u64().unwrap() as usize >= n {
                return v["tasks"].as_array().unwrap().clone();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the copy never showed {n} requests");
    };
    request(&mut t, "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1");
    let first = rows_when(&mut t, 1);
    assert_eq!(first[0]["ahead"], 0, "{first:?}");
    let first_id = first[0]["task_id"].clone();
    request(&mut t, "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1");
    let both = rows_when(&mut t, 2);
    for r in &both {
        if r["task_id"] == first_id {
            assert_eq!(r["ahead"], 0, "{r}");
        } else {
            assert_eq!((&r["ahead"], &r["eta"]), (&serde_json::Value::Null, &serde_json::json!("unknown")), "newer than the merge: {r}");
        }
    }
}

/// `my-queue` paging: `total_own` counts every live own task whatever the
/// page, `offset`/`limit` walk the own list in its usual order, a page past
/// the end is empty, and `limit=0` answers only the totals.
#[test]
fn my_queue_pages_the_own_tasks() {
    // A zero ttl: every call merges, so the places follow the published copy
    // while the test waits for it (production keeps a merge 20 s).
    let s = server_with(false, |st, _| st.places = Arc::new(av2_queue::eta::PlacesCache::new(0)));
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    let fens = [
        "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
        "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1",
        "rnbqkbnr/pppppppp/8/8/3P4/8/PPP1PPPP/RNBQKBNR b KQkq - 0 1",
        "rnbqkbnr/pppppppp/8/8/2P5/8/PP1PPPPP/RNBQKBNR b KQkq - 0 1",
        "rnbqkbnr/pppppppp/8/8/8/5N2/PPPPPPPP/RNBQKB1R b KQkq - 1 1",
    ];
    for fen in fens {
        let form = vec![("fen".into(), fen.into()), ("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
        let r = t.send(&Request::post("/atomicdb/api/request", form)).unwrap();
        assert!(r.status == 200 && r.text().contains(r#""status": "queued""#), "{}", r.text());
    }
    let page = |t: &mut HttpTransport, query: &[(&str, &str)]| -> serde_json::Value {
        let req = Request {
            query: query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            ..Request::post("/atomicdb/api/my-queue/", vec![("username".into(), USER.into()), ("password".into(), PASSWORD.into())])
        };
        let r = t.send(&req).unwrap();
        assert_eq!(r.status, 200, "{}", r.text());
        serde_json::from_str(&r.text()).unwrap()
    };
    let ids =
        |v: &serde_json::Value| -> Vec<i64> { v["tasks"].as_array().unwrap().iter().map(|r| r["task_id"].as_i64().unwrap()).collect() };
    // The API reads a published copy of the queue (`start_flusher`): wait
    // until it shows the five requests.
    let mut all = page(&mut t, &[]);
    for _ in 0..100 {
        if all["total_own"].as_u64().unwrap() as usize >= fens.len() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        all = page(&mut t, &[]);
    }
    let total = all["total_own"].as_u64().unwrap() as usize;
    assert_eq!(total, fens.len(), "{all}");
    assert_eq!(all["total_backed"], 0);
    let every = ids(&all);
    assert_eq!(every.len(), total, "the default page holds them all (under 200)");
    // The estimate (av2_queue::eta): every waiting row has its place in the
    // visitor queue, distinct and starting at 0; with no measured pace (no
    // start in the last ten minutes) the time is unknown, never invented.
    assert_eq!(all["starts_last_10_min"], 0);
    let mut places: Vec<u64> =
        all["tasks"].as_array().unwrap().iter().map(|r| r["ahead"].as_u64().expect("a waiting row's place")).collect();
    places.sort();
    assert_eq!(places, (0..total as u64).collect::<Vec<_>>(), "{all}");
    for r in all["tasks"].as_array().unwrap() {
        assert_eq!(
            (&r["state"], &r["eta_seconds"], &r["eta"]),
            (&serde_json::json!("PENDING"), &serde_json::Value::Null, &serde_json::json!("unknown")),
            "{r}"
        );
    }
    assert_eq!(ids(&page(&mut t, &[("limit", "5000")])), every);
    assert_eq!(ids(&page(&mut t, &[("limit", "99999")])), every, "limit is clamped, not refused");
    let mid = page(&mut t, &[("offset", "1"), ("limit", "2")]);
    assert_eq!(ids(&mid), every[1..3].to_vec());
    assert_eq!(mid["total_own"].as_u64().unwrap() as usize, total);
    let tail = page(&mut t, &[("offset", &(total - 1).to_string())]);
    assert_eq!(ids(&tail), vec![*every.last().unwrap()]);
    assert!(ids(&page(&mut t, &[("offset", &total.to_string())])).is_empty());
    let none = page(&mut t, &[("limit", "0")]);
    assert!(ids(&none).is_empty());
    assert_eq!(none["total_own"].as_u64().unwrap() as usize, total);
    // `page` (1-based, size `limit`): 5 tasks in pages of 2 are 3 pages.
    let nums = |v: &serde_json::Value| (v["page"].as_u64().unwrap(), v["total_pages"].as_u64().unwrap());
    assert_eq!(nums(&all), (1, 1), "the default answer is page 1");
    let p1 = page(&mut t, &[("page", "1"), ("limit", "2")]);
    assert_eq!((ids(&p1), nums(&p1)), (every[0..2].to_vec(), (1, 3)));
    let p2 = page(&mut t, &[("page", "2"), ("limit", "2"), ("offset", "0")]);
    assert_eq!((ids(&p2), nums(&p2)), (every[2..4].to_vec(), (2, 3)), "page wins over offset");
    let p3 = page(&mut t, &[("page", "3"), ("limit", "2")]);
    assert_eq!((ids(&p3), nums(&p3)), (every[4..5].to_vec(), (3, 3)), "the last, partial page");
    let p4 = page(&mut t, &[("page", "4"), ("limit", "2")]);
    assert_eq!((ids(&p4), nums(&p4)), (Vec::new(), (4, 3)), "beyond the end: empty, not an error");
    assert_eq!(p4["total_own"].as_u64().unwrap() as usize, total);
}

/// The rollback's contract (docs/ops.md section 10): an accepted submit logs
/// `SearchLanded` with the form's replayed fields as strings, the account
/// and the receipt time, and never the password or the lease token.
#[test]
fn an_accepted_submit_logs_the_form_for_the_rollback() {
    let s = server(false);
    let mut transport = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    let mut transcript = Vec::new();
    let verdicts = scenarios::run_all(&mut transport, &settings(false), &["lease-heartbeat-submit".to_string()], &mut transcript);
    assert!(verdicts.iter().all(|v| v.passed), "{verdicts:?}");
    let mut landed = Vec::new();
    for dir in av2_server::explain::fact_dirs(&s.db) {
        av2_store::log::for_each_frame(&dir, |_, fr| {
            for f in av2_facts::decode_all(fr.facts).unwrap() {
                if let av2_facts::Fact::SearchLanded(l) = f {
                    landed.push(l);
                }
            }
            Ok(())
        })
        .unwrap();
    }
    assert_eq!(landed.len(), 1, "one accepted submit, one SearchLanded");
    let l = &landed[0];
    assert_eq!(l.account, USER);
    assert!(l.received_unix_ms > 1_700_000_000_000);
    assert_eq!(l.position.len(), 64);
    let form: serde_json::Value = serde_json::from_str(&l.payload.0).unwrap();
    let o = form.as_object().unwrap();
    for k in ["task_id", "lines", "nodes", "elapsed", "machine", "engine_sha", "searchmoves"] {
        assert!(o.get(k).is_some_and(|v| v.is_string()), "{k} in {o:?}");
    }
    assert_eq!(o["task_id"].as_str().unwrap(), l.task.to_string());
    assert!(serde_json::from_str::<serde_json::Value>(o["lines"].as_str().unwrap()).unwrap().is_array());
    assert!(!o.contains_key("password") && !o.contains_key("lease_token") && !o.contains_key("username"));
    assert!(!l.payload.0.contains(PASSWORD));
}

/// A stop right after a worker's result was accepted (production,
/// 4-Dec-2026): `api/submit` through the HTTP layer, then at once what
/// SIGTERM does (`Drain::wait`).  The drain returns only once the result
/// has landed, and a submit after the drain began is refused with a 503
/// (nothing written; the worker retries it after the restart).
#[test]
fn a_stop_after_an_accepted_submit_waits_for_its_landing() {
    use av2_server::api::landing::{Drain, LanderLandings, Landings};
    let mut hold: Option<(Arc<Drain>, Arc<LanderLandings>)> = None;
    let s = server_with(false, |st, _| {
        let l = Arc::new(LanderLandings::start(st.svc.clone(), av2_server::landing::Lander::new(st.reader.clone()), 1));
        st.landings = l.clone();
        hold = Some((st.drain.clone(), l));
    });
    let (drain, landings) = hold.unwrap();
    let mut transport = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    let mut transcript = Vec::new();
    let verdicts = scenarios::run_all(&mut transport, &settings(false), &["lease-heartbeat-submit".to_string()], &mut transcript);
    assert!(verdicts.iter().all(|v| v.passed), "{verdicts:?}");
    let r = drain.wait(&*landings, Duration::from_secs(60));
    assert!(r.drained, "{r:?}");
    assert_eq!(landings.outstanding(), 0);
    assert_eq!(landings.landed.load(std::sync::atomic::Ordering::SeqCst), 1, "the accepted result landed before the drain returned");
    // The log agrees: nothing accepted is left for a restart to re-land.
    assert!(av2_server::recovery::PendingLandings::rebuild(&s.db, None).unwrap().claims().is_empty());
    // A submit once the drain began: refused before the writer.
    let form: Vec<(String, String)> = [("username", USER), ("password", PASSWORD), ("task_id", "1"), ("lines", "[]")]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let resp = transport.send(&Request::post("/atomicdb/api/submit", form)).unwrap();
    assert_eq!(resp.status, 503, "{}", resp.text());
}

/// `api/request-children` end to end: a FEN the tree does not have is
/// seeded, every move becomes a node with its edge (Click without completing
/// the parent, then one Complete marks the parent expanded), each child gets
/// a request; asked again the same address is told `already-requested`;
/// `select` names moves and echoes the illegal ones.
#[test]
fn request_children_seeds_links_completes_and_requests() {
    let s = server(false);
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
    let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    let form = |extra: &[(&str, &str)]| {
        let mut f: Vec<(String, String)> = vec![("fen".into(), start.into())];
        f.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        f
    };
    let r = t.send(&Request::post("/atomicdb/api/request-children", form(&[]))).unwrap();
    assert_eq!(r.status, 200, "{}", r.text());
    let v: serde_json::Value = serde_json::from_str(&r.text()).unwrap();
    assert!(r.text().starts_with(r#"{"key": ""#), "{}", r.text());
    assert_eq!(v["seeded"], true);
    assert_eq!(v["status"], "done");
    assert_eq!(v["queued"].as_array().unwrap().len(), 20);
    assert_eq!(v["skipped"].as_array().unwrap().len(), 0);
    let row = &v["queued"][0];
    let keys: Vec<&str> = row.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys.len(), 6, "{row}");
    assert_eq!(row["task_state"], "waiting");
    assert_eq!(row["priority"], "low");
    assert_eq!(v["counts"], serde_json::json!({"queued": 20}));
    // The parent is expanded: api/query lists its twenty moves.
    let q = Request {
        method: "GET".into(),
        path: "/atomicdb/api/query".into(),
        query: vec![("fen".into(), start.into())],
        ..Request::default()
    };
    let r = t.send(&q).unwrap();
    let qv: serde_json::Value = serde_json::from_str(&r.text()).unwrap();
    assert_eq!(qv["moves"].as_array().unwrap().len(), 20, "{}", r.text());
    // Again from the same address: every child already requested.
    let r = t.send(&Request::post("/atomicdb/api/request-children", form(&[]))).unwrap();
    let v: serde_json::Value = serde_json::from_str(&r.text()).unwrap();
    assert_eq!(v["seeded"], false);
    assert_eq!(v["queued"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(v["counts"]["already-requested"], 20, "{v}");
    // `select`: named moves, illegal tokens echoed in the order given.
    let r = t.send(&Request::post("/atomicdb/api/request-children", form(&[("select", "e2e4, zz9")]))).unwrap();
    let v: serde_json::Value = serde_json::from_str(&r.text()).unwrap();
    let skipped = v["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 2, "{v}");
    assert_eq!(skipped[0]["move"], "e2e4");
    assert_eq!(skipped[1], serde_json::json!({"move": "zz9", "key": null, "reason": "illegal"}));
    let r = t.send(&Request::post("/atomicdb/api/request-children", form(&[("select", "zz9")]))).unwrap();
    assert_eq!(r.status, 400);
    let r = t.send(&Request::post("/atomicdb/api/request-children", form(&[("budget", "10000000000")]))).unwrap();
    assert_eq!(r.status, 400);
}

/// `api/request-children` with `search=0` (jean_heibig, 22-Dec-2026): the
/// moves enter the tree and nothing is queued.
#[test]
fn request_children_without_a_search_only_adds() {
    let s = server(false);
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
    let fen = "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1";
    let mut call = |login: bool, extra: &[(&str, &str)]| {
        let mut f: Vec<(String, String)> = vec![("fen".into(), fen.into())];
        if login {
            f.extend([("username".into(), USER.into()), ("password".into(), PASSWORD.into())]);
        }
        f.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let r = t.send(&Request::post("/atomicdb/api/request-children", f)).unwrap();
        (r.status, serde_json::from_str::<serde_json::Value>(&r.text()).unwrap())
    };
    let (status, v) = call(false, &[("search", "0")]);
    assert_eq!((status, v["reason"].as_str()), (403, Some("search=0 needs your username and password")), "{v}");
    let (status, v) = call(true, &[("search", "no")]);
    assert_eq!(status, 400, "{v}");
    // Named moves, an illegal one among them.
    let (status, v) = call(true, &[("search", "0"), ("select", "e7e5,zz9")]);
    assert_eq!(status, 200, "{v}");
    assert_eq!((v["seeded"].as_bool(), v["status"].as_str()), (Some(true), Some("done")), "{v}");
    assert_eq!(v["counts"], serde_json::json!({"queued": 0, "added": 1, "illegal": 1}), "{v}");
    assert_eq!(v["added"][0]["move"], "e7e5");
    assert_eq!(v["added"][0]["key"].as_str().map(str::len), v["key"].as_str().map(str::len), "{v}");
    // Every other reply.
    let (_, v) = call(true, &[("search", "0")]);
    assert_eq!(v["counts"], serde_json::json!({"queued": 0, "added": 19, "in-tree": 1}), "{v}");
    assert_eq!(v["skipped"][0]["move"], "e7e5");
    let (_, v) = call(true, &[("search", "0")]);
    assert_eq!(v["status"], "nothing-to-do", "{v}");
    assert_eq!(v["counts"], serde_json::json!({"queued": 0, "added": 0, "in-tree": 20}), "{v}");
    // Without `search=0` the same twenty are still unanalysed and unasked for.
    let (_, v) = call(true, &[]);
    assert_eq!(v["counts"], serde_json::json!({"queued": 20}), "{v}");
    assert!(v.get("added").is_none(), "only a search=0 answer has it: {v}");
}

/// A search with more than v1's 32 lines lands (23-Dec-2026).
#[test]
fn a_search_with_34_lines_lands() {
    let s = server(false);
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
    let mut call = |door: &str, extra: &[(&str, &str)]| {
        let mut f: Vec<(String, String)> = vec![("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
        f.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let r = t.send(&Request::post(&format!("/atomicdb/api/{door}"), f)).unwrap();
        (r.status, serde_json::from_str::<serde_json::Value>(&r.text()).unwrap())
    };
    // 34 legal moves for Black in the second one.
    let white = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    let black = "r1bqk2r/ppp2ppp/2n5/3pp3/1b1P4/2N5/PPP2PPP/R1BQKB1R b KQkq - 0 1";
    let mut tasks = Vec::new();
    for (machine, fen) in [("m1", white), ("m2", black)] {
        assert_eq!(call("request", &[("fen", fen)]).1["status"], "queued");
        let (status, v) =
            call("lease", &[("machine", machine), ("threads", "8"), ("worker_build", "2147483647"), ("lease_session", machine)]);
        assert_eq!((status, v["tasks"][0]["fen"].as_str()), (200, Some(fen)), "{v}");
        tasks.push(v["tasks"][0].clone());
    }
    let moves: Vec<String> = av2_landing::link::prepare_moves(black).unwrap().iter().map(|(m, _)| m.to_uci()).collect();
    assert!(moves.len() > 32, "{}", moves.len());
    let lines: Vec<serde_json::Value> = moves
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let raw = format!("info depth 30 seldepth 40 multipv {} score cp {i} nodes 128000000 pv {m} a2a3", i + 1);
            serde_json::json!({"move": m, "eval_cp": i, "mate": null, "pv": [m, "a2a3"], "raw": raw})
        })
        .collect();
    let (id, lines) = (tasks[1]["id"].to_string(), serde_json::Value::Array(lines).to_string());
    let token = tasks[1]["lease_token"].as_str().unwrap();
    let (status, v) =
        call("submit", &[("machine", "m2"), ("task_id", &id), ("lease_token", token), ("nodes", "128000000"), ("lines", &lines)]);
    assert_eq!(status, 200, "{v}");
}

/// `AV2_LOOK_NODES` (Max, 28-Dec-2026): only a search with Black to move is
/// asked to look at the other replies, and never when it is off.
#[test]
fn a_black_search_is_asked_for_a_quick_look() {
    let white = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    let black = "r1bqk2r/ppp2ppp/2n5/3pp3/1b1P4/2N5/PPP2PPP/R1BQKB1R b KQkq - 0 1";
    for (nodes, asked) in [(0, None), (10_000, Some(10_000))] {
        let s = server_with(false, |st, _| st.look_nodes = nodes);
        let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
        let mut call = |door: &str, extra: &[(&str, &str)]| {
            let mut f: Vec<(String, String)> = vec![("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
            f.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
            let r = t.send(&Request::post(&format!("/atomicdb/api/{door}"), f)).unwrap();
            serde_json::from_str::<serde_json::Value>(&r.text()).unwrap()
        };
        for (machine, fen, look) in [("m1", white, None), ("m2", black, asked)] {
            assert_eq!(call("request", &[("fen", fen)])["status"], "queued");
            let v = call("lease", &[("machine", machine), ("threads", "8"), ("worker_build", "2147483647"), ("lease_session", machine)]);
            assert_eq!(v["tasks"][0]["fen"].as_str(), Some(fen), "{v}");
            assert_eq!(v["tasks"][0].get("look").and_then(|l| l.as_i64()), look, "{v}");
        }
    }
}

/// `AV2_WORKER_PROVARI` (Max, 30-Dec-2026): only a worker that can run
/// provari is asked to, and never when it is off.
#[test]
fn a_worker_with_provari_is_asked_for_a_proof() {
    let after = |m: &str| format!("rnbqkbnr/pppppppp/8/8/8/{m} b KQkq - 0 1");
    for (seconds, asked) in [(0, None), (10, Some(10))] {
        let s = server_with(false, |st, _| st.prove_seconds = seconds);
        let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
        let mut call = |door: &str, extra: &[(&str, &str)]| {
            let mut f: Vec<(String, String)> = vec![("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
            f.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
            let r = t.send(&Request::post(&format!("/atomicdb/api/{door}"), f)).unwrap();
            serde_json::from_str::<serde_json::Value>(&r.text()).unwrap()
        };
        for (machine, prover, fen, wanted) in
            [("m1", "", after("P7/1PPPPPPP/RNBQKBNR"), None), ("m2", "1", after("1P6/P1PPPPPP/RNBQKBNR"), asked)]
        {
            assert_eq!(call("request", &[("fen", &fen)])["status"], "queued");
            let v = call(
                "lease",
                &[("machine", machine), ("threads", "8"), ("worker_build", "2147483647"), ("lease_session", machine), ("prover", prover)],
            );
            assert_eq!(v["tasks"][0]["prove"]["seconds"].as_i64(), wanted, "{v}");
        }
    }
}

/// `AV2_PROVE_WINS` (Max, 30-Dec-2026): one lease in two brings the next
/// position of the list that is open, to a worker that says it has time.
#[test]
fn a_lease_can_bring_a_win_to_prove() {
    let after = |m: &str| format!("rnbqkbnr/pppppppp/8/8/8/{m} b KQkq - 0 1");
    let fens = [after("P7/1PPPPPPP/RNBQKBNR"), after("1P6/P1PPPPPP/RNBQKBNR"), after("2P5/PP1PPPPP/RNBQKBNR")];
    let mut made = None;
    let s = server_with(false, |st, dir| {
        let w = Arc::new(api::wins::Wins::open(&dir.join("wins"), (60, 2)).unwrap());
        st.wins = Some(w.clone());
        made = Some((w, dir.join("wins")));
    });
    let (wins, dir) = made.unwrap();
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
    let mut call = |door: &str, extra: &[(&str, &str)]| {
        let mut f: Vec<(String, String)> = vec![("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
        f.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let r = t.send(&Request::post(&format!("/atomicdb/api/{door}"), f)).unwrap();
        serde_json::from_str::<serde_json::Value>(&r.text()).unwrap()
    };
    for fen in &fens {
        assert_eq!(call("request", &[("fen", fen)])["status"], "queued");
    }
    let reader = s.svc.reader();
    assert!(!wins.step(&reader).unwrap(), "no list yet");
    let key = |fen: &str| av2_chess::key_of(fen).to_hex();
    // A key the tree does not have is passed over.
    let list = format!("{} w-below x\n{} w-own y\n{} b-tables-own z\n", key(&after("8/PPPPPPPP/RNBQKBNR")), key(&fens[1]), key(&fens[2]));
    std::fs::write(dir.join("list.txt"), &list).unwrap();
    assert!(wins.step(&reader).unwrap() && !wins.step(&reader).unwrap());
    let mut lease = |machine: &str, says: &str| {
        let form = [("machine", machine), ("threads", "8"), ("worker_build", "2147483647"), ("lease_session", machine), ("wins", says)];
        call("lease", &form)["tasks"][0].clone()
    };
    // The last one asks again, as after an answer that got lost.
    let given = [lease("m1", "1"), lease("m2", ""), lease("m3", "1"), lease("m3", "1")];
    let given = given.map(|t| (t["id"].is_u64(), t.get("win").cloned()));
    let win = serde_json::json!({ "key": key(&fens[1]), "fen": fens[1], "attacker": "white", "seconds": 60, "memory_mb": 300 });
    assert_eq!(given, [(true, None), (true, None), (true, Some(win.clone())), (true, Some(win))]);
    assert_eq!(std::fs::read_to_string(dir.join("given.txt")).unwrap(), format!("{}\n", key(&fens[1])));
    // It goes on there after a restart, and at the top of another list.
    wins.save().unwrap();
    let again = api::wins::Wins::open(&dir, (60, 1)).unwrap();
    assert!(again.step(&reader).unwrap());
    let said = |w: av2_view::json::Json, word: &str| w.get(word).unwrap().as_str().unwrap().to_string();
    let next = || again.take(&reader, "token", 1, false).map(|w| said(w, "fen"));
    // A browser that asks again at once gets the same one, and who wins.
    let browse = |now: i64| again.browse(&reader, "ana", "", now).map(|w| said(w, "attacker"));
    assert_eq!((browse(10_000), browse(14_999), browse(15_000)), (Some("black".into()), Some("black".into()), None));
    assert_eq!(next(), None);
    std::fs::write(dir.join("list.txt"), key(&fens[0])).unwrap();
    assert!(again.step(&reader).unwrap());
    assert_eq!((next(), again.place().given), (Some(fens[0].clone()), 1));
}

/// jean_heibig, 31-Dec-2026: a machine that only runs provari takes several
/// wins at a time, when its account is trusted.
#[test]
fn a_trusted_account_takes_several_wins() {
    let after = |m: &str| format!("rnbqkbnr/pppppppp/8/8/8/{m} b KQkq - 0 1");
    let fens = [after("P7/1PPPPPPP/RNBQKBNR"), after("1P6/P1PPPPPP/RNBQKBNR"), after("2P5/PP1PPPPP/RNBQKBNR")];
    let mut made = None;
    let s = server_with(false, |st, dir| {
        st.people.as_ref().unwrap().write().unwrap().trusted.insert(TRUSTED_USER.to_string());
        let w = Arc::new(api::wins::Wins::open(&dir.join("wins"), (3, 6)).unwrap());
        st.wins = Some(w.clone());
        made = Some((w, dir.join("wins")));
    });
    let (wins, dir) = made.unwrap();
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
    let mut call = |door: &str, user: &str, more: (&str, &str)| {
        let form = [("username", user), ("password", PASSWORD), more].map(|(k, v)| (k.to_string(), v.to_string()));
        let r = t.send(&Request::post(&format!("/atomicdb/api/{door}"), form.to_vec())).unwrap();
        (r.status, serde_json::from_str::<serde_json::Value>(&r.text()).unwrap())
    };
    for fen in &fens {
        assert_eq!(call("request", USER, ("fen", fen)).1["status"], "queued");
    }
    let list: String = fens.iter().map(|fen| format!("{} w-own\n", av2_chess::key_of(fen).to_hex())).collect();
    std::fs::write(dir.join("list.txt"), list).unwrap();
    assert!(wins.step(&s.svc.reader()).unwrap());
    assert_eq!((call("prove-list", USER, ("n", "2")).0, wins.place().given), (403, 0));
    let mut take = |n: &str| {
        let (status, said) = call("prove-list", TRUSTED_USER, ("n", n));
        let wins = said["wins"].as_array().unwrap().clone();
        assert!(status == 200 && wins.iter().all(|w| w["seconds"] == 3 && w["attacker"] == "white"), "{said}");
        wins.iter().map(|w| w["fen"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    assert_eq!((take("2"), take("64"), take("64")), (fens[..2].to_vec(), fens[2..].to_vec(), Vec::new()));
}

/// `next=1` in a submit (celierra, 29-Dec-2026): the answer brings the next
/// lease, the same one when the submit is sent again; without the word the
/// answer has no `tasks`.
#[test]
fn a_submit_can_bring_the_next_task() {
    let s = server(false);
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
    let mut call = |door: &str, extra: &[(&str, &str)]| {
        let mut f: Vec<(String, String)> = [("username", USER), ("password", PASSWORD), ("machine", "m1"), ("threads", "8")]
            .iter()
            .chain(extra)
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        f.push(("worker_build".into(), "2147483647".into()));
        let r = t.send(&Request::post(&format!("/atomicdb/api/{door}"), f)).unwrap();
        (r.status, serde_json::from_str::<serde_json::Value>(&r.text()).unwrap())
    };
    let after = |m: &str| format!("rnbqkbnr/pppppppp/8/8/8/{m} b KQkq - 0 1");
    let fens = [after("P7/1PPPPPPP/RNBQKBNR"), after("1P6/P1PPPPPP/RNBQKBNR"), after("2P5/PP1PPPPP/RNBQKBNR")];
    for fen in &fens {
        assert_eq!(call("request", &[("fen", fen)]).1["status"], "queued");
    }
    let line = r#"[{"move": "a7a6", "eval_cp": 12, "mate": null, "pv": ["a7a6"], "raw": "info depth 9 multipv 1 score cp 12 nodes 5000 pv a7a6"}]"#;
    let mut task = call("lease", &[("lease_session", "one")]).1["tasks"][0].clone();
    let mut seen = vec![task["id"].clone()];
    for (session, next) in [("two", true), ("three", true), ("four", false)] {
        let (id, token) = (task["id"].to_string(), task["lease_token"].as_str().unwrap().to_string());
        let mut form =
            vec![("task_id", id.as_str()), ("lease_token", &token), ("nodes", "5000"), ("lines", line), ("lease_session", session)];
        if next {
            form.push(("next", "1"));
        }
        let (status, v) = call("submit", &form);
        assert_eq!((status, &v["ok"], v.get("tasks").is_some()), (200, &serde_json::json!(true), next), "{v}");
        if !next {
            break;
        }
        assert!(v["summary"]["queued"].as_bool() == Some(true) && !seen.contains(&v["tasks"][0]["id"]), "{v}");
        // The answer got lost and the worker sends it again: the same lease.
        let (_, again) = call("submit", &form);
        assert_eq!((&again["dup"], &again["tasks"][0]["id"]), (&serde_json::json!(true), &v["tasks"][0]["id"]), "{again}");
        task = again["tasks"][0].clone();
        seen.push(task["id"].clone());
    }
}

/// `AV2_NEW_NET_ONLY` (math_god, 31-Dec-2026): an engine with an old net gets
/// no search, neither with a lease nor after its last one, which still
/// counts.  The same for macOS, which has no newer engine yet (jean_heibig).
#[test]
fn an_old_net_gets_no_search() {
    use av2_model::{GraphRead, PosId};
    use av2_queue::{Input, MintPlan, MintTask, Source};
    use av2_server::pipeline::PipelineInput;
    const OLD: &str = "e273e31ff99d";
    let sha = |head: &str| format!("{head}{}", "0".repeat(64 - head.len()));
    let line = r#"[{"move": "a2a3", "eval_cp": 12, "mate": null, "pv": ["a2a3"], "raw": "info depth 9 multipv 1 score cp 12 nodes 5000 pv a2a3"}]"#;
    // The strict rule, the engine, whether it gets a search.
    for (strict, engine, gets) in [(false, OLD, true), (true, OLD, false), (true, "74339e240af5", false), (true, "c59c0bebe8a2", true)] {
        let s = server_with(false, |st, _| st.new_net_only = strict);
        let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let f = [("username", USER), ("password", PASSWORD), ("fen", start), ("search", "0"), ("select", "a2a3")];
        let f = f.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert_eq!(t.send(&Request::post("/atomicdb/api/request-children", f)).unwrap().status, 200);
        let pos = s.svc.reader().read(|v| (0..v.len()).find(|&i| v.fen(PosId(i)).as_deref() == Some(start))).unwrap();
        let task = MintTask { pos, budget: 64_000_000, multipv: 5, source: Source::Auto, arm: String::new() };
        let plan = MintPlan { tasks: vec![task], ..Default::default() };
        s.svc.submit(PipelineInput::Queue(Box::new(Input::Mint { now, plan }))).recv().unwrap().unwrap();
        let mut call = |door: &str, engine: &str, extra: &[(&str, &str)]| {
            let own = [("username", USER), ("password", PASSWORD), ("machine", "m1"), ("threads", "8"), ("worker_build", "2027010201")];
            let mut f: Vec<(String, String)> = own.iter().chain(extra).map(|(k, v)| (k.to_string(), v.to_string())).collect();
            f.push(("engine_sha".into(), sha(engine)));
            let r = t.send(&Request::post(&format!("/atomicdb/api/{door}"), f)).unwrap();
            (r.status, serde_json::from_str::<serde_json::Value>(&r.text()).unwrap())
        };
        let (status, v) = call("lease", engine, &[("lease_session", "one")]);
        if !gets {
            assert_eq!((status, v["error"].as_str()), (400, Some("upgrade-required")), "{v}");
            continue;
        }
        assert_eq!((status, v["tasks"].as_array().unwrap().len()), (200, 1), "{engine}: {v}");
        // What an old engine still had in hand counts; nothing comes after it.
        let (id, token) = (v["tasks"][0]["id"].to_string(), v["tasks"][0]["lease_token"].as_str().unwrap().to_string());
        let form = [
            ("task_id", id.as_str()),
            ("lease_token", &token),
            ("nodes", "5000"),
            ("lines", line),
            ("lease_session", "two"),
            ("next", "1"),
        ];
        let (status, v) = call("submit", OLD, &form);
        assert_eq!((status, v["summary"]["queued"].as_bool()), (200, Some(true)), "{v}");
        assert_eq!(v.get("tasks").is_none(), strict, "{v}");
    }
}

/// `AV2_LEASE_BATCH` (Max, 29-Dec-2026): a worker that can hold several
/// searches gets the small ones together, and sends each on its own; one that
/// does not say it, and every worker while it is off, gets one.
#[test]
fn small_searches_come_in_one_lease() {
    use av2_model::{GraphRead, PosId};
    use av2_queue::{Input, MintPlan, MintTask, Source};
    use av2_server::pipeline::PipelineInput;
    let after = |m: &str| format!("rnbqkbnr/pppppppp/8/8/8/{m} b KQkq - 0 1");
    let fens = [after("P7/1PPPPPPP/RNBQKBNR"), after("1P6/P1PPPPPP/RNBQKBNR"), after("2P5/PP1PPPPP/RNBQKBNR")];
    let line = r#"[{"move": "a7a6", "eval_cp": 12, "mate": null, "pv": ["a7a6"], "raw": "info depth 9 multipv 1 score cp 12 nodes 5000 pv a7a6"}]"#;
    for (limit, said, together) in [(1, "8", 1), (4, "", 1), (4, "x", 1), (2, "8", 2), (4, "8", 3)] {
        let s = server_with(false, |st, _| st.lease_batch = limit);
        let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
        let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let f = [("username", USER), ("password", PASSWORD), ("fen", start), ("search", "0"), ("select", "a2a3,b2b3,c2c3")];
        let f = f.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        assert_eq!(t.send(&Request::post("/atomicdb/api/request-children", f)).unwrap().status, 200);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        for fen in &fens {
            let pos = s.svc.reader().read(|v| (0..v.len()).find(|&i| v.fen(PosId(i)).as_deref() == Some(fen))).unwrap();
            let task = MintTask { pos, budget: 8_000_000, multipv: 5, source: Source::Auto, arm: String::new() };
            let plan = MintPlan { tasks: vec![task], ..Default::default() };
            s.svc.submit(PipelineInput::Queue(Box::new(Input::Mint { now, plan }))).recv().unwrap().unwrap();
        }
        let mut call = |door: &str, extra: &[(&str, &str)]| {
            let mut f: Vec<(String, String)> = [("username", USER), ("password", PASSWORD), ("machine", "m1"), ("threads", "8")]
                .iter()
                .chain(extra)
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            f.push(("worker_build".into(), "2147483647".into()));
            f.push(("batch".into(), said.into()));
            serde_json::from_str::<serde_json::Value>(&t.send(&Request::post(&format!("/atomicdb/api/{door}"), f)).unwrap().text()).unwrap()
        };
        let tasks = call("lease", &[("lease_session", "one")])["tasks"].as_array().unwrap().clone();
        assert_eq!(tasks.len(), together, "limit {limit}, the worker says {said:?}");
        let mut left = 3 - together;
        for (i, task) in tasks.iter().enumerate() {
            let (id, token) = (task["id"].to_string(), task["lease_token"].as_str().unwrap());
            let mut form =
                vec![("task_id", id.as_str()), ("lease_token", token), ("nodes", "5000"), ("lines", line), ("lease_session", "two")];
            if i + 1 == tasks.len() {
                form.push(("next", "1"));
            }
            let v = call("submit", &form);
            assert_eq!(v["summary"]["queued"].as_bool(), Some(true), "{v}");
            if i + 1 == tasks.len() {
                left = left.saturating_sub(v["tasks"].as_array().unwrap().len());
            }
        }
        assert_eq!(left, if together == 1 { 1 } else { 0 });
    }
}

/// `AV2_SHOWN_EVALS` (jean_heibig, 24-Dec-2026): answers show the evals of
/// `av2-shown`'s file, and the store keeps its own, so taking the setting
/// away is the whole way back.
#[test]
fn shown_evals_change_the_answers_and_not_the_store() {
    use av2_model::{GraphRead, PosId};
    use av2_store::shown::{Entry, Shown};
    use av2_tools::minimax::{Live, load_ready};
    let mut file = None;
    let s = server_with(false, |st, dir| {
        let path = dir.join("evals");
        assert!(Shown::open(&path).is_err(), "no file yet");
        let f = Shown::create(&path, 4096).unwrap();
        assert!(Shown::open(&path).is_err(), "not complete yet");
        f.complete();
        // The landings as in production, from the stored evals.
        st.landings = Arc::new(api::landing::LanderLandings::start(st.svc.clone(), av2_server::landing::Lander::new(st.reader.clone()), 1));
        st.reader = st.reader.clone().showing(Some(Arc::new(Shown::open(&path).unwrap())));
        file = Some(f);
    });
    let file = file.unwrap();
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
    let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    let mut post = |door: &str, extra: &[(&str, &str)]| {
        let mut f: Vec<(String, String)> = vec![("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
        f.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let r = t.send(&Request::post(&format!("/atomicdb/api/{door}"), f)).unwrap();
        (r.status, serde_json::from_str::<serde_json::Value>(&r.text()).unwrap())
    };
    assert_eq!(post("request", &[("fen", start)]).1["status"], "queued");
    let (_, v) = post("lease", &[("machine", "m1"), ("threads", "8"), ("worker_build", "2147483647"), ("lease_session", "m1")]);
    let task = v["tasks"][0].clone();
    let lines: Vec<serde_json::Value> = ["g1f3", "e2e4", "d2d4", "b1c3", "g1h3"]
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let cp = 60 - 10 * i as i32;
            let raw = format!("info depth 30 seldepth 40 multipv {} score cp {cp} nodes 128000000 pv {m}", i + 1);
            serde_json::json!({"move": m, "eval_cp": cp, "mate": null, "pv": [m], "raw": raw})
        })
        .collect();
    let (id, lines) = (task["id"].to_string(), serde_json::Value::Array(lines).to_string());
    let token = task["lease_token"].as_str().unwrap();
    let (status, v) =
        post("submit", &[("machine", "m1"), ("task_id", &id), ("lease_token", token), ("nodes", "128000000"), ("lines", &lines)]);
    assert_eq!(status, 200, "{v}");
    let stored = s.svc.reader();
    // The start position is the only one with this search.
    let find = || stored.read(|v| (0..v.len()).find(|&i| v.core(PosId(i)).eval_cp == 60));
    let root = (0..200).find_map(|_| {
        std::thread::sleep(Duration::from_millis(50));
        find()
    });
    let root = root.expect("the search never landed");
    let of_root = || stored.read(|v| v.core(PosId(root)));
    let kept = of_root();
    let mut score = || {
        let q = Request {
            method: "GET".into(),
            path: "/atomicdb/api/query".into(),
            query: vec![("fen".into(), start.into())],
            ..Request::default()
        };
        let v: serde_json::Value = serde_json::from_str(&t.send(&q).unwrap().text()).unwrap();
        (v["score"].as_i64(), v["best_move"].as_str().map(str::to_string))
    };
    // The file as av2-shown fills it: the best line of the only search.
    stored.read(|v| {
        let mut live = Live::new(load_ready(v));
        assert_eq!(live.check(), 0);
        live.place_all(v, |id, e| {
            file.put(id, e);
        });
        assert_eq!(live.wrong_in(|id| file.get(id)), 0);
    });
    assert_eq!(score(), (Some(60), Some("g1f3".into())));
    // Another eval in the file: the answer moves, the store does not.
    file.put(root, Some(Entry { eval: 777, mv: av2_model::Move::parse("e2e4").unwrap(), plies: 3 }));
    assert_eq!(score(), (Some(777), Some("e2e4".into())));
    let after = of_root();
    assert_eq!((after.backed_eval, after.backed_move, after.backed_plies), (kept.backed_eval, kept.backed_move, kept.backed_plies));

    // This search names no engine, so it counts as the old net's.  The file
    // says what such an eval counts as, and its readers divide by the same.
    let shown = stored.clone().showing(Some(Arc::new(Shown::open(&s._dir.path().join("evals")).unwrap())));
    let own = || shown.read(|v| v.core(PosId(root)).eval_cp);
    assert_eq!((file.old_counts(), own()), (100, 60));
    file.set_old_counts(120);
    assert_eq!((own(), of_root().eval_cp), (50, 60));
    file.set_old_counts(100);
    assert_eq!(own(), 60);
}

/// `api/request` with `improve=1` (cz_eclipsia, 23-Dec-2026): one more search
/// of a won position, as the explorer's button asks for it.
#[test]
fn a_request_for_a_shorter_mate() {
    let s = server(false);
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
    // b2-b3 opens the diagonal, Kg8 is the only move, and Qxg7 blows the king up.
    let fen = "7k/6p1/6P1/8/8/8/PPPP3P/Q3K3 w - - 0 1";
    let (black, last) = ("7k/6p1/6P1/8/8/1P6/P1PP3P/Q3K3 b - - 0 1", "6k1/6p1/6P1/8/8/1P6/P1PP3P/Q3K3 w - - 0 1");
    let mut at = |fen: &str, door: &str, login: bool, extra: &[(&str, &str)]| {
        let mut f: Vec<(String, String)> = vec![("fen".into(), fen.into())];
        if login {
            f.extend([("username".into(), USER.into()), ("password".into(), PASSWORD.into())]);
        }
        f.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let r = t.send(&Request::post(&format!("/atomicdb/api/{door}"), f)).unwrap();
        (r.status, serde_json::from_str::<serde_json::Value>(&r.text()).unwrap())
    };
    // With the three moves in the tree the position is won.
    for (fen, uci) in [(fen, "b2b3"), (black, "h8g8"), (last, "a1g7")] {
        let (_, v) = at(fen, "request-children", true, &[("search", "0"), ("select", uci)]);
        assert_eq!(v["counts"], serde_json::json!({"queued": 0, "added": 1}), "{v}");
    }
    // Nothing is shorter than a mate on the next move (celierra, 29-Dec-2026).
    for fen in [last, black] {
        let (status, v) = at(fen, "request", true, &[("improve", "1")]);
        assert_eq!((status, v["status"].as_str()), (200, Some("already-solved")), "{v}");
    }
    let mut call = |door: &str, login: bool, extra: &[(&str, &str)]| at(fen, door, login, extra);
    let (status, v) = call("request", true, &[]);
    assert_eq!((status, v["status"].as_str()), (200, Some("already-solved")), "{v}");
    assert!(v["task"].is_null(), "{v}");
    let (status, v) = call("request", false, &[("improve", "1")]);
    assert_eq!((status, v["reason"].as_str()), (403, Some("improve=1 needs your username and password")), "{v}");
    let (status, v) = call("request", true, &[("improve", "1"), ("budget", "10000000000")]);
    assert_eq!((status, v["status"].as_str()), (400, Some("refused")), "{v}");
    // No search of it yet, so `only_if_missing` lets it through.
    let (status, v) = call("request", true, &[("improve", "1"), ("only_if_missing", "1")]);
    assert_eq!((status, v["status"].as_str()), (200, Some("queued")), "{v}");
    assert_eq!((v["task_state"].as_str(), v["priority"].as_str()), (Some("waiting"), Some("low")), "{v}");
    assert!(v["budget_nodes"].as_u64().is_some_and(|n| n > 0), "{v}");
    // Asked again before it lands, it is the same search.
    let task = v["task"].clone();
    let (_, v) = call("request", true, &[("improve", "1")]);
    assert_eq!(v["task"], task, "{v}");
    assert_ne!(v["status"], "queued", "{v}");
}

/// `api/roots` from the projection: the first table (start, twenty first
/// moves, three replies) with the graph's values and the projection's
/// records, the catalogue's openings, v1's headers.
#[test]
fn roots_from_the_projection() {
    let s = server_with(false, |st, dir| {
        let path = dir.join("meta.sqlite");
        let c = rusqlite::Connection::open(&path).unwrap();
        av2_projection::schema::migrate(&c).unwrap();
        let start = av2_model::Key::of_canonical_fen(&av2_chess::start_fen()).to_hex();
        c.execute("INSERT INTO watched_key (key, source, added) VALUES (?1, 'ROOT', 1)", [&start]).unwrap();
        c.execute(
            // Times in Unix ms, as the importer and the projector write them.
            "INSERT INTO root_extreme VALUES (?1, 40, 'UNKNOWN', 1795852360000, -12, 'UNKNOWN', 1795852000000, 30, 'UNKNOWN', 0, 7, 1795800000000)",
            [&start],
        )
        .unwrap();
        drop(c);
        let meta = std::sync::Arc::new(av2_projection::MetaReader::open(&path).unwrap());
        let text = r#"{"entries": [{"position_key": "ab", "name": "Zed Opening", "reference_line_uci": ["e2e4"], "reference_line_san": "1. e4"}]}"#;
        st.catalogue = api::roots::catalogue_rows(text).unwrap();
        let cat = av2_view::openings::Catalog::parse(text).unwrap();
        st.openings = Some(std::sync::Arc::new(api::openings::Openings::new(cat, Some(meta.clone()))));
        st.meta = Some(meta);
    });
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    let r = t.send(&Request::get("/atomicdb/api/roots")).unwrap();
    assert_eq!(r.status, 200, "{}", r.text());
    assert_eq!(r.headers.get("cache-control").map(String::as_str), Some("max-age=30"));
    assert!(r.headers.get("expires").is_some_and(|e| e.ends_with(" GMT")));
    let v: serde_json::Value = serde_json::from_str(&r.text()).unwrap();
    assert!(r.text().starts_with(r#"{"perspective": "white", "since": "2026-11-27T"#), "{}", r.text());
    let positions = v["positions"].as_array().unwrap();
    assert_eq!(positions.len(), 24);
    let first = &positions[0];
    assert_eq!(first["kind"], "start");
    assert_eq!(first["best_value"], 40);
    assert_eq!(first["changes"], 7);
    assert_eq!(first["best_at"], "2026-11-28T07:52:40+00:00");
    let keys: Vec<&str> = first.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys.len(), 18);
    let openings = v["openings"].as_array().unwrap();
    assert_eq!(openings.len(), 1);
    assert_eq!(openings[0]["label"], "Zed Opening");
    assert_eq!(openings[0]["present"], false);
    assert_eq!(openings[0]["votes_up"], 0);
    assert_eq!(openings[0]["under_review"], false);
    assert_eq!(r.headers.get("x-frame-options").map(String::as_str), Some("DENY"));
}

/// Landings where the test says what still waits.
#[derive(Default)]
struct Waits(std::sync::Mutex<Option<(u64, i64)>>);

impl av2_server::api::landing::Landings for Waits {
    fn accepted(&self, _: av2_server::api::landing::AcceptedSearch) {}
    fn oldest(&self) -> Option<(u64, i64)> {
        *self.0.lock().unwrap()
    }
}

/// math_god, 29-Dec-2026: a script asks which of its requests finished since
/// the last time, with what the site says of them, and keeps its own.
#[test]
fn a_script_asks_which_requests_finished() {
    const T: i64 = 1_798_500_000_000;
    let start = av2_chess::start_fen();
    let key = av2_model::Key::of_canonical_fen(&start).to_hex();
    let (k, k2) = (key.clone(), key.clone());
    let waits = Arc::new(Waits::default());
    let landings = waits.clone();
    let meta = Arc::new(std::sync::Mutex::new(None));
    let kept = meta.clone();
    let drain = Arc::new(std::sync::Mutex::new(None));
    let kept_drain = drain.clone();
    let row = |c: &rusqlite::Connection, id: i64, key: &str, who: &str, at: i64, seq: i64| {
        c.execute(
            "INSERT INTO task (id, key, state, source, budget_nodes, nodes_searched, route, requested_by, completed, seq)
             VALUES (?1, ?2, 'COMPLETED', 'USER', 64000000, 64000123, 'e2e4', ?3, ?4, ?5)",
            rusqlite::params![id, key, who, at, seq],
        )
        .unwrap();
    };
    let reach = |c: &rusqlite::Connection, clock: i64, seq: i64| {
        av2_projection::schema::set(c, "clock_ms", &clock.to_string()).unwrap();
        av2_projection::schema::set(c, "applied_seq", &seq.to_string()).unwrap();
    };
    let s = server_with(false, move |st, dir| {
        let path = dir.join("meta.sqlite");
        let c = rusqlite::Connection::open(&path).unwrap();
        av2_projection::schema::migrate(&c).unwrap();
        for (id, who, at, seq) in
            [(7, USER, T, 107), (8, USER, T + 5_000, 108), (9, "somebody", T + 5_000, 109), (10, USER, T + 59_500, 110)]
        {
            row(&c, id, &k, who, at, seq);
        }
        reach(&c, T + 60_000, 112);
        *kept.lock().unwrap() = Some(c);
        st.meta = Some(Arc::new(av2_projection::MetaReader::open(&path).unwrap()));
        st.clock = Arc::new(|| T + 90_000);
        st.landings = landings;
        *kept_drain.lock().unwrap() = Some(st.drain.clone());
    });
    let drain = drain.lock().unwrap().take().unwrap();
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    // The request puts the position in the tree.
    let form = vec![("fen".into(), start.clone()), ("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
    assert_eq!(t.send(&Request::post("/atomicdb/api/request", form)).unwrap().status, 200);
    let mut ask = |more: &[(&str, &str)]| {
        let mut form = vec![("username".to_string(), USER.to_string()), ("password".into(), PASSWORD.into())];
        form.extend(more.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let r = t.send(&Request::post("/atomicdb/api/my-results", form)).unwrap();
        let v = serde_json::from_str::<serde_json::Value>(&r.text()).unwrap();
        let ids: Vec<i64> = v["results"].as_array().into_iter().flatten().map(|r| r["task_id"].as_i64().unwrap()).collect();
        (r.status, ids, v["until"].as_str().unwrap_or_default().to_string(), v)
    };
    // The search of frame 110 is in the log and nobody has it to land yet.
    let pass = drain.enter(110, T + 59_600);
    let (status, ids, until, all) = ask(&[]);
    assert_eq!((status, ids, &all["more"]), (200, vec![7, 8], &serde_json::json!(false)), "the last hour: {all}");
    assert_eq!(until, format!("{}-109", T + 59_600));
    let row7 = &all["results"][0];
    assert_eq!((&row7["completed"], &row7["nodes_searched"], &row7["backed"]), (&T.into(), &64_000_123.into(), &false.into()));
    // The same values as the query door.
    let q = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30))
        .send(&Request { query: vec![("fen".into(), start.clone())], ..Request::get("/atomicdb/api/query") })
        .unwrap();
    let q: serde_json::Value = serde_json::from_str(&q.text()).unwrap();
    for name in ["fen", "key", "status", "closure", "score", "point", "visits", "nodes", "best_move"] {
        assert_eq!(row7[name], q[name], "{name}");
    }
    assert_eq!(row7["key"], key.as_str());
    // Now it waits to be written into the tree.
    *waits.0.lock().unwrap() = Some((110, T + 59_600));
    drop(pass);
    let (_, ids, same, _) = ask(&[("since", &until)]);
    assert_eq!((ids, &same), (vec![], &until), "nothing new yet, and the same place");
    // It lands, and ends a request of the same position with the time the
    // search came in: earlier than what the last answer covered.
    {
        let c = meta.lock().unwrap();
        let c = c.as_ref().unwrap();
        row(c, 11, &k2, USER, T + 59_000, 113);
        reach(c, T + 70_000, 114);
    }
    *waits.0.lock().unwrap() = None;
    let (_, ids, until, _) = ask(&[("since", &until)]);
    assert_eq!((ids, until), (vec![10, 11], format!("{}-114", T + 70_000)));
    // One at a time.
    let mut since = (T - 1).to_string();
    let mut seen = Vec::new();
    for _ in 0..4 {
        let (_, ids, until, v) = ask(&[("since", &since), ("limit", "1")]);
        assert_eq!(v["more"], seen.len() < 3, "{v}");
        seen.extend(ids);
        since = until;
    }
    assert_eq!(seen, [7, 8, 10, 11]);
    for bad in ["1798500000", "yesterday", "-5", "1798500000000-x", "1798500000000000"] {
        let (status, _, _, no) = ask(&[("since", bad)]);
        assert!(status == 400 && no["error"].as_str().unwrap().contains("milliseconds"), "{bad}: {no}");
    }
}

/// Every FEN from the public goes through `av2_chess::checked_fen` first
/// (#417): inputs that crashed Fairy-Stockfish's own validator (the fuzz
/// corpus of `av2-chess/tests/public_fen.rs`) are refused with v1's answers
/// by `api/query`, `api/request` and `api/request-children`, and the server
/// keeps answering.
#[test]
fn fens_that_crashed_the_library_are_refused_at_every_door() {
    let s = server(false);
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(30));
    let long_tail = format!("1Q4r1/r3k2p/p1P1p3/3p1pp1/P3B3/3b4/7P/1RK5 w Q - 0 1{}", "Q".repeat(600));
    for fen in ["4k3/8/8/8/8/8/PPp5/KQ6", "q/rkrbbnNppppp1pp12n2p2/8/8/2P2P2/PP1PP1PP/QNRKRBB/ w KQkq - 0 1", long_tail.as_str()] {
        for path in ["/atomicdb/api/query", "/atomicdb/api/principal-variations", "/atomicdb/api/backed-source"] {
            let q = Request { method: "GET".into(), path: path.into(), query: vec![("fen".into(), fen.into())], ..Request::default() };
            let r = t.send(&q).unwrap();
            assert_eq!((r.status, r.text()), (400, r#"{"error": "invalid fen"}"#.to_string()), "{path} {fen:?}");
        }
        for path in ["/atomicdb/api/request", "/atomicdb/api/request-children"] {
            let r = t.send(&Request::post(path, vec![("fen".into(), fen.into())])).unwrap();
            assert_eq!(r.status, 400, "{path} {fen:?}: {}", r.text());
            let v: serde_json::Value = serde_json::from_str(&r.text()).unwrap();
            assert_eq!(v["status"], "refused");
            assert_eq!(v.as_object().unwrap().len(), 2, "{}", r.text());
        }
    }
    let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    let q = Request {
        method: "GET".into(),
        path: "/atomicdb/api/query".into(),
        query: vec![("fen".into(), start.into())],
        ..Request::default()
    };
    assert_eq!(t.send(&q).unwrap().status, 404, "the server still answers");
}

/// `AV2_LOOK_BLOCKS`: a block goes with a big search to a worker that says it
/// runs the newest net, and comes back with that search's result.
#[test]
fn a_big_search_brings_a_block_of_quick_looks() {
    // The first letters say which engine it is (`av2_model::nets`).
    let [newest, older] = ["c59c0bebe8a2", "e273e31ff99d"].map(|s| format!("{s:0<64}"));
    let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    let mut blocks = None;
    let s = server_with(false, |st, dir| {
        let b = Arc::new(api::looks::LookBlocks::open(&dir.join("looks"), 1, 10_000).unwrap());
        st.look_blocks = Some(b.clone());
        blocks = Some(b);
    });
    let blocks = blocks.unwrap();
    let mut t = HttpTransport::new(&s.base, 0.0, Duration::from_secs(60));
    let ask = |t: &mut HttpTransport, fen: &str| {
        let form = vec![("fen".into(), fen.into()), ("username".into(), USER.into()), ("password".into(), PASSWORD.into())];
        let r = t.send(&Request::post("/atomicdb/api/request", form)).unwrap();
        assert_eq!(r.status, 200, "{}", r.text());
    };
    ask(&mut t, start);
    // 1.e4 e5: White to move, never searched, below 1.e4, which is open.
    let e4 = av2_chess::apply_move(start, "e2e4").unwrap();
    let e5 = av2_chess::apply_move(&e4, "e7e5").unwrap();
    for (fen, mv) in [(start, "e2e4"), (e4.as_str(), "e7e5")] {
        let r = t.send(&Request::get(&format!("/atomicdb/goto/{}/{mv}/", av2_chess::key_of(fen).to_hex()))).unwrap();
        assert_eq!(r.status, 302, "{}", r.text());
    }
    ask(&mut t, &e4);
    let reader = s.svc.reader();
    while blocks.step(&reader, 0) {}

    let lease = |t: &mut HttpTransport, machine: &str, engine: &str| -> serde_json::Value {
        let form = vec![
            ("username".into(), USER.into()),
            ("password".into(), PASSWORD.into()),
            ("machine".into(), machine.into()),
            ("worker_build".into(), "2147483647".into()),
            ("lease_session".into(), format!("session-{machine}")),
            ("look_blocks".into(), "1".into()),
            ("engine_sha".into(), engine.into()),
        ];
        let r = t.send(&Request::post("/atomicdb/api/lease", form)).unwrap();
        assert_eq!(r.status, 200, "{}", r.text());
        serde_json::from_str::<serde_json::Value>(&r.text()).unwrap()["tasks"][0].clone()
    };
    let old = lease(&mut t, "old-net", &older);
    assert!(old["id"].is_u64() && old.get("looks").is_none(), "an old net's evals are of no use: {old}");
    let task = lease(&mut t, "new-net", &newest);
    let block = task["looks"]["block"].as_u64().unwrap();
    assert_eq!(task["looks"], serde_json::json!({ "block": block, "nodes": 10_000, "fens": [e5] }), "{task}");
    let line = serde_json::json!([{ "move": "e7e6", "eval_cp": 20, "mate": null, "pv": ["e7e6"], "raw": "info depth 20" }]);
    let line = if task["fen"] == start { line.to_string().replace("e7e6", "e2e4") } else { line.to_string() };
    let form = vec![
        ("username".into(), USER.into()),
        ("password".into(), PASSWORD.into()),
        ("machine".into(), "new-net".into()),
        ("worker_build".into(), "2147483647".into()),
        ("task_id".into(), task["id"].to_string()),
        ("lease_token".into(), task["lease_token"].as_str().unwrap().into()),
        ("lines".into(), line),
        ("nodes".into(), "64000000".into()),
        ("engine_sha".into(), newest),
        ("looks".into(), serde_json::json!({ "block": block, "seen": [77] }).to_string()),
    ];
    let r = t.send(&Request::post("/atomicdb/api/submit", form)).unwrap();
    assert_eq!(r.status, 200, "{}", r.text());
    let id = reader.read(|v| av2_model::GraphRead::lookup(v, &av2_chess::key_of(&e5).fingerprint())).unwrap();
    assert_eq!(blocks.looks().get(id.0), Some(av2_store::looks::Look::Eval(77)));
    assert_eq!((blocks.counts().given, blocks.counts().answered), (1, 1));
}
