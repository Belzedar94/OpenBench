//! The +16 sweep (Q-10.1 .. Q-10.11): `test_sweep.py` (rule, plan, drip,
//! revive, rewind, withdraw) and the drip-side rows of `test_backlog.py`.
//! The lease side (share pass, waiting flag) is in `tests/lease.rs`.

mod common;

use av2_model::record::{F_BLACK_TO_MOVE, NO_CP};
use av2_model::{Core, Edge, Ext, Fingerprint, GraphRead, GraphWrite, Move, PosId, Status};
use av2_queue::arm_state::SharedPlan;
use av2_queue::consts::*;
use av2_queue::sweep::*;
use av2_queue::*;
use av2_store::mem::MemGraph;
use common::*;
use std::sync::Arc;

const ONCE: u64 = 128_001_500;

fn info(stm_white: bool, f: impl FnOnce(&mut PosInfo)) -> PosInfo {
    let mut p = PosInfo {
        exists: true,
        status: Status::Unknown,
        visits: 1,
        nodes_invested: ONCE,
        eval_cp: Some(2000),
        white_to_move: stm_white,
        ..Default::default()
    };
    f(&mut p);
    p
}

/// test_sweep.py::SweepRuleTests (all six)
#[test]
fn sweep_rule() {
    // ::test_white_to_move_and_winning_by_16_to_90
    assert!(qualifies(&info(true, |p| p.eval_cp = Some(1600))));
    assert!(qualifies(&info(true, |p| p.eval_cp = Some(8999))));
    assert!(!qualifies(&info(true, |p| p.eval_cp = Some(1599))));
    assert!(!qualifies(&info(true, |p| p.eval_cp = Some(9000))));
    // ::test_black_to_move_and_winning_too
    assert!(qualifies(&info(false, |p| p.eval_cp = Some(-2000))));
    assert!(!qualifies(&info(false, |p| p.eval_cp = Some(2000))));
    assert!(!qualifies(&info(true, |p| p.eval_cp = Some(-2000))));
    // ::test_the_value_shown_is_the_backed_one
    assert!(!qualifies(&info(true, |p| p.backed_eval = Some(1200))));
    assert!(qualifies(&info(true, |p| {
        p.eval_cp = Some(900);
        p.backed_eval = Some(1700)
    })));
    // ::test_only_one_search_of_about_128m
    assert!(!qualifies(&info(true, |p| p.visits = 2)));
    assert!(!qualifies(&info(true, |p| p.visits = 0)));
    assert!(!qualifies(&info(true, |p| p.nodes_invested = 32_000_000)));
    assert!(!qualifies(&info(true, |p| p.nodes_invested = 512_000_000)));
    // ::test_only_open_positions
    assert!(!qualifies(&info(true, |p| p.status = Status::WhiteWin)));
    // ::test_no_value_no_sweep
    assert!(!qualifies(&info(true, |p| p.eval_cp = None)));
    assert_eq!(SWEEP_NODES, 128_640_000);
}

// ------------------------------------------------------------ the plan

#[derive(Default)]
struct P {
    black: bool,
    status: Option<Status>,
    eval: Option<i16>,
    backed: Option<i16>,
    backed_move: Option<&'static str>,
    visits: i32,
    nodes: u64,
}

fn cand(black: bool, eval: i16) -> P {
    P { black, eval: Some(eval), visits: 1, nodes: ONCE, ..Default::default() }
}

struct G {
    g: MemGraph,
}

impl G {
    fn pos(&mut self, p: P) -> u64 {
        let mut c = Core::default();
        c.set_status(p.status.unwrap_or(Status::Unknown), Default::default(), Default::default());
        c.set_flag(F_BLACK_TO_MOVE, p.black);
        c.eval_cp = p.eval.unwrap_or(NO_CP);
        c.backed_eval = p.backed.unwrap_or(NO_CP);
        c.backed_move = p.backed_move.map(|m| Move::parse(m).unwrap()).unwrap_or(Move::NONE);
        let fp = Fingerprint::from_hex(&format!("{:024x}", self.g.len() + 1)).unwrap();
        let id = self.g.create(fp, None, c).unwrap();
        self.g.put_ext(id, Ext { visits: p.visits, nodes_invested: p.nodes, ..Ext::default() }).unwrap();
        id.0
    }
    fn edge(&mut self, parent: u64, mv: &str, child: u64) {
        let mut es = Vec::new();
        self.g.children(PosId(parent), &mut es);
        es.push(Edge { child: PosId(child), mv: Move::parse(mv).unwrap() });
        self.g.set_children(PosId(parent), &es).unwrap();
    }
    fn set(&mut self, id: u64, f: impl FnOnce(&mut Core)) {
        let mut c = self.g.core(PosId(id));
        f(&mut c);
        self.g.put_core(PosId(id), c).unwrap();
    }
}

