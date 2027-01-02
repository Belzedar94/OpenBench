//! The measurer (`measure.rs`): v1's hourly capture (`capture_atomicdb_progress`
//! with `roots.capture`) and the root extremes, from the graph, the
//! projection and the proof tables, handed to the writer as people ops.
//! Ported from `test_progress_capture.py` and `test_roots.py`.

use av2_facts::meta::MetaOp;
use av2_model::{Closure, Core, Edge, GraphWrite, Key, Move, PosId, Proof, Status};
use av2_projection::query::MetaReader;
use av2_server::measure::{CAPTURE_OFFSET_MS, Counts, HOUR_MS, Measurer, Submit, census, counts_since};
use av2_server::people::{PeopleInput, PeopleState, SharedPeople};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::projection::{Projection, ProjectionConfig};
use av2_server::{Service, ServiceConfig};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// The start of a UTC hour.
const H: i64 = 1_800_000_000_000 - 1_800_000_000_000 % HOUR_MS;

fn cfg() -> av2_store::Config {
    av2_store::Config {
        durable: false,
        seg_bytes: 64 << 10,
        prealloc: false,
        ckpt_bytes: 96 << 10,
        ckpt_interval: Duration::from_millis(50),
        shard_bits: 2,
        initial_positions: 1024,
        km_compact_min: 4096,
        ..av2_store::Config::default()
    }
}

fn key_of(fen: &str) -> Key {
    Key::of_canonical_fen(&av2_chess::canonical_fen(fen))
}

/// The start position (eval +30, best move Nf3) and 1. Nf3 (eval +45, no
/// move): the main line is one ply long and stops at NO_MOVE.
fn build(store: &mut av2_store::Store) -> (PosId, PosId, String, String) {
    let start = av2_chess::start_fen();
    let after = av2_chess::apply_move(&start, "g1f3").unwrap();
    let (ks, kn) = (key_of(&start), key_of(&after));
    let mut b = store.batch();
    let c = Core { eval_cp: 30, best_move: Move::parse("g1f3").unwrap(), ..Core::default() };
    let s = b.create(ks.fingerprint(), Some(&av2_chess::canonical_fen(&start)), c).unwrap();
    let mut c = Core { eval_cp: 45, ..Core::default() };
    c.set_flag(av2_model::record::F_BLACK_TO_MOVE, true);
    let n = b.create(kn.fingerprint(), Some(&av2_chess::canonical_fen(&after)), c).unwrap();
    b.set_children(s, &[Edge { child: n, mv: Move::parse("g1f3").unwrap() }]).unwrap();
    store.commit(b, &[]).unwrap();
    (s, n, ks.to_hex(), kn.to_hex())
}

fn set_eval(store: &mut av2_store::Store, id: PosId, eval: i16) {
    let mut c = store.reader().read(|v| av2_model::GraphRead::core(v, id));
    c.eval_cp = eval;
    let mut b = store.batch();
    b.put_core(id, c).unwrap();
    store.commit(b, &[]).unwrap();
}

/// An empty `meta.sqlite` (the schema only).
fn empty_meta(dir: &std::path::Path) -> Arc<MetaReader> {
    let path = dir.join("meta.sqlite");
    drop(av2_projection::Projector::open(&path, Box::new(av2_projection::NoResolver)).unwrap());
    Arc::new(MetaReader::open(&path).unwrap())
}

fn clock() -> i64 {
    H + CAPTURE_OFFSET_MS + 31_000
}

