//! Q-7: frontier ranking and width, the breadth swap's descent, the subtree
//! request, the uncertainty expansion and the witness-refuted revisit.
//!
//! Ports of `test_frontier.py`, `test_subtree_request.py`,
//! `test_idle_pool_budget.py::BreadthSwapArmTests` and the Q-7 parts of
//! `tests.py` / `test_multi_request.py` / `test_notifications.py`; each test
//! names the v1 tests it ports.  v1's `mock.patch` of a module constant is
//! `QueueConfig::limits` here.  Real chess positions are synthetic trees:
//! a position's legal moves exist only once the writer expands it (the
//! harness answers `Output::Expand` the way the writer will).

mod common;
use av2_model::Status;
use av2_queue::consts::*;
use av2_queue::frontier::*;
use av2_queue::*;
use common::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Start-position moves, in this harness's movegen order.
const START: [&str; 20] = [
    "a2a3", "b2b3", "c2c3", "d2d3", "e2e3", "f2f3", "g2g3", "h2h3", "a2a4", "b2b4", "c2c4", "d2d4", "e2e4", "f2f4", "g2g4", "h2h4", "b1a3",
    "b1c3", "g1f3", "g1h3",
];
/// Black's replies after 1.e4.
const AFTER_E4: [&str; 20] = [
    "a7a6", "b7b6", "c7c6", "d7d6", "e7e6", "f7f6", "g7g6", "h7h6", "a7a5", "b7b5", "c7c5", "d7d5", "e7e5", "f7f5", "g7g5", "h7h5", "b8a6",
    "b8c6", "g8f6", "g8h6",
];

struct T {
    h: H,
    /// Legal moves of positions not expanded yet.
    legal: BTreeMap<u64, Vec<(String, u64)>>,
    /// Expansions the writer made.
    expanded: Vec<u64>,
}

impl T {
    fn new() -> T {
        T { h: H::new(), legal: BTreeMap::new(), expanded: Vec::new() }
    }
    fn limits(&mut self, f: impl FnOnce(&mut RuleLimits)) {
        self.h.config(|c| f(&mut c.limits));
    }
    fn swap(&mut self) {
        self.h.config(|c| c.breadth_swap = true);
    }
    /// An open position, not expanded.
    fn node(&mut self, white: bool) -> u64 {
        let p = self.h.pos();
        self.h.env.info(p).white_to_move = white;
        p
    }
    /// A synthetic position already expanded (v1 `_node`).
    fn synth(&mut self, white: bool) -> u64 {
        let p = self.node(white);
        self.h.env.info(p).expanded = true;
        p
    }
    /// v1 `_children(parent, names, stm, multipv)`: expanded children on
    /// edges `u0`, `u1`...; `multipv` writes the parent's lines over them.
    fn kids(&mut self, parent: u64, n: usize, white: bool, multipv: bool) -> Vec<u64> {
        let kids: Vec<u64> = (0..n)
            .map(|i| {
                let c = self.synth(white);
                self.h.env.edge(parent, &format!("u{i}"), c);
                c
            })
            .collect();
        if multipv {
            let moves: Vec<String> = (0..n).map(|i| format!("u{i}")).collect();
            self.lines(parent, &moves.iter().map(String::as_str).collect::<Vec<_>>(), 0);
        }
        kids
    }
    /// Legal moves of an unexpanded position: the children exist (as v1's
    /// `expand` would make them) but no edge does until the writer expands.
    fn movegen(&mut self, parent: u64, moves: &[&str]) -> BTreeMap<String, u64> {
        let white = !self.h.env.info(parent).white_to_move;
        let mut out = BTreeMap::new();
        let mut list = Vec::new();
        for m in moves {
            let c = self.node(white);
            out.insert(m.to_string(), c);
            list.push((m.to_string(), c));
        }
        self.legal.insert(parent, list);
        out
    }
    fn start(&mut self) -> (u64, BTreeMap<String, u64>) {
        let root = self.node(true);
        let kids = self.movegen(root, &START);
        (root, kids)
    }
    fn after_e4(&mut self) -> (u64, BTreeMap<String, u64>) {
        let root = self.node(false);
        let kids = self.movegen(root, &AFTER_E4);
        (root, kids)
    }
    /// EXP-1 as the writer does it.
    fn expand(&mut self, p: u64) {
        let info = self.h.env.info(p);
        assert!(!info.expanded && info.status == Status::Unknown, "asked to expand {p} twice");
        info.expanded = true;
        for (m, c) in self.legal.remove(&p).unwrap_or_default() {
            self.h.env.edge(p, &m, c);
        }
        self.expanded.push(p);
    }
    /// v1 `_multipv(*moves)` lines on a position.
    fn lines(&mut self, pos: u64, moves: &[&str], top: i64) {
        let v: Vec<Value> =
            moves.iter().enumerate().map(|(i, m)| json!({"move": m, "eval_cp": top - 10 * i as i64, "mate": null, "pv": [m]})).collect();
        self.h.env.analysis.insert(pos, Value::Array(v));
    }
    /// v1 `_exhaust_ladder(pos, budget)`: a COMPLETED (absorbed) row.
    fn exhaust(&mut self, pos: u64, budget: u64) -> u64 {
        let mut g = self.h.env.info(pos).visits;
        while self.h.q.slot(pos, g).is_some() {
            g += 1;
        }
        let id = self.h.q.max_task_id() + 1;
        let mut t = Task::new(id, pos, g, budget, self.h.now);
        t.state = TState::Completed;
        t.source = Source::User;
        t.completed = Some(self.h.now);
        self.h.q.import_task(t);
        id
    }
    /// v1 `_searched(pos, budget)`: a search that ran, visits + 1.
    fn searched(&mut self, pos: u64, budget: u64) {
        let g = self.h.env.info(pos).visits;
        let id = self.h.q.max_task_id() + 1;
        let mut t = Task::new(id, pos, g, budget, self.h.now);
        t.state = TState::Completed;
        t.source = Source::User;
        t.nodes_searched = budget;
        t.machine = "box0".into();
        t.completed = Some(self.h.now);
        self.h.q.import_task(t);
        let info = self.h.env.info(pos);
        info.visits = g + 1;
        info.nodes_invested = budget;
    }
    /// A request through the door, expanding what the walk asks for.
    fn request_full(&mut self, account: &str, pos: u64, f: impl Fn(&mut RequestReq)) -> (RequestOut, Applied) {
        loop {
            let mut r = RequestReq { now: self.h.now, account: account.into(), pos, ip: "10.0.0.1".into(), ..Default::default() };
            f(&mut r);
            let a = self.h.apply(Input::Request(r));
            match &a.output {
                Output::Request(o) => return (o.clone(), a),
                Output::Expand { positions } => {
                    assert!(a.deltas.is_empty() && a.events.is_empty(), "an expansion answer changed the queue");
                    for p in positions.clone() {
                        self.expand(p);
                    }
                }
                o => panic!("{o:?}"),
            }
        }
    }
    fn request(&mut self, account: &str, pos: u64, f: impl Fn(&mut RequestReq)) -> RequestOut {
        self.request_full(account, pos, f).0
    }
    /// v1 `request_subtree` (the 10B stop of a chooser).
    fn subtree(&mut self, pos: u64, user: &str, route: &str) -> RequestOut {
        let route = route.to_string();
        self.request(user, pos, move |r| {
            r.budget_floor = Some(B10);
            r.route = route.clone();
        })
    }
    /// v1 `_descend(pos)` read without buying (the saturated endings).
    fn preview(&mut self, pos: u64) -> (bool, serde_json::Map<String, Value>) {
        loop {
            match self.h.q.descent_preview(pos, "", &self.h.env) {
                Ok(r) => return r,
                Err(ps) => {
                    for p in ps {
                        self.expand(p);
                    }
                }
            }
        }
    }
    fn live(&self, pos: u64) -> Vec<Task> {
        self.h.q.live_tasks_of(pos).into_iter().cloned().collect()
    }
    fn all_live(&self) -> Vec<Task> {
        self.h.q.tasks().filter(|t| t.state.charged()).cloned().collect()
    }
    /// v1 `_queued_moves(parent)`.
    fn queued_moves(&self, parent: u64) -> Vec<String> {
        let mut v: Vec<String> =
            self.h.env.children(parent).into_iter().filter(|(_, c)| !self.live(*c).is_empty()).map(|(m, _)| m).collect();
        v.sort();
        v
    }
    fn events(&self, a: &Applied, kind: &str) -> usize {
        a.events.iter().filter(|e| e.kind == kind).count()
    }
}

