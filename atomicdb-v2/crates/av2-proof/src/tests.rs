//! Ports of v1's tree-level proof tests (they need a graph), plus property
//! tests.  v1 file/class/test names are kept in the function names so that
//! `test-map.csv` rows can be found here by grep.
//!
//! v1 builds its fixtures with `ingest.expand` (pyffish).  There is no move
//! generator in v2 yet (phase 3), and none of these rules looks at the
//! moves themselves: a fixture "expanded start position" is a white-to-move
//! node with 20 black-to-move children, edges in creation order.
#![allow(non_snake_case)]

use crate::campaign::Campaign;
use crate::clamp::{OR_CLAMP_MULTIPV, OR_CLAMP_NODES, proved_or_clamp};
use crate::frontier::{self, Saturation};
use crate::gate::GateConfig;
use crate::maintain::{Proofs, RecascadeEnd};
use crate::numbers::{Goal, PROOF_INFINITY, PROOF_MAX_LEAF};
use crate::rebuild::{Scope, rebuild};
use crate::refresh::{ChildEdge, Cycling, GuardReason, LoopRule, ProofEvent, RefreshConfig, compute_numbers, cycling_edges, load_children};
use crate::table::{ProofTable, Row};
use av2_model::record::{F_BLACK_TO_MOVE, NO_CP};
use av2_model::{Core, Edge, Ext, Fingerprint, GraphRead, GraphWrite, Move, PosId, Rng, Status};
use av2_store::mem::MemGraph;

const INF: u64 = PROOF_INFINITY;
const START: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
const AFTER_E4: &str = "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1";
const BARE_BLACK: &str = "4k3/pp4pp/8/8/8/8/PP4PP/3RK2R b K - 0 1";
const MANOEUVRE: [&str; 6] = ["d1d2", "e8e7", "d2d1", "e7e8", "d1d2", "e8e7"];

/// A small graph builder over `MemGraph`.
struct T {
    g: MemGraph,
    next: u64,
}

fn mv(s: &str) -> Move {
    Move::parse(s).unwrap()
}

/// 20 distinct moves for fixture edges.
fn moves20() -> Vec<Move> {
    (0..20u8).map(|i| Move::new(i, i + 20, 0)).collect()
}

impl T {
    fn new() -> T {
        T { g: MemGraph::new(), next: 0 }
    }
    fn pos(&mut self, black: bool, status: Status, eval: Option<i16>) -> PosId {
        self.pos_fen(None, black, status, eval)
    }
    fn pos_fen(&mut self, fen: Option<&str>, black: bool, status: Status, eval: Option<i16>) -> PosId {
        let mut c = Core::default();
        c.set_status(status, Default::default(), Default::default());
        c.set_flag(F_BLACK_TO_MOVE, black);
        c.eval_cp = eval.unwrap_or(NO_CP);
        let mut fp = [0u8; 12];
        fp[..8].copy_from_slice(&self.next.to_be_bytes());
        self.next += 1;
        let id = self.g.create(Fingerprint(fp), fen, c).unwrap();
        // A fixture eval stands for the position's own search.
        if eval.is_some() {
            self.set_searched(id, true);
        }
        id
    }
    fn set_searched(&mut self, id: PosId, searched: bool) {
        let e = Ext { nodes_invested: if searched { 1_000_000 } else { 0 }, ..self.g.ext(id).unwrap_or_default() };
        self.g.put_ext(id, e).unwrap();
    }
    fn edge(&mut self, parent: PosId, child: PosId, m: Move) {
        let mut es = Vec::new();
        self.g.children(parent, &mut es);
        es.push(Edge { child, mv: m });
        self.g.set_children(parent, &es).unwrap();
        // A fixture's edges stand for a complete move list (`expanded`).
        let mut c = self.g.core(parent);
        c.set_flag(av2_model::record::F_EXPANDED, true);
        self.g.put_core(parent, c).unwrap();
    }
    fn set_eval(&mut self, id: PosId, eval: Option<i16>) {
        let mut c = self.g.core(id);
        c.eval_cp = eval.unwrap_or(NO_CP);
        self.g.put_core(id, c).unwrap();
        // An eval is the position's own search; no eval, no search.
        self.set_searched(id, eval.is_some());
    }
    fn set_status(&mut self, id: PosId, s: Status) {
        let mut c = self.g.core(id);
        c.set_status(s, Default::default(), Default::default());
        self.g.put_core(id, c).unwrap();
    }
    fn set_analysis(&mut self, id: PosId, json: &serde_json::Value) {
        let r = self.g.put_blob(json.to_string().as_bytes()).unwrap();
        let e = Ext { analysis: r, ..self.g.ext(id).unwrap_or_default() };
        self.g.put_ext(id, e).unwrap();
    }
    fn kids(&self, id: PosId) -> Vec<Edge> {
        let mut es = Vec::new();
        self.g.children(id, &mut es);
        es
    }
    /// The "expanded start position": root (White to move) with 20 children.
    fn expanded_root(&mut self) -> (PosId, Vec<PosId>) {
        let root = self.pos_fen(Some(START), false, Status::Unknown, None);
        let kids = self.expand(root, true);
        (root, kids)
    }
    /// 20 children with the opposite side to move.
    fn expand(&mut self, parent: PosId, children_black: bool) -> Vec<PosId> {
        let fen = if children_black { AFTER_E4 } else { START };
        let mut ids = Vec::new();
        for m in moves20() {
            let c = self.pos_fen(Some(fen), children_black, Status::Unknown, None);
            self.edge(parent, c, m);
            ids.push(c);
        }
        ids
    }
}

fn campaign() -> Campaign {
    Campaign::default_for(1, PosId(0))
}

fn proofs(cfg: RefreshConfig) -> Proofs {
    Proofs::new(vec![campaign()], cfg)
}

fn row(p: &Proofs, id: PosId) -> Option<Row> {
    p.table(1).unwrap().get(id)
}

// ---------------------------------------------------------------- IncrementalMaintenanceTests

#[test]
fn test_proof_manager__numbers_are_written_for_the_touched_cone() {
    let mut t = T::new();
    let (root, kids) = t.expanded_root();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &[kids[0]], 1, 0.0);
    let r = row(&p, root).unwrap();
    assert!(r.expanded);
    assert!(!r.selected.is_none());
    assert!(r.pn >= 1);
}

#[test]
fn test_proof_manager__one_level_costs_a_fixed_number_of_statements() {
    // v1 pins 4 SQL statements per level; the in-memory port pins that one
    // level processes exactly the level's rows, however wide the node is.
    let mut t = T::new();
    let (_root, kids) = t.expanded_root();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &[kids[0]], 1, 0.0);
    p.cfg.max_plies = 1;
    let r = p.refresh(&t.g, &[kids[0]], 2, 0.0);
    assert_eq!((r.processed, r.plies), (1, 1));
}

#[test]
fn test_proof_manager__an_idempotent_refresh_stops_at_the_first_level() {
    let mut t = T::new();
    let (_root, kids) = t.expanded_root();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &[kids[0]], 1, 0.0);
    let before = p.table(1).unwrap().len();
    let r = p.refresh(&t.g, &[kids[0]], 2, 0.0);
    assert_eq!(r.written, 0);
    assert_eq!(r.plies, 1);
    assert_eq!(p.table(1).unwrap().len(), before);
}

#[test]
fn test_proof_manager__a_transposition_with_two_parents_updates_both() {
    let mut t = T::new();
    let _ = t.expanded_root();
    let shared = t.pos(false, Status::Unknown, None);
    let first = t.pos(true, Status::Unknown, None);
    let second = t.pos(true, Status::Unknown, None);
    t.edge(first, shared, mv("g1h1"));
    t.edge(second, shared, mv("g1h1"));
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &[shared], 1, 0.0);
    assert!(row(&p, first).is_some());
    assert!(row(&p, second).is_some());
}

#[test]
fn test_proof_manager__guard_emits_an_event_and_stops() {
    let mut t = T::new();
    let (_root, kids) = t.expanded_root();
    let mut p = proofs(RefreshConfig { max_nodes: 1, ..RefreshConfig::default() });
    let r = p.refresh(&t.g, &[kids[0]], 1, 0.0);
    assert_eq!(r.guard, Some(GuardReason::NodeBudget));
    match &r.events[..] {
        [ProofEvent::Guard { reason, campaign, processed, plies, seed_count }] => {
            assert_eq!(reason.v1(), "node-budget");
            assert_eq!(campaign, "root-white-win");
            assert_eq!((*processed, *plies, *seed_count), (1, 1, 1));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn ply_guard_is_reported_when_the_level_cap_ends_the_loop() {
    // PN-4.4: no direct v1 test exists for this path (spec gap).
    let mut t = T::new();
    let (root, kids) = t.expanded_root();
    let mut p = proofs(RefreshConfig { max_plies: 1, ..RefreshConfig::default() });
    let r = p.refresh(&t.g, &[kids[0]], 1, 0.0);
    assert_eq!(r.guard, Some(GuardReason::PlyGuard));
    assert!(row(&p, root).is_none());
}

#[test]
fn test_proof_manager__a_proved_child_drives_the_parent_to_zero_pn() {
    let mut t = T::new();
    let (root, kids) = t.expanded_root();
    t.set_status(kids[0], Status::WhiteWin);
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &[kids[0]], 1, 0.0);
    let r = row(&p, root).unwrap();
    assert_eq!(r.pn, 0);
    assert_eq!(r.selected, t.kids(root)[0].mv);
}

// test_proof_skip_locked.py::OutsideTransactionTests
#[test]
fn test_proof_skip_locked__numbers_are_still_written() {
    let mut t = T::new();
    let (root, _) = t.expanded_root();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &[root], 1, 0.0);
    assert!(row(&p, root).is_some());
}

// ---------------------------------------------------------------- SelectedChildHysteresisTests

/// `_selected`: the root's primary with these numbers on its first children.
fn selected(t: &T, root: PosId, numbers: &[(u64, u64)], previous: Option<Move>) -> Move {
    let edges = t.kids(root);
    let children: Vec<ChildEdge> = edges[..numbers.len()]
        .iter()
        .map(|e| ChildEdge { mv: e.mv, child: e.child, node: crate::Node { status: Status::Unknown, eval_cp: None, black_to_move: true } })
        .collect();
    let rows: Vec<(PosId, Row)> = children
        .iter()
        .zip(numbers)
        .map(|(c, &(pn, dn))| (c.child, Row { pn, dn, expanded: false, selected: Move::NONE, born: 0, h: 0 }))
        .collect();
    let (c, _) = compute_numbers(
        &t.g,
        Goal::WhiteWin,
        GateConfig::default(),
        root,
        crate::graph::ProofGraph::node(&t.g, root),
        &children,
        |id| rows.iter().find(|r| r.0 == id).map(|r| r.1),
        previous.unwrap_or(Move::NONE),
        &Cycling::new(),
    );
    c.selected
}

fn hysteresis_fixture() -> (T, PosId, Vec<Move>) {
    let mut t = T::new();
    let (root, _) = t.expanded_root();
    let moves = t.kids(root).iter().map(|e| e.mv).collect();
    (t, root, moves)
}

#[test]
fn test_proof_manager__a_flicker_does_not_move_the_primary() {
    let (t, r, m) = hysteresis_fixture();
    assert_eq!(selected(&t, r, &[(60, 5), (30, 5)], Some(m[0])), m[0]);
}
#[test]
fn test_proof_manager__crossing_the_threshold_does_move_it() {
    let (t, r, m) = hysteresis_fixture();
    assert_eq!(selected(&t, r, &[(60, 5), (19, 5)], Some(m[0])), m[1]);
}
#[test]
fn test_proof_manager__the_boundary_itself_is_not_a_change() {
    let (t, r, m) = hysteresis_fixture();
    assert_eq!(selected(&t, r, &[(60, 5), (20, 5)], Some(m[0])), m[0]);
}
#[test]
fn test_proof_manager__a_proved_primary_is_never_dethroned() {
    let (t, r, m) = hysteresis_fixture();
    assert_eq!(selected(&t, r, &[(0, INF), (0, INF)], Some(m[1])), m[1]);
    assert_eq!(selected(&t, r, &[(0, INF), (1, 5)], Some(m[0])), m[0]);
}
#[test]
fn test_proof_manager__a_refuted_primary_hands_the_seat_over() {
    let (t, r, m) = hysteresis_fixture();
    assert_eq!(selected(&t, r, &[(INF, 0), (7, 5)], Some(m[0])), m[1]);
}
#[test]
fn test_proof_manager__with_no_primary_yet_the_best_pn_takes_it() {
    let (t, r, m) = hysteresis_fixture();
    assert_eq!(selected(&t, r, &[(60, 5), (30, 5)], None), m[1]);
}
#[test]
fn test_proof_manager__a_primary_that_is_no_longer_a_child_is_not_honoured() {
    let (t, r, m) = hysteresis_fixture();
    assert_eq!(selected(&t, r, &[(60, 5), (30, 5)], Some(mv("h7h8"))), m[1]);
}
#[test]
fn test_proof_manager__an_and_node_is_not_sticky() {
    let mut t = T::new();
    let black = t.pos_fen(Some(AFTER_E4), true, Status::Unknown, None);
    let replies = t.expand(black, false);
    let edges = t.kids(black);
    let children: Vec<ChildEdge> =
        edges[..2].iter().map(|e| ChildEdge { mv: e.mv, child: e.child, node: crate::graph::ProofGraph::node(&t.g, e.child) }).collect();
    let rows = [
        (replies[0], Row { pn: 5, dn: 60, expanded: false, selected: Move::NONE, born: 0, h: 0 }),
        (replies[1], Row { pn: 5, dn: 30, expanded: false, selected: Move::NONE, born: 0, h: 0 }),
    ];
    let (c, _) = compute_numbers(
        &t.g,
        Goal::WhiteWin,
        GateConfig::default(),
        black,
        crate::graph::ProofGraph::node(&t.g, black),
        &children,
        |id| rows.iter().find(|r| r.0 == id).map(|r| r.1),
        edges[0].mv,
        &Cycling::new(),
    );
    assert_eq!(c.selected, edges[1].mv);
}
#[test]
fn test_proof_manager__the_stored_primary_survives_a_refresh() {
    let mut t = T::new();
    let (root, kids) = t.expanded_root();
    for &k in &kids {
        t.set_eval(k, Some(-400));
    }
    t.set_eval(kids[9], Some(3_000));
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &kids, 1, 0.0);
    let edges = t.kids(root);
    assert_eq!(row(&p, root).unwrap().selected, edges[9].mv);
    t.set_eval(kids[2], Some(3_000));
    p.refresh(&t.g, &[kids[2]], 2, 0.0);
    assert_eq!(row(&p, root).unwrap().selected, edges[9].mv);
}

