//! The selector arms that read outside the queue (`selector.rs`, docs/queue.md
//! section 16): the debt scan over the committed graph (sliced, bounded,
//! wrapping, excluding what the queue took), the debt step through the
//! writer (the cap, no second mint), the repair-backlog walk with the task
//! history, the top-up with the active accounts, and the skips when a
//! source is missing.

use av2_model::{Closure, Core, GraphRead, GraphWrite, Key, PosId, Proof, Status};
use av2_queue::history_walk::HistoryRow;
use av2_queue::{Input, Output};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::selector::{
    ArmSources, Arms, DebtScan, SelectorConfig, SelectorStats, debt_input, history_from_meta, pass_with, repair_input, top_up_input,
};
use av2_server::{Service, ServiceConfig};
use av2_store::{Config, Store};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

const T0: i64 = 1_800_000_000_000;

fn cfg() -> Config {
    Config { durable: false, background_checkpoint: false, prealloc: false, shard_bits: 2, initial_positions: 4096, ..Config::default() }
}

fn key(i: u64) -> Key {
    // Distinct leading bytes: the fingerprint is the key's prefix.
    Key::from_hex(&format!("{:016x}{}", (i + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15), "7".repeat(48))).unwrap()
}

/// Ten positions; 2, 5, 7 and 9 are engine debt (MATE_PV, decisive, ENGINE
/// or no proof, a won line).  3 is certified (ANDOR), 4 has no won line, 6
/// is a DRAW: none of those is debt.
fn debt_store(dir: &std::path::Path) -> Store {
    let mut store = Store::create(dir, cfg()).unwrap();
    let mut b = store.batch();
    let mut lines = Vec::new();
    for i in 0..10u64 {
        let mut core = Core::default();
        let (status, proof, line) = match i {
            2 | 7 => (Status::WhiteWin, Proof::Engine, true),
            5 => (Status::BlackWin, Proof::Engine, true),
            9 => (Status::WhiteWin, Proof::None, true),
            3 => (Status::WhiteWin, Proof::AndOr, true),
            4 => (Status::WhiteWin, Proof::Engine, false),
            6 => (Status::Draw, Proof::Engine, true),
            _ => (Status::Unknown, Proof::None, false),
        };
        if status != Status::Unknown {
            core.set_status(status, Closure::MatePv, proof);
        }
        let id = b.create(key(i).fingerprint(), None, core).unwrap();
        assert_eq!(id, PosId(i));
        if line {
            lines.push(id);
        }
    }
    store.commit(b, &[]).unwrap();
    // The won lines in a second batch (a position's ext once it exists).
    let mut b = store.batch();
    for id in lines {
        let mut ext = b.ext(id).unwrap_or_default();
        ext.won_line = b.put_blob(b"e2e4 e7e5").unwrap();
        b.put_ext(id, ext).unwrap();
    }
    store.commit(b, &[]).unwrap();
    store
}

#[test]
fn the_debt_scan_is_sliced_bounded_and_wraps() {
    let d = tempfile::tempdir().unwrap();
    let store = debt_store(d.path());
    let reader = store.reader();
    let taken: BTreeSet<u64> = [5].into();
    let mut scan = DebtScan::default();
    // Two slots: 2 and 7 (5 is taken), stopping right after 7.
    let (got, read) = scan.scan(&reader, &taken, 2, 2, 100);
    assert_eq!(got, vec![(2, "WHITE_WIN".to_string()), (7, "WHITE_WIN".to_string())]);
    assert_eq!((scan.cursor, read), (8, 8));
    // The next pass goes on from there and wraps once round the store.
    let (got, read) = scan.scan(&reader, &taken, 10, 3, 100);
    assert_eq!(got.iter().map(|c| c.0).collect::<Vec<_>>(), vec![9, 2, 7]);
    assert_eq!(read, 10, "one lap at most");
    // The budget cuts a pass: three positions, one candidate.
    let mut scan = DebtScan::default();
    let (got, read) = scan.scan(&reader, &BTreeSet::new(), 500, 64, 3);
    assert_eq!((got.len(), read, scan.cursor), (1, 3, 3));
    // No room: nothing is read.
    assert_eq!(scan.scan(&reader, &BTreeSet::new(), 0, 64, 100), (vec![], 0));
    // Every debt candidate, as the whole-store scan (the shim's) lists them.
    let all = reader.read(|v| av2_queue::arms::scan_engine_debt(v));
    assert_eq!(all.iter().map(|c| c.0).collect::<Vec<_>>(), vec![2, 5, 7, 9]);
}