fn n(o: &RequestOut, k: &str) -> u64 {
    o.detail.get(k).and_then(Value::as_u64).unwrap_or_else(|| panic!("no {k} in {:?}", o.detail))
}
fn d(m: &serde_json::Map<String, Value>, k: &str) -> Value {
    m.get(k).cloned().unwrap_or(Value::Null)
}

// ---------------------------------------------------------------- constants

/// test_frontier.py::AndNodeExpansionTests::test_declared_caps_match_the_approved_design
/// test_frontier.py::DescentTests::test_declared_descent_guard_matches_the_approved_design
/// test_subtree_request.py::NumbersTests::test_the_request_spends_the_old_top_rung_in_128m_searches
#[test]
fn declared_constants() {
    assert_eq!((FRONTIER_OR_WIDTH, FRONTIER_AND_CAP, FRONTIER_CLICK_CAP), (3, 64, 64));
    assert_eq!(FRONTIER_DESCENT_MAX_PLIES, 32);
    assert_eq!(SUBTREE_REQUEST_NODES, 10_000_000_000);
    assert_eq!(SUBTREE_SEARCH_NODES, REQUEST_BUDGET_LADDER[0]);
    assert_eq!(SUBTREE_TASK_CAP, 78);
    const { assert!(SUBTREE_TASK_CAP * SUBTREE_SEARCH_NODES <= SUBTREE_REQUEST_NODES) };
    const { assert!((SUBTREE_TASK_CAP + 1) * SUBTREE_SEARCH_NODES > SUBTREE_REQUEST_NODES) };
    assert_eq!(RuleLimits::default(), QueueConfig::default().limits);
}

// ---------------------------------------------------------------- the ladder's end

/// test_frontier.py::LadderExhaustionTests::test_exhausted_ladder_no_longer_requeues_the_parent
/// tests.py::RequestTests::test_reanalysis_uses_128m_512m_2b_staircase (past the top rung: 'expanded', no generation 3)
/// test_multi_request.py::SpentLadderTests::test_its_own_button_still_buys_the_searches_below
#[test]
fn exhausted_ladder_no_longer_requeues_the_parent() {
    let mut t = T::new();
    let (root, _) = t.start();
    let spent = t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert_eq!(o.status, "expanded");
    assert!(n(&o, "searches_queued") > 1);
    assert_eq!(t.h.q.tasks().filter(|x| x.pos == root).map(|x| x.id).collect::<Vec<_>>(), vec![spent]);
    assert_eq!(t.expanded, vec![root]);
}

// ---------------------------------------------------------------- breadth swap (Q-7.6)

/// test_frontier.py::BreadthSwapTests::test_a_deep_revisit_request_expands_instead_of_deepening
/// test_notifications.py::NotificationCreationTests::test_an_expansion_notifies_through_each_child_it_bought (child tasks carry requested_by)
#[test]
fn a_deep_revisit_request_expands_instead_of_deepening() {
    let mut t = T::new();
    t.swap();
    let (root, _) = t.start();
    t.exhaust(root, B512);
    let i = t.h.env.info(root);
    i.visits = 2;
    i.eval_cp = Some(30);
    let (o, a) = t.request_full("wolfram", root, |_| {});
    assert_eq!(o.status, "expanded");
    assert_eq!(t.h.q.tasks().filter(|x| x.pos == root).count(), 1);
    let kids: Vec<Task> = t.all_live();
    assert!(!kids.is_empty());
    for k in &kids {
        assert_eq!((k.budget, k.source, k.requested_by.as_str()), (B128, Source::User, "wolfram"));
    }
    assert_eq!(t.events(&a, "BREADTH_SWAP"), 1);
    let ev = a.events.iter().find(|e| e.kind == "BREADTH_SWAP").unwrap();
    assert_eq!(ev.payload["outcome"], "expanded");
    assert_eq!(ev.payload["key"], json!(root));
    assert_eq!(ev.payload["children_queued"], json!(kids.len()));
}

/// test_frontier.py::BreadthSwapTests::test_the_first_deep_look_is_never_swapped
#[test]
fn the_first_deep_look_is_never_swapped() {
    let mut t = T::new();
    t.swap();
    let (root, _) = t.start();
    t.exhaust(root, B128);
    let i = t.h.env.info(root);
    i.visits = 1;
    i.eval_cp = Some(30);
    let (o, a) = t.request_full("", root, |_| {});
    assert_eq!(o.status, "queued");
    assert_eq!(t.live(root)[0].budget, B512);
    assert_eq!(t.events(&a, "BREADTH_SWAP"), 0);
    assert!(t.expanded.is_empty() && t.h.env.children(root).is_empty());
}

/// test_frontier.py::BreadthSwapTests::test_the_seeding_pass_is_never_swapped
/// test_frontier.py::UnchangedLadderTests::test_fresh_request_keeps_the_classic_single_task (no edges)
#[test]
fn the_seeding_pass_is_never_swapped() {
    let mut t = T::new();
    t.swap();
    let (root, _) = t.start();
    assert_eq!(t.request("", root, |_| {}).status, "queued");
    assert_eq!(t.live(root)[0].budget, B128);
    assert!(t.h.env.children(root).is_empty());
}

/// test_frontier.py::BreadthSwapTests::test_a_mate_band_node_still_buys_depth
#[test]
fn a_mate_band_node_still_buys_depth() {
    let mut t = T::new();
    t.swap();
    let (root, _) = t.start();
    t.exhaust(root, B128);
    let i = t.h.env.info(root);
    i.visits = 1;
    i.eval_cp = Some(MATE_BAND + 50);
    let (o, a) = t.request_full("", root, |_| {});
    assert_eq!(o.status, "queued");
    assert_eq!(t.h.q.tasks().filter(|x| x.pos == root).count(), 2);
    assert_eq!(t.events(&a, "BREADTH_SWAP"), 0);
}

/// test_frontier.py::DescentRequestApiTests::test_a_saturated_click_still_leaves_one_receipt
#[test]
fn a_saturated_click_still_leaves_one_receipt() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| {
        l.frontier_or_width = 1;
        l.frontier_and_cap = 1;
    });
    let line = spent_line(&mut t, 4, true);
    let before = t.h.q.retained_count();
    let (o, a) = t.request_full("", line[0], |_| {});
    assert_eq!(o.status, "saturated");
    assert!(a.deltas.iter().any(|d| matches!(d, Delta::Receipt { key, .. } if *key == format!("req:10.0.0.1:{}", line[0]))));
    assert_eq!(t.h.q.retained_count(), before);
}

// ---------------------------------------------------------------- frontier one ply below (Q-7.1, Q-7.2, Q-7.4)

fn or_root(t: &mut T, moves: &[&str]) -> (u64, BTreeMap<String, u64>) {
    t.swap();
    let (root, kids) = t.start();
    if !moves.is_empty() {
        t.lines(root, moves, 40);
    }
    (root, kids)
}

