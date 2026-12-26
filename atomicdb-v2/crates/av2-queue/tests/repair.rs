//! Idle repair (Q-10.20 .. Q-10.27): `test_idle_repair.py` and the repair rows
//! of `test_sweep.py::InteriorRungRuleTests`.
//!
//! A v1 landing (`ingest_analysis`) is simulated: the position's visits go
//! up, its showcase becomes what the ingest leaves (`_budget` on the first
//! line), the search absorbs what it covers (`Input::Landed`), then the
//! landing's arms run (`Input::LandingArms`).  Lease routing
//! (`LeaseRoutingTests`) is in `tests/lease.rs`, the pool count
//! (`PoolTests`) in `tests/selector.rs`.

mod common;

use av2_model::Status;
use av2_queue::arm_state::WalkArm;
use av2_queue::consts::*;
use av2_queue::history_walk::{HistoryRow, WalkStep};
use av2_queue::repair::*;
use av2_queue::*;
use common::*;
use serde_json::{Value, json};

const FLOOR: u64 = 128_000_000;
const SEARCHED: u64 = 128_001_500;
const WIDE: u64 = 128_010_000;
const REPAIR_128M: u64 = 128_640_000;

fn raw(depth: u64, nodes: u64, uci: &str, score: i64, multipv: usize) -> String {
    format!(
        "info depth {depth} seldepth {} multipv {multipv} score cp {score} nodes {nodes} nps 6000000 hashfull 412 tbhits 0 time 21000 pv {uci}",
        depth + 9
    )
}

/// `_showcase(depth, nodes, score, **extra)`.
fn showcase(depth: u64, nodes: u64, score: i64) -> Value {
    json!([{"move": "e1e2", "eval_cp": score, "mate": null, "pv": ["e1e2"], "raw": raw(depth, nodes, "e1e2", score, 1), "_budget": nodes}])
}

/// What `ingest_analysis(_lines(fen, depth, nodes, score, width, mate, raw))` leaves.
fn landed(depth: u64, nodes: u64, score: i64, width: usize, mate: Option<i64>, with_raw: bool) -> Value {
    let mut lines = Vec::new();
    for i in 0..width {
        let uci = format!("m{i}");
        let value = score - 10 * i as i64;
        let mut l = json!({"move": uci, "eval_cp": value, "mate": null, "pv": [uci]});
        if with_raw {
            l["raw"] = json!(raw(depth, nodes, &uci, value, i + 1));
        }
        lines.push(l);
    }
    if let Some(m) = mate {
        lines[0]["mate"] = json!(m);
    }
    lines[0]["_budget"] = json!(nodes);
    Value::Array(lines)
}

/// One landing; `(repaired, events)`.
fn land_with(h: &mut H, pos: u64, analysis: Value, nodes: u64) -> (usize, Vec<Event>) {
    h.env.info(pos).visits += 1;
    h.env.info(pos).nodes_invested += nodes;
    h.env.analysis.insert(pos, analysis);
    h.apply(Input::Landed { now: h.now, pos, task: None, arbiter: nodes, trusted: false });
    let parents = h.env.parents(pos);
    let a = h.apply(Input::LandingArms { now: h.now, pos, parents, interior: None });
    let Output::LandingArms { repaired, .. } = a.output else { panic!() };
    (repaired, a.events)
}

fn land(h: &mut H, pos: u64, depth: u64) -> usize {
    land_with(h, pos, landed(depth, SEARCHED, 30, 5, None, true), SEARCHED).0
}