// ---------------------------------------------------------------- test_proof_kpi.py::HeadlineNumbersTests

#[test]
fn test_proof_kpi__the_default_campaign_is_the_headline() {
    let mut t = T::new();
    let (root, _) = t.expanded_root();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &[root], 1, 0.0);
    let r = row(&p, root).unwrap();
    assert_eq!(p.headline_numbers(&t.g), (Some(r.pn), Some(r.dn)));
}
#[test]
fn test_proof_kpi__no_active_campaign_means_no_headline() {
    let t = {
        let mut t = T::new();
        t.expanded_root();
        t
    };
    let mut p = proofs(RefreshConfig::default());
    p.campaigns[0].active = false;
    assert_eq!(p.headline_numbers(&t.g), (None, None));
}
#[test]
fn test_proof_kpi__a_proved_root_reads_zero_and_infinity() {
    let mut t = T::new();
    let (_root, kids) = t.expanded_root();
    t.set_status(kids[0], Status::WhiteWin);
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &[kids[0]], 1, 0.0);
    let (pn, dn) = p.headline_numbers(&t.g);
    assert_eq!(pn, Some(0));
    assert_eq!(crate::numbers::format_number(dn), "\u{221e}");
}
#[test]
fn root_numbers_without_a_row_are_the_root_leaf() {
    // PN-4.6: no row -> leaf numbers of the root (classic 1/1 with no eval).
    let mut t = T::new();
    let (_root, _) = t.expanded_root();
    let p = proofs(RefreshConfig::default());
    assert_eq!(p.root_numbers(&t.g, 1), Some((1, 1)));
    assert_eq!(p.numbers_for(&[PosId(0)]), vec![None]);
}

// ---------------------------------------------------------------- test_proof_cycles.py

struct Shuttle {
    t: T,
    a: PosId,
    b: PosId,
    c: PosId,
    d: PosId,
    p1: PosId,
}

fn shuttle() -> Shuttle {
    let mut t = T::new();
    // id 0 is a dummy campaign root so the shuttle is not the root.
    t.pos(false, Status::Unknown, None);
    let a = t.pos(false, Status::Unknown, Some(900));
    let b = t.pos(true, Status::Unknown, Some(950));
    let c = t.pos(false, Status::Unknown, Some(950));
    let d = t.pos(true, Status::Unknown, Some(900));
    let e = t.pos(true, Status::Unknown, Some(400));
    let q = t.pos(true, Status::Unknown, Some(-300));
    let p1 = t.pos(false, Status::WhiteWin, None);
    let p2 = t.pos(false, Status::WhiteWin, None);
    t.edge(a, e, mv("d2d4"));
    t.edge(a, b, mv("e8f7"));
    t.edge(b, p1, mv("e6f6"));
    t.edge(b, c, mv("e6d7"));
    t.edge(c, q, mv("a2a3"));
    t.edge(c, d, mv("f7e8"));
    t.edge(d, p2, mv("d7d8"));
    t.edge(d, a, mv("d7e6"));
    Shuttle { t, a, b, c, d, p1 }
}

impl Shuttle {
    fn poison(&self, p: &mut Proofs) {
        for (n, s) in [(self.a, "e8f7"), (self.b, "e6d7"), (self.c, "f7e8"), (self.d, "d7e6")] {
            p.table_mut(1).unwrap().put(n, Row { pn: 1, dn: INF, expanded: true, selected: mv(s), born: 0, h: 0 });
        }
    }
    fn seeds(&self) -> Vec<PosId> {
        vec![self.a, self.b, self.c, self.d]
    }
    fn children(&self, id: PosId) -> Vec<ChildEdge> {
        let (mut e, mut o) = (Vec::new(), Vec::new());
        load_children(&self.t.g, &[id], &mut e, &mut o);
        e
    }
    fn cycling_of_a(&self, table: &ProofTable) -> Cycling {
        let kids = self.children(self.a);
        cycling_edges(&self.t.g, Goal::WhiteWin, &[self.a], &[&kids], table, 32)
    }
}

fn until_fixpoint(p: &mut Proofs, g: &MemGraph, seeds: &[PosId], cap: usize) -> bool {
    (0..cap).any(|i| p.refresh(g, seeds, i as u64 + 10, 0.0).written == 0)
}

#[test]
fn test_proof_cycles__cycling_edge_is_detected_along_value_carriers() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    s.poison(&mut p);
    assert_eq!(s.cycling_of_a(p.table(1).unwrap()), [(s.a.0, mv("e8f7").0)].into_iter().collect());
}

#[test]
fn test_proof_cycles__the_walk_follows_values_not_the_sticky_primary() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    s.poison(&mut p);
    let t = p.table_mut(1).unwrap();
    let ra = t.get(s.a).unwrap();
    t.put(s.a, Row { selected: mv("d2d4"), ..ra });
    let rc = t.get(s.c).unwrap();
    t.put(s.c, Row { selected: mv("a2a3"), ..rc });
    assert_eq!(s.cycling_of_a(p.table(1).unwrap()), [(s.a.0, mv("e8f7").0)].into_iter().collect());
}

#[test]
fn test_proof_cycles__cycling_edge_contributes_a_leaf_estimate_not_the_loop_number() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    s.poison(&mut p);
    let kids = s.children(s.a);
    let b_row = row(&p, s.b);
    let only_b = |id: PosId| if id == s.b { b_row } else { None };
    let node = crate::graph::ProofGraph::node(&s.t.g, s.a);
    let (poisoned, _) =
        compute_numbers(&s.t.g, Goal::WhiteWin, GateConfig::default(), s.a, node, &kids, only_b, mv("e8f7"), &Cycling::new());
    assert!(poisoned.dn >= INF);
    let cyc: Cycling = [(s.a.0, mv("e8f7").0)].into_iter().collect();
    let (clean, _) = compute_numbers(&s.t.g, Goal::WhiteWin, GateConfig::default(), s.a, node, &kids, only_b, mv("e8f7"), &cyc);
    assert!(clean.pn < INF && clean.dn < INF);
}

#[test]
fn test_proof_cycles__poisoned_shuttle_drains_to_a_fixpoint() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    s.poison(&mut p);
    assert!(until_fixpoint(&mut p, &s.t.g, &s.seeds(), 16), "the ratchet did not reach a fixpoint");
    for n in s.seeds() {
        let r = row(&p, n).unwrap();
        assert!(r.pn < INF && r.dn < INF, "{n}");
    }
    assert_eq!(row(&p, s.a).unwrap().selected, mv("d2d4"));
    assert_eq!(p.refresh(&s.t.g, &s.seeds(), 99, 0.0).written, 0);
}

#[test]
fn test_proof_cycles__the_rule_is_idempotent_and_never_oscillates() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    s.poison(&mut p);
    assert!(until_fixpoint(&mut p, &s.t.g, &s.seeds(), 16));
    let settled: Vec<Row> = s.seeds().iter().map(|&n| row(&p, n).unwrap()).collect();
    for i in 0..8 {
        assert_eq!(p.refresh(&s.t.g, &s.seeds(), 100 + i, 0.0).written, 0);
        let now: Vec<Row> = s.seeds().iter().map(|&n| row(&p, n).unwrap()).collect();
        assert!(now.iter().zip(&settled).all(|(a, b)| a.same_values(b)));
    }
}

#[test]
fn test_proof_cycles__the_dn_ratchet_is_dead() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    s.poison(&mut p);
    until_fixpoint(&mut p, &s.t.g, &s.seeds(), 16);
    let before = row(&p, s.a).unwrap().dn;
    for i in 0..6 {
        p.refresh(&s.t.g, &s.seeds(), 200 + i, 0.0);
    }
    assert_eq!(row(&p, s.a).unwrap().dn, before);
}

#[test]
fn test_proof_cycles__fresh_component_does_not_ratchet() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    let seeds = vec![s.d, s.c, s.b, s.a];
    assert!(until_fixpoint(&mut p, &s.t.g, &seeds, 16), "the fresh component does not converge");
    let settled: Vec<(u64, u64)> = s.seeds().iter().map(|&n| row(&p, n).unwrap().numbers()).collect();
    for i in 0..3 {
        p.refresh(&s.t.g, &seeds, 300 + i, 0.0);
    }
    for (k, &n) in s.seeds().iter().enumerate() {
        let r = row(&p, n).unwrap();
        assert_eq!(r.numbers(), settled[k]);
        assert!(r.dn < INF);
    }
}

fn chain_fixture(len: usize) -> (T, PosId, ProofTable) {
    let mut t = T::new();
    let parent = t.pos(false, Status::Unknown, None);
    let chain: Vec<PosId> = (0..len).map(|i| t.pos(i % 2 == 0, Status::Unknown, None)).collect();
    t.edge(parent, chain[0], mv("a1a2"));
    let mut table = ProofTable::new();
    table.put(parent, Row { pn: 1, dn: 1, expanded: false, selected: mv("a1a2"), born: 0, h: 0 });
    table.put(chain[0], Row { pn: 1, dn: 1, expanded: false, selected: mv("b1b2"), born: 0, h: 0 });
    for i in 0..len - 1 {
        t.edge(chain[i], chain[i + 1], mv("b1b2"));
        table.put(chain[i + 1], Row { pn: 1, dn: 1, expanded: false, selected: mv("b1b2"), born: 0, h: 0 });
    }
    t.edge(chain[len - 1], parent, mv("b1b2"));
    (t, parent, table)
}

#[test]
fn test_proof_cycles__long_cycles_beyond_the_cap_claim_nothing() {
    let (t, parent, table) = chain_fixture(32 + 2);
    let (mut e, mut o) = (Vec::new(), Vec::new());
    load_children(&t.g, &[parent], &mut e, &mut o);
    assert!(cycling_edges(&t.g, Goal::WhiteWin, &[parent], &[&e], &table, 32).is_empty());
}

#[test]
fn test_proof_cycles__a_cycle_within_the_cap_is_claimed() {
    let (t, parent, table) = chain_fixture(4);
    let (mut e, mut o) = (Vec::new(), Vec::new());
    load_children(&t.g, &[parent], &mut e, &mut o);
    assert_eq!(cycling_edges(&t.g, Goal::WhiteWin, &[parent], &[&e], &table, 32), [(parent.0, mv("a1a2").0)].into_iter().collect());
}

// SaturationVisibilityTests
#[test]
fn test_proof_cycles__open_saturated_nodes_are_counted_apart() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    let count = |p: &Proofs| frontier::saturated_open_count(&s.t.g, p.table(1).unwrap(), Saturation::Any);
    assert_eq!(count(&p), 0);
    s.poison(&mut p);
    assert_eq!(count(&p), 4);
    assert_eq!(p.census(&s.t.g).1, 4); // every campaign
    p.table_mut(1).unwrap().put(s.p1, Row::PROVED);
    assert_eq!(count(&p), 4);
}
#[test]
fn test_proof_cycles__the_columns_are_counted_separately() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    s.poison(&mut p);
    let c = |p: &Proofs, k| frontier::saturated_open_count(&s.t.g, p.table(1).unwrap(), k);
    assert_eq!((c(&p, Saturation::Dn), c(&p, Saturation::Impossible), c(&p, Saturation::Pn)), (4, 4, 0));
    let rb = row(&p, s.b).unwrap();
    p.table_mut(1).unwrap().put(s.b, Row { pn: INF, dn: 0, ..rb });
    assert_eq!((c(&p, Saturation::Pn), c(&p, Saturation::Impossible)), (1, 3));
}
#[test]
fn test_proof_cycles__a_proved_node_awaiting_its_closure_is_not_an_anomaly() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    p.table_mut(1).unwrap().put(s.c, Row { pn: 0, dn: INF, expanded: true, selected: Move::NONE, born: 0, h: 0 });
    let c = |k| frontier::saturated_open_count(&s.t.g, p.table(1).unwrap(), k);
    assert_eq!((c(Saturation::Dn), c(Saturation::Impossible)), (1, 0));
}
#[test]
fn test_proof_cycles__frontier_stats_carry_the_impossible_count() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    s.poison(&mut p);
    let st = frontier::frontier_dn_stats(&s.t.g, p.table(1).unwrap(), Goal::WhiteWin, 2, frontier::PROOF_FRONTIER_SCAN);
    assert_eq!(st.saturated, 4);
    assert_eq!(st.and_nodes, 0);
}

// RecascadeProofCommandTests (mixed in v1: through the command)
#[test]
fn test_proof_cycles__command_drains_the_ratchet_and_reports_the_three_columns() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    s.poison(&mut p);
    let rep = p.recascade(&s.t.g, None, 500, 8, 1);
    assert_eq!(rep.before.0, 4);
    assert!(matches!(rep.end, RecascadeEnd::Fixpoint(_) | RecascadeEnd::NothingSaturated(_)), "{:?}", rep.end);
    assert_eq!(rep.after, (0, 0, 0));
}
#[test]
fn test_proof_cycles__command_with_nothing_to_do_says_so() {
    let s = shuttle();
    let mut p = proofs(RefreshConfig::default());
    assert_eq!(p.recascade(&s.t.g, None, 500, 12, 1).end, RecascadeEnd::NothingSaturated(1));
}

