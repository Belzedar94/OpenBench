//! The writer's state outside the graph across a `kill -9` (landing.md
//! section 8): the accepted-not-landed claims, the claim book (CLM-4.1) and
//! the queue (its leases) are not in the graph's checkpoint, so they must
//! come back from the facts (`archive/` + `log/`), with or without the
//! snapshot of `restart.rs`, and come back the same either way.
//!
//! The child process (`AV2_RESTART_STATE_DIR` set) uses a store that
//! checkpoints after every commit and rolls 64 KiB segments, so most of the
//! history is in `archive/` when it dies:
//!
//! 1. task A: requested, leased, submitted, landed;
//! 2. a pending claim (the claim book) on the position of A;
//! 3. a restart snapshot (`RestartState::write`) while the writer runs;
//! 4. task B: requested, leased, submitted (accepted), NOT landed;
//! 5. task C: requested and leased, not submitted;
//!
//! then it reports and waits to be killed (`TerminateProcess`: no
//! destructor, no checkpoint).  The parent reopens the store and checks
//! that the snapshot plus the frames after it and the whole log give the
//! same state; that the restarted writer re-lands B once, refuses B's
//! resubmit as a duplicate, still knows C's lease and accepts its submit;
//! and that a second restart finds nothing pending.

use av2_model::{GraphRead, PosId};
use av2_queue::{Input, LeaseOut, LeaseReq, Output, QueueConfig, QueueState, RequestReq, SubmitOut, SubmitReq};
use av2_server::landing::{Door, LandError, Lander};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::restart::{RestartState, SNAPSHOT_DIR, key_lookup};
use av2_server::{Service, ServiceConfig};
use av2_store::{Config, Store};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

const CHILD_ENV: &str = "AV2_RESTART_STATE_DIR";

type Svc = Service<PipelineInput, PipelineOutput>;

fn cfg() -> Config {
    Config {
        durable: true,
        background_checkpoint: false,
        prealloc: false,
        seg_bytes: 64 << 10,
        ckpt_bytes: 1,
        initial_positions: 1024,
        shard_bits: 2,
        ..Config::default()
    }
}

fn empty_queue() -> QueueState {
    QueueState::new(QueueConfig::default())
}

const FENS: [&str; 3] = [
    "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
    "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1",
    "rnbqkbnr/pppppppp/8/8/3P4/8/PPP1PPPP/RNBQKBNR b KQkq - 0 1",
];

fn queue(svc: &Svc, input: Input) -> Output {
    match svc.submit_wait(PipelineInput::Queue(Box::new(input))).unwrap().output {
        PipelineOutput::Queue(o) => o,
        other => panic!("{other:?}"),
    }
}

fn pos_of(svc: &Svc, fen: &str) -> PosId {
    let key = av2_expand::NewPosition::from_fen(fen).unwrap().key;
    svc.reader().read(|g| g.lookup(&key.fingerprint())).expect("position")
}

fn create(svc: &Svc, fen: &str, now: i64) -> PosId {
    let new = av2_expand::NewPosition::from_fen(fen).unwrap();
    let out = svc.submit_wait(PipelineInput::Door(Box::new(Door::Create { now, new, campaign: None, moves: Vec::new() }))).unwrap();
    assert!(matches!(out.output, PipelineOutput::Door(ref d) if d.created), "{:?}", out.output);
    pos_of(svc, fen)
}

/// Request `pos` and lease it with `token`; returns (task, budget).
fn lease(svc: &Svc, pos: PosId, token: &str, now: i64) -> (u64, u64) {
    let r = queue(svc, Input::Request(RequestReq { now, account: "alice".into(), pos: pos.0, ..Default::default() }));
    assert!(matches!(r, Output::Request(_)), "{r:?}");
    let req = LeaseReq {
        now: now + 1,
        account: "alice".into(),
        machine: "box".into(),
        build: av2_queue::consts::LEASE_TOKEN_BUILD,
        token: token.into(),
        ..Default::default()
    };
    let Output::Lease(LeaseOut::Task { grant }) = queue(svc, Input::Lease(req)) else { panic!("no lease for {pos}") };
    assert_eq!(grant.pos, pos.0);
    (grant.id, grant.budget)
}

fn submit_req(task: u64, budget: u64, token: &str, now: i64) -> SubmitReq {
    SubmitReq {
        now,
        account: "alice".into(),
        machine: "box".into(),
        task,
        token: token.into(),
        nodes: budget,
        elapsed: 7.5,
        lines: r#"[{"move":"e2e4","eval_cp":40,"mate":null,"pv":["e2e4","e7e5"]},{"move":"d2d4","eval_cp":31,"mate":null,"pv":["d2d4"]}]"#
            .into(),
        ..Default::default()
    }
}