/// test_idle_repair.py::ShallowLandingTests::test_a_shallow_512m_buys_the_512m_rung,
/// as the landing pipeline runs it: the landing's backed ascent gives the
/// root a `backed_move` before the arms run, but v1's `propagate_landings`
/// hands `queue_from_landing` the row as stage (a) left it (no backing yet),
/// so the interior cap does not apply and the 512M rung is bought.  The
/// writer passes that snapshot in `LandingArms::interior`.
#[test]
fn the_512m_repair_reads_the_row_as_stage_a_left_it() {
    let mut h = H::new();
    let root = h.pos();
    h.env.info(root).visits += 1;
    h.env.info(root).nodes_invested += 512_002_000;
    h.env.analysis.insert(root, landed(16, 512_002_000, 30, 2, None, true));
    h.apply(Input::Landed { now: h.now, pos: root, task: None, arbiter: 512_002_000, trusted: false });
    // The climb of the same landing set the backing.
    h.env.info(root).backed_move = true;
    let a = h.apply(Input::LandingArms { now: h.now, pos: root, parents: vec![], interior: Some(false) });
    assert!(matches!(a.output, Output::LandingArms { repaired: 1, .. }), "{:?}", a.output);
    assert_eq!(repairs(&h)[0].budget, 514_560_000);
    // Reading the graph after the climb (no snapshot) would see an interior
    // node and buy nothing: the difference the snapshot exists for.
    let mut h = H::new();
    let other = h.pos();
    h.env.info(other).visits += 1;
    h.env.analysis.insert(other, landed(16, 512_002_000, 30, 2, None, true));
    h.env.info(other).backed_move = true;
    let a = h.apply(Input::LandingArms { now: h.now, pos: other, parents: vec![], interior: None });
    assert!(matches!(a.output, Output::LandingArms { repaired: 0, .. }));
}
fn repairs(h: &H) -> Vec<Task> {
    h.q.tasks().filter(|t| t.arm == ARM_REPAIR).cloned().collect()
}

fn repairs_of(h: &H, pos: u64) -> Vec<Task> {
    repairs(h).into_iter().filter(|t| t.pos == pos).collect()
}

/// `idle_repair.queue_from_landing(pos, [])` on a position as it is.
fn queue_from_landing(h: &mut H, pos: u64) -> usize {
    match h.apply(Input::LandingArms { now: h.now, pos, parents: vec![], interior: None }).output {
        Output::LandingArms { repaired, .. } => repaired,
        o => panic!("{o:?}"),
    }
}

// ------------------------------------------------------------ the rule

/// test_idle_repair.py::ShallowRuleTests (all but the routing one, which is in tests/lease.rs)
/// test_sweep.py::InteriorRungRuleTests::test_an_interior_repair_above_the_first_rung_is_not_bought
/// ::test_the_setting_restores_the_deep_repair
#[test]
fn shallow_rule_and_repair_budget() {
    // ::test_a_shallow_showcase_of_128m_is_found
    assert_eq!(shallow_showcase(Some(&showcase(15, SEARCHED, 30))), Some(SEARCHED));
    // ::test_depth_18_is_not_shallow
    assert_eq!(shallow_showcase(Some(&showcase(18, SEARCHED, 30))), None);
    assert_eq!(shallow_showcase(Some(&showcase(17, SEARCHED, 30))), Some(SEARCHED));
    // ::test_under_128m_is_not_this_arms_business
    assert_eq!(shallow_showcase(Some(&showcase(12, 127_999_000, 30))), None);
    // ::test_an_unknown_depth_is_not_a_shallow_one
    let mut no_raw = showcase(15, SEARCHED, 30);
    no_raw[0].as_object_mut().unwrap().remove("raw");
    assert_eq!(shallow_showcase(Some(&no_raw)), None);
    assert_eq!(shallow_showcase(None), None);
    assert_eq!(shallow_showcase(Some(&json!([]))), None);
    // ::test_a_mate_is_not_repaired
    let mut mate = showcase(15, SEARCHED, 9995);
    mate[0]["mate"] = json!(5);
    assert_eq!(shallow_showcase(Some(&mate)), None);
    assert_eq!(shallow_showcase(Some(&showcase(15, SEARCHED, -9200))), None);
    // ::test_only_the_current_pass_is_the_showcase
    let mut prior = showcase(15, SEARCHED, 30)[0].clone();
    prior["prior_pass"] = json!(true);
    let kept = showcase(30, 512_000_400, 30)[0].clone();
    assert_eq!(shallow_showcase(Some(&json!([prior, kept]))), None);
    // ::test_the_repair_outbids_the_rung_it_repairs_by_a_hair
    assert_eq!(repair_budget(SEARCHED, false, false), Some(REPAIR_128M));
    assert_eq!(repair_budget(WIDE, false, false), Some(REPAIR_128M));
    assert_eq!(repair_budget(512_002_000, false, false), Some(514_560_000));
    // ::test_the_overbid_keeps_it_on_the_same_rung
    assert!((REPAIR_OVERBID_PER_MILLE as f64 / 1000.0) < RUNG_OVERSHOOT_TOLERANCE);
    assert_eq!(budget::rung_matching(REPAIR_128M), FLOOR);
    // ::test_a_2b_search_is_not_bought_again
    assert_eq!(repair_budget(2_000_010_000, false, false), None);
    // ::test_a_search_reported_past_the_overbid_is_left_alone
    assert_eq!(repair_budget(129_000_000, false, false), None);
    // InteriorRungRuleTests
    assert_eq!(repair_budget(512_002_000, true, false), None);
    assert_eq!(repair_budget(128_001_500, true, false), Some(REPAIR_128M));
    assert_eq!(repair_budget(512_002_000, true, true), Some(514_560_000));
}

