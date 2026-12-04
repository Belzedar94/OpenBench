//! A worker's result accepted just before a stop is never lost (production,
//! 4-Dec-2026: a deploy's restart left tasks COMPLETED with nothing landed).
//!
//! - The worker submit door (`PipelineInput::Api(DoorInput::Submit)`, the
//!   path `api/submit` takes) logs the claim for recovery in the frame that
//!   makes the task COMPLETED: a stop before the landing is followed by a
//!   re-landing at the next start (`RestartState::pending`, what `main.rs`
//!   hands to `Lander::recover`).
//! - The one-off repair (`reland.rs`) finds results accepted before that
//!   fix and never landed, in a completion window, and re-lands them from
//!   the log; a dry run lists them and lands nothing.

use av2_model::{GraphRead, PosId};
use av2_queue::{Input, LeaseOut, LeaseReq, Output, QueueConfig, QueueState, RequestReq, SubmitOut, SubmitReq, TState};
use av2_server::door::{DoorInput, DoorOutput, DoorSubmit};
use av2_server::landing::{Door, Lander};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::projection::{Projection, ProjectionConfig};
use av2_server::recovery::PendingLandings;
use av2_server::restart::{RestartState, key_lookup};
use av2_server::{Service, ServiceConfig};
use av2_store::{Config, Store};
use std::sync::Arc;
use std::time::Duration;

type Svc = Service<PipelineInput, PipelineOutput>;

/// Production's clock range (the repair's window is in Unix ms).
const NOW: i64 = 1_800_000_000_000;
const LINES: &str =
    r#"[{"move":"e2e4","eval_cp":40,"mate":null,"pv":["e2e4","e7e5"]},{"move":"d2d4","eval_cp":31,"mate":null,"pv":["d2d4"]}]"#;

fn cfg() -> Config {
    Config { durable: true, background_checkpoint: false, prealloc: false, initial_positions: 1024, shard_bits: 2, ..Config::default() }
}

fn start(store: Store) -> Arc<Svc> {
    Service::start(store, PipelineRules::with_defaults(PosId(0)), ServiceConfig::default()).unwrap()
}

fn queue(svc: &Svc, input: Input) -> Output {
    match svc.submit_wait(PipelineInput::Queue(Box::new(input))).unwrap().output {
        PipelineOutput::Queue(o) => o,
        other => panic!("{other:?}"),
    }
}

/// The start position, a request, a lease, and the accepted submit through
/// the worker door, as `api/submit` sends it.  Nothing lands it.  Returns
/// the task id and the submit's frame.
fn accept_through_the_door(svc: &Svc, t0: i64) -> (u64, u64) {
    let new = av2_expand::NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
    svc.submit_wait(PipelineInput::Door(Box::new(Door::Create { now: t0, new, campaign: None, moves: Vec::new() }))).unwrap();
    let r = queue(svc, Input::Request(RequestReq { now: t0 + 1_000, account: "alice".into(), pos: 0, ..Default::default() }));
    assert!(matches!(r, Output::Request(_)), "{r:?}");
    let lease = LeaseReq {
        now: t0 + 2_000,
        account: "alice".into(),
        machine: "box".into(),
        build: av2_queue::consts::LEASE_TOKEN_BUILD,
        token: "tok-1".into(),
        ..Default::default()
    };
    let Output::Lease(LeaseOut::Task { grant }) = queue(svc, Input::Lease(lease)) else { panic!("no lease") };
    let req = SubmitReq {
        now: t0 + 3_000,
        account: "alice".into(),
        machine: "box".into(),
        task: grant.id,
        token: "tok-1".into(),
        nodes: grant.budget,
        elapsed: 7.5,
        lines: LINES.into(),
        ..Default::default()
    };
    let door = DoorSubmit { req, form: "{}".into() };
    let ack = svc.submit_wait(PipelineInput::Api(Box::new(DoorInput::Submit(Box::new(door))))).unwrap();
    match ack.output {
        PipelineOutput::Api(d) => assert!(matches!(*d, DoorOutput::Submit(SubmitOut::Accepted { .. })), "{d:?}"),
        other => panic!("{other:?}"),
    }
    (grant.id, ack.seq)
}

fn landed(svc: &Svc) -> (i32, Option<i16>) {
    svc.reader().read(|v| (v.ext(PosId(0)).map(|e| e.visits).unwrap_or(0), v.core(PosId(0)).eval()))
}