/// The whole capture through the writer and the projection: the progress
/// row, the main line, the watch list, the extremes and the start record
/// land in `meta.sqlite`; the same hour again writes nothing.
#[test]
fn the_hourly_capture_lands_in_the_projection() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store");
    let mut store = av2_store::Store::create(&db, cfg()).unwrap();
    let (_, nf3, start_key, nf3_key) = build(&mut store);
    let rules = PipelineRules::with_defaults(PosId(0));
    let (proofs, people) = (rules.proofs.clone(), rules.people.clone());
    let svc: Arc<Service<PipelineInput, PipelineOutput>> =
        Service::start(store, rules, ServiceConfig { max_batch: 64, metrics_addr: None, ..Default::default() }).unwrap();
    let mut pcfg = ProjectionConfig::new(dir.path().join("meta.sqlite"), db.clone());
    pcfg.poll = Duration::from_millis(5);
    let projection = Projection::start(pcfg, svc.reader()).unwrap();
    // A waiting request: one PENDING row.
    let req = av2_queue::Input::Request(av2_queue::RequestReq { now: H, account: "alice".into(), pos: nf3.0, ..Default::default() });
    let ack = svc.submit_wait(PipelineInput::Queue(Box::new(req))).unwrap();
    assert!(projection.wait_for(ack.seq, Duration::from_secs(10)));

    let weak = Arc::downgrade(&svc);
    let submit: Submit = Box::new(move |i: PeopleInput| -> Result<av2_server::people::PeopleOutput, String> {
        match weak.upgrade().ok_or("stopped")?.submit_wait(PipelineInput::People(Box::new(i)))?.output {
            PipelineOutput::People(o) => Ok(o),
            other => Err(format!("{other:?}")),
        }
    });
    let mut m = Measurer::new(svc.reader(), projection.reader(), proofs, people, submit);
    m.clock = clock;
    let now = H + CAPTURE_OFFSET_MS + 2_000;
    let r = m.capture(now).unwrap();
    let p = r.progress.expect("a progress row");
    assert_eq!(p["bucket_start"], H);
    assert_eq!(p["captured_at"], clock());
    assert_eq!(
        (p["positions_total"].as_u64(), p["positions_unknown"].as_u64(), p["positions_closed"].as_u64()),
        (Some(2), Some(2), Some(0))
    );
    // The first capture of a database measures the full breakdown.
    assert_eq!(
        (p["positions_expanded"].as_u64(), p["closure_unclassified"].as_u64(), p["trust_unclassified"].as_u64()),
        (Some(0), Some(0), Some(0))
    );
    assert_eq!(
        (p["tasks_pending"].as_i64(), p["analyses_completed"].as_i64(), p["engine_seconds_total"].as_f64()),
        (Some(1), Some(0), Some(0.0))
    );
    assert_eq!(
        (p["closures_user"].as_u64(), p["human_close_samples"].as_u64(), p["frontier_and_nodes"].as_u64()),
        (Some(0), Some(0), Some(0))
    );
    assert!(p["root_pn"].as_u64().is_some() && p["root_dn"].as_u64().is_some());
    let line = r.main_line.expect("a main line");
    assert_eq!((line["plies"].as_u64(), line["moves"].as_str(), line["san"].as_str()), (Some(1), Some("g1f3"), Some("Nf3")));
    assert_eq!((line["value"].as_i64(), line["end_value"].as_i64(), line["end_reason"].as_str()), (Some(30), Some(45), Some("NO_MOVE")));
    assert_eq!(line["end_key"].as_str(), Some(nf3_key.as_str()));
    // The first table: the start, twenty moves and three replies; the two
    // positions with a value start their extremes rows.
    assert_eq!(r.watch_added, 24);
    assert_eq!(r.record, Some((30, "UNKNOWN".to_string(), now)));

    let again = m.capture(now + 60_000).unwrap();
    assert_eq!((again.progress, again.main_line, again.watch_added, again.extremes, again.record), (None, None, 0, (0, 0), None));

    let seq = svc.reader().applied_seq();
    assert!(projection.wait_for(seq, Duration::from_secs(10)), "{:?}", projection.status());
    let meta = projection.reader();
    let row = meta.progress_latest().unwrap().unwrap();
    assert_eq!((row["bucket_start"].as_i64(), row["positions_total"].as_u64()), (Some(H), Some(2)));
    let ml = meta.main_line_latest().unwrap().unwrap();
    assert_eq!((ml.bucket_start, ml.captured_at, ml.plies, ml.end_reason.as_str()), (H, clock(), 1, "NO_MOVE"));
    assert_eq!(meta.watched_keys().unwrap().len(), 24);
    let ex = meta.root_extremes().unwrap();
    assert_eq!(ex.len(), 2);
    assert_eq!((ex[&start_key].best_value, ex[&start_key].since, ex[&nf3_key].last_value), (30, now, 45));
    assert_eq!(meta.root_records(&start_key).unwrap(), vec![(now, 30, "UNKNOWN".to_string())]);
    // The next hour: a new row, without the breakdown (measured < 24 h ago).
    let next = m.capture(now + HOUR_MS).unwrap().progress.unwrap();
    assert_eq!(next["bucket_start"], H + HOUR_MS);
    assert!(next["positions_expanded"].is_null() && next["closure_tb"].is_null());
    assert_eq!((next["positions_total"].as_u64(), next["positions_unknown"].as_u64()), (Some(2), Some(2)));
    assert_eq!(next["open_counter"], p["open_counter"]);
    // The frontier statistics are measured with the breakdown: the hours
    // between repeat the last row's.
    let mut row = next.clone();
    row.insert("bucket_start".into(), (H + 2 * HOUR_MS).into());
    let stats = [("frontier_and_nodes", 227), ("frontier_dn_median", 76), ("frontier_dn_thin", 48), ("frontier_saturated", 1)];
    // And so do the retries, and the searches and closures before the row.
    let sums = [("tasks_retried", 5), ("engine_nodes_total", 9_000), ("analyses_completed", 3), ("closures_user", 12)];
    for (k, n) in stats.into_iter().chain(sums) {
        row.insert(k.into(), n.into());
    }
    let input = PeopleInput::Meta { now: now + 2 * HOUR_MS, op: MetaOp::Progress { row } };
    let ack = svc.submit_wait(PipelineInput::People(Box::new(input))).unwrap();
    assert!(projection.wait_for(ack.seq, Duration::from_secs(10)));
    let later = m.capture(now + 3 * HOUR_MS).unwrap().progress.unwrap();
    assert!(stats.iter().chain(&sums).all(|&(k, n)| later[k] == n), "{later:?}");
    assert_eq!((later["tasks_pending"].as_i64(), later["facts_until"].as_i64()), (Some(1), Some(H + 3 * HOUR_MS)));
    let other = m.other_values(now + 3 * HOUR_MS, None).unwrap();
    assert_eq!(other.proof.frontier.unwrap().and_nodes, 0, "measured again with the breakdown");
    drop(m);
    drop(projection);
    svc.shutdown();
}

