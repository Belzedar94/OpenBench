//! MPV-6, the Verify-PV walk (`ingest.enqueue_pv_verification`), ported by
//! rules-core from `test_pv_verify.py`, `test_then_verify.py` and
//! `test_link_children_at_creation.py`.  The walk runs over the in-memory
//! graph with the queue's own state answering the purchases
//! (`av2_queue::Input::VerifyBuy`); a COMPLETED search of a fixture is the
//! position's folded ladder (`Ext::ladder_bought`), which is where the queue
//! reads what was searched.

mod v1_common;

use av2_chess as chess;
use av2_landing::link::DoorOutcome;
use av2_landing::verify::{Buy, VerifyOutcome, WalkEnv, enqueue_pv_verification, line_of, prepare_walk};
use av2_model::{Closure, Ext, GraphRead, GraphWrite, PosId, Proof, Status};
use av2_queue::consts::{BUDGET_LADDER, REQUEST_BUDGET_LADDER};
use av2_queue::{GraphEnv, Input, NoRefill, Output, QueueConfig, QueueState, Source, TState, VerifyState};
use av2_rules::RulesError;
use av2_store::mem::MemGraph;
use serde_json::{Value, json};
use v1_common::*;

const LINE: [&str; 4] = ["e2e4", "e7e5", "g1f3", "b8c6"];

/// `_line_fens(ucis)`: the canonical FENs along `ucis` from the start.
fn line_fens(ucis: &[&str]) -> Vec<String> {
    let mut fen = chess::start_fen();
    ucis.iter()
        .map(|u| {
            fen = chess::apply_move(&fen, u).unwrap();
            chess::canonical_fen(&fen)
        })
        .collect()
}

/// `_analysis(pv, extra)`.
fn analysis(pv: &[&str], extra: Option<Value>) -> Value {
    let mut l = json!({"move": pv[0], "eval_cp": 42, "mate": null, "pv": pv});
    if let Some(Value::Object(e)) = extra {
        for (k, v) in e {
            l[k] = v;
        }
    }
    l
}

fn store(g: &mut MemGraph, id: PosId, lines: Value) {
    let r = g.put_blob(lines.to_string().as_bytes()).unwrap();
    set_ext(g, id, |e| e.analysis = r);
}

/// `_covered(fen, own_pv, budget)`: a position already verified at
/// `budget` (a COMPLETED search, its visit counted), with a line of its own.
fn covered(g: &mut MemGraph, fen: &str, own_pv: Option<&[&str]>, budget: u64) -> PosId {
    let p = pos(g, fen);
    set_ext(g, p, |e| {
        e.ladder_bought = Ext::ladder_units(budget);
        e.ladder_searched = Ext::ladder_units(budget);
        e.visits = 1;
    });
    if let Some(own) = own_pv {
        store(g, p, json!([analysis(own, None)]));
    }
    p
}

/// The writer around the walk: the climbs and revivals of each door, the
/// purchases answered by the queue.
struct Env {
    q: QueueState,
    now: i64,
    user: String,
}

impl Env {
    fn new() -> Env {
        Env { q: QueueState::new(QueueConfig::default()), now: 1_795_851_829_000, user: String::new() }
    }
}

impl WalkEnv for Env {
    fn after_step(&mut self, g: &mut dyn GraphWrite, out: &DoorOutcome) -> Result<(), RulesError> {
        if !out.climb.is_empty() {
            let cfg = av2_rules::config::RulesConfig::default();
            let mut rec = av2_rules::effects::Recorder::default();
            let mut z = av2_rules::exact::BoardZeroing;
            let mut t = av2_rules::purchase::NoPurchases;
            let mut loops = av2_rules::loops::V1Loops::default();
            let a = av2_rules::effects::Attribution::default();
            let mut env = av2_rules::climb::ClimbEnv {
                cfg: &cfg,
                effects: &mut rec,
                zeroing: &mut z,
                tasks: &mut t,
                loops: &mut loops,
                attribution: &a,
            };
            av2_rules::climb::climb(g, &out.climb.cascade, &out.climb.backed, &mut env)?;
        }
        if !out.linked.reached.is_empty() {
            let positions = out.linked.reached.iter().map(|p| p.0).collect();
            self.q.apply(&Input::Revive { now: self.now, positions }, &GraphEnv::new(&*g), &mut NoRefill);
        }
        Ok(())
    }