/// test_frontier.py::OrNodeExpansionTests::test_multipv_order_picks_the_top_k
#[test]
fn multipv_order_picks_the_top_k() {
    let mut t = T::new();
    let (root, _) = or_root(&mut t, &["e2e4", "d2d4", "g1f3", "b1c3"]);
    t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert_eq!(o.status, "expanded");
    assert_eq!(n(&o, "children_queued"), FRONTIER_OR_WIDTH as u64);
    assert_eq!(t.queued_moves(root), ["d2d4", "e2e4", "g1f3"]);
}

/// test_frontier.py::OrNodeExpansionTests::test_children_enter_the_ladder_at_their_own_floor
#[test]
fn children_enter_the_ladder_at_their_own_floor() {
    let mut t = T::new();
    let (root, _) = or_root(&mut t, &["e2e4", "d2d4", "g1f3"]);
    t.exhaust(root, B2);
    t.request("", root, |_| {});
    let tasks = t.all_live();
    assert_eq!(tasks.len(), 3);
    for x in tasks {
        assert_eq!((x.state, x.source, x.budget, x.generation), (TState::Pending, Source::User, B128, 0));
    }
}

/// test_frontier.py::OrNodeExpansionTests::test_solved_children_never_take_a_slot
#[test]
fn solved_children_never_take_a_frontier_slot() {
    let mut t = T::new();
    let (root, kids) = or_root(&mut t, &["e2e4", "d2d4", "g1f3", "b1c3"]);
    t.h.env.close(kids["e2e4"], Status::Draw);
    t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert!(t.live(kids["e2e4"]).is_empty());
    assert_eq!(t.queued_moves(root), ["b1c3", "d2d4", "g1f3"]);
    assert_eq!(n(&o, "children_queued"), 3);
}

/// test_frontier.py::OrNodeExpansionTests::test_child_evals_order_the_expansion_without_multipv
#[test]
fn child_evals_order_the_expansion_without_multipv() {
    let mut t = T::new();
    let (root, kids) = or_root(&mut t, &[]);
    for (m, e) in [("e2e4", 40), ("d2d4", 60), ("g1f3", 10)] {
        t.h.env.info(kids[m]).eval_cp = Some(e);
    }
    t.exhaust(root, B2);
    t.request("", root, |_| {});
    assert_eq!(t.queued_moves(root), ["d2d4", "e2e4", "g1f3"]);
}

/// test_frontier.py::OrNodeExpansionTests::test_no_ordering_at_all_falls_back_to_the_first_legal_moves
#[test]
fn no_ordering_at_all_falls_back_to_the_first_legal_moves() {
    let mut t = T::new();
    let (root, _) = or_root(&mut t, &[]);
    t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert_eq!(n(&o, "children_queued"), FRONTIER_BLIND_WIDTH as u64);
    let mut first: Vec<String> = START[..FRONTIER_BLIND_WIDTH].iter().map(|s| s.to_string()).collect();
    first.sort();
    assert_eq!(t.queued_moves(root), first);
}

/// test_frontier.py::OrNodeExpansionTests::test_multipv_entries_the_movegen_rejects_are_ignored
#[test]
fn multipv_entries_the_movegen_rejects_are_ignored() {
    let mut t = T::new();
    let (root, _) = or_root(&mut t, &["e2e5", "d2d4", "g1f3", "b1c3"]);
    t.exhaust(root, B2);
    t.request("", root, |_| {});
    assert_eq!(t.queued_moves(root), ["b1c3", "d2d4", "g1f3"]);
}

/// test_frontier.py::AndNodeExpansionTests::test_every_legal_reply_is_queued
#[test]
fn every_legal_reply_is_queued() {
    let mut t = T::new();
    t.swap();
    let (root, _) = t.after_e4();
    t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert_eq!(o.status, "expanded");
    assert_eq!(n(&o, "children_queued"), AFTER_E4.len() as u64);
    let mut all: Vec<String> = AFTER_E4.iter().map(|s| s.to_string()).collect();
    all.sort();
    assert_eq!(t.queued_moves(root), all);
}

/// test_frontier.py::AndNodeExpansionTests::test_cap_bounds_a_wide_and_node
#[test]
fn cap_bounds_a_wide_and_node() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| l.frontier_and_cap = 5);
    let (root, _) = t.after_e4();
    t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert_eq!(n(&o, "children_queued"), 5);
    assert_eq!(t.queued_moves(root).len(), 5);
}

/// test_frontier.py::AndNodeExpansionTests::test_no_click_can_exceed_the_hard_task_cap
#[test]
fn no_click_can_exceed_the_hard_task_cap() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| {
        l.frontier_and_cap = 1000;
        l.frontier_click_cap = 4;
    });
    let (root, _) = t.after_e4();
    t.exhaust(root, B2);
    assert_eq!(n(&t.request("", root, |_| {}), "children_queued"), 4);
}

/// test_frontier.py::PartialExhaustionTests::test_child_with_a_spent_ladder_is_counted_not_recursed
#[test]
fn child_with_a_spent_ladder_is_counted_not_recursed() {
    let mut t = T::new();
    let (root, kids) = or_root(&mut t, &["e2e4", "d2d4", "g1f3"]);
    let deep = kids["e2e4"];
    t.movegen(deep, &AFTER_E4);
    let spent = t.exhaust(deep, B2);
    t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert_eq!((n(&o, "children_exhausted"), n(&o, "children_queued"), n(&o, "descent_plies")), (1, 2, 0));
    assert_eq!(t.queued_moves(root), ["d2d4", "g1f3"]);
    assert!(t.h.env.children(deep).is_empty());
    assert_eq!(t.h.q.tasks().filter(|x| x.pos == deep).map(|x| x.id).collect::<Vec<_>>(), vec![spent]);
}

/// test_frontier.py::PartialExhaustionTests::test_a_child_already_queued_is_reported_as_covered
#[test]
fn a_child_already_queued_is_reported_as_covered() {
    let mut t = T::new();
    let (root, kids) = or_root(&mut t, &["e2e4", "d2d4", "g1f3"]);
    let child = kids["e2e4"];
    let id = t.h.q.max_task_id() + 1;
    t.h.q.import_task(Task::new(id, child, 0, B128, t.h.now));
    t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert_eq!(n(&o, "children_queued"), 3);
    assert_eq!(t.h.t(id).source, Source::User);
}

// ---------------------------------------------------------------- descent (Q-7.5)

/// v1 `_spent_line(*moves)`: `k` spent nodes, each naming its one heir in
/// its lines (with two siblings it does not name), and the unspent tail.
/// `cycle`: the last node's heir is the first node.
fn spent_line(t: &mut T, k: usize, cycle: bool) -> Vec<u64> {
    let mut nodes = vec![t.node(true)];
    for i in 0..k {
        let cur = nodes[i];
        let heir = if cycle && i == k - 1 { nodes[0] } else { t.node(i % 2 == 1) };
        let s1 = t.node(i % 2 == 1);
        let s2 = t.node(i % 2 == 1);
        t.legal.insert(cur, vec![("l".into(), heir), ("x1".into(), s1), ("x2".into(), s2)]);
        t.expand(cur);
        t.lines(cur, &["l"], 0);
        t.exhaust(cur, B2);
        if !(cycle && i == k - 1) {
            nodes.push(heir);
        }
    }
    if cycle {
        nodes.push(nodes[0]);
    }
    nodes
}

fn eval_children(t: &mut T, kids: &BTreeMap<String, u64>, evals: &[(&str, i32)]) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for (m, e) in evals {
        let c = kids[*m];
        t.h.env.info(c).eval_cp = Some(*e);
        t.exhaust(c, B2);
        out.insert(m.to_string(), c);
    }
    out
}