/// The hours between two full counts go by the store's open counter: a
/// stored row and the counter now give what counting every position gives.
#[test]
fn a_row_and_the_open_counter_give_the_count_of_now() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = av2_store::Store::create(&dir.path().join("store"), cfg()).unwrap();
    let (start, nf3, ..) = build(&mut store);
    let r = store.reader();
    let (c, open) = census(&r, false);
    assert_eq!(c, Counts { total: 2, unknown: 2, ..Counts::default() });
    let row = serde_json::json!({ "positions_unknown": c.unknown, "open_counter": open });
    // One closes, one is made open and one closed.
    let mut b = store.batch();
    let mut won = Core::default();
    won.set_status(Status::WhiteWin, Closure::Minimax, Proof::AndOr);
    b.put_core(nf3, won).unwrap();
    for (fen, core) in [("8/8/8/8/8/8/8/K6k w - - 0 1", Core::default()), ("8/8/8/8/8/8/P7/K6k w - - 0 1", won)] {
        b.create(key_of(fen).fingerprint(), Some(fen), core).unwrap();
    }
    store.commit(b, &[]).unwrap();
    let now = Counts { total: 4, unknown: 2, ..Counts::default() };
    assert_eq!((counts_since(&r, &row).map(|c| c.0), census(&r, false).0), (Some(now), now));
    // And opens again.
    set_eval(&mut store, start, 10);
    let mut b = store.batch();
    b.put_core(nf3, Core::default()).unwrap();
    store.commit(b, &[]).unwrap();
    assert_eq!(counts_since(&r, &row).map(|c| c.0), Some(Counts { unknown: 3, ..now }));
    // A row of a release without the counter: every position is read.
    assert_eq!(counts_since(&r, &serde_json::json!({ "positions_unknown": 2 })), None);
}

/// A measurer whose writer is the people state itself (the door without
/// the log), over a store the test changes between looks.
fn standalone(dir: &std::path::Path) -> (av2_store::Store, Measurer, SharedPeople, Arc<Mutex<Vec<MetaOp>>>) {
    let store = av2_store::Store::create(&dir.join("store"), cfg()).unwrap();
    let people: SharedPeople = Arc::new(RwLock::new(PeopleState::default()));
    let log = Arc::new(Mutex::new(Vec::new()));
    let (p, l) = (people.clone(), log.clone());
    let submit: Submit = Box::new(move |i: PeopleInput| -> Result<av2_server::people::PeopleOutput, String> {
        if let PeopleInput::Meta { op, .. } = &i {
            l.lock().unwrap().push(op.clone());
        }
        Ok(p.write().unwrap().apply(&i).0)
    });
    let proofs = PipelineRules::with_defaults(PosId(0)).proofs;
    let m = Measurer::new(store.reader(), empty_meta(dir), proofs, people.clone(), submit);
    (store, m, people, log)
}