struct Tree {
    g: G,
    root: u64,
    black: u64,
    in_tree: u64,
    off_black: u64,
    off_tree: u64,
    off_tree_high: u64,
    black_wins: u64,
}

/// `SweepPlanTests.setUp`: root -e2e3-> B (Black) -> e7e6 / d7d6 / c7c6;
/// root -a2a3-> off tree.
fn tree() -> Tree {
    let mut g = G { g: MemGraph::new() };
    let root = g.pos(P { backed_move: Some("e2e3"), backed: Some(2500), visits: 1, ..Default::default() });
    let black = g.pos(P { black: true, visits: 1, nodes: ONCE, backed_move: Some("e7e6"), backed: Some(2500), ..Default::default() });
    g.edge(root, "e2e3", black);
    let in_tree = g.pos(cand(false, 1700));
    g.edge(black, "e7e6", in_tree);
    let low = g.pos(cand(false, 900));
    g.edge(black, "d7d6", low);
    let closed = g.pos(P { status: Some(Status::WhiteWin), ..cand(false, 2000) });
    g.edge(black, "c7c6", closed);
    let off_black = g.pos(P { black: true, visits: 1, nodes: ONCE, eval: Some(100), ..Default::default() });
    g.edge(root, "a2a3", off_black);
    let off_tree = g.pos(cand(false, 3000));
    g.edge(off_black, "e7e6", off_tree);
    let off_tree_high = g.pos(cand(false, 5000));
    g.edge(off_black, "d7d6", off_tree_high);
    let black_wins = g.pos(cand(true, -2500));
    g.edge(off_tree, "h2h3", black_wins);
    Tree { g, root, black, in_tree, off_black, off_tree, off_tree_high, black_wins }
}

/// test_sweep.py::SweepPlanTests::test_the_walk_finds_only_what_the_tree_holds
/// ::test_the_walk_follows_the_best_child_without_a_backed_move ::test_the_walk_stops_at_its_node_cap
/// ::test_the_plan_puts_the_tree_first_then_the_highest_value
#[test]
fn sweep_plan() {
    let mut t = tree();
    let (keys, stats) = walk_strategy_tree(&t.g.g, t.root, TREE_MAX_NODES, TREE_MAX_PLIES);
    assert_eq!(keys, vec![t.in_tree]);
    assert_eq!(stats.stopped, "exhausted");

    let (keys, stats) = walk_strategy_tree(&t.g.g, t.root, 1, TREE_MAX_PLIES);
    assert_eq!((keys, stats.stopped.as_str()), (vec![], "max_nodes"));

    let plan = build_plan(&t.g.g, t.root, TREE_MAX_NODES, TREE_MAX_PLIES, "b1".into(), T0);
    assert_eq!(plan.keys, vec![t.in_tree, t.off_tree_high, t.off_tree, t.black_wins]);
    assert_eq!((plan.tree_count, plan.rest_count), (1, 3));

    // Without a backed move White follows its best child by value.
    t.g.set(t.root, |c| c.backed_move = Move::NONE);
    t.g.set(t.black, |c| c.eval_cp = 2500);
    t.g.set(t.off_black, |c| {
        c.backed_eval = NO_CP;
        c.eval_cp = -100;
    });
    let (keys, _) = walk_strategy_tree(&t.g.g, t.root, TREE_MAX_NODES, TREE_MAX_PLIES);
    assert_eq!(keys, vec![t.in_tree]);
    // A ply cap that cuts the walk short says so.
    let (_, stats) = walk_strategy_tree(&t.g.g, t.root, TREE_MAX_NODES, 0);
    assert_eq!(stats.stopped, "max_plies");
}

