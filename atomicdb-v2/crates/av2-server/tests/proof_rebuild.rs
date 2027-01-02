//! The background startup rebuild of the proof tables (`proof_rebuild.rs`):
//! the writer serves while it builds, the batches committed meanwhile are
//! replayed on install, and the result equals a rebuild from scratch of the
//! final graph.

use av2_model::{GraphRead, PosId};
use av2_proof::rebuild::{Scope, rebuild};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::proof_rebuild::{Built, LiveGraph, SharedRebuild, save, spawn};
use av2_server::{Service, ServiceConfig};
use av2_store::{Config, Store};
use std::sync::Arc;
use std::time::{Duration, Instant};

const T0: i64 = 1_800_000_000_000;

fn cfg(n: u64) -> Config {
    Config { durable: false, background_checkpoint: false, prealloc: false, shard_bits: 4, initial_positions: n, ..Config::default() }
}

type Svc = Arc<Service<PipelineInput, PipelineOutput>>;

fn land(svc: &Svc, from: u64, to: u64) {
    for seed in from..to {
        svc.submit_wait(PipelineInput::Synthetic { seed, now: T0 + seed as i64 }).unwrap();
    }
}

fn wait_installed(slot: &SharedRebuild, svc: &Svc, mut seed: u64) -> u64 {
    let t = Instant::now();
    while slot.lock().unwrap().installed.is_none() {
        assert!(t.elapsed() < Duration::from_secs(120), "never installed");
        // A commit installs the tables once they are built.
        land(svc, seed, seed + 1);
        seed += 1;
        std::thread::sleep(Duration::from_millis(20));
    }
    seed
}

/// Root numbers and row count of a table.
type Summary = (Option<(u64, u64)>, u64);

