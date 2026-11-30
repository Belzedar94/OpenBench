//! The background startup rebuild of the proof tables (`proof_rebuild.rs`):
//! the writer serves while it builds, the batches committed meanwhile are
//! replayed on install, and the result equals a rebuild from scratch of the
//! final graph.

use av2_model::{GraphRead, PosId};
use av2_proof::rebuild::{Scope, rebuild};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::proof_rebuild::{LiveGraph, SharedRebuild, spawn};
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

/// Root numbers and row count of campaign 1, and the same from scratch.
fn compare(svc: &Svc, rules_proofs: &av2_proof::SharedProofs) -> (Summary, Summary) {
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
    let h = spawn(svc.reader(), proofs.clone(), slot.clone());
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