fn submit(svc: &Svc, req: SubmitReq) -> SubmitOut {
    match queue(svc, Input::Submit(req)) {
        Output::Submit(s) => s,
        other => panic!("{other:?}"),
    }
}

/// Enough opaque facts to roll a few 64 KiB segments into `archive/`.
fn filler(svc: &Svc, frames: usize) {
    for i in 0..frames {
        let data = format!("{{\"i\":{i},\"pad\":\"{}\"}}", "x".repeat(30_000));
        let f = av2_facts::Fact::Opaque(av2_facts::Opaque { kind: "TEST_FILLER".into(), data: av2_facts::RawJson(data) });
        svc.submit_wait(PipelineInput::Facts(vec![f])).unwrap();
    }
}

/// A pending claim of the claim book, logged as the writer logs it.
fn claim_fact(key: &str) -> PipelineInput {
    let op = av2_facts::meta::MetaOp::ClaimStored {
        id: Some(1),
        position_key: key.into(),
        parent_key: key.into(),
        task: None,
        account: "mallory".into(),
        engine_sha: String::new(),
        kind: "MATE".into(),
        winner: "WHITE".into(),
        pv: "e2e4 e7e5".into(),
    };
    PipelineInput::Facts(vec![av2_facts::meta::Meta::new(5_500, op).to_fact()])
}

/// The child: steps 1 to 5 of the module notes, then wait for the kill.
#[test]
fn restart_state_child() {
    let Ok(dir) = std::env::var(CHILD_ENV) else { return };
    let dir = std::path::PathBuf::from(dir);
    let store = Store::create(&dir, cfg()).unwrap();
    let svc = Service::start(store, PipelineRules::with_defaults(PosId(0)), ServiceConfig::default()).unwrap();
    let (pa, pb, pc) = (create(&svc, FENS[0], 1_000), create(&svc, FENS[1], 1_100), create(&svc, FENS[2], 1_200));
    // 1. A lands.
    let (ta, budget) = lease(&svc, pa, "tok-a", 2_000);
    let SubmitOut::Accepted { claim } = submit(&svc, submit_req(ta, budget, "tok-a", 3_000)) else { panic!("A refused") };
    Lander::new(svc.reader()).land_or_fail(&svc, &claim, 3_500).expect("A lands");
    // 2. A pending claim.
    svc.submit_wait(claim_fact(&av2_expand::NewPosition::from_fen(FENS[0]).unwrap().key.to_hex())).unwrap();
    filler(&svc, 4);
    // 3. The snapshot, taken from the log while the writer runs.
    let reader = svc.reader();
    let lookup = key_lookup(&reader);
    RestartState::load(&dir, empty_queue, &lookup).unwrap().write(&dir).unwrap();
    filler(&svc, 3);
    // 4. B accepted, not landed.
    let (tb, budget) = lease(&svc, pb, "tok-b", 6_000);
    assert!(matches!(submit(&svc, submit_req(tb, budget, "tok-b", 7_000)), SubmitOut::Accepted { .. }));
    // 5. C leased.
    let (tc, _) = lease(&svc, pc, "tok-c", 8_000);
    println!("\nREADY {ta} {tb} {tc}");
    use std::io::Write;
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn spawn_child(dir: &std::path::Path) -> (u64, u64, u64) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "restart_state_child", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some(t) = line.split("READY ").nth(1) {
                let v: Vec<u64> = t.split_whitespace().filter_map(|s| s.parse().ok()).collect();
                let _ = tx.send((v.len() == 3).then(|| (v[0], v[1], v[2])));
                return;
            }
        }
        let _ = tx.send(None);
    });
    let got = rx.recv_timeout(Duration::from_secs(300));
    let Ok(Some(tasks)) = got else {
        let _ = child.kill();
        panic!("the child never reported: {got:?}");
    };
    // kill -9.
    child.kill().unwrap();
    child.wait().unwrap();
    tasks
}

/// The state as JSON plus the queue's snapshot bytes, for equality.
fn image(st: &RestartState) -> (u64, String, Vec<u8>) {
    let q = st.queue.as_ref().map(QueueState::snapshot).unwrap_or_default();
    (st.seq, serde_json::to_string(st).unwrap(), q)
}