/// Root numbers and row count of campaign 1, and the same from scratch.  The
/// writer answers a landing before it brings the table up to it, so the two may
/// differ for a moment.
fn compare(svc: &Svc, rules_proofs: &av2_proof::SharedProofs) -> (Summary, Summary) {
    let t = Instant::now();
    loop {
        let (live, fresh) = compare_now(svc, rules_proofs);
        if live == fresh || t.elapsed() > Duration::from_secs(5) {
            return (live, fresh);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn compare_now(svc: &Svc, rules_proofs: &av2_proof::SharedProofs) -> (Summary, Summary) {
    let reader = svc.reader();
    let p = rules_proofs.read().unwrap();
    let c = p.campaign(1).unwrap().clone();
    let t = p.table(1).unwrap();
    let live = (t.get(c.root).map(|r| r.numbers()), t.len());
    let (fresh, _) = reader.read(|v| rebuild(v, &c, av2_proof::gate::GateConfig { enabled: false }, Scope::Below(c.root), 0));
    (live, (fresh.get(c.root).map(|r| r.numbers()), fresh.len()))
}

#[test]
fn the_rebuild_runs_beside_the_writer_and_installs_with_the_batches_it_missed() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::create(d.path(), cfg(1 << 16)).unwrap();
    // A "restart": the graph has positions, the writer's tables are empty.
    {
        let rules = PipelineRules::with_defaults(PosId(0));
        let svc: Svc = Service::start(store, rules, ServiceConfig::default()).unwrap();
        land(&svc, 1, 200);
        drop(svc.shutdown());
    }
    let store = Store::open(d.path(), cfg(1 << 16)).unwrap();
    let slot: SharedRebuild = Default::default();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    rules.rebuild = Some(slot.clone());
    let proofs = rules.proofs.clone();
    let svc: Svc = Service::start(store, rules, ServiceConfig::default()).unwrap();
    assert!(proofs.read().unwrap().table(1).unwrap().is_empty(), "empty after a start");
    let h = spawn(svc.reader(), proofs.clone(), slot.clone(), None);
    // The writer keeps serving while the build runs.
    land(&svc, 200, 260);
    h.join().unwrap();
    wait_installed(&slot, &svc, 260);
    let (rows, replayed) = slot.lock().unwrap().installed.clone().unwrap();
    assert!(rows[0].1 > 0, "{rows:?}");
    let _ = replayed;
    let (live, fresh) = compare(&svc, &proofs);
    assert!(live.1 > 0);
    assert_eq!(live.0, fresh.0, "root numbers equal a rebuild of the final graph");
    assert_eq!(live.1, fresh.1, "row count equals a rebuild of the final graph");
    drop(svc.shutdown());
}

/// A server on the store in `d`, its tables read from `saved` if they count.
fn start_on(d: &std::path::Path, saved: &std::path::Path) -> (Svc, av2_proof::SharedProofs, SharedRebuild) {
    let slot: SharedRebuild = Default::default();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    rules.rebuild = Some(slot.clone());
    let proofs = rules.proofs.clone();
    let svc: Svc = Service::start(Store::open(d, cfg(1 << 16)).unwrap(), rules, ServiceConfig::default()).unwrap();
    spawn(svc.reader(), proofs.clone(), slot.clone(), Some(saved.into())).join().unwrap();
    (svc, proofs, slot)
}

#[test]
fn a_stop_in_order_keeps_the_tables_for_the_next_start() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("proof-table.bin");
    drop(Store::create(d.path(), cfg(1 << 16)).unwrap());
    let (svc, proofs, slot) = start_on(d.path(), &file);
    assert!(save(&file, &svc.reader(), &proofs, &slot).is_err(), "not installed yet: nothing to keep");
    land(&svc, 1, 200);
    // Told apart below: a table that was read keeps the time of its calculation.
    let long_ago = slot.lock().unwrap().rebuilt - 3600;
    slot.lock().unwrap().rebuilt = long_ago;
    assert!(svc.stop_writer(Duration::from_secs(20)));
    assert!(svc.submit_wait(PipelineInput::Synthetic { seed: 1, now: T0 }).is_err(), "the writer has ended");
    save(&file, &svc.reader(), &proofs, &slot).unwrap();
    let kept = proofs.read().unwrap().table(1).unwrap().clone();
    assert!(kept.len() > 100);
    drop(svc);

    let (svc, proofs, slot) = start_on(d.path(), &file);
    assert_eq!(slot.lock().unwrap().rebuilt, long_ago, "read, not calculated");
    {
        let s = slot.lock().unwrap();
        let read = &s.ready.as_ref().unwrap()[0].table;
        assert_eq!(read.len(), kept.len());
        assert!(kept.ids().all(|i| kept.get(i) == read.get(i)));
    }
    land(&svc, 200, 260);
    let (live, fresh) = compare(&svc, &proofs);
    assert_eq!(live, fresh, "it goes on from there");
    assert!(svc.stop_writer(Duration::from_secs(20)));
    drop(svc);

    // The file is of an older frame now: calculated from scratch.
    let (svc, proofs, slot) = start_on(d.path(), &file);
    assert!(slot.lock().unwrap().rebuilt > long_ago);
    land(&svc, 260, 262);
    let (live, fresh) = compare(&svc, &proofs);
    assert_eq!(live, fresh);
}

/// While the saved tables are read, a batch leaves the empty ones alone: the
/// first batch after a start spent 50 s on them (30-Dec-2026).  It is replayed
/// on the tables that were read.
#[test]
fn a_batch_waits_for_the_saved_tables() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("proof-table.bin");
    drop(Store::create(d.path(), cfg(1 << 16)).unwrap());
    let (svc, proofs, slot) = start_on(d.path(), &file);
    assert!(!slot.lock().unwrap().reading, "no file: calculated");
    land(&svc, 1, 200);
    assert!(svc.stop_writer(Duration::from_secs(20)));
    save(&file, &svc.reader(), &proofs, &slot).unwrap();
    drop(svc);

    let slot: SharedRebuild = Default::default();
    {
        let mut s = slot.lock().unwrap();
        (s.collecting, s.reading) = (Some(Vec::new()), true);
    }
    let mut rules = PipelineRules::with_defaults(PosId(0));
    rules.rebuild = Some(slot.clone());
    let proofs = rules.proofs.clone();
    let svc: Svc = Service::start(Store::open(d.path(), cfg(1 << 16)).unwrap(), rules, ServiceConfig::default()).unwrap();
    land(&svc, 200, 230);
    let kept = |n: usize| slot.lock().unwrap().collecting.as_ref().is_some_and(|c| c.iter().map(|b| b.0.len()).sum::<usize>() >= n);
    let t = Instant::now();
    while !kept(30) && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(kept(30), "every landing is kept for later");
    assert!(proofs.read().unwrap().table(1).unwrap().is_empty(), "and the empty table stays empty");

    let (_, tables) = av2_proof::saved::read(std::fs::File::open(&file).unwrap()).unwrap();
    let built = tables.into_iter().map(|(campaign, table)| Built { campaign, table, report: Default::default(), secs: 0.0 });
    {
        let mut s = slot.lock().unwrap();
        (s.ready, s.reading) = (Some(built.collect()), false);
    }
    land(&svc, 230, 231);
    let (live, fresh) = compare(&svc, &proofs);
    assert!(live.1 > 0);
    assert_eq!(live, fresh, "as if they had been there from the start");
    drop(svc.shutdown());
}