/// test_frontier.py::DescentTests::test_or_node_follows_the_best_eval
#[test]
fn or_node_follows_the_best_eval() {
    let mut t = T::new();
    t.swap();
    let (root, kids) = t.start();
    let c = eval_children(&mut t, &kids, &[("e2e4", 50), ("d2d4", 30), ("g1f3", 10)]);
    t.movegen(c["e2e4"], &AFTER_E4);
    t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert_eq!(o.status, "expanded");
    assert_eq!(n(&o, "descent_plies"), 1);
    assert_eq!(n(&o, "descent_key"), c["e2e4"]);
    assert!(t.h.env.children(c["e2e4"]).iter().any(|(_, g)| t.live(*g).iter().any(|x| x.state == TState::Pending)));
}

/// test_frontier.py::DescentTests::test_and_node_follows_the_defender_s_hardest_reply
#[test]
fn and_node_follows_the_defenders_hardest_reply() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| l.frontier_and_cap = 3);
    let (root, kids) = t.after_e4();
    let c = eval_children(&mut t, &kids, &[("c7c5", -30), ("g8f6", 10), ("e7e5", 50)]);
    t.movegen(c["c7c5"], &START);
    t.exhaust(root, B2);
    assert_eq!(n(&t.request("", root, |_| {}), "descent_key"), c["c7c5"]);
}

/// test_frontier.py::DescentTests::test_a_solved_reply_is_never_followed_however_good
#[test]
fn a_solved_reply_is_never_followed_however_good() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| l.frontier_and_cap = 3);
    let (root, kids) = t.after_e4();
    let c = eval_children(&mut t, &kids, &[("b8c6", -900), ("c7c5", -30), ("g8f6", 10), ("e7e5", 50)]);
    t.h.env.close(c["b8c6"], Status::WhiteWin);
    t.movegen(c["c7c5"], &START);
    t.exhaust(root, B2);
    assert_eq!(n(&t.request("", root, |_| {}), "descent_key"), c["c7c5"]);
    assert!(t.h.env.children(c["b8c6"]).is_empty());
}

/// test_frontier.py::DescentTests::test_the_descent_keeps_going_while_the_line_is_spent
/// test_frontier.py::DescentTests::test_the_way_down_queues_nothing_above_where_it_stops
#[test]
fn the_descent_keeps_going_while_the_line_is_spent() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| {
        l.frontier_or_width = 1;
        l.frontier_and_cap = 1;
    });
    let nodes = spent_line(&mut t, 3, false);
    let o = t.request("", nodes[0], |_| {});
    assert_eq!(o.status, "expanded");
    assert_eq!((n(&o, "descent_plies"), n(&o, "descent_key"), n(&o, "children_exhausted")), (2, nodes[2], 2));
    assert!(t.live(nodes[3]).iter().any(|x| x.state == TState::Pending));
    for node in &nodes[..3] {
        assert!(t.live(*node).is_empty());
    }
}

/// test_frontier.py::DescentTests::test_a_transposition_cycle_cannot_loop_forever
#[test]
fn a_transposition_cycle_cannot_loop_forever() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| {
        l.frontier_or_width = 1;
        l.frontier_and_cap = 1;
    });
    let nodes = spent_line(&mut t, 4, true);
    assert_eq!(nodes[4], nodes[0]);
    let (expands, detail) = t.preview(nodes[0]);
    assert!(!expands);
    assert_eq!((d(&detail, "descent_stop"), d(&detail, "descent_plies")), (json!("no-candidate"), json!(3)));
}

/// test_frontier.py::DescentTests::test_the_ply_guard_stops_a_long_spent_line
#[test]
fn the_ply_guard_stops_a_long_spent_line() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| {
        l.frontier_or_width = 1;
        l.frontier_and_cap = 1;
        l.descent_max_plies = 2;
    });
    let nodes = spent_line(&mut t, 4, false);
    let (expands, detail) = t.preview(nodes[0]);
    assert!(!expands);
    assert_eq!((d(&detail, "descent_stop"), d(&detail, "descent_plies")), (json!("depth-guard"), json!(2)));
    // Through the door: saturated, and nothing bought anywhere.
    assert_eq!(t.request("", nodes[0], |_| {}).status, "saturated");
    assert!(t.all_live().is_empty());
}

/// test_frontier.py::DescentTests::test_a_fully_solved_level_saturates_without_descending
#[test]
fn a_fully_solved_level_saturates_without_descending() {
    let mut t = T::new();
    t.swap();
    let (root, kids) = t.start();
    for c in kids.values() {
        t.h.env.close(*c, Status::Draw);
    }
    t.exhaust(root, B2);
    let (expands, detail) = t.preview(root);
    assert!(!expands);
    assert_eq!((d(&detail, "descent_plies"), d(&detail, "children_considered")), (json!(0), json!(0)));
    assert_eq!(t.request("", root, |_| {}).status, "saturated");
    assert!(t.all_live().is_empty());
}

/// test_frontier.py::DescentTests::test_one_descending_click_still_respects_the_task_budget
#[test]
fn one_descending_click_still_respects_the_task_budget() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| l.frontier_click_cap = 5);
    let (root, kids) = t.start();
    let c = eval_children(&mut t, &kids, &[("e2e4", 50), ("d2d4", 30), ("g1f3", 10)]);
    t.movegen(c["e2e4"], &AFTER_E4);
    t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert_eq!((n(&o, "descent_plies"), n(&o, "descent_key"), n(&o, "children_queued")), (1, c["e2e4"], 5));
    assert_eq!(t.all_live().len(), 5);
}

/// test_frontier.py::DescentTests::test_a_spent_budget_saturates_before_touching_anything
#[test]
fn a_spent_budget_saturates_before_touching_anything() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| l.frontier_click_cap = 0);
    let (root, _) = t.start();
    t.exhaust(root, B2);
    let (expands, detail) = t.preview(root);
    assert!(!expands);
    assert_eq!(d(&detail, "descent_stop"), json!("budget-spent"));
    assert!(t.h.env.children(root).is_empty() && t.expanded.is_empty());
}

/// Routes extend along the descent (`walked_route`) and onto the children
/// bought (Q-7.4 `child_route`).
#[test]
fn the_descent_extends_the_route() {
    let mut t = T::new();
    t.swap();
    t.limits(|l| {
        l.frontier_or_width = 1;
        l.frontier_and_cap = 1;
    });
    let nodes = spent_line(&mut t, 2, false);
    t.movegen(nodes[2], &["z9z9"]);
    t.request("bob", nodes[0], |r| r.route = "e2e4".into());
    let task = &t.live(nodes[2])[0];
    assert_eq!((task.route.as_str(), task.requested_by.as_str()), ("e2e4,l,l", "bob"));
}

// ---------------------------------------------------------------- the door (expansion and subtree)

/// test_frontier.py::ExpansionRequestApiTests::test_expansion_reports_its_counters
#[test]
fn expansion_reports_its_counters() {
    let mut t = T::new();
    let (root, _) = or_root(&mut t, &["e2e4", "d2d4", "g1f3"]);
    t.exhaust(root, B2);
    let o = t.request("", root, |_| {});
    assert_eq!(o.status, "expanded");
    assert_eq!(
        (n(&o, "children_queued"), n(&o, "children_considered"), n(&o, "children_solved"), n(&o, "children_exhausted")),
        (3, 3, 0, 0)
    );
}

/// test_frontier.py::ExpansionRequestApiTests::test_one_click_is_one_expansion_event
/// test_frontier.py::ExpansionRequestApiTests::test_an_expanded_child_is_immediately_leasable
/// test_subtree_request.py::PlainButtonTests::test_a_double_click_does_not_buy_twice
#[test]
fn one_click_is_one_expansion_event() {
    let mut t = T::new();
    let (root, kids) = t.start();
    t.lines(root, &["e2e4", "d2d4", "g1f3"], 40);
    t.exhaust(root, B2);
    let first = t.request("", root, |_| {});
    let second = t.request("", root, |_| {});
    assert_eq!(first.status, "expanded");
    assert_eq!(second.status, "already-requested");
    assert_eq!(t.all_live().len(), 3);
    let leased = t.h.lease("w", "m1").unwrap();
    assert_eq!(t.h.t(leased).budget, B128);
    assert!(kids.values().any(|c| *c == t.h.t(leased).pos));
}