// ------------------------------------------------------------ at a landing

/// test_idle_repair.py::ShallowLandingTests::test_a_shallow_search_of_128m_queues_one_repair
/// ::test_each_batch_leaves_one_hidden_event
#[test]
fn a_shallow_search_queues_one_repair() {
    let mut h = H::new();
    let root = h.pos();
    let (n, ev) = land_with(&mut h, root, landed(15, SEARCHED, 30, 5, None, true), SEARCHED);
    assert_eq!(n, 1);
    let t = repairs(&h).pop().unwrap();
    assert_eq!((t.pos, t.source, t.state, t.generation), (root, Source::Auto, TState::Pending, 1));
    assert_eq!((t.budget, t.multipv), (REPAIR_128M, DEPTH_MULTIPV));
    let e = ev.iter().find(|e| e.kind == REPAIR_EVENT).unwrap();
    assert_eq!(e.payload["via"], "landing");
    assert_eq!(e.payload["key"], root);
    assert_eq!((e.payload["queued"].clone(), e.payload["shallow"].clone(), e.payload["connector"].clone()), (json!(1), json!(1), json!(0)));
    assert_eq!(e.payload["keys"], json!([root]));
    assert_eq!(e.payload["cap"], REPAIR_QUEUE_CAP);
}

/// test_idle_repair.py::ShallowLandingTests::test_a_deep_search_queues_nothing
/// ::test_a_search_under_128m_queues_nothing ::test_a_mate_score_queues_nothing
/// ::test_a_search_without_its_info_line_queues_nothing ::test_a_landing_with_nothing_to_repair_writes_nothing
/// ::test_a_shallow_2b_is_not_bought_again ::test_a_shallow_512m_buys_the_512m_rung
/// ::test_a_shallow_pass_under_a_deeper_showcase_queues_nothing (the ingest keeps the deeper showcase)
#[test]
fn what_a_landing_does_not_repair() {
    let mut h = H::new();
    let root = h.pos();
    let (n, ev) = land_with(&mut h, root, landed(18, SEARCHED, 30, 5, None, true), SEARCHED);
    assert_eq!(n, 0);
    assert!(ev.iter().all(|e| e.kind != REPAIR_EVENT));
    land_with(&mut h, root, landed(11, 32_000_400, 30, 5, None, true), 32_000_400);
    land_with(&mut h, root, landed(15, SEARCHED, 9995, 5, Some(5), true), SEARCHED);
    land_with(&mut h, root, landed(15, SEARCHED, 9300, 5, None, true), SEARCHED);
    land_with(&mut h, root, landed(15, SEARCHED, 30, 5, None, false), SEARCHED);
    land_with(&mut h, root, landed(17, 2_000_010_000, 30, 2, None, true), 2_000_010_000);
    // The ingest kept the deeper 512M showcase: the shallow pass is history.
    let deep = landed(30, 512_001_000, 30, 2, None, true);
    land_with(&mut h, root, deep, SEARCHED);
    assert!(repairs(&h).is_empty());

    let mut h = H::new();
    let root = h.pos();
    land_with(&mut h, root, landed(16, 512_002_000, 30, 2, None, true), 512_002_000);
    assert_eq!(repairs(&h)[0].budget, 514_560_000);
}