    fn buy(&mut self, g: &dyn GraphRead, child: PosId, route: &str) -> (Buy, u64) {
        let input = Input::VerifyBuy { now: self.now, account: self.user.clone(), pos: child.0, route: route.to_string() };
        match self.q.apply(&input, &GraphEnv::new(g), &mut NoRefill).output {
            Output::VerifyBuy { state, budget } => (
                match state {
                    VerifyState::Covered => Buy::Covered,
                    VerifyState::InFlight => Buy::InFlight,
                    VerifyState::Queued => Buy::Queued,
                },
                budget,
            ),
            other => panic!("{other:?}"),
        }
    }
}

/// `ingest.enqueue_pv_verification(pos, requested_by, route, line)`.
fn verify(g: &mut MemGraph, env: &mut Env, p: PosId, user: &str, line: usize) -> VerifyOutcome {
    env.user = user.to_string();
    let mut prep = prepare_walk(&*g, p, line).unwrap();
    enqueue_pv_verification(g, env, &mut prep, p, "", line).unwrap()
}

fn tasks_of(env: &Env, p: PosId) -> Vec<av2_queue::Task> {
    env.q.live_tasks_of(p.0).into_iter().cloned().collect()
}

fn pending(env: &Env, p: PosId) -> bool {
    tasks_of(env, p).iter().any(|t| t.state == TState::Pending)
}

/// Every live task of every position of the graph.
fn all_live(env: &Env, g: &MemGraph) -> usize {
    (0..g.len()).map(|i| env.q.live_tasks_of(i).len()).sum()
}

fn id_of(g: &MemGraph, fen: &str) -> PosId {
    lookup(g, fen).unwrap_or_else(|| panic!("no position {fen}"))
}

fn start() -> (MemGraph, PosId, Env) {
    let mut g = MemGraph::new();
    let root = pos(&mut g, &chess::start_fen());
    (g, root, Env::new())
}

// ------------------------------------------------------------ EnqueuePvVerificationTests

/// test_pv_verify.py::EnqueuePvVerificationTests::test_walks_the_whole_line_and_queues_one_task_per_position
#[test]
fn walks_the_whole_line_and_queues_one_task_per_position() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&LINE, None)]));
    let out = verify(&mut g, &mut env, root, "ana", 0);
    assert_eq!(out.queued, 4);
    let ids: Vec<PosId> = line_fens(&LINE).iter().map(|f| id_of(&g, f)).collect();
    for &id in &ids {
        let ts = tasks_of(&env, id);
        assert_eq!(ts.len(), 1);
        assert_eq!((ts[0].source, ts[0].requested_by.as_str(), ts[0].state), (Source::User, "ana", TState::Pending));
    }
    let mut parent = root;
    for (&id, uci) in ids.iter().zip(LINE) {
        assert_eq!(try_child(&g, parent, uci), Some(id), "{uci} without its edge");
        parent = id;
    }
}