/// The writer over the debt store, with the queue's read copy.
fn writer(dir: &std::path::Path) -> (Arc<Service<PipelineInput, PipelineOutput>>, Arms) {
    let store = debt_store(dir);
    let reader = store.reader();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    let (queue, _stale) = av2_server::api::install_publisher(&mut rules);
    let svc: Arc<Service<_, _>> = Service::start(store, rules, ServiceConfig::default()).unwrap();
    let look: av2_server::selector::QueueLook = Arc::new(move |f: &mut dyn FnMut(&av2_queue::QueueState)| {
        f(&queue.read().unwrap().state);
        true
    });
    (svc, Arms::new(ArmSources { reader: Some(reader), queue: Some(look), ..Default::default() }))
}

/// The queue's read copy, once it holds the debt tasks just made: the room and
/// the positions taken.  The writer answers first and refreshes the copy after
/// that, so on a busy machine an answer says nothing about the copy yet
/// (30-Dec-2026).
fn copied(arms: &Arms) -> (usize, BTreeSet<u64>) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let mut look = None;
        (arms.sources.queue.as_ref().unwrap())(&mut |q| look = Some(q.debt_room()));
        let (room, taken) = look.unwrap();
        if !taken.is_empty() || std::time::Instant::now() > until {
            return (room, taken);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn the_debt_step_mints_once_per_position_through_the_writer() {
    let d = tempfile::tempdir().unwrap();
    let (svc, mut arms) = writer(d.path());
    let stats = SelectorStats::default();
    let cfg = SelectorConfig { repair_backlog: false, sweep16: false, ..SelectorConfig::default() };
    let (done, failed) = pass_with(&svc, &cfg, &stats, &mut arms, T0);
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(done.iter().find(|s| s.0 == "debt"), Some(&("debt", 4)), "{done:?}");
    assert!(stats.metrics_text().contains("av2_selector_minted_total{step=\"debt\"} 4"));
    assert!(stats.metrics_text().contains("av2_selector_debt_scanned_total"));
    // The queue now holds them: room 496, the four positions taken.
    std::thread::sleep(std::time::Duration::from_millis(1_200));
    svc.submit_wait(PipelineInput::Queue(Box::new(Input::Purchases { now: T0 + 1 }))).unwrap();
    let (room, taken) = copied(&arms);
    assert_eq!(room, av2_queue::consts::DEBT_QUEUE_CAP - 4);
    assert_eq!(taken, [2, 5, 7, 9].into());
    // The next pass finds nothing new: no input, nothing minted.
    assert_eq!(debt_input(&mut arms, &cfg, &stats, T0 + 120_000), Ok(None));
    // The writer applies the exclusion again on a stale read copy.
    let again = svc
        .submit_wait(PipelineInput::Queue(Box::new(Input::Arm {
            now: T0 + 2,
            step: av2_queue::arms::ArmStep::Debt { candidates: vec![(2, "WHITE_WIN".into())], limit: None },
        })))
        .unwrap();
    assert!(matches!(again.output, PipelineOutput::Queue(Output::Made { count: 0 })), "{:?}", again.output);
    svc.shutdown();
}

/// Production on 30-Nov: the debt arm already holds its cap of PENDING
/// tasks (500, unserved since August), so the step reads nothing and mints
/// nothing, as v1's `if room <= 0: return 0`.  The room gauge says why.
#[test]
fn a_full_debt_arm_reads_nothing_and_says_so() {
    let d = tempfile::tempdir().unwrap();
    let store = debt_store(d.path());
    let reader = store.reader();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    rules.queue = av2_queue::QueueState::new(av2_queue::QueueConfig { debt_cap: 3, ..av2_queue::QueueConfig::default() });
    let (queue, _stale) = av2_server::api::install_publisher(&mut rules);
    let svc: Arc<Service<_, _>> = Service::start(store, rules, ServiceConfig::default()).unwrap();
    let look = av2_server::api::queue_look(&queue);
    let mut arms = Arms::new(ArmSources::production(reader, Some(look), None, None));
    let stats = SelectorStats::default();
    let cfg = SelectorConfig { repair_backlog: false, sweep16: false, ..SelectorConfig::default() };
    let (done, _) = pass_with(&svc, &cfg, &stats, &mut arms, T0);
    assert_eq!(done.iter().find(|s| s.0 == "debt"), Some(&("debt", 3)));
    // The copy catches up (the API's flusher does this in production).
    std::thread::sleep(std::time::Duration::from_millis(1_200));
    svc.submit_wait(PipelineInput::Queue(Box::new(Input::Purchases { now: T0 + 1 }))).unwrap();
    assert_eq!(copied(&arms).0, 0);
    let scanned = stats.debt_scanned.load(std::sync::atomic::Ordering::Relaxed);
    let (done, _) = pass_with(&svc, &cfg, &stats, &mut arms, T0 + 120_000);
    assert_eq!(done.iter().find(|s| s.0 == "debt"), Some(&("debt", 0)));
    let m = stats.metrics_text();
    assert!(m.contains("av2_selector_debt_room 0"), "{m}");
    assert_eq!(stats.debt_scanned.load(std::sync::atomic::Ordering::Relaxed), scanned, "a full arm reads nothing");
    svc.shutdown();
}

#[test]
fn a_step_without_its_sources_is_skipped_and_counted() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::create(d.path(), cfg()).unwrap();
    let svc: Arc<Service<PipelineInput, PipelineOutput>> =
        Service::start(store, PipelineRules::with_defaults(PosId(0)), ServiceConfig::default()).unwrap();
    let stats = SelectorStats::default();
    let mut arms = Arms::default();
    let (done, failed) = pass_with(&svc, &SelectorConfig::default(), &stats, &mut arms, T0);
    assert!(failed.is_empty(), "{failed:?}");
    assert!(!done.iter().any(|s| s.0 == "debt" || s.0 == "repair-backlog"), "{done:?}");
    let m = stats.metrics_text();
    assert!(m.contains("av2_selector_skipped_total{step=\"debt\"} 1"), "{m}");
    assert!(m.contains("av2_selector_skipped_total{step=\"repair-backlog\"} 1"), "{m}");
    // The top-up never runs without the accounts (an empty list would turn
    // every subscription off).
    assert!(top_up_input(&arms, T0).is_err());
    av2_server::selector::top_up(&svc, &arms, &stats, T0);
    assert!(stats.metrics_text().contains("av2_selector_skipped_total{step=\"backlog-top-up\"} 1"));
    // Flags off: not even skipped.
    let off = SelectorConfig { debt: false, repair_backlog: false, ..SelectorConfig::default() };
    pass_with(&svc, &off, &stats, &mut arms, T0 + 1);
    assert!(stats.metrics_text().contains("av2_selector_skipped_total{step=\"debt\"} 1"));
    svc.shutdown();
}