// ---------------------------------------------------------------- test_adversarial_explorer.py::ProofFrontierTests

/// `_and_node`: an expanded defender node, refreshed.
fn and_node(t: &mut T, p: &mut Proofs) -> PosId {
    let node = t.pos_fen(Some(AFTER_E4), true, Status::Unknown, None);
    t.expand(node, false);
    p.refresh(&t.g, &[node], 1, 0.0);
    node
}

#[test]
fn test_adversarial_explorer__an_expanded_defender_node_is_an_open_obligation() {
    let mut t = T::new();
    let mut p = proofs(RefreshConfig::default());
    let node = and_node(&mut t, &mut p);
    let rows = frontier::frontier_and_rows(&t.g, p.table(1).unwrap(), Goal::WhiteWin, 20_000);
    assert!(rows.iter().any(|r| r.id == node));
}
#[test]
fn test_adversarial_explorer__a_closed_node_is_a_leaf_of_the_proof_not_frontier() {
    let mut t = T::new();
    let mut p = proofs(RefreshConfig::default());
    let node = and_node(&mut t, &mut p);
    t.set_status(node, Status::WhiteWin);
    assert!(frontier::frontier_rows(&t.g, p.table(1).unwrap(), 20_000).iter().all(|r| r.id != node));
}
#[test]
fn test_adversarial_explorer__a_refuted_node_stops_being_an_obligation() {
    let mut t = T::new();
    let mut p = proofs(RefreshConfig::default());
    let node = and_node(&mut t, &mut p);
    let r = row(&p, node).unwrap();
    p.table_mut(1).unwrap().put(node, Row { pn: INF, ..r });
    assert!(frontier::frontier_rows(&t.g, p.table(1).unwrap(), 20_000).iter().all(|r| r.id != node));
}
#[test]
fn test_adversarial_explorer__an_attacker_node_is_not_an_obligation() {
    let mut t = T::new();
    let (root, _) = t.expanded_root();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &[root], 1, 0.0);
    assert!(frontier::frontier_and_rows(&t.g, p.table(1).unwrap(), Goal::WhiteWin, 20_000).iter().all(|r| r.id != root));
}
#[test]
fn test_adversarial_explorer__the_median_is_a_median() {
    let mut t = T::new();
    let mut p = proofs(RefreshConfig::default());
    let nodes: Vec<PosId> = (0..5).map(|_| and_node(&mut t, &mut p)).collect();
    for (dn, n) in [1, 1, 7, 900, 1_000].into_iter().zip(&nodes) {
        let r = row(&p, *n).unwrap();
        p.table_mut(1).unwrap().put(*n, Row { dn, ..r });
    }
    let st = frontier::frontier_dn_stats(&t.g, p.table(1).unwrap(), Goal::WhiteWin, 2, 20_000);
    assert_eq!((st.and_nodes, st.dn_median, st.thin), (5, 7, 2));
}
#[test]
fn test_adversarial_explorer__an_empty_frontier_reports_zeroes_not_a_gap() {
    // frontier_dn_headline: None without an active campaign.
    let mut p = proofs(RefreshConfig::default());
    p.campaigns[0].active = false;
    assert!(crate::campaign::headline_campaign(&p.campaigns).is_none());
    let t = T::new();
    let st = frontier::frontier_dn_stats(&t.g, &ProofTable::new(), Goal::WhiteWin, 2, 20_000);
    assert_eq!((st.and_nodes, st.dn_median, st.thin, st.saturated), (0, 0, 0, 0));
}
#[test]
fn test_adversarial_explorer__the_scan_is_bounded() {
    let mut t = T::new();
    let mut p = proofs(RefreshConfig::default());
    for _ in 0..4 {
        and_node(&mut t, &mut p);
    }
    assert_eq!(frontier::frontier_rows(&t.g, p.table(1).unwrap(), 2).len(), 2);
}
#[test]
fn frontier_order_is_pn_then_key_and_skips_closed_rows() {
    // test_same_rows_as_the_join (v1-specific in the map: it pins the paging);
    // the property it guards: same rows and order as the JOIN, ties by key.
    let mut t = T::new();
    let ids: Vec<PosId> = (0..15).map(|_| t.pos(true, Status::Unknown, None)).collect();
    let mut table = ProofTable::new();
    for (i, &id) in ids.iter().enumerate() {
        let pn = [0, 1, 1, 2, 3][i % 5];
        let dn = if i % 7 != 0 { 5 } else { INF };
        table.put(id, Row { pn, dn, expanded: true, selected: Move::NONE, born: 0, h: 0 });
    }
    for &id in ids.iter().skip(1).step_by(3) {
        t.set_status(id, Status::WhiteWin);
    }
    let joined: Vec<PosId> = {
        let mut v: Vec<(u64, u64, PosId)> = ids
            .iter()
            .filter_map(|&id| {
                let r = table.get(id).unwrap();
                (t.g.core(id).status() == Status::Unknown && r.pn < INF && r.dn < INF).then_some((r.pn, id.0, id))
            })
            .collect();
        v.sort();
        v.into_iter().map(|x| x.2).collect()
    };
    for limit in [1, 2, 3, 5, 8, 50] {
        let got: Vec<PosId> = frontier::frontier_rows(&t.g, &table, limit).into_iter().map(|r| r.id).collect();
        assert_eq!(got, joined[..limit.min(joined.len())].to_vec(), "{limit}");
    }
}

// ---------------------------------------------------------------- test_solver_allocation.py::OrClampTests

struct ClampFix {
    t: T,
    c: Campaign,
    root: PosId,
    winner: PosId,
    sibling: PosId,
}
fn clamp_fix() -> ClampFix {
    let mut t = T::new();
    let (root, kids) = t.expanded_root();
    ClampFix { t, c: campaign(), root, winner: kids[0], sibling: kids[1] }
}
impl ClampFix {
    fn clamp(&self, id: PosId) -> Option<(u64, u32)> {
        proved_or_clamp(&self.t.g, id, &[&self.c], true)
    }
}

#[test]
fn test_solver_allocation__without_a_proven_child_nothing_is_clamped() {
    let f = clamp_fix();
    assert_eq!(f.clamp(f.sibling), None);
}
#[test]
fn test_solver_allocation__a_sibling_of_a_proven_child_falls_to_the_minimum() {
    let mut f = clamp_fix();
    f.t.set_status(f.winner, Status::WhiteWin);
    assert_eq!(f.clamp(f.sibling), Some((OR_CLAMP_NODES, OR_CLAMP_MULTIPV)));
}
#[test]
fn test_solver_allocation__the_minimum_is_far_below_the_first_rung() {
    const BUDGET_LADDER_FIRST: u64 = 8_000_000; // ingest.BUDGET_LADDER[0]
    const { assert!(OR_CLAMP_NODES * 4 < BUDGET_LADDER_FIRST) };
}
#[test]
fn test_solver_allocation__a_refuted_child_does_not_clamp_anybody() {
    let mut f = clamp_fix();
    f.t.set_status(f.winner, Status::BlackWin);
    assert_eq!(f.clamp(f.sibling), None);
}
#[test]
fn test_solver_allocation__an_and_node_is_not_touched() {
    let mut f = clamp_fix();
    let answers = f.t.expand(f.winner, false);
    f.t.set_status(answers[0], Status::WhiteWin);
    assert_eq!(f.clamp(answers[1]), None);
}
#[test]
fn test_solver_allocation__a_parent_that_still_needs_it_keeps_the_budget() {
    let mut f = clamp_fix();
    f.t.set_status(f.winner, Status::WhiteWin);
    f.t.edge(f.winner, f.sibling, mv("a7a6"));
    f.t.set_status(f.winner, Status::Unknown);
    assert_eq!(f.clamp(f.sibling), None);
}
#[test]
fn test_solver_allocation__a_closed_parent_does_not_keep_it_alive() {
    let mut f = clamp_fix();
    f.t.set_status(f.winner, Status::WhiteWin);
    let other = f.t.pos(false, Status::Draw, None);
    f.t.edge(f.root, other, mv("h2h3"));
    f.t.edge(other, f.sibling, mv("a7a6"));
    assert_eq!(f.clamp(f.sibling), Some((OR_CLAMP_NODES, OR_CLAMP_MULTIPV)));
}
#[test]
fn test_solver_allocation__another_campaign_that_still_needs_it_keeps_the_budget() {
    let mut f = clamp_fix();
    f.t.set_status(f.winner, Status::WhiteWin);
    let other = Campaign { id: 2, name: "root-black-win".into(), goal: Goal::BlackWin, ..campaign() };
    assert_eq!(proved_or_clamp(&f.t.g, f.sibling, &[&f.c, &other], true), None);
}
#[test]
fn test_solver_allocation__the_switch_gives_the_ladder_back() {
    let mut f = clamp_fix();
    f.t.set_status(f.winner, Status::WhiteWin);
    assert_eq!(proved_or_clamp(&f.t.g, f.sibling, &[&f.c], false), None);
}

// ---------------------------------------------------------------- test_solve_gate.py::GateOnTests / DisagreementQuadrantTests (tree half)

fn tedious_child(t: &mut T, child: PosId, eval: i16) {
    t.set_eval(child, Some(eval));
    t.set_analysis(child, &serde_json::json!([{ "eval_cp": eval, "pv": MANOEUVRE }]));
}

fn gate_on() -> RefreshConfig {
    RefreshConfig { gate: GateConfig { enabled: true }, max_plies: 1, ..RefreshConfig::default() }
}

#[test]
fn test_solve_gate__a_tedious_frontier_leaf_gets_more_expensive() {
    let mut t = T::new();
    let (_root, kids) = t.expanded_root();
    tedious_child(&mut t, kids[0], 1_200);
    let mut on = proofs(gate_on());
    on.refresh(&t.g, &[kids[0]], 1, 0.0);
    let mut off = proofs(RefreshConfig { max_plies: 1, ..RefreshConfig::default() });
    off.refresh(&t.g, &[kids[0]], 1, 0.0);
    assert!(row(&on, kids[0]).unwrap().pn > row(&off, kids[0]).unwrap().pn);
}
#[test]
fn test_solve_gate__turning_it_off_again_restores_the_numbers() {
    let mut t = T::new();
    let (_root, kids) = t.expanded_root();
    tedious_child(&mut t, kids[0], 1_200);
    let mut p = proofs(gate_on());
    p.refresh(&t.g, &[kids[0]], 1, 0.0);
    let gated = row(&p, kids[0]).unwrap().pn;
    p.cfg.gate.enabled = false;
    p.refresh(&t.g, &[kids[0]], 2, 0.0);
    let restored = row(&p, kids[0]).unwrap().pn;
    assert_ne!(gated, restored);
    let leaf = crate::numbers::leaf_numbers(
        crate::numbers::LeafInput { black_to_move: true, status: Status::Unknown, eval_cp: Some(1_200) },
        Goal::WhiteWin,
        None,
        None,
        false,
    );
    assert_eq!(restored, leaf.0.0);
}
#[test]
fn test_solve_gate__the_real_maintenance_pass_logs_the_frontier_leaf() {
    let mut t = T::new();
    let (_root, kids) = t.expanded_root();
    tedious_child(&mut t, kids[0], 1_500);
    let mut p = proofs(gate_on());
    let r = p.refresh(&t.g, &[kids[0]], 1, 0.0);
    let ev: Vec<&ProofEvent> = r.events.iter().filter(|e| matches!(e, ProofEvent::SolveGateDisagree { .. })).collect();
    assert_eq!(ev.len(), 1);
    match ev[0] {
        ProofEvent::SolveGateDisagree { position, eval_cp, factor, .. } => {
            assert_eq!(*position, kids[0]);
            assert_eq!(*eval_cp, Some(1_500));
            assert!(*factor > 1.0);
        }
        _ => unreachable!(),
    }
    // a second pass inside the window logs nothing (steady state)
    assert!(p.refresh(&t.g, &[kids[0]], 2, 10.0).events.is_empty());
}
#[test]
fn test_solve_gate__nothing_is_logged_with_the_gate_off() {
    let mut t = T::new();
    let (_root, kids) = t.expanded_root();
    tedious_child(&mut t, kids[0], 1_500);
    let mut p = proofs(RefreshConfig { max_plies: 1, ..RefreshConfig::default() });
    let r = p.refresh(&t.g, &[kids[0]], 1, 0.0);
    // (max_plies=1 leaves the root unrefreshed: a PROOF_GUARD, as in v1)
    assert!(r.events.iter().all(|e| !matches!(e, ProofEvent::SolveGateDisagree { .. })));
}
#[test]
fn test_solve_gate__the_descent_ranks_the_tedious_child_last() {
    // v1 pins it through `_ranked_children` (PN-6.4, the descent); the same
    // edge-view gate decides the OR primary here: two children with the same
    // winning eval, the bare endgame priced dearer than the rich middlegame.
    let mut t = T::new();
    let root = t.pos_fen(Some(START), false, Status::Unknown, None);
    let bare = t.pos_fen(Some(BARE_BLACK), true, Status::Unknown, Some(1_200));
    let rich = t.pos_fen(Some(AFTER_E4), true, Status::Unknown, Some(1_200));
    t.edge(root, bare, mv("a1a2"));
    t.edge(root, rich, mv("b1b2"));
    let (mut e, mut o) = (Vec::new(), Vec::new());
    load_children(&t.g, &[root], &mut e, &mut o);
    let node = crate::graph::ProofGraph::node(&t.g, root);
    let (on, _) =
        compute_numbers(&t.g, Goal::WhiteWin, GateConfig { enabled: true }, root, node, &e, |_| None, Move::NONE, &Cycling::new());
    assert_eq!(on.selected, mv("b1b2"));
    let (off, _) = compute_numbers(&t.g, Goal::WhiteWin, GateConfig::default(), root, node, &e, |_| None, Move::NONE, &Cycling::new());
    assert_eq!(off.selected, mv("a1a2")); // a tie without the gate: edge order
}

