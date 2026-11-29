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
/// The bytes of the test's reference engine binary.
const REFERENCE: &[u8] = b"a reference engine";

struct Server {
    db: std::path::PathBuf,
    base: String,
    _dir: tempfile::TempDir,
    svc: Arc<api::Svc>,
}

fn server(gate: bool) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let store = av2_store::Store::create(&dir.path().join("db"), av2_store::Config::default()).unwrap();
    let mut rules = PipelineRules::with_defaults(av2_model::PosId(0));
    let (queue, stale) = api::install_publisher(&mut rules);
    let svc: Arc<api::Svc> =
        Service::start(store, rules, ServiceConfig { max_batch: 256, metrics_addr: None, ..ServiceConfig::default() }).unwrap();
    let mut st = ApiState::new(svc.clone(), queue);
    let accounts = dir.path().join("accounts.sqlite3").to_string_lossy().into_owned();
    django::create_test_database(&accounts, &[(USER, PASSWORD, true, false), ("disabled", "pw", false, false)]).unwrap();
    st.accounts = Arc::new(django::DjangoAccounts::open(&accounts, "test-secret".into()).unwrap());
    let engines = dir.path().join("engines");
    std::fs::create_dir_all(&engines).unwrap();
    std::fs::write(engines.join("Atomic-Stockfish-test"), REFERENCE).unwrap();
    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, if gate { r#"{"mode": "enforce"}"# } else { "{}" }).unwrap();
    st.gate = av2_queue::gate::GateFiles::new(&policy, &engines);
    api::start_flusher(svc.clone(), stale);
    let addr = api::start(Arc::new(st), "127.0.0.1:0", 2).unwrap();
    Server { base: format!("http://{addr}"), db: dir.path().join("db"), _dir: dir, svc }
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
    assert_eq!((r.status, r.text()), (200, format!(r#"{{"account": "{USER}", "tasks": []}}"#)));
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