#[test]
fn the_repair_walk_reads_its_window_of_history_and_the_top_up_its_accounts() {
    let d = tempfile::tempdir().unwrap();
    let (svc, mut arms) = writer(d.path());
    let asked: Arc<Mutex<Vec<(u64, u64)>>> = Default::default();
    let a2 = asked.clone();
    arms.sources.history = Some(Arc::new(move |floor, cursor| {
        a2.lock().unwrap().push((floor, cursor));
        Ok(vec![HistoryRow { id: cursor.saturating_sub(1), pos: 1, nodes_searched: 5 }])
    }));
    arms.sources.accounts = Some(Arc::new(|| Ok(vec!["alice".to_string()])));
    // The walk starts at the next task id the writer hands out (none yet: 1).
    let Ok(Input::HistoryWalk { step, .. }) = repair_input(&arms, T0) else { panic!() };
    assert_eq!(step.arm, av2_queue::arm_state::WalkArm::Repair);
    assert_eq!((step.cursor, step.window, step.scan), (1, 2_000, 200));
    assert_eq!(asked.lock().unwrap().as_slice(), &[(0, 1)]);
    assert_eq!(step.history, vec![HistoryRow { id: 0, pos: 1, nodes_searched: 5 }]);
    // Through the writer: the pass runs it in v1's place (after debt, before
    // the sweep and the pool).
    let stats = SelectorStats::default();
    let (done, failed) = pass_with(&svc, &SelectorConfig::default(), &stats, &mut arms, T0);
    assert!(failed.is_empty(), "{failed:?}");
    let order: Vec<&str> = done.iter().map(|s| s.0).collect();
    assert_eq!(order, vec!["solve-leases", "debt", "repair-backlog", "sweep16", "pool"]);
    // The top-up carries the accounts and answers v1's summary.
    let Ok(Input::BacklogTopUp { active_accounts, max_subscriptions: None, step_budget: None, .. }) = top_up_input(&arms, T0) else {
        panic!()
    };
    assert_eq!(active_accounts, vec!["alice"]);
    av2_server::selector::top_up(&svc, &arms, &stats, T0);
    assert!(stats.metrics_text().contains("av2_selector_backlog_top_up_checked 0"));
    svc.shutdown();
}