// ---------------------------------------------------------------- PN-4.3 in-place mutation (no v1 test: spec gap)

#[test]
fn a_level_reads_updated_rows_but_not_created_ones() {
    // Level 1 holds X (child of P) and P.  Ordered P before X: P reads X's old
    // row.  Ordered X before P: P reads X's new row if X was updated, but its
    // edge view if X's row was created in this level.
    let build = |x_first: bool, x_has_row: bool| -> (u64, u64) {
        // P: White to move (OR); X: Black to move (AND), eval 1000, one child.
        let mut t = T::new();
        let (p, x) = if x_first {
            let x = t.pos(true, Status::Unknown, Some(1_000));
            (t.pos(false, Status::Unknown, None), x)
        } else {
            let p = t.pos(false, Status::Unknown, None);
            (p, t.pos(true, Status::Unknown, Some(1_000)))
        };
        let leaf = t.pos(false, Status::Unknown, Some(-1_000));
        t.edge(p, x, mv("a1a2"));
        t.edge(x, leaf, mv("b1b2"));
        let mut pr = proofs(RefreshConfig { max_plies: 1, ..RefreshConfig::default() });
        if x_has_row {
            pr.table_mut(1).unwrap().put(x, Row { pn: 77, dn: 77, expanded: true, selected: mv("b1b2"), born: 0, h: 0 });
        }
        pr.refresh(&t.g, &[p, x], 1, 0.0);
        let r = row(&pr, p).unwrap();
        (r.pn, r.dn)
    };
    // X processed first and updated: P sees X's new numbers, the sum/min of
    // its one child priced from its edge: eval -1000 at an OR node, band
    // (32, 2).
    assert_eq!(build(true, true), (32, 2));
    // X processed first and created: P prices X from its edge (eval 1000 at
    // an AND node: band (2, 16)).
    assert_eq!(build(true, false), (2, 16));
    // P processed first: P reads X's old row (77, 77).
    assert_eq!(build(false, true), (77, 77));
}

// ---------------------------------------------------------------- PN-8 writer hook

#[test]
fn after_batch_replays_the_calls_in_order() {
    let mut t = T::new();
    let (root, kids) = t.expanded_root();
    t.set_status(kids[3], Status::WhiteWin);
    let mut a = proofs(RefreshConfig::default());
    let mut b = proofs(RefreshConfig::default());
    let calls = vec![vec![kids[3], root], vec![kids[1]]];
    a.after_batch(&t.g, &calls, 1, 0.0);
    for c in &calls {
        b.refresh(&t.g, c, 1, 0.0);
    }
    assert!(a.table(1).unwrap().same_as(b.table(1).unwrap()));
    assert_eq!(row(&a, root).unwrap().pn, 0);
}

// ---------------------------------------------------------------- property tests

/// A random growing proof tree: each step lands on an unexpanded open
/// position, creates 1..6 children (some transpositions to existing nodes,
/// some closed), with random evals.  `cyclic` adds back edges.
struct Grow {
    t: T,
    rng: Rng,
    cyclic: bool,
}

impl Grow {
    fn new(seed: u64, cyclic: bool) -> Grow {
        let mut t = T::new();
        t.pos(false, Status::Unknown, Some(0));
        Grow { t, rng: Rng::new(seed), cyclic }
    }
    fn eval(&mut self) -> Option<i16> {
        if self.rng.chance(0.2) { None } else { Some(self.rng.below(4_000) as i16 - 2_000) }
    }
    /// One landing; returns the refresh seeds v1 would use (landed + closed).
    fn land(&mut self) -> Vec<PosId> {
        let n = self.t.g.len();
        let mut tries = 0;
        let p = loop {
            let id = PosId(self.rng.below(n));
            tries += 1;
            if self.t.g.core(id).status() == Status::Unknown && self.t.kids(id).is_empty() {
                break id;
            }
            if tries > 64 {
                break PosId(self.rng.below(n));
            }
        };
        let black = self.t.g.core(p).black_to_move();
        let e = self.eval();
        self.t.set_eval(p, e);
        let mut seeds = vec![p];
        let k = 1 + self.rng.below(6);
        let mut used: Vec<u64> = self.t.kids(p).iter().map(|e| e.child.0).collect();
        for i in 0..k {
            let m = Move::new(i as u8, (i + 20) as u8, 0);
            if self.t.kids(p).iter().any(|e| e.mv == m) {
                continue;
            }
            let child = if self.rng.chance(0.15) && n > 2 {
                // transposition: an existing node with the right side to move,
                // later than the parent (keeps the graph acyclic) unless cyclic
                let c = PosId(self.rng.below(n));
                let ok = self.t.g.core(c).black_to_move() != black && (self.cyclic || c.0 > p.0) && c != p && !used.contains(&c.0);
                if !ok {
                    continue;
                }
                c
            } else {
                let st = if self.rng.chance(0.08) {
                    [Status::WhiteWin, Status::BlackWin, Status::Draw][self.rng.below(3) as usize]
                } else {
                    Status::Unknown
                };
                let ev = self.eval();
                let c = self.t.pos(!black, st, ev);
                if st != Status::Unknown {
                    seeds.push(c);
                }
                c
            };
            used.push(child.0);
            self.t.edge(p, child, m);
        }
        seeds
    }
}

fn numbers_of(t: &ProofTable, ids: impl Iterator<Item = PosId>) -> Vec<(PosId, (u64, u64))> {
    ids.filter_map(|id| t.get(id).map(|r| (id, r.numbers()))).collect()
}

#[test]
fn property_incremental_at_rest_equals_rebuild_on_dags() {
    for seed in 1..=40u64 {
        let mut gr = Grow::new(seed, false);
        let mut p = proofs(RefreshConfig::uncapped());
        for step in 0..120u64 {
            let seeds = gr.land();
            let r = p.refresh(&gr.t.g, &seeds, step, 0.0);
            assert!(r.at_rest());
        }
        let (fresh, rep) = rebuild(&gr.t.g, &campaign(), GateConfig::default(), Scope::All, 0);
        assert_eq!(rep.unconverged, 0);
        let inc = p.table(1).unwrap();
        // Every row the incremental table holds with out-edges agrees.
        let mut buf = Vec::new();
        for id in inc.ids() {
            buf.clear();
            gr.t.g.children(id, &mut buf);
            if buf.is_empty() && gr.t.g.core(id).status() == Status::Unknown {
                continue; // a searched leaf: the rebuild gives it no row
            }
            let (a, b) = (inc.get(id).unwrap(), fresh.get(id));
            assert_eq!(Some(a.numbers()), b.map(|r| r.numbers()), "seed {seed} id {id}");
            assert_eq!(a.expanded, b.unwrap().expanded);
        }
    }
}

#[test]
fn property_refresh_is_idempotent() {
    for seed in 1..=30u64 {
        let mut gr = Grow::new(seed, seed % 2 == 0);
        let mut p = proofs(RefreshConfig::default());
        let mut all = Vec::new();
        for step in 0..60u64 {
            let s = gr.land();
            all.extend(s.iter().copied());
            p.refresh(&gr.t.g, &s, step, 0.0);
        }
        if seed % 2 == 1 {
            // acyclic and uncapped by size: a second refresh of everything changes nothing
            let mut q = p.clone();
            q.cfg = RefreshConfig::uncapped();
            q.refresh(&gr.t.g, &all, 999, 0.0);
            let snap = q.clone();
            assert_eq!(q.refresh(&gr.t.g, &all, 1000, 0.0).written, 0, "seed {seed}");
            assert!(q.table(1).unwrap().same_as(snap.table(1).unwrap()));
        }
    }
}

#[test]
fn property_batch_size_does_not_change_pn_dn_at_rest_on_dags() {
    for seed in 100..=130u64 {
        let mut gr = Grow::new(seed, false);
        let mut batches = Vec::new();
        for _ in 0..80 {
            batches.push(gr.land());
        }
        // one refresh per landing vs one refresh of every seed at the end
        let mut one = proofs(RefreshConfig::uncapped());
        for (i, b) in batches.iter().enumerate() {
            one.refresh(&gr.t.g, b, i as u64, 0.0);
        }
        let mut all = proofs(RefreshConfig::uncapped());
        let seeds: Vec<PosId> = batches.concat();
        all.refresh(&gr.t.g, &seeds, 0, 0.0);
        let ids: Vec<PosId> = one.table(1).unwrap().ids().collect();
        assert_eq!(
            numbers_of(one.table(1).unwrap(), ids.iter().copied()),
            numbers_of(all.table(1).unwrap(), ids.iter().copied()),
            "seed {seed}"
        );
    }
}

#[test]
fn property_key_order_and_id_order_agree_at_rest_on_dags() {
    use crate::graph::KeyOrdered;
    for seed in 200..=220u64 {
        let mut gr = Grow::new(seed, false);
        let mut batches = Vec::new();
        for _ in 0..60 {
            batches.push(gr.land());
        }
        let mut keys: Vec<u128> = (0..gr.t.g.len()).map(|i| (i as u128).wrapping_mul(0x9e37_79b9_7f4a_7c15) % 1_000_003).collect();
        keys.iter_mut().enumerate().for_each(|(i, k)| *k = *k * 1_000_000 + i as u128);
        let ko = KeyOrdered { graph: &gr.t.g, keys: &keys };
        let mut a = proofs(RefreshConfig::uncapped());
        let mut b = proofs(RefreshConfig::uncapped());
        for (i, s) in batches.iter().enumerate() {
            a.refresh(&gr.t.g, s, i as u64, 0.0);
            b.refresh(&ko, s, i as u64, 0.0);
        }
        let ids: Vec<PosId> = a.table(1).unwrap().ids().collect();
        assert_eq!(
            numbers_of(a.table(1).unwrap(), ids.iter().copied()),
            numbers_of(b.table(1).unwrap(), ids.iter().copied()),
            "seed {seed}"
        );
    }
}

// ---------------------------------------------------------------- loops: `exact` and `LoopRule::Exact`

/// The recurrences without any loop rule, from infinity down until nothing
/// changes: the reference for [`crate::exact`].
fn plain_recurrences(g: &MemGraph) -> std::collections::BTreeMap<u64, (u64, u64)> {
    let gate = GateConfig::default();
    let mut t = ProofTable::new();
    let rows: Vec<PosId> = (0..g.len()).map(PosId).filter(|&id| !t_kids(g, id).is_empty() || g.core(id).status() != Status::Unknown || id.0 == 0).collect();
    for &id in &rows {
        t.put(id, Row { pn: INF, dn: INF, expanded: true, selected: Move::NONE, born: 0, h: 0 });
    }
    let (mut edges, mut offsets) = (Vec::new(), Vec::new());
    load_children(g, &rows, &mut edges, &mut offsets);
    loop {
        let mut changed = false;
        for (i, &id) in rows.iter().enumerate() {
            let kids = &edges[offsets[i]..offsets[i + 1]];
            let node = crate::graph::ProofGraph::node(g, id);
            let (c, _) = compute_numbers(g, Goal::WhiteWin, gate, id, node, kids, |c| t.get(c), Move::NONE, &Cycling::new());
            let old = t.get(id).unwrap();
            if (c.pn, c.dn) != old.numbers() {
                t.put(id, Row { pn: c.pn, dn: c.dn, ..old });
                changed = true;
            }
        }
        if !changed {
            return rows.iter().map(|&id| (id.0, t.get(id).unwrap().numbers())).collect();
        }
    }
}

#[test]
fn exact_numbers_are_the_least_finite_proofs() {
    let mut looped = 0;
    for seed in 300..=420u64 {
        let mut gr = Grow::new(seed, seed % 4 != 0);
        for _ in 0..80 {
            gr.land();
        }
        let x = crate::exact::exact_numbers(&gr.t.g, &campaign(), GateConfig::default(), Scope::All);
        looped += x.loops_only[0] + x.loops_only[1];
        let want = plain_recurrences(&gr.t.g);
        assert_eq!(x.rows.len(), want.len());
        for (i, id) in x.rows.iter().enumerate() {
            let w = want[&id.0];
            for (have, w, loops) in [(x.pn[i], w.0, x.loops_only[0]), (x.dn[i], w.1, x.loops_only[1])] {
                // Without a finite proof only because of loops: 2^20 and up.
                assert!(have == w || (w == INF && loops > 0 && have >= PROOF_MAX_LEAF), "seed {seed} {id:?}: {have} for {w}");
            }
        }
        if seed % 4 == 0 {
            let (fresh, _) = rebuild(&gr.t.g, &campaign(), GateConfig::default(), Scope::All, 0);
            let (exact, _) = crate::exact::rebuild_exact(&gr.t.g, &campaign(), GateConfig::default(), Scope::All, 0);
            assert!(fresh.same_as(&exact), "seed {seed}: without loops both rebuilds agree");
        }
    }
    assert!(looped > 0, "no graph with a position whose every route loops");
}