/// A new search of the position gives a line another number, past the third
/// too; the walk says which position it waits for and the nodes it had.
#[test]
fn a_line_is_found_again_under_its_new_number() {
    let (mut g, root, mut env) = start();
    let first = ["e2e4", "d2d4", "c2c4", "b1c3", "g1f3"];
    store(&mut g, root, Value::Array(first.iter().map(|m| analysis(&[m], None)).collect()));
    let now = |g: &MemGraph, m: &str, was: usize| line_of(g, root, m, was);
    assert_eq!((now(&g, "e2e4", 1), now(&g, "g1f3", 1), now(&g, "c2c4", 5)), (Some(1), Some(5), Some(3)));
    assert_eq!(now(&g, "h2h4", 2), None);
    let there = pos(&mut g, &line_fens(&["g1f3"])[0]);
    set_ext(&mut g, there, |e| e.nodes_invested = 7);
    let out = verify(&mut g, &mut env, root, "ana", 5);
    assert_eq!((out.next, out.first.as_str()), (Some((there, 7)), "g1f3"));
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_a_withdrawn_request_on_the_line_is_bought_again
#[test]
fn a_withdrawn_request_on_the_line_is_bought_again() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&LINE, None)]));
    let second = pos(&mut g, &line_fens(&LINE)[1]);
    env.user = "moky".into();
    env.buy(&g, second, "");
    let id = env.q.slot(second.0, 0).unwrap().id;
    env.q.apply(&Input::Withdraw { now: env.now, account: "moky".into(), task: id }, &GraphEnv::new(&g), &mut NoRefill);
    assert_eq!(env.q.slot(second.0, 0).unwrap().state, TState::Cancelled);
    let out = verify(&mut g, &mut env, root, "ana", 0);
    assert_eq!(out.queued, 4);
    let t = env.q.slot(second.0, 0).unwrap();
    assert_eq!((t.state, t.requested_by.as_str(), t.budget), (TState::Pending, "ana", REQUEST_BUDGET_LADDER[0]));
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_the_budget_is_the_request_floor_not_a_coverage_seed
#[test]
fn the_budget_is_the_request_floor_not_a_coverage_seed() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&LINE, None)]));
    verify(&mut g, &mut env, root, "", 0);
    let first = id_of(&g, &line_fens(&LINE)[0]);
    assert_eq!(tasks_of(&env, first)[0].budget, REQUEST_BUDGET_LADDER[0]);
    assert!(REQUEST_BUDGET_LADDER[0] > BUDGET_LADDER[0]);
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_a_node_already_analysed_deeper_is_not_bought_again
#[test]
fn a_node_already_analysed_deeper_is_not_bought_again() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&LINE, None)]));
    let fens = line_fens(&LINE);
    let deep = covered(&mut g, &fens[0], None, 512_000_000);
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!(out.queued, 3);
    assert!(!pending(&env, deep));
    assert!(!tasks_of(&env, id_of(&g, &fens[3])).is_empty());
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_only_a_completed_budget_that_reaches_the_request_skips
#[test]
fn only_a_completed_budget_that_reaches_the_request_skips() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&LINE, None)]));
    let fens = line_fens(&LINE);
    let cheap = covered(&mut g, &fens[0], None, 8_000_000);
    let exact = covered(&mut g, &fens[1], None, REQUEST_BUDGET_LADDER[0]);
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!(out.queued, 3);
    assert!(pending(&env, cheap));
    assert!(!pending(&env, exact));
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_the_walk_descends_through_covered_ground_and_buys_below,
/// changed 12-Dec-2026 (MoKy): an engine line is walked as shown, so a
/// covered position no longer hands the walk to its own line.
#[test]
fn the_walk_keeps_to_the_shown_line_through_covered_ground() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4", "e7e5"], None)]));
    let after_e4 = after(&["e2e4"]);
    covered(&mut g, &after_e4, Some(&["c7c5", "g1f3"]), 512_000_000);
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!(out.queued, 1);
    assert!(!pending(&env, id_of(&g, &after_e4)));
    assert!(!tasks_of(&env, id_of(&g, &after_from(&after_e4, &["e7e5"]))).is_empty());
    assert!(lookup(&g, &after_from(&after_e4, &["c7c5"])).is_none_or(|p| tasks_of(&env, p).is_empty()));
    assert_eq!((out.line, out.covered_plies, out.mv.as_str()), (1, 1, "e7e5"));
}