/// test_frontier.py::ExpansionRequestApiTests::test_a_different_visitor_is_not_deduplicated
#[test]
fn a_different_visitor_is_not_deduplicated() {
    let mut t = T::new();
    let (root, _) = t.start();
    t.lines(root, &["e2e4", "d2d4", "g1f3"], 40);
    t.exhaust(root, B2);
    t.request("", root, |_| {});
    let (o, a) = t.request_full("", root, |r| r.ip = "203.0.113.7".into());
    assert_eq!(o.status, "expanded");
    assert!(a.deltas.iter().any(|d| matches!(d, Delta::Receipt { key, .. } if key.starts_with("req:203.0.113.7:"))));
}

/// test_subtree_request.py::PlainButtonTests::test_the_click_after_2b_buys_the_searches_below
/// test_subtree_request.py::PlainButtonTests::test_the_click_leaves_its_receipt_off_the_public_feed (the event)
#[test]
fn the_click_after_2b_buys_the_searches_below() {
    let mut t = T::new();
    let (root, kids) = t.start();
    t.h.env.info(root).eval_cp = Some(30);
    t.lines(root, &["e2e4", "d2d4", "g1f3"], 30);
    t.searched(root, B2);
    let (o, a) = t.request_full("", root, |_| {});
    assert_eq!(o.status, "expanded");
    assert_eq!(o.detail["subtree"], json!(true));
    assert_eq!((n(&o, "searches_queued"), n(&o, "subtree_plies")), (3, 1));
    assert_eq!(t.queued_moves(root), ["d2d4", "e2e4", "g1f3"]);
    assert!(t.live(root).is_empty());
    for x in t.all_live() {
        assert_eq!((x.source, x.budget, x.requested_by.as_str()), (Source::User, B128, ""));
    }
    let ev: Vec<&Event> = a.events.iter().filter(|e| e.kind == SUBTREE_EVENT).collect();
    assert_eq!(ev.len(), 1);
    assert_eq!((ev[0].payload["key"].clone(), ev[0].payload["queued"].clone()), (json!(root), json!(3)));
    assert!(a.deltas.iter().any(|d| matches!(d, Delta::Receipt { key, .. } if *key == format!("req:10.0.0.1:{root}"))));
    let _ = kids;
}

/// test_subtree_request.py::PlainButtonTests::test_nor_when_the_searches_sit_further_down
#[test]
fn nor_when_the_searches_sit_further_down() {
    let mut t = T::new();
    let (root, kids) = t.start();
    t.h.env.info(root).eval_cp = Some(30);
    t.lines(root, &["e2e4", "d2d4", "g1f3"], 30);
    t.searched(root, B2);
    t.expand(root);
    for m in ["e2e4", "d2d4", "g1f3"] {
        t.searched(kids[m], B128);
        t.movegen(kids[m], &AFTER_E4);
    }
    let first = t.request("", root, |_| {});
    let bought = t.all_live().len() as u64;
    let second = t.request("", root, |_| {});
    assert_eq!((first.status.as_str(), n(&first, "subtree_plies"), n(&first, "searches_queued")), ("expanded", 2, bought));
    assert!(bought > 3);
    assert_eq!((second.status.as_str(), n(&second, "searches_queued"), n(&second, "searches_waiting")), ("expanded", 0, bought));
    assert_eq!(t.all_live().len() as u64, bought);
}

/// test_subtree_request.py::PlainButtonTests::test_nothing_left_to_buy_is_said_and_still_leaves_one_receipt
#[test]
fn nothing_left_to_buy_still_leaves_one_receipt() {
    let mut t = T::new();
    let (root, kids) = t.start();
    t.h.env.info(root).eval_cp = Some(30);
    t.searched(root, B2);
    for c in kids.values() {
        t.h.env.close(*c, Status::Draw);
    }
    let (o, a) = t.request_full("", root, |_| {});
    assert_eq!((o.status.as_str(), n(&o, "searches_queued")), ("saturated", 0));
    assert!(t.all_live().is_empty());
    assert!(a.deltas.iter().any(|d| matches!(d, Delta::Receipt { .. })));
}

/// test_subtree_request.py::SliderTests::test_a_chooser_buys_the_searches_below_without_the_ladder
/// test_subtree_request.py::SliderTests::test_a_repeated_last_stop_does_not_buy_twice
/// test_subtree_request.py::ApiTests::test_the_old_top_value_buys_the_searches_below (`task` null)
#[test]
fn a_chooser_buys_the_searches_below_without_the_ladder() {
    let mut t = T::new();
    let (root, _) = t.start();
    let o = t.subtree(root, "wolfram", "");
    assert_eq!((o.status.as_str(), n(&o, "searches_queued")), ("expanded", FRONTIER_BLIND_WIDTH as u64));
    assert!(t.live(root).is_empty());
    assert_eq!(o.detail["task"], Value::Null);
    for x in t.all_live() {
        assert_eq!((x.requested_by.as_str(), x.budget), ("wolfram", B128));
    }
    let again = t.subtree(root, "wolfram", "");
    assert_eq!((n(&again, "searches_queued"), n(&again, "searches_waiting")), (0, FRONTIER_BLIND_WIDTH as u64));
    assert_eq!(t.all_live().len(), FRONTIER_BLIND_WIDTH);
}

/// v1 raises `ValueError` for the subtree stop with `only_if_missing`
/// (`test_subtree_request.py::ApiTests::test_the_ingest_door_will_not_mix_the_two_either`): nothing written.
#[test]
fn the_subtree_stop_does_not_mix_with_only_if_missing() {
    let mut t = T::new();
    let (root, _) = t.start();
    let (o, a) = t.request_full("torom", root, |r| {
        r.budget_floor = Some(B10);
        r.one_search = true;
    });
    assert_eq!(o.status, "refused");
    assert!(a.deltas.is_empty());
}

// ---------------------------------------------------------------- subtree walk shape (Q-7.7..Q-7.9)

fn wroot(t: &mut T, eval: Option<i32>) -> u64 {
    let r = t.synth(true);
    t.h.env.info(r).eval_cp = eval;
    r
}

/// test_subtree_request.py::WalkShapeTests::test_white_ahead_and_to_move_takes_its_best_three
#[test]
fn white_ahead_and_to_move_takes_its_best_three() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let kids = t.kids(root, 5, false, true);
    let o = t.subtree(root, "", "");
    assert_eq!((o.status.as_str(), n(&o, "searches_queued")), ("expanded", 3));
    let mut live: Vec<u64> = t.all_live().iter().map(|x| x.pos).collect();
    live.sort();
    assert_eq!(live, kids[..3].to_vec());
}

/// test_subtree_request.py::WalkShapeTests::test_black_ahead_makes_white_the_defender
/// test_subtree_request.py::WalkShapeTests::test_the_backed_value_decides_before_the_own_eval
/// test_subtree_request.py::WalkShapeTests::test_a_level_value_keeps_white_as_the_attacker
#[test]
fn the_attacker_is_the_side_the_value_favours() {
    for (eval, backed, want) in [(Some(-40), None, 5), (Some(40), Some(-40), 5), (Some(0), None, 3)] {
        let mut t = T::new();
        let root = wroot(&mut t, eval);
        t.h.env.info(root).backed_eval = backed;
        t.kids(root, 5, false, true);
        assert_eq!(n(&t.subtree(root, "", ""), "searches_queued"), want, "{eval:?} {backed:?}");
    }
    assert!(subtree_attacker_white(&PosInfo::default()));
}