// ------------------------------------------------------------ the drip

struct D {
    h: H,
    root: u64,
    parent: u64,
    keys: Vec<u64>,
}

/// `SweepDripTests.setUp` with `OPEN_RATE` (`ATOMICDB_ARM_RATE_SWEEP16=1000`).
fn drip_setup() -> D {
    let mut h = H::new();
    h.config(|c| {
        c.arm_rates.insert(ARM_SWEEP16.into(), 1000);
    });
    let root = h.pos();
    let parent = h.pos();
    h.env.edge(root, "e2e3", parent);
    *h.env.info(parent) = info(false, |p| p.eval_cp = Some(0));
    let mut keys = Vec::new();
    for mv in ["e7e6", "d7d6", "c7c6", "b7b6", "a7a6"] {
        let k = h.pos();
        h.env.edge(parent, mv, k);
        *h.env.info(k) = info(true, |_| {});
        keys.push(k);
    }
    D { h, root, parent, keys }
}

impl D {
    fn plan(&mut self, build_id: &str, keys: Vec<u64>) {
        let plan = SweepPlan { build_id: build_id.into(), keys, ..Default::default() };
        self.h.apply(Input::Sweep16 { now: self.h.now, sweep: SweepOp::plan(plan) });
    }
    fn plan_keys(&mut self) {
        let k = self.keys.clone();
        self.plan("b1", k);
    }
    fn drip_with(&mut self, cap: usize, user_backlog_max: i64, scan: usize) -> (usize, Vec<Event>) {
        let a = self.h.apply(Input::Sweep16 { now: self.h.now, sweep: SweepOp::Drip { cap, user_backlog_max, scan } });
        let Output::Made { count } = a.output else { panic!("{:?}", a.output) };
        (count, a.events)
    }
    fn drip(&mut self) -> usize {
        self.drip_with(SWEEP_PENDING_CAP, SWEEP_USER_BACKLOG_MAX, SWEEP_SCAN).0
    }
    fn drip_cap(&mut self, cap: usize) -> usize {
        self.drip_with(cap, SWEEP_USER_BACKLOG_MAX, SWEEP_SCAN).0
    }
    fn swept(&self) -> Vec<Task> {
        self.h.q.tasks().filter(|t| t.arm == ARM_SWEEP16).cloned().collect()
    }
    fn swept_pending(&self) -> Vec<u64> {
        let mut v: Vec<u64> = self.swept().iter().filter(|t| t.state == TState::Pending).map(|t| t.pos).collect();
        v.sort();
        v
    }
    /// `ingest.absorb_tasks(self._swept())` / `.update(state=COMPLETED)`.
    fn absorb_all(&mut self) {
        for k in self.keys.clone() {
            self.h.apply(Input::Landed { now: self.h.now, pos: k, task: None, arbiter: u64::MAX, trusted: false });
        }
    }
    fn rewind(&mut self) -> Option<String> {
        match self.h.apply(Input::Sweep16 { now: self.h.now, sweep: SweepOp::Rewind }).output {
            Output::Rewound { build_id } => build_id,
            o => panic!("{o:?}"),
        }
    }
}

/// test_sweep.py::SweepDripTests::test_without_a_list_nothing_is_queued ::test_it_queues_one_line_of_128m_in_the_fill_band
/// ::test_the_pool_does_not_count_it
#[test]
fn drip_queues_one_line_of_128m_in_the_fill_band() {
    let mut d = drip_setup();
    assert_eq!(d.drip(), 0);
    assert!(d.swept().is_empty());
    d.plan_keys();
    let (n, ev) = d.drip_with(SWEEP_PENDING_CAP, SWEEP_USER_BACKLOG_MAX, SWEEP_SCAN);
    assert_eq!(n, 5);
    for t in d.swept() {
        assert_eq!((t.source, t.budget, t.multipv, t.generation, t.state), (Source::Fill, 128_640_000, 1, 1, TState::Pending));
    }
    let e = ev.iter().find(|e| e.kind == SWEEP_EVENT).unwrap();
    assert_eq!(e.payload["queued"], 5);
    assert_eq!(e.payload["total"], 5);
    assert_eq!(e.payload["cursor"], 5);
    // The pool counts AUTO rows only.
    assert_eq!(d.h.q.pool_pending(), 0);
    assert_eq!(d.h.q.sweep_status().pending, 5);
}