/// MoKy, 12-Dec-2026: a depth-30 line requests its first 7 moves only.
#[test]
fn an_engine_line_stops_where_its_depth_stops_covering() {
    let (mut g, root, mut env) = start();
    let long = ["g1f3", "g8f6", "b1c3", "b8c6", "e2e4", "e7e5", "d2d4", "d7d6", "f1b5", "c8d7"];
    let raw = json!({"raw": "info depth 30 seldepth 41 multipv 1 score cp 42 nodes 1000 pv g1f3"});
    store(&mut g, root, json!([analysis(&long, Some(raw))]));
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!((out.queued, out.plies), (7, 7));
    let fens = line_fens(&long);
    assert!(!tasks_of(&env, id_of(&g, &fens[6])).is_empty());
    assert!(lookup(&g, &fens[7]).is_none());
    assert_eq!(av2_landing::verify::line_plies(Some(30)), 7);
    assert_eq!(av2_landing::verify::line_plies(Some(20)), 1);
    assert_eq!(av2_landing::verify::line_plies(Some(60)), av2_landing::verify::PV_VERIFY_MAX_PLIES);
    assert_eq!(av2_landing::verify::line_plies(None), av2_landing::verify::PV_VERIFY_MAX_PLIES);
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_a_line_covered_to_its_leaf_hands_the_click_to_the_next
#[test]
fn a_line_covered_to_its_leaf_hands_the_click_to_the_next() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4"], None), analysis(&["d2d4", "d7d5"], None)]));
    let after_e4 = after(&["e2e4"]);
    covered(&mut g, &after_e4, None, 512_000_000);
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!((out.queued, out.line), (2, 2));
    assert!(!pending(&env, id_of(&g, &after_e4)));
    for fen in line_fens(&["d2d4", "d7d5"]) {
        assert!(!tasks_of(&env, id_of(&g, &fen)).is_empty(), "{fen}");
    }
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_with_every_line_covered_the_click_buys_nothing_and_says_so
#[test]
fn with_every_line_covered_the_click_buys_nothing_and_says_so() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4"], None), analysis(&["d2d4"], None), analysis(&["g1f3"], None)]));
    for u in ["e2e4", "d2d4", "g1f3"] {
        covered(&mut g, &after(&[u]), None, 512_000_000);
    }
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!(out.queued, 0);
    assert_eq!(all_live(&env, &g), 0);
    assert_eq!((out.line, out.lines_tried, out.covered_plies), (0, 3, 1));
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_a_cycle_of_covered_lines_terminates
#[test]
fn a_cycle_of_covered_lines_terminates() {
    let (mut g, root, mut env) = start();
    // Since 12-Dec-2026 the shown line itself carries the cycle: the walk
    // keeps to it instead of following each position's own line.
    store(&mut g, root, json!([analysis(&["g1f3", "g8f6", "f3g1", "f6g8"], None)]));
    let fens = line_fens(&["g1f3", "g8f6", "f3g1"]);
    for (fen, own) in fens.iter().zip([["g8f6"], ["f3g1"], ["f6g8"]]) {
        covered(&mut g, fen, Some(&own), 512_000_000);
    }
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!(out.queued, 0);
    assert_eq!((out.covered_plies, out.plies), (3, 4), "the 4th ply closes the cycle");
    assert!(tasks_of(&env, root).is_empty());
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_a_line_already_in_the_queue_does_not_pay_for_the_next_one
#[test]
fn a_line_already_in_the_queue_does_not_pay_for_the_next_one() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4"], None), analysis(&["d2d4"], None)]));
    let first = verify(&mut g, &mut env, root, "", 0);
    let second = verify(&mut g, &mut env, root, "", 0);
    assert_eq!((first.queued, second.queued), (1, 0));
    assert_eq!((second.in_flight, second.line), (1, 1));
    assert!(lookup(&g, &line_fens(&["d2d4"])[0]).is_none_or(|p| tasks_of(&env, p).is_empty()));
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_a_second_click_does_not_duplicate_live_work
#[test]
fn a_second_click_does_not_duplicate_live_work() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&LINE, None)]));
    let first = verify(&mut g, &mut env, root, "", 0);
    let second = verify(&mut g, &mut env, root, "", 0);
    assert_eq!((first.queued, second.queued), (4, 0));
    assert_eq!(all_live(&env, &g), 4);
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_an_autonomous_pending_task_is_promoted_and_counted
#[test]
fn an_autonomous_pending_task_is_promoted_and_counted() {
    use av2_rules::purchase::{Purchase, PurchaseKind, TaskSink};
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&LINE, None)]));
    let child = pos(&mut g, &line_fens(&LINE)[0]);
    {
        // An autonomous PENDING row on the child's slot (the quality arm's).
        let mut b = env.q.quality_buyer(env.now);
        assert!(b.buy(&Purchase { kind: PurchaseKind::QualityConvergence, child, generation: 0, budget: 8_000_000 }));
        b.finish();
    }
    assert_ne!(env.q.slot(child.0, 0).unwrap().source, Source::User);
    let out = verify(&mut g, &mut env, root, "ana", 0);
    assert_eq!(out.queued, 4, "the promotion counts as bought");
    let t = env.q.slot(child.0, 0).unwrap();
    assert_eq!((t.source, t.requested_by.as_str()), (Source::User, "ana"));
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_a_closed_position_is_skipped_and_the_walk_continues
#[test]
fn a_closed_position_is_skipped_and_the_walk_continues() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&LINE, None)]));
    let fens = line_fens(&LINE);
    let middle = pos(&mut g, &fens[1]);
    set_core(&mut g, middle, |c| c.set_status(Status::Draw, Closure::Minimax, Proof::None));
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!(out.queued, 3);
    assert!(tasks_of(&env, middle).is_empty());
    assert!(!tasks_of(&env, id_of(&g, &fens[3])).is_empty());
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_an_illegal_move_cuts_the_walk_without_an_error
#[test]
fn an_illegal_move_cuts_the_walk_without_an_error() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4", "e7e5", "e2e4", "g8f6"], None)]));
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!(out.queued, 2);
    assert_eq!(all_live(&env, &g), 2);
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_the_ply_cap_bounds_one_click
#[test]
fn the_ply_cap_bounds_one_click() {
    let long_pv = [
        "g1f3", "g8f6", "b1c3", "b8c6", "e2e3", "e7e6", "d2d3", "d7d6", "f1e2", "f8e7", "e1g1", "e8g8", "a2a3", "a7a6", "b2b3", "b7b6",
        "h2h3", "h7h6",
    ];
    assert!(long_pv.len() > av2_landing::verify::PV_VERIFY_MAX_PLIES);
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&long_pv, None)]));
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!(out.queued as usize, av2_landing::verify::PV_VERIFY_MAX_PLIES);
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_an_earlier_wider_pass_is_not_the_current_line
#[test]
fn an_earlier_wider_pass_is_not_the_current_line() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["d2d4", "d7d5", "c2c4", "c7c6"], Some(json!({"prior_pass": true}))), analysis(&LINE, None)]));
    verify(&mut g, &mut env, root, "", 0);
    assert!(!tasks_of(&env, id_of(&g, &line_fens(&LINE)[0])).is_empty());
    assert!(lookup(&g, &line_fens(&["d2d4"])[0]).is_none_or(|p| tasks_of(&env, p).is_empty()));
}