/// Refreshed landing by landing, the corrected rule rests on the exact
/// numbers; v1's rule does not.
#[test]
fn the_exact_loop_rule_rests_on_the_exact_numbers() {
    let wrong = |loops: LoopRule| {
        let (mut wrong, mut rows, mut moving) = (0u64, 0u64, 0u64);
        for seed in 300..=420u64 {
            let mut gr = Grow::new(seed, true);
            let mut p = proofs(RefreshConfig { loops, max_revisits: 60, ..RefreshConfig::default() });
            for step in 0..80u64 {
                let s = gr.land();
                moving += u64::from(!p.refresh(&gr.t.g, &s, step, 0.0).at_rest());
            }
            let x = crate::exact::exact_numbers(&gr.t.g, &campaign(), GateConfig::default(), Scope::All);
            for (i, &id) in x.rows.iter().enumerate() {
                let Some(r) = p.table(1).unwrap().get(id) else { continue };
                let same = |a: u64, b: u64| a == b || (a >= PROOF_MAX_LEAF && b >= PROOF_MAX_LEAF);
                rows += 1;
                wrong += u64::from(!same(r.pn, x.pn[i]) || !same(r.dn, x.dn[i]));
            }
        }
        (wrong, rows, moving)
    };
    let (v1, exact) = (wrong(LoopRule::V1), wrong(LoopRule::Exact));
    println!("wrong rows, rows, refreshes not at rest: v1 {v1:?}, exact {exact:?}");
    assert!(v1.0 > 0);
    assert_eq!((exact.0, exact.2), (0, 0));
}

#[test]
fn property_cyclic_graphs_terminate_and_stay_in_range() {
    let mut fixpoints = 0;
    for seed in 300..=340u64 {
        let mut gr = Grow::new(seed, true);
        let mut p = proofs(RefreshConfig::default());
        let mut all = Vec::new();
        for step in 0..80u64 {
            let s = gr.land();
            all.extend(s.iter().copied());
            p.refresh(&gr.t.g, &s, step, 0.0);
        }
        for id in p.table(1).unwrap().ids() {
            let r = p.table(1).unwrap().get(id).unwrap();
            assert!(r.pn <= INF && r.dn <= INF);
            if gr.t.g.core(id).status() == Status::Unknown && !r.expanded {
                assert!(r.pn <= PROOF_MAX_LEAF && r.dn <= PROOF_MAX_LEAF && r.pn >= 1 && r.dn >= 1);
            }
        }
        if (0..16).any(|i| p.refresh(&gr.t.g, &all, 1_000 + i, 0.0).written == 0) {
            fixpoints += 1;
        }
        // the rebuild terminates too
        let (_, rep) = rebuild(&gr.t.g, &campaign(), GateConfig::default(), Scope::All, 0);
        assert!(rep.computations > 0);
    }
    // FINDING (not a port bug: `v1diff` reproduces v1 row for row on cyclic
    // graphs): v1's cycle rule (PN-3) is not a fixpoint rule in general.  Its
    // detection reads the current numbers, and pricing a cycling edge at
    // 2^20 changes those numbers, so on 7 of these 41 random cyclic graphs
    // repeated refreshes oscillate with period 2 (one node flips between
    // ~(36, 2) and ~(2^20 + 34, 1)), even uncapped.  The shuttle of
    // test_proof_cycles converges; general cycles need not.  Pinned so that
    // a change of the rule shows up here.
    assert_eq!(fixpoints, 34, "{fixpoints}/41 cyclic graphs reached a fixpoint in 16 passes");
}

#[test]
fn property_table_matches_a_plain_map() {
    let mut rng = Rng::new(7);
    let mut t = ProofTable::new();
    let mut m = std::collections::BTreeMap::new();
    for _ in 0..20_000 {
        let id = PosId(rng.below(3_000));
        match rng.below(5) {
            0 => {
                t.remove(id);
                m.remove(&id.0);
            }
            k => {
                let r = match k {
                    1 => Row::PROVED,
                    2 => Row::REFUTED,
                    _ => Row {
                        pn: if rng.chance(0.2) { 0 } else { rng.below(1 << 30) },
                        dn: if rng.chance(0.2) { INF } else { rng.below(1 << 30) },
                        expanded: rng.chance(0.5),
                        selected: if rng.chance(0.5) { Move::NONE } else { Move(rng.below(4096) as u16 + 1) },
                        born: rng.below(1000),
                        h: rng.below(32_000) as u16,
                    },
                };
                t.put(id, r);
                let implicit =
                    (r.same_values(&Row::PROVED) && r.h == Row::PROVED.h) || (r.same_values(&Row::REFUTED) && r.h == Row::REFUTED.h);
                m.insert(id.0, if implicit { Row { born: 0, ..r } } else { r });
            }
        }
    }
    assert_eq!(t.len(), m.len() as u64);
    for (&k, r) in &m {
        assert_eq!(t.get(PosId(k)), Some(*r));
    }
    assert_eq!(t.ids().map(|i| i.0).collect::<Vec<_>>(), m.keys().copied().collect::<Vec<_>>());
}

/// Owner, 1-Dec (production: g6 after 52a88beb..., 71d55f7e...): an open
/// Black-to-move position that is NOT expanded, whose few existing replies
/// (Na4, Nb5, Qd3) are all WHITE_WIN, is a frontier leaf, not "proved"
/// (v1 PN-4.1 step 3 gave 0 / INF from those replies).  Once its move list
/// is complete (`expanded`), the replies make its numbers.
#[test]
fn an_unexpanded_open_position_is_a_leaf_whatever_replies_exist() {
    let mut t = T::new();
    let root = t.pos(false, Status::Unknown, Some(150));
    let x = t.pos(true, Status::Unknown, Some(300));
    t.edge(root, x, mv("g7g6"));
    let mut replies = Vec::new();
    for m in ["b2a4", "b2b5", "d1d3"] {
        let c = t.pos(false, Status::WhiteWin, None);
        replies.push(Edge { child: c, mv: mv(m) });
    }
    // Replies that exist without the move list being complete.
    t.g.set_children(x, &replies).unwrap();
    assert!(!t.g.core(x).expanded());
    let c = Campaign::default_for(1, root);
    let gate = crate::gate::GateConfig { enabled: false };
    let (table, _) = crate::rebuild::rebuild(&t.g, &c, gate, crate::rebuild::Scope::Below(root), 0);
    let r = table.get(x).expect("x has a row");
    assert!(r.pn > 0 && r.dn > 0 && r.dn < INF, "a frontier leaf, not proved: {r:?}");
    assert!(!r.expanded);
    let leaf = crate::numbers::leaf_numbers(
        crate::numbers::LeafInput { black_to_move: true, status: Status::Unknown, eval_cp: Some(300) },
        c.goal,
        None,
        None,
        true,
    )
    .0;
    assert_eq!((r.pn, r.dn), leaf, "the leaf numbers of its own eval");
    let root_unexpanded_x = table.get(root).unwrap().numbers();
    assert_ne!(root_unexpanded_x.0, 0, "the root is not proved through it");
    // Expanded: the three replies are its whole move list, all won: proved.
    let mut core = t.g.core(x);
    core.set_flag(av2_model::record::F_EXPANDED, true);
    t.g.put_core(x, core).unwrap();
    let (table, _) = crate::rebuild::rebuild(&t.g, &c, gate, crate::rebuild::Scope::Below(root), 0);
    assert_eq!(table.get(x).unwrap().numbers(), (0, INF));
    assert_eq!(table.get(root).unwrap().numbers(), (0, INF));
}

// ---------------------------------------------------------------- display-only entropy (solver PLAN section 3)
//
// jean, 3-Dec-2026: an attacker (White) position is the min over every move
// that has a value (an unexplored one at the estimate from its own value);
// its own leaf only when no move has one.  A defender (Black) position is
// the log2-sum over its legal replies once one has been searched, else its
// own leaf.  A row equals the position after the move.

/// root (White, +900) -> A (Black, +1900, expanded: a1 +2000, a2 +2000
/// searched, a3 proven) and B (Black, +1000, a leaf nobody has explored).
struct EntropyTree {
    t: T,
    root: PosId,
    a: PosId,
    a1: PosId,
    a2: PosId,
    a3: PosId,
    b: PosId,
}

fn entropy_tree() -> EntropyTree {
    let mut t = T::new();
    let root = t.pos(false, Status::Unknown, Some(900));
    let a = t.pos(true, Status::Unknown, Some(1_900));
    let b = t.pos(true, Status::Unknown, Some(1_000));
    let a1 = t.pos(false, Status::Unknown, Some(2_000));
    let a2 = t.pos(false, Status::Unknown, Some(2_000));
    let a3 = t.pos(false, Status::WhiteWin, None);
    let m = moves20();
    t.edge(root, a, m[0]);
    t.edge(root, b, m[1]);
    t.edge(a, a1, m[2]);
    t.edge(a, a2, m[3]);
    t.edge(a, a3, m[4]);
    EntropyTree { t, root, a, a1, a2, a3, b }
}

fn t_kids(g: &MemGraph, id: PosId) -> Vec<Edge> {
    let mut es = Vec::new();
    g.children(id, &mut es);
    es
}

fn close(a: Option<f64>, b: f64) -> bool {
    a.is_some_and(|a| (a.is_infinite() && b.is_infinite()) || (a - b).abs() <= 1.0 / 32.0)
}

/// `bits` as the table stores it (1/32 bit).
fn qb(bits: f64) -> f64 {
    crate::entropy::decode(crate::entropy::encode(bits))
}

/// The stored leaf of an open position at `cp` for the target side.
fn lb(cp: i32) -> f64 {
    qb(crate::entropy::leaf_bits(Some(cp), None))
}

/// The stored defender sum of `hs` (stored values themselves).
fn dsum(hs: impl IntoIterator<Item = f64>) -> f64 {
    qb(crate::entropy::defender_bits(hs))
}

/// jean's invariants (3-Dec-2026), through the functions the page and the
/// API read, at a fixed state:
///
/// - every row equals the position after the move: H(P, m) == H(P after m);
/// - White: H(P) = the min of its rows with a value (its own leaf when none
///   has), so H(P) <= H(P_i) for every child with a value;
/// - Black: H(P) = the log2-sum of its rows once a reply has been searched
///   (else its own leaf), so H(P) >= H(P_i) for every child;
/// - a position at or below 0 is +inf.
fn assert_entropy_invariants(p: &Proofs, g: &MemGraph, ids: &[PosId]) {
    let goal = campaign().goal;
    let leaf = |id: PosId| {
        let known = crate::graph::ProofGraph::known_cp(g, id);
        crate::entropy::decode(crate::entropy::encode(crate::entropy::leaf_bits(goal.attacker_score(known), None)))
    };
    let table = |x: PosId| p.table(1).and_then(|t| t.get(x));
    // A child's value of its own (not the one its parents' rows give it).
    let own = |c: PosId| crate::refresh::own_entropy(g, goal, c, &table);
    let parents = |c: PosId| {
        let mut ps = Vec::new();
        g.parents(c, &mut ps);
        ps.len()
    };
    for &id in ids {
        let node = crate::graph::ProofGraph::node(g, id);
        let kids = t_kids(g, id);
        let rows: Vec<Option<f64>> = kids.iter().map(|e| p.row_entropy(g, id, e)).collect();
        for (e, row) in kids.iter().zip(&rows) {
            // A child with no value of its own and several parents takes the
            // cheapest of their rows: only one of them can match.
            if own(e.child).is_some() || parents(e.child) <= 1 {
                assert_eq!(*row, p.entropy_for(g, e.child), "{id:?} -> {:?}: row vs the child's block", e.child);
            }
        }
        if node.status != Status::Unknown || kids.is_empty() {
            continue;
        }
        let have = p.entropy_for(g, id);
        let known = crate::graph::ProofGraph::known_cp(g, id);
        if matches!(goal.attacker_score(known), Some(s) if s <= 0) {
            assert_eq!(have, Some(f64::INFINITY), "{id:?}: at or below 0");
            continue;
        }
        let kid_values: Vec<f64> = kids.iter().filter_map(|e| own(e.child)).collect();
        if goal.is_or_node(node.black_to_move) {
            let vals: Vec<f64> = rows.iter().flatten().copied().collect();
            if vals.is_empty() {
                if crate::refresh::own_search(g, id) {
                    assert!(close(have, leaf(id)), "{id:?}: no move with a value: its own leaf");
                }
                continue;
            }
            assert!(close(have, crate::entropy::attacker_bits(vals.clone())), "{id:?}: {have:?} vs min {vals:?}");
            for v in kid_values {
                assert!(have.unwrap() <= v + 1.0 / 32.0, "{id:?}: White {have:?} above a child at {v}");
            }
        } else if kids.iter().any(|e| crate::refresh::own_search(g, e.child)) {
            let vals: Vec<f64> = rows.iter().map(|r| r.unwrap()).collect();
            assert!(close(have, crate::entropy::defender_bits(vals.clone())), "{id:?}: {have:?} vs sum {vals:?}");
            for v in kid_values {
                assert!(have.unwrap() >= v - 1.0 / 32.0, "{id:?}: Black {have:?} below a child at {v}");
            }
        } else if crate::refresh::own_search(g, id) {
            assert!(close(have, leaf(id)), "{id:?}: an unexplored defender is its own leaf");
        }
    }
}

/// jean's invariants (3-Dec-2026) on every position of grown random graphs
/// (transpositions, closed children, evals on both sides of 0, positions
/// with no eval), after incremental refreshes and after a rebuild.
#[test]
fn property_entropy_invariants_hold_on_grown_graphs() {
    for seed in 1..=25u64 {
        let mut gr = Grow::new(seed, false);
        let mut p = proofs(RefreshConfig::uncapped());
        for step in 0..80u64 {
            let seeds = gr.land();
            p.refresh(&gr.t.g, &seeds, step, 0.0);
        }
        let ids: Vec<PosId> = (0..gr.t.g.len()).map(PosId).collect();
        let (fresh, _) = rebuild(&gr.t.g, &campaign(), GateConfig::default(), Scope::All, 0);
        let mut q = proofs(RefreshConfig::default());
        q.set_table(1, fresh);
        assert_entropy_invariants(&q, &gr.t.g, &ids);
        assert_entropy_invariants(&p, &gr.t.g, &ids);
        let finite = ids.iter().filter(|&&id| q.entropy_for(&gr.t.g, id).is_some_and(f64::is_finite)).count();
        assert!(finite > 0, "seed {seed}: not every position is null or infinite");
    }
}