/// test_idle_repair.py::ShallowLandingTests::test_a_second_shallow_landing_does_not_queue_again
/// ::test_a_repair_that_came_out_shallow_is_not_repaired ::test_a_repair_absorbed_unsearched_does_not_count
#[test]
fn once_per_position_at_landings() {
    let mut h = H::new();
    let root = h.pos();
    land(&mut h, root, 15);
    land(&mut h, root, 14);
    assert_eq!(repairs(&h).len(), 1);

    // The repair ran (a narrow slot took it) and came out shallow again.
    let id = h.lease_with("w", "narrow", |r| r.telemetry.threads = 8).unwrap();
    assert_eq!(h.t(id).arm, ARM_REPAIR);
    let mut r = h.submit_req(id);
    r.nodes = REPAIR_128M + 300;
    h.submit(r);
    land_with(&mut h, root, landed(16, REPAIR_128M + 300, 30, 2, None, true), REPAIR_128M + 300);
    assert_eq!(repairs(&h).len(), 1);

    let mut h = H::new();
    let root = h.pos();
    land(&mut h, root, 15);
    // Absorbed unsearched: another search covered it before a worker took it.
    h.apply(Input::Landed { now: h.now, pos: root, task: None, arbiter: u64::MAX, trusted: false });
    land(&mut h, root, 15);
    assert_eq!(repairs(&h).iter().filter(|t| t.state == TState::Pending).count(), 1);
    assert_eq!(repairs(&h).len(), 2);
}

/// test_idle_repair.py::ShallowLandingTests::test_a_position_repaired_once_is_never_bought_another
/// ::test_a_closed_position_is_not_repaired ::test_a_task_already_on_the_next_visit_is_the_next_search
#[test]
fn guards_at_a_landing() {
    let mut h = H::new();
    let pos = h.pos();
    h.env.info(pos).visits = 2;
    h.env.analysis.insert(pos, showcase(15, SEARCHED, 30));
    h.row(B128, |t| {
        t.pos = pos;
        t.generation = 1;
        t.arm = ARM_REPAIR.into();
        t.state = TState::Completed;
        t.nodes_searched = FLOOR;
        t.budget = REPAIR_128M;
    });
    assert_eq!(queue_from_landing(&mut h, pos), 0);
    assert_eq!(repairs_of(&h, pos).len(), 1);

    let mut h = H::new();
    let closed = h.pos();
    h.env.close(closed, Status::WhiteWin);
    h.env.info(closed).visits = 1;
    h.env.analysis.insert(closed, showcase(15, SEARCHED, 30));
    assert_eq!(queue_from_landing(&mut h, closed), 0);
    assert!(repairs(&h).is_empty());

    let mut h = H::new();
    let root = h.pos();
    h.row(FLOOR, |t| {
        t.pos = root;
        t.generation = 1;
        t.source = Source::User;
        t.requested_by = "alice".into();
    });
    land(&mut h, root, 15);
    assert!(repairs(&h).is_empty());
    assert_eq!(h.q.tasks().filter(|t| t.pos == root).count(), 1);
}

/// Q-10.23 across retention: a repair that ran is "repaired" for good, after
/// its row is folded out of memory too (and after a restart).
#[test]
fn a_repair_that_ran_is_remembered_after_retention() {
    let mut h = H::new();
    let root = h.pos();
    land(&mut h, root, 15);
    let id = h.lease_with("w", "narrow", |r| r.telemetry.threads = 8).unwrap();
    h.complete(id);
    h.env.info(root).visits += 1; // the repair landed
    h.advance(2 * HOUR);
    let a = h.apply(Input::Tick { now: h.now });
    assert!(matches!(a.output, Output::Tick { pruned: 1, .. }));
    assert!(h.q.task(id).is_none());
    assert!(h.q.arm_searched(root, ARM_REPAIR));
    h.q = QueueState::restore(&h.q.snapshot()).unwrap();
    land(&mut h, root, 15);
    assert!(repairs(&h).is_empty());
}

// ------------------------------------------------------------ connectors

struct C {
    h: H,
    root: u64,
    link: u64,
    below: u64,
}

/// `ConnectorTests.setUp`: a searched grandparent, an unsearched link, the
/// explorer's own edge below it (the quality arm is off).
fn connectors() -> C {
    let mut h = H::new();
    h.config(|c| {
        c.arm_rates.insert(ARM_QUALITY.into(), 0);
    });
    let root = h.pos();
    land(&mut h, root, 24);
    let link = h.pos();
    h.env.edge(root, "e2e4", link);
    let below = h.pos();
    h.env.edge(link, "e7e5", below);
    C { h, root, link, below }
}