/// test_sweep.py::SweepDripTests::test_it_only_tops_up_to_its_cap_in_list_order
#[test]
fn drip_tops_up_to_its_cap_in_list_order() {
    let mut d = drip_setup();
    d.plan_keys();
    assert_eq!(d.drip_cap(2), 2);
    assert_eq!(d.swept_pending(), d.keys[..2].to_vec());
    assert_eq!(d.drip_cap(2), 0);
    d.absorb_all();
    assert_eq!(d.drip_cap(2), 2);
    assert_eq!(d.swept_pending(), d.keys[2..4].to_vec());
}

/// test_sweep.py::SweepDripTests::test_every_key_is_checked_again
/// ::test_a_position_whose_parents_are_all_proven_is_passed_over ::test_the_arm_at_zero_stops_it
#[test]
fn drip_checks_every_key_again() {
    let mut d = drip_setup();
    d.h.env.close(d.keys[0], Status::WhiteWin);
    d.h.env.info(d.keys[1]).visits = 2;
    let k2 = d.keys[2];
    d.h.row(B128, |t| {
        t.pos = k2;
        t.generation = 1;
    });
    d.plan_keys();
    assert_eq!(d.drip(), 2);
    assert_eq!(d.swept_pending(), d.keys[3..].to_vec());

    let mut d = drip_setup();
    d.h.env.close(d.parent, Status::BlackWin);
    d.plan_keys();
    assert_eq!(d.drip(), 0);

    let mut d = drip_setup();
    d.plan_keys();
    d.h.config(|c| {
        c.arm_rates.insert(ARM_SWEEP16.into(), 0);
    });
    assert_eq!(d.drip(), 0);
}

/// test_sweep.py::SweepDripTests::test_the_hourly_ceiling_clips_the_batch
#[test]
fn drip_hourly_ceiling() {
    let mut d = drip_setup();
    d.plan_keys();
    d.h.config(|c| {
        c.arm_rates.insert(ARM_SWEEP16.into(), 3);
    });
    assert_eq!(d.drip(), 3);
    d.absorb_all();
    let (n, ev) = d.drip_with(SWEEP_PENDING_CAP, SWEEP_USER_BACKLOG_MAX, SWEEP_SCAN);
    assert_eq!(n, 0);
    assert_eq!(ev[0].kind, "ARM_RATE_BUDGET");
    d.h.advance(HOUR + 1);
    assert_eq!(d.drip(), 2, "the window rolled; the last two keys are left");
}

/// test_sweep.py::SweepDripTests::test_it_waits_while_the_requests_pile_up
/// ::test_with_a_share_it_queues_whatever_the_requests
#[test]
fn drip_and_the_user_backlog() {
    let mut d = drip_setup();
    d.plan_keys();
    d.h.config(|c| c.sweep16_share = 0.0);
    let root = d.root;
    d.h.row(B128, |t| {
        t.pos = root;
        t.source = Source::User;
    });
    assert_eq!(d.drip_with(SWEEP_PENDING_CAP, 0, SWEEP_SCAN).0, 0);
    assert_eq!(d.drip_with(SWEEP_PENDING_CAP, 1, SWEEP_SCAN).0, 5);

    let mut d = drip_setup();
    d.plan_keys();
    let root = d.root;
    d.h.row(B128, |t| {
        t.pos = root;
        t.source = Source::User;
    });
    assert_eq!(d.drip_with(SWEEP_PENDING_CAP, 0, SWEEP_SCAN).0, 5);
    assert_eq!(d.h.q.sweep_waiting_flag().map(|w| w.0), Some(true), "has_waiting");
}