/// test_pv_verify.py::EnqueuePvVerificationTests::test_without_a_stored_analysis_there_is_nothing_to_verify
#[test]
fn without_a_stored_analysis_there_is_nothing_to_verify() {
    let (mut g, root, mut env) = start();
    assert_eq!(verify(&mut g, &mut env, root, "", 0).queued, 0);
    store(&mut g, root, json!([{"move": "e2e4", "eval_cp": 42}]));
    assert_eq!(verify(&mut g, &mut env, root, "", 0).queued, 0);
    assert_eq!(all_live(&env, &g), 0);
}

// ------------------------------------------------------------ TreeCandidateTests (MPV-6.1)

/// `TreeCandidateTests._seeded_child(uci, eval_cp)`: an edge and an eval, no search.
fn seeded_child(g: &mut MemGraph, root: PosId, uci: &str, ev: i16) -> PosId {
    let fen = after_from(&g.fen(root).unwrap(), &[uci]);
    let c = pos(g, &fen);
    set_core(g, c, |core| core.eval_cp = ev);
    edge(g, root, uci, c);
    c
}

/// test_pv_verify.py::TreeCandidateTests::test_a_child_the_current_lines_forgot_is_still_walkable
/// (and `test_the_receipt_says_the_candidate_came_from_the_tree`: the
/// receipt's `line` and `from_tree`; the sentence is the page's)
#[test]
fn a_child_the_current_lines_forgot_is_still_walkable() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4"], None), analysis(&["d2d4"], None)]));
    for u in ["e2e4", "d2d4"] {
        covered(&mut g, &after(&[u]), None, 512_000_000);
    }
    let forgotten = seeded_child(&mut g, root, "h2h3", 40);
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!((out.queued, out.line, out.from_tree), (1, 3, true));
    assert!(pending(&env, forgotten));
}

/// test_pv_verify.py::TreeCandidateTests::test_the_tree_candidates_go_in_order_of_what_the_tree_knows
#[test]
fn the_tree_candidates_go_in_order_of_what_the_tree_knows() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4"], None)]));
    covered(&mut g, &after(&["e2e4"]), None, 512_000_000);
    let best = seeded_child(&mut g, root, "h2h3", 400);
    let worst = seeded_child(&mut g, root, "a2a3", 40);
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!((out.queued, out.line), (1, 2));
    assert!(!tasks_of(&env, best).is_empty());
    assert!(tasks_of(&env, worst).is_empty());
}