/// test_subtree_request.py::WalkShapeTests::test_the_attacker_holds_for_the_whole_walk
#[test]
fn the_attacker_holds_for_the_whole_walk() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(-40));
    let lr = t.kids(root, 2, false, false);
    let mut fourth = Vec::new();
    for p in &lr {
        t.searched(*p, B128);
        let k = t.kids(*p, 4, true, true);
        fourth.push(k[3]);
    }
    let o = t.subtree(root, "", "");
    assert_eq!((n(&o, "searches_queued"), n(&o, "subtree_plies")), (6, 2));
    for f in fourth {
        assert!(t.live(f).is_empty());
    }
}

/// test_subtree_request.py::WalkShapeTests::test_solved_children_never_take_a_slot
#[test]
fn solved_children_never_take_a_subtree_slot() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let kids = t.kids(root, 4, false, true);
    t.h.env.close(kids[0], Status::WhiteWin);
    let o = t.subtree(root, "", "");
    assert!(t.h.q.tasks().all(|x| x.pos != kids[0]));
    let mut live: Vec<u64> = t.all_live().iter().map(|x| x.pos).collect();
    live.sort();
    assert_eq!(live, kids[1..].to_vec());
    assert_eq!(n(&o, "searches_queued"), 3);
}

/// test_subtree_request.py::WalkShapeTests::test_a_searched_position_is_walked_through_not_bought_again
#[test]
fn a_searched_position_is_walked_through_not_bought_again() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let middle = t.kids(root, 1, false, true)[0];
    t.searched(middle, B128);
    let leaves = t.kids(middle, 2, true, false);
    let o = t.subtree(root, "", "");
    assert!(t.live(middle).is_empty());
    let mut live: Vec<u64> = t.all_live().iter().map(|x| x.pos).collect();
    live.sort();
    assert_eq!(live, leaves);
    assert_eq!((n(&o, "positions_searched"), n(&o, "subtree_plies")), (1, 2));
}

/// test_subtree_request.py::WalkShapeTests::test_a_rung_bought_but_never_searched_is_not_a_search
#[test]
fn a_rung_bought_but_never_searched_is_not_a_search() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let kid = t.kids(root, 1, false, true)[0];
    t.exhaust(kid, B128);
    let o = t.subtree(root, "", "");
    assert_eq!(n(&o, "searches_queued"), 1);
    assert_eq!(t.live(kid)[0].budget, B128);
}

/// test_subtree_request.py::WalkShapeTests::test_a_position_in_flight_is_not_walked_through
#[test]
fn a_position_in_flight_is_not_walked_through() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let kid = t.kids(root, 1, false, true)[0];
    t.kids(kid, 2, true, false);
    t.h.row(B128, |x| {
        x.pos = kid;
        x.source = Source::User;
        x.requested_by = "wolfram".into();
        x.state = TState::Leased;
        x.machine = "box1".into();
        x.leased_at = Some(T0);
        x.attempts = 1;
    });
    let o = t.subtree(root, "wolfram", "");
    assert_eq!((n(&o, "searches_waiting"), n(&o, "searches_queued")), (1, 0));
    assert_eq!(t.all_live().len(), 1);
}

/// test_subtree_request.py::WalkShapeTests::test_the_route_follows_the_path
/// test_subtree_request.py::WalkShapeTests::test_without_a_route_there_is_none_to_extend
#[test]
fn the_route_follows_the_path() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let middle = t.kids(root, 1, false, true)[0];
    t.searched(middle, B128);
    let leaf = t.kids(middle, 1, true, false)[0];
    t.subtree(root, "wolfram", "e2e4,e7e5");
    let task = &t.live(leaf)[0];
    assert_eq!((task.route.as_str(), task.requested_by.as_str()), ("e2e4,e7e5,u0,u0", "wolfram"));

    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let kid = t.kids(root, 1, false, true)[0];
    t.subtree(root, "", "");
    assert_eq!(t.live(kid)[0].route, "");
}

// ---------------------------------------------------------------- subtree bounds (Q-7.10)

/// test_subtree_request.py::WalkBoundTests::test_no_search_is_bought_above_128m
#[test]
fn no_search_is_bought_above_128m() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let k = t.kids(root, 3, false, true);
    t.exhaust(k[0], B2);
    t.h.env.info(k[1]).visits = 4;
    t.h.env.info(k[2]).eval_cp = Some(MATE_BAND + 100);
    let o = t.subtree(root, "", "");
    assert_eq!(n(&o, "searches_queued"), 3);
    assert!(t.all_live().iter().all(|x| x.budget == B128));
}

/// test_subtree_request.py::WalkBoundTests::test_one_click_buys_78_at_most
#[test]
fn one_click_buys_78_at_most() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let lines = t.kids(root, 3, false, true);
    for l in &lines {
        t.searched(*l, B128);
        t.kids(*l, 30, true, false);
    }
    let o = t.subtree(root, "", "");
    assert_eq!((n(&o, "searches_queued"), n(&o, "subtree_plies")), (78, 2));
    assert_eq!(o.detail["subtree_stop"], "cap");
    assert_eq!(t.all_live().len(), 78);
    for (l, want) in lines.iter().zip([30, 30, 18]) {
        let under = t.h.env.children(*l).iter().filter(|(_, c)| !t.live(*c).is_empty()).count();
        assert_eq!(under, want);
    }
}

/// test_subtree_request.py::WalkBoundTests::test_the_best_line_gets_its_searches_when_the_cap_cuts
#[test]
fn the_best_line_gets_its_searches_when_the_cap_cuts() {
    let mut t = T::new();
    t.limits(|l| l.subtree_task_cap = 5);
    let root = wroot(&mut t, Some(40));
    let lines = t.kids(root, 3, false, false);
    t.lines(root, &["u2", "u1", "u0"], 60);
    let mut replies = Vec::new();
    for l in &lines {
        t.searched(*l, B128);
        replies.push(t.kids(*l, 4, true, false));
    }
    t.subtree(root, "", "");
    let mut bought: Vec<u64> = t.all_live().iter().map(|x| x.pos).collect();
    bought.sort();
    let mut want = replies[2].clone();
    want.push(replies[1][0]);
    want.sort();
    assert_eq!(bought, want);
}

/// test_subtree_request.py::WalkBoundTests::test_the_ply_guard_stops_a_long_searched_line
#[test]
fn the_ply_guard_stops_a_long_searched_line() {
    let mut t = T::new();
    t.limits(|l| l.descent_max_plies = 2);
    let root = wroot(&mut t, Some(40));
    let (mut node, mut white) = (root, false);
    for _ in 0..4 {
        node = t.kids(node, 1, white, true)[0];
        t.searched(node, B128);
        white = !white;
    }
    let o = t.subtree(root, "", "");
    assert_eq!((o.status.as_str(), o.detail["subtree_stop"].clone()), ("saturated", json!("depth-guard")));
    assert!(t.all_live().is_empty());
}

/// test_subtree_request.py::WalkBoundTests::test_the_rows_one_click_reads_are_bounded
#[test]
fn the_rows_one_click_reads_are_bounded() {
    let mut t = T::new();
    t.limits(|l| {
        l.subtree_chunk = 1;
        l.subtree_scan_cap = 3;
    });
    let root = wroot(&mut t, Some(40));
    for l in t.kids(root, 3, false, true) {
        t.searched(l, B128);
        t.kids(l, 2, true, false);
    }
    let o = t.subtree(root, "", "");
    assert_eq!(o.status, "saturated");
    assert_eq!((o.detail["subtree_stop"].clone(), n(&o, "positions_scanned")), (json!("scan-limit"), 3));
    assert!(t.all_live().is_empty());
}