/// test_idle_repair.py::ConnectorTests::test_an_unsearched_link_between_searched_positions_is_bought
/// ::test_a_connector_is_bought_once ::test_a_shallow_landing_below_a_connector_buys_both
#[test]
fn an_unsearched_link_is_bought() {
    let mut c = connectors();
    let (n, ev) = land_with(&mut c.h, c.below, landed(24, SEARCHED, 30, 5, None, true), SEARCHED);
    assert_eq!(n, 1);
    let t = repairs(&c.h).pop().unwrap();
    assert_eq!((t.pos, t.source, t.state, t.generation), (c.link, Source::Auto, TState::Pending, 0));
    // A connector is an ordinary first look: single PV with White to move
    // (poll 0 / 4 / 4); the shallow repair keeps DEPTH_MULTIPV (above).
    assert_eq!((t.budget, t.multipv), (FLOOR, budget::analysis_multipv(true, 0, Some(FLOOR), None)));
    assert_eq!(t.multipv, 1);
    let e = ev.iter().find(|e| e.kind == REPAIR_EVENT).unwrap();
    assert_eq!((e.payload["shallow"].clone(), e.payload["connector"].clone()), (json!(0), json!(1)));
    land(&mut c.h, c.below, 25);
    assert_eq!(repairs(&c.h).len(), 1);

    let mut c = connectors();
    land(&mut c.h, c.below, 15);
    let mut got: Vec<u64> = repairs(&c.h).iter().map(|t| t.pos).collect();
    got.sort();
    assert_eq!(got, vec![c.link, c.below]);
}

/// test_idle_repair.py::ConnectorTests::test_without_a_searched_parent_it_is_not_a_connector
/// ::test_a_link_with_a_search_of_its_own_is_not_a_connector ::test_a_solved_link_is_not_a_connector
/// ::test_a_closed_grandparent_does_not_make_one ::test_a_dead_branch_is_not_bought
#[test]
fn near_misses_are_not_connectors() {
    type Case = Box<dyn Fn(&mut C)>;
    let cases: Vec<Case> = vec![
        Box::new(|c| c.h.env.info(c.root).visits = 0),
        Box::new(|c| c.h.env.info(c.link).visits = 1),
        Box::new(|c| c.h.env.close(c.link, Status::WhiteWin)),
        Box::new(|c| c.h.env.close(c.root, Status::Draw)),
        Box::new(|c| c.h.q.import_dead(c.link)),
        Box::new(|c| {
            c.h.env.priority.insert(c.link, DEAD);
        }),
    ];
    for case in cases {
        let mut c = connectors();
        case(&mut c);
        land(&mut c.h, c.below, 24);
        assert!(repairs(&c.h).is_empty());
    }
}

/// test_idle_repair.py::ConnectorTests::test_another_arms_search_of_the_link_is_enough: the
/// backed ascent (BKD-7) runs before the landing's arms; whoever queues the link's search first
/// owns it.
#[test]
fn another_arms_search_of_the_link_is_enough() {
    let mut c = connectors();
    c.h.config(|cfg| {
        cfg.arm_rates.insert(ARM_QUALITY.into(), 120);
    });
    // The ascent's convergence purchase on the link (`av2_rules::purchase`
    // prices it at the 128M floor), through the queue's quality buyer.
    use av2_rules::purchase::{Purchase, PurchaseKind, TaskSink};
    let link = c.link;
    let before = c.h.q.clone();
    let deltas = {
        let mut buyer = c.h.q.quality_buyer(c.h.now);
        assert!(buyer.quality_room() > 0);
        assert!(buyer.buy(&Purchase {
            kind: PurchaseKind::QualityConvergence,
            child: av2_model::PosId(link),
            generation: 0,
            budget: B128,
            white_to_move: true,
        }));
        buyer.finish().0
    };
    let mut rebuilt = before;
    rebuilt.apply_deltas(&deltas);
    assert_eq!(rebuilt.digest(), c.h.q.digest());
    land(&mut c.h, c.below, 24);
    let tasks: Vec<&Task> = c.h.q.tasks().filter(|t| t.pos == c.link).collect();
    assert_eq!(tasks.len(), 1);
    assert_eq!((tasks[0].generation, tasks[0].arm.as_str()), (0, ARM_QUALITY));
}

// ------------------------------------------------------------ cap and rate

fn waiting(h: &mut H, n: usize, status: Status) {
    for _ in 0..n {
        let id = h.row(REPAIR_128M, |t| t.arm = ARM_REPAIR.into());
        let p = h.t(id).pos;
        h.env.close(p, status);
    }
}