/// Rates for the production estimate (`-- --ignored --nocapture`): a store of
/// ~1.5M positions built by synthetic landings; the rebuild through a plain
/// view and through `LiveGraph` (one seqlock read per record, what the
/// writer's thread does).
#[test]
#[ignore]
fn rebuild_rates() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::create(d.path(), cfg(1 << 21)).unwrap();
    let rules = PipelineRules::with_defaults(PosId(0));
    let svc: Svc = Service::start(store, rules, ServiceConfig::default()).unwrap();
    let t = Instant::now();
    land(&svc, 1, 60_000);
    let reader = svc.reader();
    let n = reader.read(|v| v.len());
    eprintln!("store: {n} positions in {:.1} s", t.elapsed().as_secs_f64());
    let c = av2_proof::Campaign::default_for(1, PosId(0));
    let gate = av2_proof::gate::GateConfig { enabled: false };
    let t = Instant::now();
    let (tv, rv) = reader.read(|v| rebuild(v, &c, gate, Scope::Below(c.root), 0));
    let view_s = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let (tl, rl) = rebuild(&LiveGraph::new(reader.clone()), &c, gate, Scope::Below(c.root), 0);
    let live_s = t.elapsed().as_secs_f64();
    assert_eq!(tv.len(), tl.len());
    eprintln!(
        "rebuild: {} rows ({rv:?}); view {view_s:.2} s = {:.0} rows/s; LiveGraph {live_s:.2} s = {:.0} rows/s ({rl:?})",
        tv.len(),
        tv.len() as f64 / view_s,
        tl.len() as f64 / live_s
    );
    drop(svc.shutdown());
}

/// The build's graph keeps the id range it started with: positions created
/// afterwards (the writer keeps landing) are hidden from it, edges to them
/// included, so the arrays sized from `len` hold.
#[test]
fn the_build_graph_hides_positions_created_after_it_started() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::create(d.path(), cfg(1 << 16)).unwrap();
    let svc: Svc = Service::start(store, PipelineRules::with_defaults(PosId(0)), ServiceConfig::default()).unwrap();
    land(&svc, 1, 3);
    let g = LiveGraph::new(svc.reader());
    let n = g.len();
    land(&svc, 3, 40);
    assert!(svc.reader().read(|v| v.len()) > n);
    assert_eq!(g.len(), n);
    for id in 0..n {
        let mut kids = Vec::new();
        g.children(PosId(id), &mut kids);
        assert!(kids.iter().all(|e| e.child.0 < n));
        let mut ps = Vec::new();
        g.parents(PosId(id), &mut ps);
        assert!(ps.iter().all(|p| p.0 < n));
    }
    drop(svc.shutdown());
}