/// Unexpanded parents of the walk are expanded by the writer, chunk by
/// chunk in walk order, and the re-applied input finishes the walk (v1
/// `_subtree_parents` expands them inside the walk).
#[test]
fn the_walk_asks_the_writer_to_expand_its_parents() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let lines = t.kids(root, 2, false, true);
    for l in &lines {
        t.searched(*l, B128);
        t.h.env.info(*l).expanded = false;
        t.movegen(*l, &["a1a1", "b1b1"]);
    }
    let o = t.subtree(root, "", "");
    assert_eq!(n(&o, "searches_queued"), 4);
    assert_eq!(t.expanded, lines);
}

// ---------------------------------------------------------------- transpositions

/// test_subtree_request.py::TranspositionTests::test_a_transposition_is_asked_about_once
#[test]
fn a_transposition_is_asked_about_once() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let lr = t.kids(root, 2, false, true);
    let shared = t.synth(true);
    for p in &lr {
        t.searched(*p, B128);
        t.h.env.edge(*p, "s0", shared);
        let own = t.synth(true);
        t.h.env.edge(*p, "s1", own);
    }
    let o = t.subtree(root, "", "a1a2");
    assert_eq!(n(&o, "searches_queued"), 3);
    assert_eq!(t.live(shared).len(), 1);
    assert_eq!(t.live(shared)[0].route, "a1a2,u0,s0");
}

/// test_subtree_request.py::TranspositionTests::test_a_cycle_back_to_the_root_ends_the_walk
#[test]
fn a_cycle_back_to_the_root_ends_the_walk() {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let knight = t.kids(root, 1, false, true)[0];
    let back = t.kids(knight, 1, true, true)[0];
    let again = t.kids(back, 1, false, true)[0];
    t.h.env.edge(again, "u0", root);
    t.lines(again, &["u0"], 0);
    for p in [knight, back, again] {
        t.searched(p, B128);
    }
    let o = t.subtree(root, "", "");
    assert_eq!(o.status, "saturated");
    assert_eq!((o.detail["subtree_stop"].clone(), n(&o, "positions_searched")), (json!("exhausted"), 3));
    assert!(t.all_live().is_empty());
}

// ---------------------------------------------------------------- whose search (Q-7.9)

fn whose_setup() -> (T, u64, Vec<u64>) {
    let mut t = T::new();
    let root = wroot(&mut t, Some(40));
    let kids = t.kids(root, 3, false, true);
    (t, root, kids)
}

fn on(t: &mut T, pos: u64, f: impl FnOnce(&mut Task)) -> u64 {
    t.h.row(B128, |x| {
        x.pos = pos;
        f(x);
    })
}

/// test_subtree_request.py::WhoseSearchTests::test_somebody_elses_request_is_left_to_them
#[test]
fn somebody_elses_request_is_left_to_them() {
    let (mut t, root, kids) = whose_setup();
    let theirs = on(&mut t, kids[0], |x| {
        x.source = Source::User;
        x.requested_by = "eclipsia".into();
    });
    let o = t.subtree(root, "wolfram", "");
    assert_eq!((n(&o, "positions_others"), n(&o, "searches_queued")), (1, 2));
    assert_eq!((t.h.t(theirs).requested_by.as_str(), t.h.t(theirs).also.len()), ("eclipsia", 0));
}

/// test_subtree_request.py::WhoseSearchTests::test_server_work_is_promoted_and_counts_as_bought
#[test]
fn server_work_is_promoted_and_counts_as_bought() {
    let (mut t, root, kids) = whose_setup();
    let picked = on(&mut t, kids[0], |_| {});
    let o = t.subtree(root, "wolfram", "");
    assert_eq!(n(&o, "searches_queued"), 3);
    assert_eq!((t.h.t(picked).source, t.h.t(picked).requested_by.as_str()), (Source::User, "wolfram"));
    assert_eq!(t.h.q.tasks().filter(|x| x.pos == kids[0]).count(), 1);
}

/// test_subtree_request.py::WhoseSearchTests::test_a_request_this_account_backs_is_its_own
#[test]
fn a_request_this_account_backs_is_its_own() {
    let (mut t, root, kids) = whose_setup();
    on(&mut t, kids[0], |x| {
        x.source = Source::User;
        x.requested_by = "eclipsia".into();
        x.also = vec!["wolfram".into()];
    });
    let o = t.subtree(root, "wolfram", "");
    assert_eq!((n(&o, "searches_waiting"), n(&o, "searches_queued")), (1, 2));
}

/// test_subtree_request.py::WhoseSearchTests::test_anonymous_clicks_share_the_anonymous_name
/// test_subtree_request.py::WhoseSearchTests::test_a_named_click_leaves_the_anonymous_searches_alone
#[test]
fn anonymous_clicks_share_the_anonymous_name() {
    let (mut t, root, _) = whose_setup();
    t.subtree(root, "", "");
    let again = t.subtree(root, "", "");
    assert_eq!((again.status.as_str(), n(&again, "searches_waiting"), n(&again, "searches_queued")), ("expanded", 3, 0));
    let named = t.subtree(root, "wolfram", "");
    assert_eq!((named.status.as_str(), n(&named, "positions_others")), ("saturated", 3));
    assert_eq!(t.all_live().len(), 3);
}

/// A normal click lifts the background mark of the searches it counts as
/// its own (Q-7.10, PR #331; any author's row on that position).
#[test]
fn a_normal_click_lifts_its_own_background_searches() {
    let (mut t, root, kids) = whose_setup();
    let mine = on(&mut t, kids[0], |x| {
        x.source = Source::User;
        x.requested_by = "wolfram".into();
        x.background = true;
    });
    let o = t.request("wolfram", root, |r| {
        r.budget_floor = Some(B10);
        r.background = true;
    });
    assert_eq!(n(&o, "searches_waiting"), 1);
    assert!(t.h.t(mine).background);
    t.subtree(root, "wolfram", "");
    assert!(!t.h.t(mine).background);
}

/// test_subtree_request.py::WhoseSearchTests::test_a_closed_position_buys_nothing
#[test]
fn a_closed_root_buys_nothing() {
    let (mut t, root, _) = whose_setup();
    t.h.env.close(root, Status::Draw);
    assert_eq!(t.subtree(root, "", "").status, "already-solved");
    assert!(t.all_live().is_empty());
}

// ---------------------------------------------------------------- landing arms (Q-7.11, Q-7.12)

fn uncertain_parent(t: &mut T) -> (u64, BTreeMap<String, u64>) {
    let (root, kids) = t.start();
    t.expand(root);
    let i = t.h.env.info(root);
    i.eval_cp = Some(100);
    i.backed_eval = Some(400);
    (root, kids)
}

/// test_frontier.py::BreadthSwapTests::test_uncertainty_gap_buys_virgin_children
#[test]
fn uncertainty_gap_buys_virgin_children() {
    let mut t = T::new();
    t.swap();
    let (root, _) = uncertain_parent(&mut t);
    let a = t.h.apply(Input::UncertaintyExpand { now: t.h.now, keys: vec![root] });
    assert_eq!(a.output, Output::Made { count: 2 });
    let tasks = t.all_live();
    assert_eq!(tasks.len(), 2);
    assert!(tasks.iter().all(|x| x.source == Source::Auto));
    assert_eq!(t.events(&a, "UNCERTAINTY_EXPAND"), 1);
    assert_eq!(a.events[0].payload, json!({"key": root, "own": 100, "backed": 400, "queued": 2}));
}