/// test_idle_repair.py::CapAndRateTests::test_a_full_queue_buys_nothing
/// ::test_repairs_left_on_closed_positions_hold_no_place ::test_what_other_arms_queue_is_not_counted
#[test]
fn its_own_cap() {
    let mut h = H::new();
    waiting(&mut h, REPAIR_QUEUE_CAP, Status::Unknown);
    let root = h.pos();
    land(&mut h, root, 15);
    assert!(repairs_of(&h, root).is_empty());

    let mut h = H::new();
    waiting(&mut h, REPAIR_QUEUE_CAP, Status::WhiteWin);
    let root = h.pos();
    land(&mut h, root, 15);
    assert_eq!(repairs_of(&h, root).len(), 1);

    let mut h = H::new();
    for _ in 0..REPAIR_QUEUE_CAP {
        h.row(FLOOR, |t| t.arm = ARM_CASCADE.into());
    }
    let root = h.pos();
    land(&mut h, root, 15);
    assert_eq!(repairs_of(&h, root).len(), 1);
}

/// test_idle_repair.py::CapAndRateTests::test_an_arm_at_its_hourly_count_buys_nothing
/// ::test_the_hour_rolls ::test_the_default_ceiling ::test_zero_turns_the_arm_off
/// ::test_the_other_arms_keep_their_settings
#[test]
fn its_own_hourly_ceiling() {
    let tight = |h: &mut H| {
        h.config(|c| {
            c.arm_rates.insert(ARM_REPAIR.into(), 4);
        })
    };
    let mut h = H::new();
    tight(&mut h);
    for _ in 0..4 {
        h.q.import_arm_created(ARM_REPAIR, h.now);
    }
    let root = h.pos();
    let (_, ev) = land_with(&mut h, root, landed(15, SEARCHED, 30, 5, None, true), SEARCHED);
    assert!(repairs_of(&h, root).is_empty());
    assert!(ev.iter().any(|e| e.kind == "ARM_RATE_BUDGET" && e.payload["arm"] == ARM_REPAIR));

    let mut h = H::new();
    tight(&mut h);
    for _ in 0..4 {
        h.q.import_arm_created(ARM_REPAIR, h.now - 61 * MINUTE);
    }
    let root = h.pos();
    land(&mut h, root, 15);
    assert_eq!(repairs_of(&h, root).len(), 1);

    assert_eq!(QueueConfig::default().arm_rate(ARM_REPAIR), Some(60));
    let mut h = H::new();
    h.config(|c| {
        c.arm_rates.insert(ARM_REPAIR.into(), 0);
        c.arm_rates.insert(ARM_CASCADE.into(), 30);
    });
    let root = h.pos();
    let (_, ev) = land_with(&mut h, root, landed(15, SEARCHED, 30, 5, None, true), SEARCHED);
    assert!(repairs(&h).is_empty());
    assert!(ev.iter().all(|e| e.kind != "ARM_RATE_BUDGET"));
    assert_eq!(h.q.config().arm_rate(ARM_CASCADE), Some(30));
}

// ------------------------------------------------------------ the history walk

struct B {
    h: H,
    /// Rows of the task history the queue no longer holds.
    history: Vec<HistoryRow>,
}

impl B {
    fn new() -> B {
        B { h: H::new(), history: Vec::new() }
    }
    /// `_searched(name, depth, nodes, **fields)`: a position searched before
    /// the arm existed, and its COMPLETED task.
    fn searched_with(&mut self, analysis: Value, nodes: u64) -> u64 {
        let id = self.h.row(FLOOR, |t| {
            t.state = TState::Completed;
            t.nodes_searched = nodes;
            t.machine = "m1".into();
        });
        let pos = self.h.t(id).pos;
        self.h.env.info(pos).visits = 1;
        self.h.env.analysis.insert(pos, analysis);
        pos
    }
    fn searched(&mut self, depth: u64) -> u64 {
        self.searched_with(showcase(depth, SEARCHED, 30), SEARCHED)
    }
    fn step_with(&mut self, target: usize, scan: usize, window: u64) -> (usize, Vec<Event>) {
        let mut step = WalkStep::new(&self.h.q, WalkArm::Repair, self.history.clone());
        step.target = target;
        step.scan = scan;
        step.window = window;
        step.cursor = self.h.q.walk_window(WalkArm::Repair, window).0;
        let a = self.h.apply(Input::HistoryWalk { now: self.h.now, step });
        let Output::Made { count } = a.output else { panic!() };
        (count, a.events)
    }
    fn drip(&mut self) -> usize {
        self.step_with(REPAIR_BACKLOG_TARGET, 200, 2_000).0
    }
    fn cursor(&self) -> Option<u64> {
        self.h.q.arm_state().repair_cursor
    }
    /// `AnalysisTask.objects.filter(arm=ARM).update(state=COMPLETED, nodes_searched=FLOOR)`.
    fn complete_repairs(&mut self) {
        for mut t in repairs(&self.h) {
            t.state = TState::Completed;
            t.nodes_searched = FLOOR;
            self.h.q.import_task(t);
        }
    }
}