#[test]
fn entropy_is_computed_by_the_refresh_next_to_the_numbers() {
    let e = entropy_tree();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 1, 0.0);
    assert_eq!(p.entropy_for(&e.t.g, e.a1), Some(lb(2_000)), "+2000 -> its leaf");
    assert_eq!(p.entropy_for(&e.t.g, e.a3), Some(0.0), "a proven win");
    // Defender: the two +2000 leaves summed in base 2, the proven reply left out.
    let a = dsum([lb(2_000), lb(2_000)]);
    assert_eq!(p.entropy_for(&e.t.g, e.a), Some(a));
    // B is a defender nobody has explored: its own leaf (+1000), on its
    // block and on its row.
    assert_eq!(p.entropy_for(&e.t.g, e.b), Some(lb(1_000)));
    assert_eq!(p.row_entropy(&e.t.g, e.root, &Edge { child: e.b, mv: moves20()[1] }), Some(lb(1_000)));
    assert!(a < lb(1_000));
    assert_eq!(p.entropy_for(&e.t.g, e.root), Some(a));
    assert_entropy_invariants(&p, &e.t.g, &[e.root, e.a, e.a1, e.a2, e.a3, e.b]);
}

#[test]
fn the_rebuild_gives_the_same_entropy() {
    let e = entropy_tree();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 1, 0.0);
    for scope in [Scope::All, Scope::Below(e.root)] {
        let (table, _) = rebuild(&e.t.g, &campaign(), GateConfig::default(), scope, 0);
        let mut q = proofs(RefreshConfig::default());
        q.set_table(1, table);
        for id in [e.root, e.a, e.a1, e.a2, e.a3, e.b] {
            assert_eq!(q.entropy_for(&e.t.g, id), p.entropy_for(&e.t.g, id), "{id:?}");
        }
    }
}

#[test]
fn entropy_never_changes_the_numbers() {
    let e = entropy_tree();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 1, 0.0);
    let mut q = proofs(RefreshConfig::default());
    q.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 1, 0.0);
    let ids: Vec<PosId> = q.table(1).unwrap().ids().collect();
    for id in ids {
        q.table_mut(1).unwrap().set_h(id, 0);
    }
    q.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 2, 0.0);
    for id in [e.root, e.a] {
        assert_eq!(row(&p, id).unwrap().numbers(), row(&q, id).unwrap().numbers());
    }
}

/// An eval that moves inside one eval band leaves pn/dn as they were, so the
/// numbers' refresh stops at once; the entropy still reaches the ancestors.
#[test]
fn an_eval_change_inside_a_band_still_reaches_the_ancestors() {
    let mut e = entropy_tree();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 1, 0.0);
    let before = (row(&p, e.a).unwrap().numbers(), row(&p, e.root).unwrap().numbers());
    e.t.set_eval(e.a1, Some(1_600));
    let rep = p.refresh(&e.t.g, &[e.a1], 2, 0.0);
    assert_eq!(rep.written, 0, "no number changed");
    assert_eq!((row(&p, e.a).unwrap().numbers(), row(&p, e.root).unwrap().numbers()), before);
    assert_eq!(p.entropy_for(&e.t.g, e.a1), Some(lb(1_600)), "+1600 -> its leaf");
    let want = dsum([lb(1_600), lb(2_000)]);
    assert!(want < lb(1_000), "the root still takes A");
    assert!(close(p.entropy_for(&e.t.g, e.a), want));
    assert!(close(p.entropy_for(&e.t.g, e.root), want));
}

#[test]
fn a_reply_at_or_below_zero_or_a_draw_makes_the_defender_infinite() {
    let mut e = entropy_tree();
    e.t.set_eval(e.a2, Some(0));
    let (table, _) = rebuild(&e.t.g, &campaign(), GateConfig::default(), Scope::All, 0);
    let mut q = proofs(RefreshConfig::default());
    q.set_table(1, table);
    assert_eq!(q.entropy_for(&e.t.g, e.a), Some(f64::INFINITY));
    assert!(close(q.entropy_for(&e.t.g, e.root), lb(1_000)), "White takes its other move, B (+1000)");
    e.t.set_eval(e.a2, Some(2_000));
    e.t.set_status(e.a2, Status::Draw);
    let (table, _) = rebuild(&e.t.g, &campaign(), GateConfig::default(), Scope::All, 0);
    q.set_table(1, table);
    assert_eq!(q.entropy_for(&e.t.g, e.a), Some(f64::INFINITY));
    // An unsearched reply takes the eval of the node being computed, its
    // parent (+1900), here and on that node's rows.
    e.t.set_status(e.a2, Status::Unknown);
    e.t.set_eval(e.a2, None);
    let (table, _) = rebuild(&e.t.g, &campaign(), GateConfig::default(), Scope::All, 0);
    q.set_table(1, table);
    let want = dsum([lb(2_000), lb(1_900)]);
    assert!(close(q.entropy_for(&e.t.g, e.a), want), "{:?}", q.entropy_for(&e.t.g, e.a));
    let row = q.row_entropy(&e.t.g, e.a, &Edge { child: e.a2, mv: moves20()[3] });
    assert!(close(row, lb(1_900)), "{row:?}");
    assert_eq!(q.entropy_for(&e.t.g, e.a2), row, "its own page: nothing searched there, its parent's row");
}

#[test]
fn entropy_rows_and_nodes_agree_after_refreshes_and_rebuilds() {
    let mut e = entropy_tree();
    // a1 expanded too: two Black replies nobody has explored.
    let a1x = e.t.pos(true, Status::Unknown, Some(1_200));
    let a1y = e.t.pos(true, Status::Unknown, Some(2_500));
    let m = moves20();
    e.t.edge(e.a1, a1x, m[5]);
    e.t.edge(e.a1, a1y, m[6]);
    let all = [e.root, e.a, e.a1, e.a2, e.a3, e.b, a1x, a1y];
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&e.t.g, &[a1x, a1y, e.a2, e.a3, e.b], 1, 0.0);
    assert_entropy_invariants(&p, &e.t.g, &all);
    assert_eq!(p.entropy_for(&e.t.g, e.a1), Some(lb(2_500)), "a1: the min of its unexplored moves' estimates (+2500)");
    for (seq, (id, ev)) in
        [(a1y, Some(1_700)), (e.a2, Some(1_500)), (e.b, Some(450)), (a1x, Some(3_000)), (e.a2, None)].into_iter().enumerate()
    {
        e.t.set_eval(id, ev);
        p.refresh(&e.t.g, &[id], seq as u64 + 2, 0.0);
        p.touch_entropy(&e.t.g, &[id]);
        assert_entropy_invariants(&p, &e.t.g, &all);
    }
    let (table, _) = rebuild(&e.t.g, &campaign(), GateConfig::default(), Scope::All, 9);
    let mut q = proofs(RefreshConfig::default());
    q.set_table(1, table);
    assert_entropy_invariants(&q, &e.t.g, &all);
    for id in all {
        assert_eq!(p.entropy_for(&e.t.g, id), q.entropy_for(&e.t.g, id), "{id:?}: incremental vs rebuild");
    }
}

#[test]
fn a_position_without_a_row_is_priced_by_the_same_rules() {
    let e = entropy_tree();
    let p = proofs(RefreshConfig::default());
    assert_eq!(p.entropy_for(&e.t.g, e.a1), Some(lb(2_000)), "a searched attacker leaf");
    assert_eq!(p.entropy_for(&e.t.g, e.b), Some(lb(1_000)), "an unexplored defender: its own leaf");
    assert!(close(p.entropy_for(&e.t.g, e.a), dsum([lb(2_000), lb(2_000)])), "combined now from its moves");
    assert_eq!(p.entropy_for(&e.t.g, e.a3), Some(0.0));
    assert_eq!(p.entropy_for(&e.t.g, PosId(10_000)), None);
    let mut off = campaign();
    off.active = false;
    assert_eq!(Proofs::new(vec![off], RefreshConfig::default()).entropy_for(&e.t.g, e.a1), None);
}

/// jean, 2-Dec-2026: (1) a child whose best known value (the score) is at or
/// below 0 for the target side is +inf, even when its own eval is positive;
/// (2) an attacker's move with no value at all is out of the min.
#[test]
fn entropy_follows_the_score_and_skips_unexplored_attacker_moves() {
    let mut e = entropy_tree();
    let u = e.t.pos(true, Status::Unknown, None);
    e.t.edge(e.root, u, moves20()[7]);
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 1, 0.0);
    assert_eq!(p.row_entropy(&e.t.g, e.root, &Edge { child: u, mv: moves20()[7] }), None, "a move with no value");
    assert_eq!(p.entropy_for(&e.t.g, e.root), Some(dsum([lb(2_000), lb(2_000)])));
    // A's backed value turns to -30 for White; its eval stays +1900.
    let mut c = e.t.g.core(e.a);
    c.backed_eval = -30;
    e.t.g.put_core(e.a, c).unwrap();
    p.touch_entropy(&e.t.g, &[e.a]);
    assert_eq!(p.row_entropy(&e.t.g, e.root, &Edge { child: e.a, mv: moves20()[0] }), Some(f64::INFINITY));
    assert_eq!(p.entropy_for(&e.t.g, e.a), Some(f64::INFINITY));
    assert!(lb(900) > lb(1_000));
    assert!(close(p.entropy_for(&e.t.g, e.root), lb(1_000)), "White takes B (+1000), no cap by its own +900");
}

/// jean, 2-Dec-2026: a defender's unsearched reply is priced from the LAST
/// line of the defender's MultiPV analysis, a mate line by its
/// mate-converted eval; without an analysis, from the defender's value.
#[test]
fn an_unvalued_reply_takes_the_last_multipv_line() {
    let mut e = entropy_tree();
    e.t.set_eval(e.a2, None);
    let fallback_row = |e: &EntropyTree| {
        let (table, _) = rebuild(&e.t.g, &campaign(), GateConfig::default(), Scope::All, 0);
        let mut q = proofs(RefreshConfig::default());
        q.set_table(1, table);
        assert_entropy_invariants(&q, &e.t.g, &[e.root, e.a]);
        q.row_entropy(&e.t.g, e.a, &Edge { child: e.a2, mv: moves20()[3] })
    };
    assert!(close(fallback_row(&e), lb(1_900)), "no analysis: A's own value");
    e.t.set_analysis(
        e.a,
        &serde_json::json!([
            {"move": "a1a2", "eval_cp": 2400},
            {"move": "b1b2", "eval_cp": 2100},
            {"move": "c1c2", "eval_cp": 9997, "mate": 3},
            {"move": "d1d2", "eval_cp": 1000, "prior_pass": true},
        ]),
    );
    // A mate line is past LEAF_PROVEN_CP: the reply is priced as proven.
    assert_eq!(lb(9_997), 0.0);
    assert_eq!(fallback_row(&e), Some(lb(9_997)), "priced from the mate line");
}

#[test]
fn the_last_multipv_line_value() {
    use crate::graph::last_line_cp;
    let v = serde_json::json!([{"eval_cp": 30}, {"eval_cp": -12}, {"eval_cp": 500, "prior_pass": true}]);
    assert_eq!(last_line_cp(&v), Some(-12));
    assert_eq!(last_line_cp(&serde_json::json!([{"eval_cp": 30}, {"mate": 4}])), Some(9_996));
    assert_eq!(last_line_cp(&serde_json::json!([{"mate": -2}])), Some(-9_998));
    assert_eq!(last_line_cp(&serde_json::json!([])), None);
    assert_eq!(last_line_cp(&serde_json::json!({"x": 1})), None);
}

/// jean, 2-Dec-2026: the writer changes backed values after the cascade
/// without a proof refresh, and the entropy reads them.  `touch_entropy`
/// recomputes the touched positions and their parents.
#[test]
fn a_backed_change_without_a_refresh_is_caught_by_touch_entropy() {
    let mut e = entropy_tree();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 1, 0.0);
    let mut c = e.t.g.core(e.a1);
    c.backed_eval = 500;
    e.t.g.put_core(e.a1, c).unwrap();
    // Every row is read from the table: until the touch, a1 (and so A and
    // the root) still read the +2000 they had.
    assert_eq!(p.entropy_for(&e.t.g, e.a1), Some(lb(2_000)), "stale before the touch");
    p.touch_entropy(&e.t.g, &[e.a1]);
    assert_eq!(p.entropy_for(&e.t.g, e.a1), Some(lb(500)), "+500 -> its leaf");
    let want = dsum([lb(500), lb(2_000)]);
    assert!(close(p.entropy_for(&e.t.g, e.a), want), "{:?}", p.entropy_for(&e.t.g, e.a));
    assert!(want > lb(1_000));
    assert!(close(p.entropy_for(&e.t.g, e.root), lb(1_000)), "the root moves to B (+1000)");
    assert_entropy_invariants(&p, &e.t.g, &[e.root, e.a, e.a1, e.a2, e.a3, e.b]);
}

/// jean, 3-Dec-2026: an unexplored move's estimate is part of the parent's
/// value, so an eval change on that child (recorded by the writer's
/// `Touch`) must reach the parent.
#[test]
fn an_unexplored_childs_eval_change_reaches_the_parent() {
    let mut e = entropy_tree();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 1, 0.0);
    assert_eq!(p.entropy_for(&e.t.g, e.root), Some(dsum([lb(2_000), lb(2_000)])));
    let mut c = e.t.g.core(e.b);
    c.eval_cp = 2_500;
    e.t.g.put_core(e.b, c).unwrap();
    p.touch_entropy(&e.t.g, &[e.b]);
    assert_eq!(p.entropy_for(&e.t.g, e.b), Some(lb(2_500)));
    assert!(lb(2_500) < dsum([lb(2_000), lb(2_000)]));
    assert_eq!(p.entropy_for(&e.t.g, e.root), Some(lb(2_500)), "the root takes B's new estimate");
    assert_entropy_invariants(&p, &e.t.g, &[e.root, e.a, e.b]);
}