/// test_pv_verify.py::TreeCandidateTests::test_a_tree_child_already_verified_hands_the_click_to_the_next
#[test]
fn a_tree_child_already_verified_hands_the_click_to_the_next() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4"], None)]));
    covered(&mut g, &after(&["e2e4"]), None, 512_000_000);
    let strong = seeded_child(&mut g, root, "h2h3", 400);
    let weak = seeded_child(&mut g, root, "a2a3", 40);
    let strong_fen = g.fen(strong).unwrap();
    covered(&mut g, &strong_fen, None, 512_000_000);
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!((out.queued, out.line, out.from_tree), (1, 3, true));
    assert!(!pending(&env, strong));
    assert!(!tasks_of(&env, weak).is_empty());
}

/// test_pv_verify.py::TreeCandidateTests::test_three_current_lines_leave_no_room_for_the_tree
#[test]
fn three_current_lines_leave_no_room_for_the_tree() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4"], None), analysis(&["d2d4"], None), analysis(&["g1f3"], None)]));
    for u in ["e2e4", "d2d4", "g1f3"] {
        covered(&mut g, &after(&[u]), None, 512_000_000);
    }
    let forgotten = seeded_child(&mut g, root, "h2h3", 400);
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!((out.queued, out.lines_tried), (0, 3));
    assert!(tasks_of(&env, forgotten).is_empty());
}

/// test_pv_verify.py::TreeCandidateTests::test_what_the_tree_knows_nothing_about_is_not_a_candidate
#[test]
fn what_the_tree_knows_nothing_about_is_not_a_candidate() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4"], None)]));
    covered(&mut g, &after(&["e2e4"]), None, 512_000_000);
    let blank = pos(&mut g, &after(&["a2a3"]));
    edge(&mut g, root, "a2a3", blank);
    let closed = seeded_child(&mut g, root, "h2h3", 400);
    set_core(&mut g, closed, |c| c.set_status(Status::Draw, Closure::Minimax, Proof::None));
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!(out.queued, 0);
    assert_eq!(all_live(&env, &g), 0);
}

/// test_pv_verify.py::TreeCandidateTests::test_black_to_move_ranks_the_lowest_white_eval_first
#[test]
fn black_to_move_ranks_the_lowest_white_eval_first() {
    let mut g = MemGraph::new();
    let after_e4 = pos(&mut g, &after(&["e2e4"]));
    for (u, ev) in [("e7e5", 30), ("c7c5", -120)] {
        seeded_child(&mut g, after_e4, u, ev);
    }
    assert_eq!(av2_landing::verify::verify_tree_moves(&g, after_e4, &[]), vec!["c7c5".to_string(), "e7e5".to_string()]);
}

// ------------------------------------------------------------ ChosenLineTests (MPV-6.6)

const SHOWCASE: [[&str; 4]; 4] = [
    ["e2e4", "e7e5", "g1f3", "b8c6"],
    ["d2d4", "d7d5", "c2c4", "e7e6"],
    ["g1f3", "g8f6", "c2c4", "e7e6"],
    ["c2c4", "e7e5", "b1c3", "g8f6"],
];

fn showcase() -> (MemGraph, PosId, Env) {
    let (mut g, root, env) = start();
    let lines: Vec<Value> = SHOWCASE.iter().map(|pv| analysis(pv, None)).collect();
    store(&mut g, root, Value::Array(lines));
    (g, root, env)
}

/// `_bought()`: which showcase lines got a PENDING task on their first child.
fn bought(g: &MemGraph, env: &Env) -> Vec<usize> {
    (1..=SHOWCASE.len()).filter(|&i| lookup(g, &line_fens(&SHOWCASE[i - 1])[0]).is_some_and(|p| pending(env, p))).collect()
}