/// Production's shape (30-Nov): the start position has parents, so the
/// loader did not give it id 0 and id 0 is another orphan.  The default
/// campaign's root must be the start position by key (`start_root`), and the
/// startup rebuild then covers its whole open subtree: one row per expanded
/// open position and per closed position reached, as `Scope::Below` counts.
#[test]
fn the_campaign_root_is_the_start_position_by_key_and_the_rebuild_covers_its_tree() {
    use av2_model::{Closure, Core, Edge, GraphWrite, Key, Move, Proof, Status};
    let d = tempfile::tempdir().unwrap();
    let mut store = Store::create(d.path(), cfg(1 << 16)).unwrap();
    let fp = |i: u64| Key::from_hex(&format!("{:016x}{:048x}", (i + 7).wrapping_mul(0x9E37_79B9_7F4A_7C15), i)).unwrap().fingerprint();
    let mut b = store.batch();
    // id 0: an orphan endgame with two children (what production's id 0 is).
    let orphan = b.create(fp(1), None, Core::default()).unwrap();
    let o1 = b.create(fp(2), None, Core::default()).unwrap();
    let o2 = b.create(fp(3), None, Core::default()).unwrap();
    b.set_children(orphan, &[Edge { child: o1, mv: Move::parse("e7e5").unwrap() }, Edge { child: o2, mv: Move::parse("e7e6").unwrap() }])
        .unwrap();
    // The start position, 20 children, each with 5 grandchildren; every
    // third grandchild closed.
    let start = b.create(Key::from_hex(av2_server::pipeline::START_KEY).unwrap().fingerprint(), None, Core::default()).unwrap();
    let moves = [
        "a2a3", "b2b3", "c2c3", "d2d3", "e2e3", "f2f3", "g2g3", "h2h3", "a2a4", "b2b4", "c2c4", "d2d4", "e2e4", "f2f4", "g2g4", "h2h4",
        "b1a3", "b1c3", "g1f3", "g1h3",
    ];
    let replies = ["a7a6", "b7b6", "c7c6", "d7d6", "e7e6"];
    let (mut next, mut kids, mut closed) = (10u64, Vec::new(), 0u64);
    for mv in moves {
        let c = b.create(fp(next), None, Core::default()).unwrap();
        next += 1;
        let mut grand = Vec::new();
        for (j, r) in replies.iter().enumerate() {
            let mut core = Core::default();
            if (next + j as u64).is_multiple_of(3) {
                core.set_status(Status::WhiteWin, Closure::Terminal, Proof::None);
                closed += 1;
            }
            let gc = b.create(fp(next * 10 + j as u64), None, core).unwrap();
            grand.push(Edge { child: gc, mv: Move::parse(r).unwrap() });
        }
        b.set_children(c, &grand).unwrap();
        kids.push(Edge { child: c, mv: Move::parse(mv).unwrap() });
    }
    // A position leading back to the start (the start is not an orphan).
    let back = b.create(fp(999), None, Core::default()).unwrap();
    b.set_children(back, &[Edge { child: start, mv: Move::parse("g8f6").unwrap() }]).unwrap();
    b.set_children(start, &kids).unwrap();
    store.commit(b, &[]).unwrap();
    let root = store.reader().read(|v| av2_server::pipeline::start_root(v));
    assert_eq!(root, start);
    assert_ne!(root, PosId(0), "id 0 is the orphan, not the start position");
    let slot: SharedRebuild = Default::default();
    let mut rules = PipelineRules::with_defaults(root);
    rules.rebuild = Some(slot.clone());
    let proofs = rules.proofs.clone();
    let svc: Svc = Service::start(store, rules, ServiceConfig::default()).unwrap();
    spawn(svc.reader(), proofs.clone(), slot.clone(), None).join().unwrap();
    wait_installed(&slot, &svc, 1_000_000);
    // The start (1) + its 20 expanded children + the closed grandchildren.
    let expected = 1 + 20 + closed;
    let rows = slot.lock().unwrap().installed.clone().unwrap().0[0].1;
    assert_eq!(rows, expected, "{closed} closed grandchildren");
    // With id 0 as the root (the bug) the table is the orphan's: one row.
    let wrong = svc.reader().read(|v| {
        rebuild(
            v,
            &av2_proof::Campaign::default_for(1, PosId(0)),
            av2_proof::gate::GateConfig { enabled: false },
            Scope::Below(PosId(0)),
            0,
        )
        .0
        .len()
    });
    assert_eq!(wrong, 1);
    drop(svc.shutdown());
}