/// The production wiring (`main.rs`: `ArmSources::production` over the
/// API's queue copy, the projection and Django's accounts) on the selector
/// thread (`spawn_with`): the debt arm mints, the top-up checks the active
/// account's subscription, nothing is skipped, and the metrics say so.
#[test]
fn the_production_wiring_runs_every_arm_on_the_selector_thread() {
    use av2_server::projection::{Projection, ProjectionConfig};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("store");
    let store = debt_store(&db);
    let mut rules = PipelineRules::with_defaults(PosId(0));
    let (queue, _stale) = av2_server::api::install_publisher(&mut rules);
    let svc: Arc<Service<PipelineInput, PipelineOutput>> = Service::start(store, rules, ServiceConfig::default()).unwrap();
    let mut pcfg = ProjectionConfig::new(d.path().join("meta.sqlite"), db.clone());
    pcfg.poll = Duration::from_millis(5);
    let projection = Projection::start(pcfg, svc.reader()).unwrap();
    let django = d.path().join("django.sqlite3").to_string_lossy().into_owned();
    av2_server::api::django::create_test_database(&django, &[("alice", "pw", true, false)]).unwrap();
    let sub = svc
        .submit_wait(PipelineInput::Queue(Box::new(Input::BacklogSubscribe {
            now: T0,
            account: "alice".into(),
            backlog: "shallow".into(),
            size: 50,
        })))
        .unwrap();
    assert!(matches!(sub.output, PipelineOutput::Queue(_)), "{:?}", sub.output);

    let sources = ArmSources::production(
        svc.reader(),
        Some(av2_server::api::queue_look(&queue)),
        Some(projection.reader()),
        Some(av2_server::api::django::accounts_look(django.clone())),
    );
    assert_eq!(sources.describe(), "graph reader true, queue copy true, task history true, accounts true");
    let cfg = SelectorConfig { backlog_top_up_first: Duration::ZERO, ..SelectorConfig::default() };
    let stats = Arc::new(SelectorStats::default());
    let stop = Arc::new(AtomicBool::new(false));
    let h = av2_server::selector::spawn_with(svc.clone(), cfg, stats.clone(), Arms::new(sources), stop.clone());
    let t0 = Instant::now();
    while (stats.passes.load(Ordering::Relaxed) == 0 || stats.top_up_checked.load(Ordering::Relaxed) == 0)
        && t0.elapsed() < Duration::from_secs(30)
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::Release);
    h.join().unwrap();
    let m = stats.metrics_text();
    assert!(m.contains("av2_selector_minted_total{step=\"debt\"} 4"), "{m}");
    assert!(m.contains("av2_selector_debt_room 500"), "{m}");
    assert!(m.contains("av2_selector_debt_scanned_total 10"), "{m}");
    assert!(m.contains("av2_selector_minted_total{step=\"repair-backlog\"} 0"), "the walk ran: {m}");
    assert!(m.contains("av2_selector_backlog_top_up_checked 1"), "{m}");
    for step in ["debt", "repair-backlog", "backlog-top-up"] {
        assert!(m.contains(&format!("av2_selector_skipped_total{{step=\"{step}\"}} 0")), "{step}: {m}");
    }
    drop(projection);
    svc.shutdown();
}

/// `history_from_meta`: COMPLETED rows of the window, `pos_id` or the key
/// looked up in the graph, rows of unknown keys left out.
#[test]
fn the_history_comes_from_the_projection_task_table() {
    let d = tempfile::tempdir().unwrap();
    let store = debt_store(&d.path().join("store"));
    let meta = d.path().join("meta.sqlite");
    {
        let c = av2_projection::rusqlite::Connection::open(&meta).unwrap();
        av2_projection::schema::prepare_writer(&c).unwrap();
        av2_projection::schema::migrate(&c).unwrap();
        type Row = (i64, Option<i64>, Option<String>, &'static str, i64);
        let rows: [Row; 6] = [
            (10, Some(3), None, "COMPLETED", 100),
            (11, None, Some(key(6).to_hex()), "COMPLETED", 200),
            (12, Some(4), None, "PENDING", 0),
            (13, None, Some("ab".repeat(32)), "COMPLETED", 5),
            (14, Some(8), None, "COMPLETED", 7),
            (20, Some(9), None, "COMPLETED", 9),
        ];
        for (id, pos, k, state, nodes) in rows {
            c.execute(
                "INSERT INTO task (id, pos_id, key, state, nodes_searched) VALUES (?1, ?2, ?3, ?4, ?5)",
                av2_projection::rusqlite::params![id, pos, k, state, nodes],
            )
            .unwrap();
        }
    }
    let reader = Arc::new(av2_projection::MetaReader::open(&meta).unwrap());
    let look = history_from_meta(reader, store.reader());
    let rows = look(10, 20).unwrap();
    assert_eq!(
        rows,
        vec![
            HistoryRow { id: 10, pos: 3, nodes_searched: 100 },
            HistoryRow { id: 11, pos: 6, nodes_searched: 200 },
            HistoryRow { id: 14, pos: 8, nodes_searched: 7 },
        ]
    );
    assert!(look(5, 5).unwrap().is_empty());
}