#[test]
fn a_door_submit_stopped_before_its_landing_lands_after_the_restart() {
    let d = tempfile::tempdir().unwrap();
    let svc = start(Store::create(d.path(), cfg()).unwrap());
    let (task, _) = accept_through_the_door(&svc, NOW);
    // The stop comes before any landing.
    drop(svc.shutdown().expect("the writer hands the store back"));

    let store = Store::open(d.path(), cfg()).unwrap();
    let reader = store.reader();
    let st = RestartState::load(d.path(), || QueueState::new(QueueConfig::default()), &key_lookup(&reader)).unwrap();
    let completed = st.queue.as_ref().and_then(|q| q.task(task)).map(|t| t.state);
    assert_eq!(completed, Some(TState::Completed), "the task is COMPLETED in the log");
    assert_eq!(store.reader().read(|v| v.ext(PosId(0)).map(|e| e.visits).unwrap_or(0)), 0, "nothing landed before the stop");
    // ... and it is pending: what the next start re-lands before it serves.
    assert_eq!(st.pending.claims().iter().map(|c| c.task).collect::<Vec<_>>(), vec![task]);

    let svc = start(store);
    let done = Lander::new(svc.reader()).recover(&svc, &st.pending, NOW + 10_000);
    assert!(matches!(&done[..], [(t, Ok(PipelineOutput::Searched(_)))] if *t == task), "{done:?}");
    assert_eq!(landed(&svc), (1, Some(40)), "the analysis is in the graph");
    drop(svc.shutdown());
    // Landed once: the next start has nothing to re-land.
    assert!(PendingLandings::rebuild(d.path(), None).unwrap().claims().is_empty());
}

/// A result lost before the door's fix: COMPLETED, nothing landed, nothing
/// pending (the fact is removed from the log by hand: a `LANDING_FAILED`
/// for the task takes it out of `PendingLandings`, as the old door's
/// missing fact did).  The repair lists it in a dry run, re-lands it from
/// the submit's queue fact, and finds nothing afterwards.
#[test]
fn the_repair_relands_a_completed_task_with_nothing_landed() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("store");
    let meta = d.path().join("meta.sqlite");
    let svc = start(Store::create(&db, cfg()).unwrap());
    let mut pcfg = ProjectionConfig::new(meta, db.clone());
    pcfg.poll = Duration::from_millis(5);
    let projection = Projection::start(pcfg, svc.reader()).unwrap();
    let (task, seq) = accept_through_the_door(&svc, NOW);
    // Out of recovery's sight, like a submit accepted by the old door.
    let gone = PipelineInput::LandingFailed { now: NOW + 4_000, task, pos: PosId(0), error: "lost in a restart".into() };
    let ack = svc.submit_wait(gone).unwrap();
    assert!(projection.wait_for(ack.seq, Duration::from_secs(10)), "{:?}", projection.status());
    assert!(PendingLandings::rebuild(&db, None).unwrap().claims().is_empty());

    let reader = projection.reader();
    let lander = Lander::new(svc.reader());
    let now = NOW + 3_600_000;
    let window = format!("since_ms={}&until_ms={}", NOW, NOW + 60_000);

    // The claim as the queue handed it over, rebuilt from the log.
    let claim = av2_server::reland::stored_claim(&db, seq, task).unwrap().expect("the submit's queue fact");
    assert_eq!((claim.task, claim.pos, claim.lines.as_str(), claim.elapsed), (task, 0, LINES, 7.5));

    // A window that misses the completion finds nothing.
    let early = format!("since_ms={}&until_ms={}", NOW - 120_000, NOW - 60_000);
    let v = av2_server::reland::admin(&svc, &lander, &reader, &db, &early, now).unwrap();
    assert_eq!(v["found"], 0, "{v}");

    // Dry run: listed, not landed.
    let v = av2_server::reland::admin(&svc, &lander, &reader, &db, &window, now).unwrap();
    assert_eq!((v["dry_run"].as_bool(), v["found"].as_u64()), (Some(true), Some(1)), "{v}");
    assert_eq!(v["tasks"][0]["task"].as_u64(), Some(task));
    assert_eq!(v["tasks"][0]["outcome"], "would re-land");
    assert_eq!(landed(&svc).0, 0, "a dry run lands nothing");

    // Apply: re-landed; the graph has the analysis.
    let v = av2_server::reland::admin(&svc, &lander, &reader, &db, &format!("{window}&apply=1"), now).unwrap();
    assert_eq!((v["relanded"].as_u64(), v["failed"].as_u64()), (Some(1), Some(0)), "{v}");
    assert_eq!(landed(&svc), (1, Some(40)));

    // Nothing left to repair, however often it runs.
    let v = av2_server::reland::admin(&svc, &lander, &reader, &db, &format!("{window}&apply=1"), now).unwrap();
    assert_eq!(v["found"], 0, "{v}");
    assert_eq!(landed(&svc).0, 1, "landed once");

    // Bad windows are refused.
    for q in ["until_ms=5", "since_ms=10&until_ms=5", &format!("since_ms=0&until_ms={}", 8 * 86_400_000_i64)] {
        assert_eq!(av2_server::reland::admin(&svc, &lander, &reader, &db, q, now).unwrap_err().0, 400, "{q}");
    }
    drop(projection);
    drop(svc.shutdown());
}

/// Results younger than `MIN_AGE_MS` are not touched (their landing may
/// still be on its way).
#[test]
fn the_repair_leaves_fresh_results_alone() {
    let w = av2_server::reland::Window::from_query("since_ms=0&until_ms=10000000", 5_000_000).unwrap();
    assert_eq!(w.until_ms, 5_000_000 - av2_server::reland::MIN_AGE_MS);
    assert_eq!(w.limit, av2_server::reland::DEFAULT_LIMIT);
    let w = av2_server::reland::Window::from_query("since_ms=0&until_ms=10&limit=999999", 5_000_000).unwrap();
    assert_eq!(w.limit, av2_server::reland::MAX_LIMIT);
}