/// test_pv_verify.py::ChosenLineTests::test_the_third_line_of_the_showcase_is_the_one_that_gets_bought
#[test]
fn the_third_line_of_the_showcase_is_the_one_that_gets_bought() {
    let (mut g, root, mut env) = showcase();
    let out = verify(&mut g, &mut env, root, "", 3);
    assert_eq!((out.queued, out.line, out.from_tree), (4, 3, false));
    assert_eq!(bought(&g, &env), vec![3]);
    for fen in line_fens(&SHOWCASE[2]) {
        assert!(pending(&env, id_of(&g, &fen)), "{fen}");
    }
}

/// test_pv_verify.py::ChosenLineTests::test_the_first_line_still_answers_to_its_own_number
#[test]
fn the_first_line_still_answers_to_its_own_number() {
    let (mut g, root, mut env) = showcase();
    let out = verify(&mut g, &mut env, root, "", 1);
    assert_eq!((out.queued, out.line), (4, 1));
    assert_eq!(bought(&g, &env), vec![1]);
}

/// test_pv_verify.py::ChosenLineTests::test_the_default_click_keeps_falling_to_the_nearest_gap
#[test]
fn the_default_click_keeps_falling_to_the_nearest_gap() {
    let (mut g, root, mut env) = showcase();
    let out = verify(&mut g, &mut env, root, "", 0);
    assert_eq!((out.queued, out.line), (4, 1));
    assert_eq!(bought(&g, &env), vec![1]);
}

/// test_pv_verify.py::ChosenLineTests::test_a_chosen_line_does_not_fall_through_to_the_next_one
#[test]
fn a_chosen_line_does_not_fall_through_to_the_next_one() {
    let (mut g, root, mut env) = showcase();
    for fen in line_fens(&SHOWCASE[1]) {
        covered(&mut g, &fen, None, 512_000_000);
    }
    let out = verify(&mut g, &mut env, root, "", 2);
    assert_eq!((out.queued, out.line, out.covered_plies), (0, 2, 4));
    assert!(bought(&g, &env).is_empty());
}

/// The page lists every engine line, so a line past the three that a click
/// without a number falls through can be picked too (v1 answered that the
/// line was gone).
#[test]
fn a_line_past_the_third_can_be_picked() {
    assert_eq!(SHOWCASE.len(), av2_landing::verify::PV_VERIFY_MAX_LINES + 1);
    let (mut g, root, mut env) = showcase();
    let out = verify(&mut g, &mut env, root, "", 4);
    assert_eq!((out.queued, out.line, out.from_tree), (4, 4, false));
    assert_eq!(bought(&g, &env), vec![4]);
}

/// test_pv_verify.py::ChosenLineTests::test_a_line_the_walk_does_not_offer_buys_nothing
#[test]
fn a_line_the_walk_does_not_offer_buys_nothing() {
    let (mut g, root, mut env) = showcase();
    let out = verify(&mut g, &mut env, root, "", SHOWCASE.len() + 1);
    assert_eq!(out.queued, 0);
    assert!(out.unknown_line);
    assert_eq!(all_live(&env, &g), 0);
}

/// test_pv_verify.py::ChosenLineTests::test_an_impossible_number_is_refused_and_not_rounded
#[test]
fn an_impossible_number_is_refused_and_not_rounded() {
    let (mut g, root, mut env) = showcase();
    for line in [99, 7] {
        let out = verify(&mut g, &mut env, root, "", line);
        assert_eq!(out.queued, 0, "{line}");
        assert!(out.unknown_line, "{line}");
    }
    assert_eq!(all_live(&env, &g), 0);
}

/// test_pv_verify.py::ChosenLineTests::test_a_tree_candidate_answers_to_its_number_too
#[test]
fn a_tree_candidate_answers_to_its_number_too() {
    let (mut g, root, mut env) = start();
    store(&mut g, root, json!([analysis(&["e2e4"], None)]));
    let forgotten = seeded_child(&mut g, root, "h2h3", 40);
    let out = verify(&mut g, &mut env, root, "", 2);
    assert_eq!((out.queued, out.line, out.from_tree), (1, 2, true));
    assert!(!tasks_of(&env, forgotten).is_empty());
    assert!(lookup(&g, &line_fens(&["e2e4"])[0]).is_none_or(|p| tasks_of(&env, p).is_empty()));
}

// ------------------------------------------------------------ PvWalkDiscoversATerminalTests (MPV-6.4)

