//! The operator's side of the service (docs/ops.md): `/status`, `/explain`,
//! `POST /admin/backup` while the writer runs, and the v1-compatible perf
//! events.

use av2_facts::{Fact, PositionCreated};
use av2_model::GraphRead;
use av2_server::stub::{StubInput, StubRules};
use av2_server::{Service, ServiceConfig, http};
use av2_store::{Config, Store};
use std::sync::Arc;

fn small() -> Config {
    Config { shard_bits: 4, initial_positions: 4096, ..Config::default() }
}

#[test]
fn status_explain_backup_and_perf_events() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("db");
    let backups = d.path().join("backups");
    let perf = d.path().join("perf");
    std::fs::create_dir_all(&backups).unwrap();
    std::fs::create_dir_all(&perf).unwrap();
    let store = Store::create(&db, small()).unwrap();
    let cfg = ServiceConfig {
        max_batch: 32,
        metrics_addr: Some("127.0.0.1:0".into()),
        backup_root: Some(backups.clone()),
        perf_dir: Some(perf.clone()),
    };
    let svc: Arc<Service<StubInput, ()>> =
        Service::start_classified(store, StubRules, cfg, |i| matches!(i, StubInput::Landing { .. })).unwrap();
    let addr = svc.metrics_addr().unwrap();

    // Writers while the backup runs.
    let writer = {
        let svc = svc.clone();
        std::thread::spawn(move || {
            for k in 0..120u64 {
                svc.submit_wait(StubInput::Landing { seed: k }).unwrap();
            }
            svc.submit_wait(StubInput::Fact(Box::new(Fact::PositionCreated(PositionCreated { id: 0, key: "00".repeat(32), fen: None }))))
                .unwrap()
                .seq
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(30));
    let (code, body) = http::call(addr, "POST", "/admin/backup?name=b1").unwrap();
    assert_eq!(code, 200, "{body}");
    let b: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(b["graph_bytes"].as_u64().unwrap() > 0);
    let (code, _) = http::call(addr, "POST", "/admin/backup?name=b1").unwrap();
    assert_eq!(code, 409, "a second backup under the same name is refused");
    let (code, _) = http::call(addr, "POST", "/admin/backup?name=../x").unwrap();
    assert_eq!(code, 400);
    let (code, _) = http::call(addr, "GET", "/admin/backup").unwrap();
    assert_eq!(code, 405);
    // The same without a copy of the graph: hold, read the files, finish.
    let (code, body) = http::call(addr, "POST", "/admin/backup?name=b2&hold=1").unwrap();
    assert_eq!(code, 200, "{body}");
    let held: serde_json::Value = serde_json::from_str(&body).unwrap();
    let except: Vec<&str> = held["except"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    let (code, _) = http::call(addr, "POST", "/admin/backup?name=b3").unwrap();
    assert_eq!(code, 409, "one at a time");
    let (code, _) = http::call(addr, "POST", "/admin/backup/finish?name=b3").unwrap();
    assert_eq!(code, 409, "another name");
    for f in std::fs::read_dir(held["graph"].as_str().unwrap()).unwrap().map(|f| f.unwrap()) {
        if !except.contains(&f.file_name().to_str().unwrap()) {
            std::fs::copy(f.path(), backups.join("b2/graph").join(f.file_name())).unwrap();
        }
    }
    let (code, body) = http::call(addr, "POST", "/admin/backup/finish?name=b2").unwrap();
    assert_eq!(code, 200, "{body}");
    let f: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(f["checkpoint_seq"], held["checkpoint_seq"]);
    let (code, _) = http::call(addr, "POST", "/admin/backup/finish?name=b2").unwrap();
    assert_eq!(code, 409, "it is over");
    let (code, _) = http::call(addr, "POST", "/admin/backup?name=b4&hold=1").unwrap();
    assert_eq!(code, 200);
    let (code, _) = http::call(addr, "POST", "/admin/backup/release?name=b4").unwrap();
    assert_eq!(code, 200);
    let last = writer.join().unwrap();
    let copy = Store::open(&backups.join("b2"), small()).unwrap();
    assert!(copy.last_seq() >= f["checkpoint_seq"].as_u64().unwrap() && copy.last_seq() <= last);
    drop(copy);

    // /status
    let st: serde_json::Value = serde_json::from_str(&http::get(addr, "/status").unwrap()).unwrap();
    assert_eq!(st["last_seq"].as_u64().unwrap(), last);
    assert_eq!(st["inputs_total"], 121);
    assert!(st["follow"].is_null());
    assert!(st["graph_bytes"].as_u64().unwrap() > 0);

    // /explain by id: the batch that last wrote the core, with its facts.
    let id = svc.reader().read(|v| v.len()) - 1;
    let e: serde_json::Value = serde_json::from_str(&http::get(addr, &format!("/explain?id={id}&history=1")).unwrap()).unwrap();
    let version = e["position"]["core"]["version"].as_u64().unwrap();
    assert!(version > 0);
    assert_eq!(e["batch"]["seq"].as_u64().unwrap(), version);
    assert!(e["batch"]["facts_total"].as_u64().unwrap() > 0, "{e}");
    assert!(e["history"]["frames_read"].as_u64().unwrap() >= last);
    // Position 0 is named by the injected fact (id 0).
    let e0: serde_json::Value = serde_json::from_str(&http::get(addr, "/explain?id=0&history=1").unwrap()).unwrap();
    assert!(e0["history"]["facts"].as_array().unwrap().iter().any(|f| f["fact"]["kind"] == "position_created"), "{e0}");
    let (code, _) = http::call(addr, "GET", "/explain?id=99999999").unwrap();
    assert_eq!(code, 404);
    let (code, _) = http::call(addr, "GET", "/explain?key=zz").unwrap();
    assert_eq!(code, 400);

    // Perf events: one `job` per landing (the fact input is not a search),
    // one `drain` per batch.
    let store = svc.shutdown().expect("sole owner");
    let batches = store.last_seq();
    drop(store);
    let mut jobs = 0;
    let mut drains = 0;
    let mut settled = 0;
    for f in std::fs::read_dir(&perf).unwrap() {
        for l in std::fs::read_to_string(f.unwrap().path()).unwrap().lines() {
            let v: serde_json::Value = serde_json::from_str(l).unwrap();
            assert_eq!(v["src"], "v2");
            match v["kind"].as_str().unwrap() {
                "job" => {
                    jobs += 1;
                    assert!(v["job"].as_i64().unwrap() <= 0);
                    assert!(v["visible_t"].as_f64().unwrap() >= v["created_t"].as_f64().unwrap());
                }
                "drain" => {
                    drains += 1;
                    settled += v["settled"].as_u64().unwrap();
                }
                _ => {}
            }
        }
    }
    assert_eq!(jobs, 120);
    assert_eq!(settled, 120);
    assert!(drains as u64 >= 1 && drains as u64 <= batches);

    // The backup copy opens (= recovery over its log) at a committed state.
    let copy = Store::open(&backups.join("b1"), small()).unwrap();
    assert!(copy.last_seq() >= b["checkpoint_seq"].as_u64().unwrap());
    assert!(copy.last_seq() <= last);
}

#[test]
fn admin_routes_refuse_without_backup_root() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::create(d.path(), small()).unwrap();
    let svc: Arc<Service<StubInput, ()>> =
        Service::start(store, StubRules, ServiceConfig { metrics_addr: Some("127.0.0.1:0".into()), ..ServiceConfig::default() }).unwrap();
    let (code, _) = http::call(svc.metrics_addr().unwrap(), "POST", "/admin/backup").unwrap();
    assert_eq!(code, 403);
}

#[test]
fn utc_stamp_format() {
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_795_867_200 + 3_723);
    assert_eq!(av2_server::utc_stamp(t), "20261128T130203Z");
}

#[test]
fn status_reports_the_stores_seq_from_the_start() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::create(d.path(), small()).unwrap();
    let svc: Arc<Service<StubInput, ()>> = Service::start(store, StubRules, ServiceConfig::default()).unwrap();
    for k in 0..5u64 {
        svc.submit_wait(StubInput::Landing { seed: k }).unwrap();
    }
    let last = svc.shutdown().unwrap().last_seq();
    let store = Store::open(d.path(), small()).unwrap();
    let svc: Arc<Service<StubInput, ()>> =
        Service::start(store, StubRules, ServiceConfig { metrics_addr: Some("127.0.0.1:0".into()), ..ServiceConfig::default() }).unwrap();
    let st: serde_json::Value = serde_json::from_str(&http::get(svc.metrics_addr().unwrap(), "/status").unwrap()).unwrap();
    assert_eq!(st["last_seq"].as_u64().unwrap(), last);
}