/// jean, 2-Dec-2026 (bmanbj's 6.6 -> 7+): queueing replies must not raise
/// the entropy.  A Black position is its own leaf until one of its replies
/// has been searched (jean, 3-Dec), then combines; its White parent follows.
#[test]
fn queueing_replies_changes_nothing_until_one_is_searched() {
    let mut t = T::new();
    let root = t.pos(false, Status::Unknown, Some(900));
    let p = t.pos(true, Status::Unknown, Some(1_000));
    let m = moves20();
    t.edge(root, p, m[0]);
    let mut pr = proofs(RefreshConfig::default());
    pr.refresh(&t.g, &[p], 1, 0.0);
    let leaf = lb(1_000);
    assert!(close(pr.entropy_for(&t.g, root), leaf), "White takes its move's estimate: {:?}", pr.entropy_for(&t.g, root));
    assert_eq!(pr.entropy_for(&t.g, p), Some(leaf), "an unexplored Black position is its own leaf (+1000)");
    // All its replies are queued: edges, no search.
    let replies: Vec<PosId> = (0..20)
        .map(|i| {
            let c = t.pos(false, Status::Unknown, None);
            t.edge(p, c, m[i]);
            c
        })
        .collect();
    pr.refresh(&t.g, &[p], 2, 0.0);
    pr.touch_entropy(&t.g, &replies);
    assert!(close(pr.entropy_for(&t.g, root), leaf), "queued replies change nothing");
    assert_eq!(pr.entropy_for(&t.g, p), Some(leaf));
    assert_eq!(pr.entropy_for(&t.g, replies[0]), Some(leaf), "an unsearched reply: its parent's row (P's +1000)");
    // The first reply returns a search (the writer records it).
    let mut c = t.g.core(replies[0]);
    c.eval_cp = 1_600;
    t.g.put_core(replies[0], c).unwrap();
    t.set_searched(replies[0], true);
    pr.touch_entropy(&t.g, &[replies[0]]);
    let rows: Vec<f64> = t_kids(&t.g, p).iter().map(|k| pr.row_entropy(&t.g, p, k).unwrap()).collect();
    assert!(close(Some(rows[0]), lb(1_600)), "the searched reply at its own value: {rows:?}");
    assert!(rows[1..].iter().all(|&r| close(Some(r), lb(1_000))), "the others from P's +1000: {rows:?}");
    let explored = crate::entropy::defender_bits(rows.clone());
    assert!(close(pr.entropy_for(&t.g, p), explored), "P combines its replies now");
    assert!(close(pr.entropy_for(&t.g, root), explored), "and White combines over it");
    assert_eq!(pr.entropy_for(&t.g, replies[0]), Some(rows[0]), "row = the child's own value");
    let (table, _) = rebuild(&t.g, &campaign(), GateConfig::default(), Scope::All, 3);
    let mut q = proofs(RefreshConfig::default());
    q.set_table(1, table);
    assert_eq!(q.entropy_for(&t.g, p), pr.entropy_for(&t.g, p));
    assert_eq!(q.entropy_for(&t.g, root), pr.entropy_for(&t.g, root));
}

/// #509 rollback, 2-Dec-2026: on production every entropy came back null.
/// A position imported from v1 may carry its eval (and analysis) with no
/// search weight recorded: it still counts as searched, so its Black parent
/// is explored and the tree gets finite values.
#[test]
fn an_imported_position_with_an_eval_counts_as_searched() {
    let mut e = entropy_tree();
    for id in [e.root, e.a, e.a1, e.a2, e.b] {
        e.t.set_searched(id, false); // no nodes_invested on the record
    }
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 1, 0.0);
    assert!(crate::refresh::own_search(&e.t.g, e.a1), "an own eval is an own search");
    assert_eq!(p.entropy_for(&e.t.g, e.a1), Some(lb(2_000)));
    let a = dsum([lb(2_000), lb(2_000)]);
    assert_eq!(p.entropy_for(&e.t.g, e.a), Some(a), "A is explored by its evaluated replies");
    assert_eq!(p.entropy_for(&e.t.g, e.root), Some(a));
    assert_entropy_invariants(&p, &e.t.g, &[e.root, e.a, e.a1, e.a2, e.a3, e.b]);
}

/// Before the startup rebuild is installed the table is (nearly) empty:
/// the page still shows finite values, and the header agrees with its rows.
#[test]
fn before_the_tables_are_built_the_page_combines_live() {
    let e = entropy_tree();
    let p = proofs(RefreshConfig::default());
    let rows: Vec<Option<f64>> = t_kids(&e.t.g, e.root).iter().map(|k| p.row_entropy(&e.t.g, e.root, k)).collect();
    let a = dsum([lb(2_000), lb(2_000)]);
    assert_eq!(rows, vec![Some(a), Some(lb(1_000))], "A combined live, B unexplored: its own leaf");
    assert_eq!(p.entropy_for(&e.t.g, e.root), Some(a), "the min of the rows shown");
}

/// Reported 5-Dec-2026 (1.Nf3 f6 2.Nc3 Nc6 3.Nd5 e6 4.Nc7 Nh6 5.g4 b5): the
/// row 5...b5 showed fewer bits than the page after 5...b5 (39.3 vs 40.47
/// under the old leaf rule).  The position after b5 (C, White to move) had
/// moves but no stored row, and every move was unexplored.  Its move Ng5
/// has a claim of +2035, but the position after Ng5 (X1) has searched
/// replies and combines to more than that claim's leaf; h4 (X2) is a plain
/// leaf at its claim (+1977).  The parent's row read C one level shallower than
/// C's own page (X1 at its claim's leaf), and the parent's stored value read
/// C as its own leaf.  Now the row, C's page and the parent's stored value
/// are the same function.
#[test]
fn a_rowless_child_is_read_by_its_parents_as_its_own_page_shows_it() {
    let mut t = T::new();
    t.g.set_claims_on_edges(true).unwrap();
    let m = moves20();
    let root = t.pos(false, Status::Unknown, Some(900));
    let g = t.pos(true, Status::Unknown, Some(1_900)); // after 5.g4, Black to move
    let s = t.pos(false, Status::Unknown, Some(2_000)); // another reply, searched
    let c = t.pos(false, Status::Unknown, Some(1_900)); // after 5...b5, no row
    let x1 = t.pos(true, Status::Unknown, None); // after Ng5: unexplored, replies
    let x2 = t.pos(true, Status::Unknown, None); // after h4: unexplored leaf
    let r1 = t.pos(false, Status::Unknown, Some(1_800));
    let r2 = t.pos(false, Status::Unknown, Some(1_800));
    t.edge(root, g, m[0]);
    t.edge(g, c, m[1]);
    t.edge(g, s, m[2]);
    t.edge(c, x1, m[3]);
    t.edge(c, x2, m[4]);
    t.edge(x1, r1, m[5]);
    t.edge(x1, r2, m[6]);
    t.g.put_claim(c, m[3], 2_035).unwrap();
    t.g.put_claim(c, m[4], 1_977).unwrap();
    let all = [root, g, s, c, x1, x2, r1, r2];

    let mut p = proofs(RefreshConfig::default());
    p.refresh(&t.g, &[s, g], 1, 0.0);
    assert!(row(&p, g).is_some() && row(&p, root).is_some(), "the parent and the root have rows");
    assert!(row(&p, c).is_none() && row(&p, x1).is_none(), "C and X1 have none");

    let claim_leaf = lb(2_035); // Ng5's claim
    let h4 = lb(1_977);
    let x1_combined = dsum([lb(1_800), lb(1_800)]);
    assert!(x1_combined > claim_leaf && x1_combined > h4);
    assert!(h4 - claim_leaf > 1.0 / 32.0, "the claim's leaf is told apart from h4's");
    let b5 = Edge { child: c, mv: m[1] };
    // C's own page: the min of its rows, X1 combined from its replies.
    let page = p.entropy_for(&t.g, c);
    assert!(close(page, h4), "C's page: {page:?}");
    assert!(close(p.row_entropy(&t.g, c, &Edge { child: x1, mv: m[3] }), x1_combined));
    // The row 5...b5 equals C's page, not Ng5's claim leaf.
    let shown = p.row_entropy(&t.g, g, &b5);
    assert_eq!(shown, page, "row 5...b5 vs the page after it");
    assert!(!close(shown, claim_leaf), "never the claim's leaf of a move whose child combines higher");
    // The parent's stored value combines the rows it shows, the row-less C
    // included (a row of each kind: C without a stored row, S with one).
    let rows: Vec<f64> = t_kids(&t.g, g).iter().map(|k| p.row_entropy(&t.g, g, k).unwrap()).collect();
    assert_eq!(rows[1], p.entropy_for(&t.g, s).unwrap(), "S's row is its stored row");
    let stored = crate::entropy::decode(row(&p, g).unwrap().h);
    assert!(close(Some(stored), crate::entropy::defender_bits(rows.clone())), "stored {stored} vs rows {rows:?}");
    assert_eq!(p.row_entropy(&t.g, root, &Edge { child: g, mv: m[0] }), p.entropy_for(&t.g, g), "a row with a stored child");
    assert_entropy_invariants(&p, &t.g, &all);

    // A change two row-less levels down (X1's replies) reaches the stored
    // parent through C and X1 (replies good enough that X1's sum drops
    // below h4).
    t.set_eval(r1, Some(4_000));
    t.set_eval(r2, Some(4_000));
    p.touch_entropy(&t.g, &[r1, r2]);
    let x1_now = dsum([lb(4_000), lb(4_000)]);
    assert!(x1_now < h4);
    assert!(close(p.entropy_for(&t.g, c), x1_now), "C now takes Ng5: {:?}", p.entropy_for(&t.g, c));
    assert_eq!(p.row_entropy(&t.g, g, &b5), p.entropy_for(&t.g, c));
    let rows: Vec<f64> = t_kids(&t.g, g).iter().map(|k| p.row_entropy(&t.g, g, k).unwrap()).collect();
    let stored = crate::entropy::decode(row(&p, g).unwrap().h);
    assert!(close(Some(stored), crate::entropy::defender_bits(rows.clone())), "stored {stored} vs rows {rows:?}");
    assert_entropy_invariants(&p, &t.g, &all);

    // The rebuild (every position with moves gets a row) agrees.
    let (table, _) = rebuild(&t.g, &campaign(), GateConfig::default(), Scope::All, 2);
    let mut q = proofs(RefreshConfig::default());
    q.set_table(1, table);
    assert!(row(&q, c).is_some());
    assert_entropy_invariants(&q, &t.g, &all);
    for id in all {
        assert_eq!(q.entropy_for(&t.g, id), p.entropy_for(&t.g, id), "{id:?}: incremental vs rebuild");
    }
}

/// jean, 2-Dec-2026 (rnb1kb1r/pp1q1Npp/... w, 38.9 over 42.0 after Qh5 Qe7):
/// a White position whose cheapest move leads to a Black position with one
/// unresolved reply (every other reply a proven win) equals that reply's
/// value: White = Black = the position after the reply.
#[test]
fn a_single_open_reply_carries_its_value_up() {
    let mut t = T::new();
    let a = t.pos(false, Status::Unknown, Some(2_058));
    let b = t.pos(true, Status::Unknown, Some(2_058));
    let other = t.pos(true, Status::Unknown, Some(1_795));
    let c = t.pos(false, Status::Unknown, Some(2_058));
    let m = moves20();
    t.edge(a, b, m[0]);
    t.edge(a, other, m[1]);
    t.edge(b, c, m[2]);
    for &mv in &m[3..10] {
        let won = t.pos(false, Status::WhiteWin, None);
        t.edge(b, won, mv);
    }
    let o1 = t.pos(false, Status::Unknown, Some(1_600));
    t.edge(other, o1, m[10]);
    let mut p = proofs(RefreshConfig::default());
    let seeds: Vec<PosId> = (0..t.g.len()).map(PosId).collect();
    p.refresh(&t.g, &seeds, 1, 0.0);
    let hc = p.entropy_for(&t.g, c).unwrap();
    assert_eq!(p.entropy_for(&t.g, b), Some(hc), "the proven replies cost nothing");
    assert_eq!(p.entropy_for(&t.g, a), Some(hc), "the min comes through that move");
    assert_entropy_invariants(&p, &t.g, &[a, b, other, c]);
}