/// test_sweep.py::SweepDripTests::test_the_scan_is_bounded ::test_a_new_list_starts_at_its_head
#[test]
fn drip_scan_bound_and_new_list() {
    let mut d = drip_setup();
    for k in d.keys.clone().into_iter().take(3) {
        d.h.env.info(k).visits = 2;
    }
    d.plan_keys();
    assert_eq!(d.drip_with(SWEEP_PENDING_CAP, SWEEP_USER_BACKLOG_MAX, 2).0, 0);
    assert_eq!(d.drip_with(SWEEP_PENDING_CAP, SWEEP_USER_BACKLOG_MAX, 2).0, 1);
    assert_eq!(d.h.q.sweep_status().cursor, 4);

    let mut d = drip_setup();
    d.plan_keys();
    d.drip_cap(1);
    let rev: Vec<u64> = d.keys.iter().rev().copied().collect();
    d.plan("b2", rev);
    d.drip_cap(2);
    assert!(d.swept_pending().contains(d.keys.last().unwrap()));
}

/// test_sweep.py::SweepDripTests::test_the_walk_resumes_from_disk (the cursor survives a
/// restart: snapshot + log), and `forget_plan` stops the sweep.
#[test]
fn drip_resumes_after_a_restart() {
    let mut d = drip_setup();
    d.plan_keys();
    d.drip_cap(2);
    let st = d.h.q.arm_state().sweep_cursor.clone().unwrap();
    assert_eq!((st.build_id.as_str(), st.cursor), ("b1", 2));
    d.h.q = QueueState::restore(&d.h.q.snapshot()).unwrap();
    d.absorb_all();
    d.drip_cap(1);
    assert_eq!(d.swept_pending(), vec![d.keys[2]]);
    d.h.apply(Input::Sweep16 { now: d.h.now, sweep: SweepOp::Forget });
    assert!(d.h.q.arm_state().plan.is_none());
    assert_eq!(d.drip(), 0);
}

/// test_sweep.py::SweepDripTests::test_an_absorbed_task_is_queued_again_from_the_head
/// ::test_rewinding_without_a_list_does_nothing ::test_the_command_rewinds
#[test]
fn an_absorbed_task_is_queued_again_from_the_head() {
    let mut d = drip_setup();
    assert_eq!(d.rewind(), None);
    d.plan_keys();
    d.drip();
    let first: Vec<(u64, Ms)> = d.swept().iter().map(|t| (t.id, t.created)).collect();
    d.absorb_all();
    assert_eq!(d.drip(), 0, "the walk is past them");
    d.h.advance(MINUTE);
    assert_eq!(d.rewind().as_deref(), Some("b1"));
    assert_eq!(d.drip(), 5);
    for t in d.swept() {
        assert_eq!((t.state, t.completed), (TState::Pending, None));
        let was = first.iter().find(|f| f.0 == t.id).unwrap().1;
        assert!(t.created > was);
    }
    assert_eq!(d.swept().len(), 5);
}

/// test_sweep.py::SweepDripTests::test_a_revived_task_is_bought_at_todays_budget
/// ::test_a_revived_task_counts_against_the_cap
#[test]
fn revived_tasks_are_bought_at_todays_budget_and_count() {
    let mut d = drip_setup();
    d.plan_keys();
    d.drip();
    d.absorb_all();
    for mut t in d.swept() {
        t.budget = 128_000_000; // made before #255
        d.h.q.import_task(t);
    }
    d.rewind();
    assert_eq!(d.drip(), 5);
    assert!(d.swept().iter().all(|t| t.budget == SWEEP_NODES));

    let mut d = drip_setup();
    d.plan_keys();
    d.drip();
    d.absorb_all();
    d.rewind();
    assert_eq!(d.drip_cap(2), 2);
    assert_eq!(d.swept_pending().len(), 2);
}

/// A revive moves the row's hourly count to now (Q-10.7: `created=now`):
/// the hour that bought it first is not charged twice.
#[test]
fn a_revive_is_charged_once_to_the_hour() {
    let mut d = drip_setup();
    d.plan_keys();
    d.h.config(|c| {
        c.arm_rates.insert(ARM_SWEEP16.into(), 10);
    });
    assert_eq!(d.drip(), 5);
    for _ in 0..3 {
        // v1 counts rows with `created` in the hour: the same five rows,
        // revived, are five, not ten.
        d.absorb_all();
        d.rewind();
        d.h.advance(MINUTE);
        assert_eq!(d.drip(), 5);
    }
    d.h.config(|c| {
        c.arm_rates.insert(ARM_SWEEP16.into(), 5);
    });
    d.absorb_all();
    d.rewind();
    assert_eq!(d.drip(), 0, "five rows created this hour fill a rate of five");
}