/// test_idle_repair.py::BacklogTests::test_the_walk_buys_the_shallow_showcases_of_the_past
#[test]
fn walk_buys_the_shallow_showcases_of_the_past() {
    let mut b = B::new();
    let shallow: Vec<u64> = (0..3).map(|_| b.searched(15)).collect();
    b.searched(26);
    let mut mate = showcase(15, SEARCHED, 9990);
    mate[0]["mate"] = json!(4);
    b.searched_with(mate, SEARCHED);
    let (n, ev) = b.step_with(REPAIR_BACKLOG_TARGET, 200, 2_000);
    assert_eq!(n, 3);
    let mut got: Vec<u64> = repairs(&b.h).iter().map(|t| t.pos).collect();
    got.sort();
    assert_eq!(got, shallow);
    assert!(repairs(&b.h).iter().all(|t| t.budget == REPAIR_128M && t.generation == 1));
    let e = ev.iter().find(|e| e.kind == REPAIR_EVENT).unwrap();
    assert_eq!((e.payload["via"].clone(), e.payload["queued"].clone()), (json!("backlog"), json!(3)));
}

/// test_idle_repair.py::BacklogTests::test_newest_first ::test_it_stops_at_half_the_cap
/// ::test_the_room_left_is_where_the_next_step_starts
#[test]
fn walk_order_cap_and_resume() {
    let mut b = B::new();
    let first = b.searched(15);
    let second = b.searched(15);
    assert_eq!(b.step_with(8, 1, 2_000).0, 1);
    assert_eq!(repairs(&b.h)[0].pos, second);
    assert_eq!(b.step_with(8, 1, 2_000).0, 1);
    assert_eq!(repairs_of(&b.h, first).len(), 1);

    let mut b = B::new();
    for _ in 0..12 {
        b.searched(15);
    }
    assert_eq!(b.drip(), REPAIR_BACKLOG_TARGET);
    assert_eq!(b.drip(), 0);

    let mut b = B::new();
    for _ in 0..10 {
        b.searched(15);
    }
    b.drip();
    b.complete_repairs();
    assert_eq!(b.drip(), 2);
    assert_eq!(repairs(&b.h).len(), 10);
}

/// test_idle_repair.py::BacklogTests::test_half_the_hourly_ceiling_is_left_to_landings
/// ::test_zero_stops_the_walk_too
#[test]
fn walk_leaves_half_the_hour_to_landings() {
    let mut b = B::new();
    b.h.config(|c| {
        c.arm_rates.insert(ARM_REPAIR.into(), 4);
    });
    for _ in 0..5 {
        b.searched(15);
    }
    assert_eq!(b.drip(), 2);
    assert_eq!(b.drip(), 0);
    let root = b.h.pos();
    land(&mut b.h, root, 15);
    assert_eq!(repairs_of(&b.h, root).len(), 1);

    let mut b = B::new();
    b.h.config(|c| {
        c.arm_rates.insert(ARM_REPAIR.into(), 0);
    });
    b.searched(15);
    assert_eq!(b.drip(), 0);
    assert!(repairs(&b.h).is_empty());
}