/// Reproduction of production's "every entropy_bits null" under the #509
/// rules (2-Dec-2026, rolled back twice).  Shape taken from production's
/// own answers (public `api/query`, #508 rules): after 1.Nf3 Black has
/// three open replies, one of which (1...e5) is already +inf under #508,
/// and the root is finite only through a move (1.e3) whose subtree is
/// rescued by White positions that still have an unexplored Black move.
///
/// The mechanism: a Black position is +inf as soon as one reply is +inf,
/// and a White position is +inf when every move it counts is +inf.  #508
/// counted an unexplored Black move as a leaf priced from its own value,
/// which kept such White positions finite.  #509 counts only explored
/// Black moves, so a White position whose explored moves are all +inf
/// becomes +inf even though it has unexplored, promising moves; the +inf
/// climbs through every Black position above it and reaches the root.
#[test]
fn reproduction_509_an_explored_tree_stays_finite() {
    let mut t = T::new();
    let m = moves20();
    // A Black position that is +inf: explored, one reply holds for Black.
    let lost_black = |t: &mut T| {
        let d = t.pos(true, Status::Unknown, Some(300));
        let good = t.pos(false, Status::Unknown, Some(-150));
        let fine = t.pos(false, Status::Unknown, Some(900));
        t.edge(d, good, moves20()[0]);
        t.edge(d, fine, moves20()[1]);
        d
    };
    let root = t.pos(false, Status::Unknown, Some(1_176));
    // 1.e3: Black's position after it has one open reply, a White position
    // w1 with one explored (+inf) and one unexplored (+700) Black move.
    let d_e3 = t.pos(true, Status::Unknown, Some(490));
    let w1 = t.pos(false, Status::Unknown, Some(490));
    let e1 = lost_black(&mut t);
    let e2 = t.pos(true, Status::Unknown, Some(700));
    t.edge(root, d_e3, m[0]);
    t.edge(d_e3, w1, m[1]);
    t.edge(w1, e1, m[2]);
    t.edge(w1, e2, m[3]);
    for &mv in &m[4..8] {
        let won = t.pos(false, Status::WhiteWin, None);
        t.edge(d_e3, won, mv);
    }
    // 1.Nf3: one open reply leads to a White position whose only explored
    // Black move is +inf (1...e5 on production).
    let d_nf3 = t.pos(true, Status::Unknown, Some(1_176));
    let x = t.pos(false, Status::Unknown, Some(1_253));
    let ex = lost_black(&mut t);
    let ux = t.pos(true, Status::Unknown, Some(1_253));
    t.edge(root, d_nf3, m[8]);
    t.edge(d_nf3, x, m[9]);
    t.edge(x, ex, m[10]);
    t.edge(x, ux, m[11]);
    let mut p = proofs(RefreshConfig::default());
    let (table, _) = rebuild(&t.g, &campaign(), GateConfig::default(), Scope::Below(root), 0);
    p.set_table(1, table);
    // jean, 3-Dec: an unexplored move counts at the estimate from its own
    // value, so w1 is its unexplored +700 move (not +inf because its one
    // explored try failed), and 1.e3, 1.Nf3 and the root stay finite.
    // Under #509 alone all were +inf.
    assert_eq!(p.entropy_for(&t.g, e1), Some(f64::INFINITY), "one reply holds for Black");
    assert!(close(p.entropy_for(&t.g, w1), lb(700)), "w1: its unexplored +700 move");
    assert!(close(p.entropy_for(&t.g, d_e3), lb(700)), "its one open reply");
    assert!(close(p.entropy_for(&t.g, d_nf3), lb(1_253)));
    assert!(close(p.entropy_for(&t.g, root), lb(1_253)), "the root: the min over its moves");
    let rows: Vec<Option<f64>> = t_kids(&t.g, root).iter().map(|k| p.row_entropy(&t.g, root, k)).collect();
    assert!(rows.iter().all(|r| r.is_some_and(f64::is_finite)), "every root row finite: {rows:?}");
    assert_entropy_invariants(&p, &t.g, &[root, d_e3, w1, e1, e2, d_nf3, x, ex, ux]);
}

/// jean, 3-Dec-2026: "H(P) = min_i H(P_i)" over all of White's moves, an
/// unexplored one at the estimate from its own value; no cap by White's own
/// estimate.  jean's example: A explored at 100 bits, B unexplored with an
/// estimate of 65: P = 65.
#[test]
fn a_white_position_is_the_min_over_all_its_moves() {
    let mut t = T::new();
    let m = moves20();
    let explored_black = |t: &mut T, reply: i16| {
        let d = t.pos(true, Status::Unknown, Some(reply));
        let r = t.pos(false, Status::Unknown, Some(reply));
        t.edge(d, r, moves20()[0]);
        d
    };
    // jean's A/B.
    let pp = t.pos(false, Status::Unknown, Some(2_000)); // own leaf: unused
    let a = explored_black(&mut t, 800);
    let b = t.pos(true, Status::Unknown, Some(1_231)); // unexplored
    t.edge(pp, a, m[1]);
    t.edge(pp, b, m[2]);
    let mut p = proofs(RefreshConfig::default());
    let (table, _) = rebuild(&t.g, &campaign(), GateConfig::default(), Scope::All, 0);
    p.set_table(1, table);
    assert!(lb(2_000) < lb(1_231) && lb(1_231) < lb(800));
    assert!(close(p.entropy_for(&t.g, a), lb(800)), "{:?}", p.entropy_for(&t.g, a));
    assert!(close(p.entropy_for(&t.g, b), lb(1_231)), "{:?}", p.entropy_for(&t.g, b));
    assert!(close(p.entropy_for(&t.g, pp), lb(1_231)), "P = min(A, B), not its own leaf: {:?}", p.entropy_for(&t.g, pp));
    assert_entropy_invariants(&p, &t.g, &[pp, a, b]);

    let a = t.pos(false, Status::Unknown, Some(900)); // its own leaf
    let d1 = explored_black(&mut t, 200);
    let d2 = explored_black(&mut t, 500);
    t.edge(a, d1, m[1]);
    t.edge(a, d2, m[2]);
    let (table, _) = rebuild(&t.g, &campaign(), GateConfig::default(), Scope::All, 0);
    p.set_table(1, table);
    assert!(lb(900) < lb(500) && lb(500) < lb(200));
    assert!(close(p.entropy_for(&t.g, a), lb(500)), "every move explored: the cheapest, above the leaf: {:?}", p.entropy_for(&t.g, a));
    assert_entropy_invariants(&p, &t.g, &[a, d1, d2]);
    // One more move, unexplored at +700: it counts at its estimate.
    let u = t.pos(true, Status::Unknown, Some(700));
    t.edge(a, u, m[3]);
    let (table, _) = rebuild(&t.g, &campaign(), GateConfig::default(), Scope::All, 1);
    p.set_table(1, table);
    assert!(close(p.entropy_for(&t.g, a), lb(700)), "the unexplored move's estimate: {:?}", p.entropy_for(&t.g, a));
    assert_entropy_invariants(&p, &t.g, &[a, d1, d2, u]);
    // A move with no value at all is left out; with no move valued, White
    // is its own leaf.
    let w = t.pos(false, Status::Unknown, Some(900));
    let nothing = t.pos(true, Status::Unknown, None);
    t.edge(w, nothing, m[4]);
    let (table, _) = rebuild(&t.g, &campaign(), GateConfig::default(), Scope::All, 2);
    p.set_table(1, table);
    assert!(close(p.entropy_for(&t.g, w), lb(900)), "{:?}", p.entropy_for(&t.g, w));
    assert_entropy_invariants(&p, &t.g, &[w, nothing]);
    // Every move explored and none can win: +inf.
    let mut t = T::new();
    let a = t.pos(false, Status::Unknown, Some(900));
    let d = t.pos(true, Status::Unknown, Some(300));
    let r = t.pos(false, Status::Unknown, Some(-40));
    t.edge(d, r, m[0]);
    t.edge(a, d, m[1]);
    let (table, _) = rebuild(&t.g, &campaign(), GateConfig::default(), Scope::All, 0);
    let mut q = proofs(RefreshConfig::default());
    q.set_table(1, table);
    assert_eq!(q.entropy_for(&t.g, a), Some(f64::INFINITY), "no winning try");
}

fn test_legal_count(fen: &str) -> Option<usize> {
    (fen == AFTER_E4).then_some(20)
}

/// bmanbj, 3-Dec-2026: queueing replies must not change a Black position's
/// entropy.  Its sum runs over every legal reply (20 after 1.e4), so the
/// replies queueing materialises were already counted at the fallback.
#[test]
fn queueing_replies_leaves_the_sum_and_the_white_parent_unchanged() {
    crate::entropy::set_legal_count(test_legal_count);
    let mut t = T::new();
    let m = moves20();
    let w = t.pos(false, Status::Unknown, Some(900));
    let d = t.pos_fen(Some(AFTER_E4), true, Status::Unknown, Some(1_000));
    t.set_searched(d, true);
    let r1 = t.pos(false, Status::Unknown, Some(1_600));
    t.edge(w, d, m[0]);
    t.edge(d, r1, m[1]);
    // D's move list is not complete yet: only the searched reply exists.
    let not_expanded = |t: &mut T, id: PosId| {
        let mut c = t.g.core(id);
        c.set_flag(av2_model::record::F_EXPANDED, false);
        t.g.put_core(id, c).unwrap();
    };
    not_expanded(&mut t, d);
    let value = |t: &T| {
        let (table, _) = rebuild(&t.g, &campaign(), GateConfig::default(), Scope::All, 0);
        let mut p = proofs(RefreshConfig::default());
        p.set_table(1, table);
        (p.entropy_for(&t.g, d), p.entropy_for(&t.g, w))
    };
    let (hd, hw) = value(&t);
    // 1 searched reply (+1600) + 19 others at the fallback (D's +1000).
    let want = crate::entropy::defender_bits(std::iter::once(lb(1_600)).chain(std::iter::repeat_n(lb(1_000), 19)));
    assert!(close(hd, want), "{hd:?} vs {want}");
    assert_eq!(hw, hd, "White's only move: all explored, so its value");
    // Ten replies are queued: their edges appear, nothing is searched.
    for &mv in &m[2..12] {
        let c = t.pos(false, Status::Unknown, None);
        t.edge(d, c, mv);
    }
    not_expanded(&mut t, d);
    assert_eq!(value(&t), (hd, hw), "queueing ten replies changes nothing");
    // All twenty queued: the move list is complete.
    for &mv in &m[12..20] {
        let c = t.pos(false, Status::Unknown, None);
        t.edge(d, c, mv);
    }
    let c = t.pos(false, Status::Unknown, None);
    t.edge(d, c, Move::new(40, 50, 0));
    assert_eq!(value(&t), (hd, hw), "the complete move list changes nothing either");
}

/// MoKy, 3-Dec-2026: two Black replies reaching the same White position
/// count it once in the Black position's sum.
#[test]
fn a_same_level_transposition_counts_once() {
    let mut t = T::new();
    let m = moves20();
    let w = t.pos(false, Status::Unknown, Some(900));
    let d = t.pos(true, Status::Unknown, Some(1_000));
    let shared = t.pos(false, Status::Unknown, Some(1_000));
    let other = t.pos(false, Status::Unknown, Some(1_000));
    t.edge(w, d, m[0]);
    t.edge(d, shared, m[1]);
    t.edge(d, shared, m[2]);
    t.edge(d, other, m[3]);
    let (table, _) = rebuild(&t.g, &campaign(), GateConfig::default(), Scope::All, 0);
    let mut p = proofs(RefreshConfig::default());
    p.set_table(1, table);
    let want = dsum([lb(1_000), lb(1_000)]);
    assert!(close(p.entropy_for(&t.g, d), want), "two equal leaves (one more bit), not three terms: {:?}", p.entropy_for(&t.g, d));
}

/// A tree whose children have LOWER ids than their parents (production's ids
/// are not parents-first).
fn post_order_tree(t: &mut T, rng: &mut Rng, depth: u32, black: bool) -> PosId {
    let k = if depth == 0 { 0 } else { 2 + rng.below(4) as usize };
    let kids: Vec<PosId> = (0..k).map(|_| post_order_tree(t, rng, depth - 1, !black)).collect();
    // Leaves sometimes without a value; a position with moves always has
    // one (a non-expanded defender's missing replies count at its own eval).
    let eval = if k == 0 && rng.chance(0.2) { None } else { Some(300 + rng.below(1_700) as i16) };
    let id = t.pos_fen(Some(if black { AFTER_E4 } else { START }), black, Status::Unknown, eval);
    for (i, c) in kids.into_iter().enumerate() {
        t.edge(id, c, Move::new(i as u8, (i + 20) as u8, 0));
    }
    id
}

/// The rebuild computes the entropy once, after the numbers' fixpoint,
/// children first: on post-order ids (a parent computed before its
/// children) every row still ends at the value its rows show, and a full
/// recompute of the installed table changes nothing.
#[test]
fn the_rebuild_entropy_holds_on_post_order_ids() {
    let mut t = T::new();
    let mut rng = Rng::new(11);
    let root = post_order_tree(&mut t, &mut rng, 5, false);
    let c = Campaign::default_for(1, root);
    let (table, _) = rebuild(&t.g, &c, GateConfig::default(), Scope::Below(root), 0);
    let mut p = Proofs::new(vec![c], RefreshConfig::default());
    p.set_table(1, table.clone());
    let ids: Vec<PosId> = (0..t.g.len()).map(PosId).collect();
    assert_entropy_invariants(&p, &t.g, &ids);
    let (next, _) = p.recompute_entropy(&t.g, 0, u64::MAX);
    assert_eq!(next, None);
    for id in table.ids() {
        assert_eq!(row(&p, id), table.get(id), "{id:?}: a recompute of a fresh rebuild changes nothing");
    }
}

/// The one-off recompute (`/admin/entropy-recompute`) repairs stale stored
/// entropy chunk by chunk, writing nothing but `h`.
#[test]
fn recompute_entropy_repairs_stale_rows_in_chunks() {
    let e = entropy_tree();
    let mut p = proofs(RefreshConfig::default());
    p.refresh(&e.t.g, &[e.a1, e.a2, e.a3, e.b], 1, 0.0);
    let good: Vec<(PosId, Row)> = p.table(1).unwrap().explicit().map(|(id, r)| (id, *r)).collect();
    for &(id, _) in &good {
        p.table_mut(1).unwrap().set_h(id, crate::entropy::encode(3.0));
    }
    let mut from = 0;
    let mut calls = 0;
    loop {
        let (next, _) = p.recompute_entropy(&e.t.g, from, 1);
        calls += 1;
        match next {
            Some(n) => from = n,
            None => break,
        }
    }
    assert!(calls > 1, "chunked");
    for (id, r) in good {
        assert_eq!(row(&p, id), Some(r), "{id:?}: restored, numbers untouched");
    }
    assert_entropy_invariants(&p, &e.t.g, &[e.root, e.a, e.a1, e.a2, e.a3, e.b]);
}
