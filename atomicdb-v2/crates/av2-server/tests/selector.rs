//! The selector inside the writer (`selector.rs`, PRI-6.1/6.2): with the
//! imported queue gone, the pass mints AUTO tasks through the pn selector and
//! workers lease them; a dead worker's lease goes back to the queue after
//! `LEASE_MINUTES` and the next worker gets it (Q-2.5).

use av2_queue::{Input, LeaseOut, LeaseReq, Output, Source, TState};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::selector::{SelectorConfig, SelectorStats, pass};
use av2_server::{Service, ServiceConfig};
use av2_store::{Config, Store};
use std::sync::Arc;

const T0: i64 = 1_800_000_000_000;

fn cfg() -> Config {
    Config { durable: false, background_checkpoint: false, prealloc: false, shard_bits: 2, initial_positions: 4096, ..Config::default() }
}

fn lease_req(account: &str, machine: &str, now: i64, n: u64) -> LeaseReq {
    LeaseReq {
        now,
        account: account.into(),
        machine: machine.into(),
        telemetry: Default::default(),
        build: av2_queue::consts::LEASE_TOKEN_BUILD,
        session: format!("s-{machine}"),
        token: format!("tok-{machine}-{n}"),
        max_budget: None,
        tb: false,
        batch: 0,
        only: None,
        old_net: false,
        main_line: false,
    }
}

fn queue(svc: &Arc<Service<PipelineInput, PipelineOutput>>, i: Input) -> Output {
    match svc.submit_wait(PipelineInput::Queue(Box::new(i))).unwrap().output {
        PipelineOutput::Queue(o) => o,
        o => panic!("{o:?}"),
    }
}

fn lease(svc: &Arc<Service<PipelineInput, PipelineOutput>>, r: LeaseReq) -> Option<u64> {
    match queue(svc, Input::Lease(r)) {
        Output::Lease(LeaseOut::Task { grant }) => Some(grant.id),
        _ => None,
    }
}

/// A writer with the selector on, over a graph the landings built (the root
/// expanded and a few children searched, so the proof table has a frontier).
fn writer(dir: &std::path::Path, selector: bool) -> Arc<Service<PipelineInput, PipelineOutput>> {
    let store = Store::create(dir, cfg()).unwrap();
    let mut rules = PipelineRules::with_defaults(av2_model::PosId(0));
    rules.selector = selector;
    let svc: Arc<Service<_, _>> = Service::start(store, rules, ServiceConfig::default()).unwrap();
    for seed in 1..=4 {
        svc.submit_wait(PipelineInput::Synthetic { seed, now: T0 - 10_000 + seed as i64 }).unwrap();
    }
    svc
}

#[test]
fn a_pass_mints_auto_tasks_that_workers_lease_once_the_imported_queue_is_gone() {
    let d = tempfile::tempdir().unwrap();
    let svc = writer(d.path(), true);
    // Nothing queued: a worker gets nothing from the queue itself ...
    let stats = SelectorStats::default();
    let (done, failed) = pass(&svc, &SelectorConfig::default(), &stats, T0);
    assert!(failed.is_empty(), "{failed:?}");
    let pool = done.iter().find(|s| s.0 == "pool").unwrap().1;
    assert!(pool > 0, "the pool step minted nothing: {done:?}");
    assert!(pool <= 64, "the pool target is the 11-Oct valve");
    assert!(stats.metrics_text().contains("av2_selector_passes_total 1"));
    // ... and workers lease what the pass made, AUTO rows.
    let mut got = Vec::new();
    for i in 0..3 {
        if let Some(id) = lease(&svc, lease_req("w", &format!("box#{i}"), T0 + 1000, i)) {
            got.push(id);
        }
    }
    assert_eq!(got.len(), 3, "three workers, three tasks");
    // A second pass tops the pool back up to its target.
    let (done2, _) = pass(&svc, &SelectorConfig::default(), &stats, T0 + 120_000);
    assert!(done2.iter().find(|s| s.0 == "pool").unwrap().1 <= 3 + 1);
    drop(svc);
}

/// The lists the server searches itself: off unless named, then a pass takes
/// rows until enough of them wait.
#[test]
fn a_pass_takes_from_the_lists_it_is_told_to() {
    let d = tempfile::tempdir().unwrap();
    let svc = writer(d.path(), false);
    let mut open: Vec<u64> = Vec::new();
    svc.reader().read(|v| {
        use av2_model::GraphRead;
        open = (0..v.len())
            .filter(|&p| {
                let id = av2_model::PosId(p);
                v.core(id).is_open() && v.ext(id).is_none_or(|x| x.visits == 0)
            })
            .take(5)
            .collect();
    });
    assert_eq!(open.len(), 5);
    let rows = open.iter().enumerate().map(|(i, &pos)| av2_queue::held::HeldRow { pos, rank: i as u32 }).collect();
    queue(&svc, Input::BacklogHeld { now: T0, backlog: "main-lines".into(), rows, gone: Vec::new() });
    let taken =
        |cfg: &SelectorConfig, now| pass(&svc, cfg, &SelectorStats::default(), now).0.iter().find(|s| s.0 == "backlog-house").map(|s| s.1);
    assert_eq!(taken(&SelectorConfig::default(), T0), None, "off");
    let cfg = SelectorConfig { house_lists: vec!["main-lines".into()], house_waiting: 3, ..SelectorConfig::default() };
    assert_eq!(taken(&cfg, T0), Some(3));
    assert_eq!(taken(&cfg, T0 + 120_000), Some(0), "enough of them wait");
    assert!(lease(&svc, lease_req("w", "box#1", T0 + 121_000, 1)).is_some());
    assert_eq!(taken(&cfg, T0 + 240_000), Some(1));
}

#[test]
fn without_the_selector_nothing_is_minted() {
    let d = tempfile::tempdir().unwrap();
    let svc = writer(d.path(), false);
    let (done, _) = pass(&svc, &SelectorConfig::default(), &SelectorStats::default(), T0);
    assert_eq!(done.iter().find(|s| s.0 == "pool").unwrap().1, 0);
    assert_eq!(lease(&svc, lease_req("w", "box#1", T0, 1)), None);
}

#[test]
fn a_dead_workers_lease_goes_back_and_the_next_worker_gets_it() {
    let d = tempfile::tempdir().unwrap();
    let svc = writer(d.path(), true);
    let stats = SelectorStats::default();
    let cfg = SelectorConfig { pool_target: 1, ..SelectorConfig::default() };
    pass(&svc, &cfg, &stats, T0);
    let dead = lease(&svc, lease_req("w", "dead#1", T0 + 1000, 1)).expect("a task for the worker that will die");
    // The worker dies: no heartbeat.  Within LEASE_MINUTES the row stays its.
    let soon = lease(&svc, lease_req("w", "alive#1", T0 + 60_000, 2));
    assert_ne!(soon, Some(dead));
    // Ticks run (solve leases, retention) ...
    for k in 1..=10 {
        queue(&svc, Input::Tick { now: T0 + k * 30_000 });
    }
    // ... and after LEASE_MINUTES the next lease recycles the silent one and
    // serves it again (v1 Q-2.5: the lease itself recycles).
    let later = T0 + 1000 + av2_queue::consts::LEASE_MINUTES + 1000;
    let mut served = Vec::new();
    for i in 0..4 {
        if let Some(id) = lease(&svc, lease_req("w", &format!("alive#{}", 10 + i), later, 10 + i)) {
            served.push(id);
        }
    }
    assert!(served.contains(&dead), "the dead worker's task {dead} is served again: {served:?}");
    let _ = (Source::Auto, TState::Pending);
}
