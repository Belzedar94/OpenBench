//! A SOLVE submission end to end (SOL-2.1, SOL-2.6): a leased solve task,
//! a certificate verified by `prepare_solve` off the writer, the queue's
//! COMPLETED transition and the tree half (`apply_solve_result` under SOLVE)
//! in the writer, v1's summary, then `dup`.  Driven through `api::handle`
//! (the multipart body the solver sends).

#![cfg(feature = "api")]

use av2_model::{GraphRead, PosId, Status};
use av2_server::api::http::Req;
use av2_server::api::{self, ApiState, django};
use av2_server::pipeline::PipelineRules;
use av2_server::{Service, ServiceConfig};
use std::sync::Arc;

const FEN: &str = "7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1";
const CERT: &str = "# atomicdb-proof/1\nruleset atomic-fide-claim-v1\ngoal WHITE_WIN\nroot 7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1\nnodes 2\n---\nO a1g7\nT explosion\n";

fn form(fields: &[(&str, &str)]) -> Req {
    let body = form_urlencoded::Serializer::new(String::new()).extend_pairs(fields.iter().copied()).finish();
    Req {
        method: "POST".into(),
        path: "/atomicdb/api/solve/acquire".into(),
        headers: vec![("content-type".into(), "application/x-www-form-urlencoded".into())],
        body: body.into_bytes(),
        ..Req::default()
    }
}

fn multipart(fields: &[(&str, &str)], file: &[u8]) -> Req {
    let b = "av2boundary7";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(format!("--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--{b}\r\nContent-Disposition: form-data; name=\"certificate\"; filename=\"proof.gz\"\r\nContent-Type: application/octet-stream\r\n\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(file);
    body.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
    Req {
        method: "POST".into(),
        path: "/atomicdb/api/solve/submit".into(),
        headers: vec![("content-type".into(), format!("multipart/form-data; boundary={b}"))],
        body,
        ..Req::default()
    }
}

#[test]
fn a_verified_certificate_closes_the_position() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = av2_store::Store::create(
        &dir.path().join("db"),
        av2_store::Config { seg_bytes: 1 << 20, prealloc: false, initial_positions: 4096, shard_bits: 4, ..av2_store::Config::default() },
    )
    .unwrap();
    let new = av2_expand::NewPosition::from_fen(FEN).unwrap();
    let mut batch = store.batch();
    let (pos, created) = av2_expand::get_or_create_position(&mut batch, &new, None).unwrap();
    assert!(created);
    store.commit(batch, &[]).unwrap();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    rules.queue.import_solve(av2_queue::SolveTask::new(1, pos.0, "WHITE_WIN", "F0", 1_000_000, "", 0));
    let (queue, _stale) = api::install_publisher(&mut rules);
    let svc: Arc<api::Svc> =
        Service::start(store, rules, ServiceConfig { max_batch: 16, metrics_addr: None, ..ServiceConfig::default() }).unwrap();
    let mut st = ApiState::new(svc.clone(), queue);
    let accounts = dir.path().join("accounts.sqlite3").to_string_lossy().into_owned();
    django::create_test_database(&accounts, &[("solver", "pw", true, false)]).unwrap();
    st.accounts = Arc::new(django::DjangoAccounts::open(&accounts, "s".into()).unwrap());
    let auth = [("username", "solver"), ("password", "pw"), ("machine", "solver-box"), ("worker_build", "2026112501")];

    let mut acquire: Vec<(&str, &str)> = auth.to_vec();
    acquire.push(("lease_session", "s1"));
    let r = api::handle(&st, &form(&acquire)).unwrap();
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    let task = &v["tasks"][0];
    assert_eq!(task["fen"], FEN);
    assert_eq!(task["goal"], "WHITE_WIN");
    let token = task["lease_token"].as_str().unwrap().to_string();
    // The read copy must see the lease before the submit's pre-checks.
    std::thread::sleep(api::PUBLISH_EVERY + std::time::Duration::from_millis(300));
    let _ = svc.submit_wait(av2_server::pipeline::PipelineInput::Queue(Box::new(av2_queue::Input::Purchases { now: 1 })));

    let blob = av2_prepare::container::compress(CERT.as_bytes());
    let mut submit: Vec<(&str, &str)> = auth.to_vec();
    submit.extend([("task_id", "1"), ("outcome", "PROVED"), ("lease_token", token.as_str()), ("nodes", "2"), ("elapsed", "0.5")]);
    let r = api::handle(&st, &multipart(&submit, &blob)).unwrap();
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(
        String::from_utf8_lossy(&r.body),
        r#"{"ok": true, "summary": {"verified": true, "closed": true, "upgraded": false, "disputed": false, "certificate_nodes": 2}}"#
    );
    let status = st.reader.read(|g| g.core(pos).status());
    assert_eq!(status, Status::WhiteWin);
    let r = api::handle(&st, &multipart(&submit, &blob)).unwrap();
    assert_eq!(String::from_utf8_lossy(&r.body), r#"{"ok": true, "dup": true}"#);

    // The state (which holds the service and the accounts file) before the
    // directory: Windows cannot delete files still open or mapped.
    drop(st);
    drop(svc);
    drop(dir);
}