/// test_frontier.py::BreadthSwapTests::test_uncertainty_stays_quiet_without_flag_or_gap
#[test]
fn uncertainty_stays_quiet_without_flag_or_gap() {
    let mut t = T::new();
    let (root, _) = uncertain_parent(&mut t);
    assert_eq!(t.h.apply(Input::UncertaintyExpand { now: t.h.now, keys: vec![root] }).output, Output::Made { count: 0 });
    t.swap();
    t.h.env.info(root).backed_eval = Some(180);
    assert_eq!(t.h.apply(Input::UncertaintyExpand { now: t.h.now, keys: vec![root] }).output, Output::Made { count: 0 });
    assert_eq!(t.h.q.retained_count(), 0);
}

/// test_idle_pool_budget.py::BreadthSwapArmTests::test_the_uncertainty_expansion_is_floored_past_a_clamp
/// test_idle_pool_budget.py::BreadthSwapArmTests::test_the_uncertainty_expansion_still_verifies_a_short_mate
#[test]
fn the_uncertainty_expansion_is_floored_past_a_clamp() {
    for (visits, budget, multipv) in [(1, B128, None), (0, 3 * MATE_CLAMP_NODES_PER_PLY, Some(MATE_CLAMP_MULTIPV))] {
        let mut t = T::new();
        t.swap();
        let (root, kids) = uncertain_parent(&mut t);
        let first = kids[START[0]];
        let i = t.h.env.info(first);
        i.mate_in = Some(3);
        i.visits = visits;
        assert_eq!(t.h.apply(Input::UncertaintyExpand { now: t.h.now, keys: vec![root] }).output, Output::Made { count: 2 });
        assert!(t.all_live().iter().all(|x| x.source == Source::Auto));
        let task = &t.live(first)[0];
        assert_eq!(task.budget, budget);
        if let Some(m) = multipv {
            assert_eq!(task.multipv, m);
        } else {
            assert!(t.all_live().iter().all(|x| x.budget == B128));
        }
    }
}

/// The cumulative cap stops after the row that reaches 4 (ascending id, D3).
#[test]
fn the_uncertainty_cap_counts_rows_in_id_order() {
    let mut t = T::new();
    t.swap();
    let mut keys = Vec::new();
    for _ in 0..3 {
        let (p, _) = uncertain_parent(&mut t);
        keys.push(p);
    }
    keys.reverse();
    let a = t.h.apply(Input::UncertaintyExpand { now: t.h.now, keys: keys.clone() });
    assert_eq!(a.output, Output::Made { count: 4 });
    keys.sort();
    let touched: Vec<u64> = a.events.iter().map(|e| e.payload["key"].as_u64().unwrap()).collect();
    assert_eq!(touched, keys[..2].to_vec());
}

fn witness_setup(t: &mut T, child_eval: i32) -> (u64, u64, String) {
    t.swap();
    let parent = t.synth(true);
    let child = t.synth(false);
    t.h.env.edge(parent, "w1w2", child);
    let i = t.h.env.info(parent);
    i.eval_cp = Some(100);
    t.h.env.analysis.insert(parent, json!([{"move": "w1w2", "eval_cp": 100, "pv": ["w1w2"]}]));
    t.h.env.info(child).eval_cp = Some(child_eval);
    (parent, child, "w1w2".into())
}

/// test_frontier.py::BreadthSwapTests::test_a_refuted_own_line_queues_a_deep_revisit_of_the_parent
/// test_idle_pool_budget.py::BreadthSwapArmTests::test_the_witness_refuted_revisit_is_floored
#[test]
fn a_refuted_own_line_queues_a_deep_revisit_of_the_parent() {
    let mut t = T::new();
    let (parent, child, mv) = witness_setup(&mut t, -400);
    t.h.env.info(parent).visits = 1;
    let a = t.h.apply(Input::WitnessRefuted { now: t.h.now, pos: child, parents: vec![parent] });
    assert_eq!(a.output, Output::Made { count: 1 });
    let task = &t.live(parent)[0];
    assert_eq!((task.source, task.budget, task.multipv, task.generation), (Source::Auto, B128, DEPTH_MULTIPV, 1));
    assert!(task.budget >= BUDGET_LADDER[1]);
    assert_eq!(a.events[0].kind, "WITNESS_REFUTED");
    assert_eq!(a.events[0].payload, json!({"parent": parent, "child": child, "move": mv, "claimed": 100, "child_value": -400}));
    // An existing slot row blocks it silently.
    let again = t.h.apply(Input::WitnessRefuted { now: t.h.now, pos: child, parents: vec![parent] });
    assert_eq!((again.output, again.events.len()), (Output::Made { count: 0 }, 0));
}

/// test_frontier.py::BreadthSwapTests::test_a_witness_within_the_gap_stays_quiet
#[test]
fn a_witness_within_the_gap_stays_quiet() {
    let mut t = T::new();
    let (parent, child, _) = witness_setup(&mut t, 40);
    let a = t.h.apply(Input::WitnessRefuted { now: t.h.now, pos: child, parents: vec![parent] });
    assert_eq!((a.output, a.events.len()), (Output::Made { count: 0 }, 0));
    assert!(t.live(parent).is_empty());
}

/// Q-7.12 details: the backed value of the child decides, the witness falls
/// back to `best_move`, and a black parent is refuted upwards.
#[test]
fn the_witness_reads_backed_values_and_best_move() {
    let mut t = T::new();
    let (parent, child, _) = witness_setup(&mut t, 40);
    t.h.env.info(child).backed_eval = Some(-200);
    t.h.env.analysis.insert(parent, json!([{"move": "w1w2", "eval_cp": 100}]));
    t.h.env.best_moves.insert(parent, "w1w2".into());
    assert_eq!(t.h.apply(Input::WitnessRefuted { now: t.h.now, pos: child, parents: vec![parent] }).output, Output::Made { count: 1 });

    let mut t = T::new();
    let (parent, child, _) = witness_setup(&mut t, 300);
    t.h.env.info(parent).white_to_move = false;
    assert_eq!(t.h.apply(Input::WitnessRefuted { now: t.h.now, pos: child, parents: vec![parent] }).output, Output::Made { count: 1 });
    // Off without the flag.
    let mut t = T::new();
    let (parent, child, _) = witness_setup(&mut t, -400);
    t.h.config(|c| c.breadth_swap = false);
    assert_eq!(t.h.apply(Input::WitnessRefuted { now: t.h.now, pos: child, parents: vec![parent] }).output, Output::Made { count: 0 });
}

// ---------------------------------------------------------------- ranking unit (Q-7.1)

/// test_selector_leak.py::RegretUsesBestKnownEvalTests::test_the_frontier_ranks_a_backed_child_as_informed
/// (the rank reads the backed value; the `informed` flag reads `eval_cp` only, as in v1)
#[test]
fn the_frontier_ranks_a_backed_child() {
    let open = |eval: Option<i32>, backed: Option<i32>| PosInfo { exists: true, eval_cp: eval, backed_eval: backed, ..Default::default() };
    assert_eq!(frontier_rank(&open(None, None), true), UNKNOWN_RANK);
    assert_eq!(frontier_rank(&open(Some(10), Some(-30)), true), -30.0);
    assert_eq!(frontier_rank(&open(Some(10), Some(-30)), false), 30.0);
    let moves = vec![
        ("a".to_string(), Child { pos: 1, info: open(None, None) }),
        ("b".to_string(), Child { pos: 2, info: open(None, Some(50)) }),
        ("c".to_string(), Child { pos: 2, info: open(None, Some(50)) }),
    ];
    let (ranked, informed) = rank_frontier(&[], true, &moves);
    assert_eq!(ranked.iter().map(|c| c.pos).collect::<Vec<_>>(), vec![2, 1]);
    assert!(!informed);
    let (ranked, informed) = rank_frontier(&[Some("c".into()), None, Some("zz".into())], true, &moves);
    assert_eq!(ranked.iter().map(|c| c.pos).collect::<Vec<_>>(), vec![2, 1]);
    assert!(informed);
}