/// test_sweep.py::SweepDripTests::test_a_task_somebody_searched_is_not_queued_again
/// ::test_another_arms_absorbed_task_is_left_alone
#[test]
fn only_its_own_absorbed_rows_are_revived() {
    let mut d = drip_setup();
    d.plan_keys();
    d.drip();
    let now = d.h.now;
    for mut t in d.swept() {
        t.state = TState::Completed;
        t.machine = "m1".into();
        t.nodes_searched = ONCE;
        t.completed = Some(now);
        d.h.q.import_task(t);
    }
    d.rewind();
    assert_eq!(d.drip(), 0);
    assert!(d.swept_pending().is_empty());

    let mut d = drip_setup();
    d.plan_keys();
    let k0 = d.keys[0];
    let other = d.h.row(B128, |t| {
        t.pos = k0;
        t.generation = 1;
        t.arm = ARM_DESCEND.into();
    });
    d.h.apply(Input::Landed { now: d.h.now, pos: k0, task: None, arbiter: u64::MAX, trusted: false });
    assert_eq!(d.drip(), 4);
    assert_eq!(d.h.t(other).state, TState::Completed);
}

/// test_sweep.py::SweepDripTests::test_the_command_stops_and_withdraws
#[test]
fn stop_and_withdraw() {
    let mut d = drip_setup();
    d.plan_keys();
    d.drip();
    let k0 = d.keys[0];
    // An adopted request of the arm (USER) is somebody's request and stays.
    let adopted = d.h.row(B128, |t| {
        t.pos = k0;
        t.generation = 5;
        t.arm = ARM_SWEEP16.into();
        t.source = Source::User;
        t.requested_by = "moky".into();
    });
    d.h.apply(Input::Sweep16 { now: d.h.now, sweep: SweepOp::Forget });
    let a = d.h.apply(Input::Sweep16 { now: d.h.now, sweep: SweepOp::WithdrawPending });
    assert_eq!(a.output, Output::Made { count: 5 });
    assert_eq!(d.swept().len(), 1);
    assert_eq!(d.swept()[0].id, adopted);
    assert_eq!(d.drip(), 0);
}

/// test_sweep.py::SweepDripTests::test_the_command_rebuilds_and_reports: the plan built over a
/// graph and dripped through `GraphEnv`.
#[test]
fn rebuild_and_drip_over_a_graph() {
    let mut g = G { g: MemGraph::new() };
    let root = g.pos(P { visits: 1, nodes: ONCE, eval: Some(0), ..Default::default() });
    let parent = g.pos(P { black: true, visits: 1, nodes: ONCE, eval: Some(0), ..Default::default() });
    g.edge(root, "e2e3", parent);
    for mv in ["e7e6", "d7d6", "c7c6", "b7b6", "a7a6"] {
        let k = g.pos(cand(false, 2000));
        g.edge(parent, mv, k);
    }
    let plan = build_plan(&g.g, root, TREE_MAX_NODES, TREE_MAX_PLIES, "rebuilt".into(), T0);
    assert_eq!(plan.tree_count + plan.rest_count, 5);
    let env = GraphEnv::new(&g.g);
    let mut q = QueueState::new(QueueConfig::default());
    q.apply(&Input::Sweep16 { now: T0, sweep: SweepOp::plan(plan) }, &env, &mut NoRefill);
    let a = q.apply(&Input::Sweep16 { now: T0, sweep: SweepOp::drip_default() }, &env, &mut NoRefill);
    assert_eq!(a.output, Output::Made { count: 5 });
    // The plan travels in the log once; the drip logs only the cursor.
    assert!(a.deltas.iter().all(|d| !matches!(d, Delta::Arms { delta: av2_queue::arm_state::ArmDelta::Plan { .. } })));
    let snap = QueueState::restore(&q.snapshot()).unwrap();
    assert_eq!(snap.digest(), q.digest());
    let _ = SharedPlan(Arc::new(SweepPlan::default()));
}