#[test]
fn the_writer_state_comes_back_the_same_after_a_kill() {
    if std::env::var(CHILD_ENV).is_ok() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let (ta, tb, tc) = spawn_child(d.path());
    assert!(d.path().join("archive").read_dir().map(|r| r.count()).unwrap_or(0) > 0, "history went to archive/");

    let store = Store::open(d.path(), cfg()).unwrap();
    let reader = store.reader();
    let lookup = key_lookup(&reader);
    // From the snapshot plus the frames after it ...
    let snaps: Vec<_> = std::fs::read_dir(d.path().join(SNAPSHOT_DIR)).unwrap().flatten().collect();
    assert_eq!(snaps.len(), 2, "one restart document and its queue file");
    let from_snapshot = RestartState::load(d.path(), empty_queue, &lookup).unwrap();
    // ... and from the whole log: the same state.
    std::fs::remove_dir_all(d.path().join(SNAPSHOT_DIR)).unwrap();
    let from_log = RestartState::load(d.path(), empty_queue, &lookup).unwrap();
    assert_eq!(image(&from_snapshot), image(&from_log), "the snapshot path and the full replay agree");
    assert_eq!(from_log.seq, store.last_seq());

    // What is outside the graph: B pending, the claim open.
    assert_eq!(from_log.pending.claims().iter().map(|c| c.task).collect::<Vec<_>>(), vec![tb]);
    let pa = reader.read(|g| g.lookup(&av2_expand::NewPosition::from_fen(FENS[0]).unwrap().key.fingerprint())).unwrap();
    assert_eq!(from_log.claim_book.open_on(pa).len(), 1);
    let pending = from_log.pending.clone();
    drop(lookup);

    // The restart sequence: install, start, re-land.
    let mut rules = PipelineRules::with_defaults(PosId(0));
    from_log.install(&mut rules);
    assert_eq!(rules.claim_book.open_on(pa).len(), 1);
    let svc = Service::start(store, rules, ServiceConfig::default()).unwrap();
    let pb = pos_of(&svc, FENS[1]);
    assert_eq!(svc.reader().read(|g| g.ext(pb).map(|e| e.visits).unwrap_or(0)), 0, "B had not landed");
    let done = Lander::new(svc.reader()).recover(&svc, &pending, 20_000);
    assert!(matches!(&done[..], [(t, Ok(PipelineOutput::Searched(_)))] if *t == tb), "{done:?}");
    assert_eq!(svc.reader().read(|g| g.ext(pb).map(|e| e.visits).unwrap_or(0)), 1, "B landed once");
    // A worker retrying B's submit (its 200 was lost) is a duplicate: no
    // second landing.
    assert_eq!(submit(&svc, submit_req(tb, 1, "tok-b", 21_000)), SubmitOut::Dup);
    assert_eq!(submit(&svc, submit_req(ta, 1, "tok-a", 21_000)), SubmitOut::Dup);
    // C's lease survived the kill: its submit is accepted.
    let pc = pos_of(&svc, FENS[2]);
    let o = submit(&svc, submit_req(tc, 1, "tok-c", 22_000));
    let SubmitOut::Accepted { claim } = o else { panic!("C's lease was lost: {o:?}") };
    assert_eq!(claim.pos, pc.0);
    Lander::new(svc.reader()).land_or_fail(&svc, &claim, 22_500).expect("C lands");
    drop(svc.shutdown().expect("the writer hands the store back"));

    // A second restart: nothing pending, the claim still open.
    let store = Store::open(d.path(), cfg()).unwrap();
    let reader = store.reader();
    let lookup = key_lookup(&reader);
    let again = RestartState::load(d.path(), empty_queue, &lookup).unwrap();
    assert!(again.pending.claims().is_empty(), "{:?}", again.pending);
    assert_eq!(again.claim_book.open_on(pa).len(), 1);
}

/// A claim that cannot be prepared is settled at once (`LANDING_FAILED`),
/// not left for the next start to retry.
#[test]
fn a_live_landing_failure_is_settled_not_left_pending() {
    if std::env::var(CHILD_ENV).is_ok() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let cfg = Config { durable: false, ..cfg() };
    let store = Store::create(d.path(), cfg.clone()).unwrap();
    let svc = Service::start(store, PipelineRules::with_defaults(PosId(0)), ServiceConfig::default()).unwrap();
    let p = create(&svc, FENS[0], 1_000);
    let (t, budget) = lease(&svc, p, "tok", 2_000);
    let SubmitOut::Accepted { claim } = submit(&svc, submit_req(t, budget, "tok", 3_000)) else { panic!("refused") };
    // The same claim pointed at a position that does not exist: the
    // preparation fails (deterministically).
    let mut bad = (*claim).clone();
    bad.pos = 999_999;
    let r = Lander::new(svc.reader()).land_or_fail(&svc, &bad, 3_500);
    assert!(matches!(r, Err(LandError::Failed(_))), "{r:?}");
    drop(svc.shutdown());
    let pending = av2_server::recovery::PendingLandings::rebuild(d.path(), None).unwrap();
    assert!(pending.pending.is_empty(), "settled as failed: {pending:?}");
}