const MATE_PARENT_FEN: &str = "4k3/4p3/8/8/8/8/4R3/4K3 w - - 0 1";
const MATE_MOVE: &str = "e2e7";

/// test_pv_verify.py::PvWalkDiscoversATerminalTests::test_the_last_ply_of_a_mate_pv_closes_the_node_that_played_it
/// (and `test_the_value_rides_up_with_the_status_and_not_instead_of_it`)
#[test]
fn the_last_ply_of_a_mate_pv_closes_the_node_that_played_it() {
    let mut g = MemGraph::new();
    let parent = pos(&mut g, MATE_PARENT_FEN);
    store(&mut g, parent, json!([analysis(&[MATE_MOVE], None)]));
    let mut env = Env::new();
    verify(&mut g, &mut env, parent, "ana", 0);
    let c = id_of(&g, &after_from(MATE_PARENT_FEN, &[MATE_MOVE]));
    assert_eq!((g.core(c).status(), g.core(c).closure()), (Status::WhiteWin, Closure::Terminal));
    assert_eq!(g.core(parent).status(), Status::WhiteWin);
    assert_ne!(g.core(parent).closure(), Closure::None);
    assert_eq!(g.core(parent).best_move.to_uci(), MATE_MOVE);
}

// ------------------------------------------------------------ test_link_children_at_creation.py::SolvedChildClimbsTests

/// test_link_children_at_creation.py::SolvedChildClimbsTests::test_the_pv_walk_closes_the_node_it_makes_on_its_solved_child
#[test]
fn the_pv_walk_closes_the_node_it_makes_on_its_solved_child() {
    let before_mate = after(&["g1f3", "a7a6", "f3g5"]);
    let mate_in_one = after_from(&before_mate, &["a6a5"]);
    let mut g = MemGraph::new();
    let parent = pos(&mut g, &before_mate);
    // The terminal child, already in the tree by some other road.
    let won = pos(&mut g, &after_from(&mate_in_one, &["g5f7"]));
    assert_eq!((g.core(won).status(), g.core(won).closure()), (Status::WhiteWin, Closure::Terminal));
    let mut env = Env::new();
    let mut prep = av2_landing::verify::PreparedWalk::default();
    av2_landing::verify::walk_pv_frontier(
        &mut g,
        &mut env,
        &mut prep,
        parent,
        &[json!("a6a5")],
        "",
        av2_landing::verify::PV_VERIFY_MAX_PLIES,
        true,
    )
    .unwrap();
    let node = id_of(&g, &mate_in_one);
    let c = g.core(node);
    assert_eq!(
        (c.status(), c.closure(), c.best_move.to_uci(), c.mate()),
        (Status::WhiteWin, Closure::Minimax, "g5f7".to_string(), Some(1))
    );
    assert!(!c.expanded());
    assert_eq!(try_child(&g, node, "g5f7"), Some(won));
}

// ------------------------------------------------------------ test_then_verify.py::VerifyHonoursNewestFirstTests (MPV-6.3)

/// test_then_verify.py::VerifyHonoursNewestFirstTests::test_a_bought_verification_is_offered_to_newest_first
/// (v1 checks that `_apply_lifo_preference` is called; here its effect: with
/// the preference on, the bought row goes ahead of the account's older one)
#[test]
fn a_bought_verification_is_offered_to_newest_first() {
    let mut g = MemGraph::new();
    let root = pos(&mut g, &chess::start_fen());
    let moves = chess::legal_moves(&chess::start_fen()).unwrap();
    let older = pos(&mut g, &after(&[&moves[1]]));
    let child = pos(&mut g, &after(&[&moves[0]]));
    let mut env = Env::new();
    let pref = av2_queue::Pref { lifo_queue: true, ..Default::default() };
    env.q.apply(&Input::SetPref { now: env.now, account: "lesha".into(), pref }, &GraphEnv::new(&g), &mut NoRefill);
    env.user = "lesha".into();
    assert_eq!(env.buy(&g, older, "").0, Buy::Queued);
    assert_eq!(env.buy(&g, child, "").0, Buy::Queued);
    let (o, c) = (env.q.slot(older.0, 0).unwrap(), env.q.slot(child.0, 0).unwrap());
    assert!((c.queue_seq, c.id) < (o.queue_seq, o.id), "the newest row leads the account's queue");
    let _ = root;
}