/// test_idle_repair.py::BacklogTests::test_a_step_reads_a_bounded_window_and_resumes_below_it
/// ::test_a_step_never_reads_more_than_its_scan ::test_past_the_oldest_search_it_starts_again_from_the_newest
/// ::test_a_full_queue_costs_one_count_and_no_walk
#[test]
fn walk_window_scan_and_wrap() {
    let mut b = B::new();
    let target = b.searched(15);
    let filler = b.h.pos();
    for g in 0..5 {
        b.h.row(8_000_000, |t| {
            t.pos = filler;
            t.generation = g;
            t.state = TState::Completed;
            t.nodes_searched = 8_000_100;
        });
    }
    assert_eq!(b.step_with(8, 200, 3).0, 0);
    assert_eq!(b.step_with(8, 200, 3).0, 1);
    assert_eq!(repairs(&b.h)[0].pos, target);

    let mut b = B::new();
    for _ in 0..7 {
        b.searched(26);
    }
    b.step_with(8, 3, 2_000);
    let third_newest = b.h.q.max_task_id() - 2;
    assert_eq!(b.cursor(), Some(third_newest));

    let mut b = B::new();
    b.searched(15);
    assert_eq!(b.step_with(8, 200, 1_000_000_000_000).0, 1);
    assert_eq!(b.cursor(), None);
    let dropped = b.searched(15);
    assert_eq!(b.step_with(8, 200, 1_000_000_000_000).0, 1);
    assert_eq!(repairs_of(&b.h, dropped).len(), 1);
    assert_eq!(repairs(&b.h).len(), 2);

    let mut b = B::new();
    for _ in 0..3 {
        b.searched(15);
    }
    waiting(&mut b.h, REPAIR_BACKLOG_TARGET, Status::Unknown);
    assert_eq!(b.drip(), 0);
    assert_eq!(b.cursor(), None);
}

/// test_idle_repair.py::BacklogTests::test_connectors_of_the_past_are_found_too
/// ::test_what_is_already_repaired_is_skipped_without_room
#[test]
fn walk_connectors_and_already_repaired() {
    let mut b = B::new();
    let grand = b.h.pos();
    b.h.env.info(grand).visits = 1;
    let link = b.h.pos();
    b.h.env.info(link).white_to_move = false;
    let below = b.searched(24);
    b.h.env.edge(grand, "e1e2", link);
    b.h.env.edge(link, "e8e7", below);
    assert_eq!(b.drip(), 1);
    let t = repairs(&b.h).pop().unwrap();
    assert_eq!((t.pos, t.budget, t.generation), (link, FLOOR, 0));

    let mut b = B::new();
    b.h.config(|c| {
        c.arm_rates.insert(ARM_REPAIR.into(), 2); // a room of one
    });
    // The repaired one is the newest: skipping it must not spend the room.
    let fresh = b.searched(15);
    let done = b.searched(15);
    b.h.row(REPAIR_128M, |t| {
        t.pos = done;
        t.generation = 1;
        t.arm = ARM_REPAIR.into();
        t.state = TState::Completed;
        t.nodes_searched = FLOOR;
    });
    assert_eq!(b.drip(), 1);
    assert_eq!(repairs_of(&b.h, fresh).len(), 1);
    assert_eq!(repairs_of(&b.h, done).len(), 1);
}

/// test_idle_repair.py::BacklogStateTests::test_a_restart_resumes_the_walk (the cursor is in the
/// snapshot), and the walk reads the rows the queue folded out of memory from the step's history.
#[test]
fn walk_resumes_after_a_restart_and_reads_the_history() {
    let mut b = B::new();
    let older = b.searched(15);
    let newer = b.searched(15);
    let newer_task = b.h.q.max_task_id();
    b.step_with(8, 1, 2_000);
    assert_eq!(b.cursor(), Some(newer_task));
    b.h.q = QueueState::restore(&b.h.q.snapshot()).unwrap();
    b.step_with(8, 1, 2_000);
    let mut got: Vec<u64> = repairs(&b.h).iter().map(|t| t.pos).collect();
    got.sort();
    assert_eq!(got, vec![older, newer]);

    // The same walk over rows the queue no longer holds.
    let mut b = B::new();
    let shallow: Vec<u64> = (0..3).map(|_| b.searched(15)).collect();
    b.searched(26);
    for t in b.h.q.tasks().cloned().collect::<Vec<_>>() {
        b.history.push(HistoryRow { id: t.id, pos: t.pos, nodes_searched: t.nodes_searched });
    }
    // Fold them out: a generation below the visits, completed long ago.
    b.h.advance(2 * HOUR);
    let a = b.h.apply(Input::Tick { now: b.h.now });
    assert!(matches!(a.output, Output::Tick { pruned: 4, .. }));
    assert_eq!(b.h.q.retained_count(), 0);
    assert_eq!(b.drip(), 3);
    let mut got: Vec<u64> = repairs(&b.h).iter().map(|t| t.pos).collect();
    got.sort();
    assert_eq!(got, shallow);
    // A step read for an older cursor does nothing.
    let mut stale = WalkStep::new(&b.h.q, WalkArm::Repair, vec![]);
    stale.cursor += 1;
    assert_eq!(b.h.apply(Input::HistoryWalk { now: b.h.now, step: stale }).output, Output::Made { count: 0 });
}
