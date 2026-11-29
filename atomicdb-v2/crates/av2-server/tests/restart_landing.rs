//! Restart safety of the landing pipeline: a claim the queue accepted but
//! that had not landed when the process was killed (`kill -9`: the child
//! process is terminated without any cleanup) lands after the restart, once.
//!
//! The test runs itself as the child (`AV2_LAND_CRASH_DIR` set): the child
//! creates a store, a position, a request, a lease and the accepted submit,
//! says so on stdout and waits; the parent kills it, reopens the store,
//! rebuilds "accepted, not landed" from the log and re-lands it.

use av2_model::{GraphRead, PosId};
use av2_queue::{Input, LeaseOut, LeaseReq, Output, RequestReq, SubmitOut, SubmitReq};
use av2_server::landing::{Door, Lander};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::recovery::PendingLandings;
use av2_server::{Service, ServiceConfig};
use av2_store::{Config, Store};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

const CHILD_ENV: &str = "AV2_LAND_CRASH_DIR";

fn cfg() -> Config {
    Config { durable: true, background_checkpoint: false, initial_positions: 1024, shard_bits: 2, ..Config::default() }
}

fn start(store: Store) -> std::sync::Arc<Service<PipelineInput, PipelineOutput>> {
    Service::start(store, PipelineRules::with_defaults(PosId(0)), ServiceConfig::default()).unwrap()
}

fn queue(svc: &Service<PipelineInput, PipelineOutput>, input: Input) -> Output {
    match svc.submit_wait(PipelineInput::Queue(Box::new(input))).unwrap().output {
        PipelineOutput::Queue(o) => o,
        other => panic!("{other:?}"),
    }
}

/// Everything up to the accepted submit; returns the task id.
fn accept_one(svc: &Service<PipelineInput, PipelineOutput>) -> u64 {
    let new = av2_expand::NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
    let out = svc.submit_wait(PipelineInput::Door(Box::new(Door::Create { now: 1_000, new, campaign: None, moves: Vec::new() }))).unwrap();
    assert!(matches!(out.output, PipelineOutput::Door(ref d) if d.created), "{:?}", out.output);
    let r = queue(svc, Input::Request(RequestReq { now: 2_000, account: "alice".into(), pos: 0, ..Default::default() }));
    assert!(matches!(r, Output::Request(_)), "{r:?}");
    let lease = LeaseReq {
        now: 3_000,
        account: "alice".into(),
        machine: "box".into(),
        build: av2_queue::consts::LEASE_TOKEN_BUILD,
        token: "tok-1".into(),
        ..Default::default()
    };
    let Output::Lease(LeaseOut::Task { grant }) = queue(svc, Input::Lease(lease)) else { panic!("no lease") };
    let sub = SubmitReq {
        now: 4_000,
        account: "alice".into(),
        machine: "box".into(),
        task: grant.id,
        token: "tok-1".into(),
        nodes: grant.budget,
        elapsed: 7.5,
        lines: r#"[{"move":"e2e4","eval_cp":40,"mate":null,"pv":["e2e4","e7e5"]},{"move":"d2d4","eval_cp":31,"mate":null,"pv":["d2d4"]}]"#
            .into(),
        ..Default::default()
    };
    let o = queue(svc, Input::Submit(sub));
    assert!(matches!(o, Output::Submit(SubmitOut::Accepted { .. })), "{o:?}");
    grant.id
}

/// The child half: accept, report, wait to be killed.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var(CHILD_ENV) else { return };
    let store = Store::create(std::path::Path::new(&dir), cfg()).unwrap();
    let svc = start(store);
    let task = accept_one(&svc);
    // On a line of its own (libtest has printed `test crash_child ...`).
    println!("\nACCEPTED {task}");
    use std::io::Write;
    std::io::stdout().flush().unwrap();
    // The landing would come now; the process dies first.
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[test]
fn an_accepted_claim_lands_after_a_kill() {
    if std::env::var(CHILD_ENV).is_ok() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, d.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some(t) = line.split("ACCEPTED ").nth(1) {
                let _ = tx.send(t.trim().parse::<u64>().ok());
                return;
            }
        }
        let _ = tx.send(None);
    });
    let got = rx.recv_timeout(Duration::from_secs(300));
    let Ok(Some(task)) = got else {
        let _ = child.kill();
        panic!("the child never reported its accepted task: {got:?}");
    };
    // kill -9: no destructor, no flush, no checkpoint.
    child.kill().unwrap();
    child.wait().unwrap();

    let store = Store::open(d.path(), cfg()).unwrap();
    // Nothing landed: the position is still unsearched.
    assert_eq!(store.reader().read(|v| v.ext(PosId(0)).map(|e| e.visits).unwrap_or(0)), 0);
    let pending = PendingLandings::rebuild(d.path(), None).unwrap();
    assert_eq!(pending.claims().iter().map(|c| c.task).collect::<Vec<_>>(), vec![task]);

    let svc = start(store);
    let lander = Lander::new(svc.reader());
    let done = lander.recover(&svc, &pending, 10_000);
    assert_eq!(done.len(), 1);
    assert!(matches!(&done[0], (t, Ok(PipelineOutput::Searched(_))) if *t == task), "{done:?}");
    let (visits, time, eval, expanded) = svc.reader().read(|v| {
        let e = v.ext(PosId(0)).unwrap_or_default();
        let c = v.core(PosId(0));
        (e.visits, e.time_invested, c.eval(), c.expanded())
    });
    assert_eq!((visits, time, eval, expanded), (1, 7.5, Some(40), true));
    let store = svc.shutdown().expect("the writer hands the store back");
    drop(store);

    // Landed once: a second restart finds nothing to re-land.
    let pending = PendingLandings::rebuild(d.path(), None).unwrap();
    assert!(pending.claims().is_empty(), "{pending:?}");
    // And the snapshot path gives the same answer.
    let snap = PendingLandings::restore(&pending.snapshot()).unwrap();
    assert_eq!(PendingLandings::rebuild(d.path(), Some(snap)).unwrap().pending, pending.pending);
}

/// The same pipeline without a kill: accepted and landed in the same run
/// leaves nothing pending; a failed preparation is logged and not retried.
#[test]
fn landed_or_failed_claims_are_not_pending() {
    if std::env::var(CHILD_ENV).is_ok() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let store = Store::create(d.path(), cfg()).unwrap();
    let svc = start(store);
    let task = accept_one(&svc);
    let store = svc.shutdown().unwrap();
    drop(store);
    let pending = PendingLandings::rebuild(d.path(), None).unwrap();
    assert_eq!(pending.pending.len(), 1);
    let store = Store::open(d.path(), cfg()).unwrap();
    let svc = start(store);
    let failed = PipelineInput::LandingFailed { now: 5_000, task, pos: PosId(0), error: "test".into() };
    assert!(matches!(svc.submit_wait(failed).unwrap().output, PipelineOutput::Done));
    drop(svc.shutdown());
    let after = PendingLandings::rebuild(d.path(), Some(pending)).unwrap();
    assert!(after.pending.is_empty(), "{after:?}");
}