/// test_backlog.py::ClearWins::test_the_drip_passes_over_an_adopted_position (an absorbed USER
/// row of the arm is somebody's request and is not revived)
/// test_backlog.py::ClearWins::test_a_sweep_task_waiting_on_the_slot_becomes_the_request (an
/// adopted row no longer counts as the drip's own)
#[test]
fn adopted_rows_are_not_the_drips() {
    let mut d = drip_setup();
    d.plan_keys();
    let k0 = d.keys[0];
    d.h.row(B128, |t| {
        t.pos = k0;
        t.generation = 1;
        t.arm = ARM_SWEEP16.into();
        t.source = Source::User;
        t.requested_by = "moky".into();
    });
    d.h.apply(Input::Landed { now: d.h.now, pos: k0, task: None, arbiter: u64::MAX, trusted: false });
    assert_eq!(d.drip(), 4);
    assert_eq!(d.h.q.sweep_status().pending, 4);
}

/// A format-2 snapshot (before the arms' state) still restores.
#[test]
fn a_format_2_snapshot_restores() {
    let mut d = drip_setup();
    d.plan_keys();
    d.drip();
    let mut v: serde_json::Value = serde_json::from_slice(&d.h.q.snapshot()).unwrap();
    v["format"] = 2.into();
    v.as_object_mut().unwrap().remove("arms");
    let q = QueueState::restore(&serde_json::to_vec(&v).unwrap()).unwrap();
    assert!(q.arm_state().plan.is_none());
    assert_eq!(q.retained_count(), d.h.q.retained_count());
}

// ------------------------------------------------------------ the drip and the hourly absorb pass (Q-3.25)

impl D {
    /// `call_command('absorb_shadowed_tasks')`: `(closed, shadowed)`.
    fn absorb_pass(&mut self) -> (usize, usize) {
        match self.h.apply(Input::Backfill { now: self.h.now }).output {
            Output::Backfill { closed, shadowed } => (closed, shadowed),
            o => panic!("{o:?}"),
        }
    }
    /// A COMPLETED search of `budget` on `pos` (generation 0), completed at `at`.
    fn searched(&mut self, pos: u64, budget: u64, nodes: u64, at: Ms) -> u64 {
        self.h.row(budget, |t| {
            t.pos = pos;
            t.generation = 0;
            t.source = Source::User;
            t.state = TState::Completed;
            t.machine = "m1".into();
            t.nodes_searched = nodes;
            t.created = at;
            t.completed = Some(at);
        })
    }
}

/// test_sweep.py::SweepDripTests::test_the_hourly_absorb_pass_leaves_its_tasks_alone: a sweep
/// task repeats the 128M search its position already had (`_searched_before`, a
/// month ago), the shape of a shadowed duplicate, and the pass leaves it waiting.
#[test]
fn the_hourly_absorb_pass_leaves_its_tasks_alone() {
    let mut d = drip_setup();
    let month_ago = d.h.now - 30 * DAY;
    for k in d.keys.clone() {
        d.searched(k, B128, ONCE, month_ago);
    }
    d.plan_keys();
    assert_eq!(d.drip(), 5);
    d.h.advance(HOUR);
    assert_eq!(d.absorb_pass(), (0, 0));
    assert_eq!(d.swept_pending().len(), 5);
}

/// test_sweep.py::SweepDripTests::test_a_search_that_lands_while_it_waits_still_absorbs_it: a
/// 512M search completed after the sweep task was made covers it.
#[test]
fn a_search_that_lands_while_it_waits_still_absorbs_it() {
    let mut d = drip_setup();
    d.plan_keys();
    assert_eq!(d.drip(), 5);
    d.h.advance(MINUTE);
    let k0 = d.keys[0];
    let now = d.h.now;
    d.searched(k0, B512, B512, now);
    d.h.advance(MINUTE);
    assert_eq!(d.absorb_pass(), (0, 1));
    let on_k0: Vec<Task> = d.swept().into_iter().filter(|t| t.pos == k0).collect();
    assert_eq!((on_k0.len(), on_k0[0].state), (1, TState::Completed));
    assert_eq!(d.swept_pending().len(), 4);
}