/// `test_roots.py`: the extremes keep the best and the worst value and when
/// they were first reached, a rewrite is not a change, and the start
/// position's record is appended only when its best differs from the newest.
#[test]
fn extremes_and_records_follow_the_graph() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, m, _people, log) = standalone(dir.path());
    let (s, _, start_key, _) = build(&mut store);
    let t = |i: i64| H + i * 10_000;
    assert_eq!(m.look(t(1)).unwrap(), (24, (0, 0)));
    // A rewrite of the same value: nothing.
    set_eval(&mut store, s, 30);
    assert_eq!(m.look(t(2)).unwrap(), (0, (0, 0)));
    set_eval(&mut store, s, 50);
    assert_eq!(m.look(t(3)).unwrap(), (0, (0, 1)));
    set_eval(&mut store, s, 20);
    assert_eq!(m.look(t(4)).unwrap(), (0, (0, 1)));
    assert_eq!(m.capture_best_record(t(4)).unwrap(), Some((50, "UNKNOWN".to_string(), t(3))));
    assert_eq!(m.capture_best_record(t(5)).unwrap(), None);
    set_eval(&mut store, s, 60);
    m.look(t(6)).unwrap();
    assert_eq!(m.capture_best_record(t(6)).unwrap(), Some((60, "UNKNOWN".to_string(), t(6))));
    let rows: Vec<MetaOp> = log.lock().unwrap().clone();
    let last = rows
        .iter()
        .rev()
        .find_map(|op| match op {
            MetaOp::RootExtreme { row } if row["key"] == start_key.as_str() => Some(row.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!((last["best_value"].as_i64(), last["best_at"].as_i64()), (Some(60), Some(t(6))));
    assert_eq!((last["worst_value"].as_i64(), last["worst_at"].as_i64()), (Some(20), Some(t(4))));
    assert_eq!((last["changes"].as_i64(), last["since"].as_i64(), last["changed_at"].as_i64()), (Some(3), Some(t(1)), Some(t(6))));
    let watch: Vec<(&str, &str)> = rows
        .iter()
        .filter_map(|op| match op {
            MetaOp::WatchKey { key, source, .. } => Some((key.as_str(), source.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(watch.len(), 24);
    assert_eq!(watch.iter().filter(|w| w.1 == "reply").count(), 3);
    assert!(watch.contains(&(start_key.as_str(), "root")));
}

/// `sync_watched_keys`: an approved community name puts its position on
/// the watch list (`community`) with its extremes row started at today's
/// value; a position not in the tree is watched and has no row yet.
#[test]
fn an_approved_name_is_watched_at_the_next_look() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, m, people, log) = standalone(dir.path());
    let (_, _, _, nf3_key) = build(&mut store);
    m.look(H).unwrap();
    let elsewhere = key_of("8/8/8/8/8/8/8/K6k w - - 0 1").to_hex();
    {
        let mut p = people.write().unwrap();
        // 1. Nf3 is already watched (first table); `elsewhere` is new.
        for (id, key) in [(1, nf3_key.clone()), (2, elsewhere.clone())] {
            let op = MetaOp::NameSuggest {
                id: Some(id),
                key,
                proposed_name: "The Wolf".into(),
                kind: "NEW".into(),
                previous_name: String::new(),
                comment: String::new(),
                suggested_by: "alice".into(),
                ip: "1.2.3.4".into(),
                line: String::new(),
            };
            p.apply(&PeopleInput::Meta { now: H, op });
            p.apply(&PeopleInput::Meta {
                now: H,
                op: MetaOp::NameResolve { id, status: "APPROVED".into(), resolved_by: "mod".into(), kind: None },
            });
        }
    }
    log.lock().unwrap().clear();
    assert_eq!(m.look(H + 10_000).unwrap(), (1, (0, 0)));
    let ops = log.lock().unwrap().clone();
    assert_eq!(ops, vec![MetaOp::WatchKey { key: elsewhere.clone(), source: "community".into(), added: Some(H + 10_000) }]);
    assert_eq!(people.read().unwrap().watched[&elsewhere], "community");
}
