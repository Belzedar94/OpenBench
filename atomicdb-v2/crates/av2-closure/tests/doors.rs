//! v1 tests ported to the closure doors.  Each test names the v1 test it
//! ports (`docs/test-map.csv`); the graph is the store's in-memory oracle.

use av2_chess as chess;
use av2_closure::chain::{materialise_won_line, won_line_materialisable};
use av2_closure::mate::apply_prepared_line;
use av2_closure::revoke::revoke_closure;
use av2_closure::solve::{SolveResult, Verification, apply_solve_result};
use av2_closure::tb::{PendingTask, apply_prepared_tb, plan_tb_sweep};
use av2_closure::{Intent, Out, won_line_text};
use av2_expand::NewPosition;
use av2_model::record::{F_EXPANDED, NO_MATE, NO_SLACK};
use av2_model::{Closure, Core, Edge, GraphRead, GraphWrite, Key, Move, PosId, Proof, Status};
use av2_prepare::mate::{PreparedLine, prepare_mate_proofs};
use av2_prepare::tb::ServerTables;
use av2_rules::climb::ClimbEnv;
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Attribution, ClosureSource, Recorder};
use av2_rules::loops::NoLoops;
use av2_rules::purchase::NoPurchases;
use av2_store::mem::MemGraph;
use serde_json::json;

struct H {
    cfg: RulesConfig,
    rec: Recorder,
    z: av2_prepare::FsfZeroing,
    tasks: NoPurchases,
    loops: NoLoops,
    attr: Attribution,
    out: Out,
}

impl H {
    fn new() -> H {
        H {
            cfg: RulesConfig::default(),
            rec: Recorder::default(),
            z: av2_prepare::FsfZeroing,
            tasks: NoPurchases,
            loops: NoLoops,
            attr: Attribution::default(),
            out: Out::default(),
        }
    }
    fn parts(&mut self) -> (ClimbEnv<'_>, &mut Out) {
        (
            ClimbEnv {
                cfg: &self.cfg,
                effects: &mut self.rec,
                zeroing: &mut self.z,
                tasks: &mut self.tasks,
                loops: &mut self.loops,
                attribution: &self.attr,
            },
            &mut self.out,
        )
    }
    fn events(&self, kind: &str) -> Vec<serde_json::Value> {
        self.out.events.iter().filter(|e| e.kind == kind).map(|e| e.payload.clone()).collect()
    }
}

fn pos(g: &mut MemGraph, fen: &str) -> PosId {
    av2_expand::get_or_create_position(g, &NewPosition::from_fen(fen).unwrap(), None).unwrap().0
}

/// A row written by hand, as v1's tests do (`Position.objects.create`).
fn raw(g: &mut MemGraph, fen: &str, f: impl FnOnce(&mut Core)) -> PosId {
    let fen = chess::canonical_fen(fen);
    let mut c = Core::default();
    if fen.split(' ').nth(1) == Some("b") {
        c.set_flag(av2_model::record::F_BLACK_TO_MOVE, true);
    }
    f(&mut c);
    g.create(Key::of_canonical_fen(&fen).fingerprint(), Some(&fen), c).unwrap()
}

fn set_line(g: &mut MemGraph, id: PosId, line: &str) {
    let r = g.put_blob(line.as_bytes()).unwrap();
    let mut e = g.ext(id).unwrap_or_default();
    e.won_line = r;
    g.put_ext(id, e).unwrap();
}

fn edge(g: &mut MemGraph, parent: PosId, uci: &str, child: PosId) {
    let mut e = Vec::new();
    g.children(parent, &mut e);
    e.push(Edge { child, mv: Move::parse(uci).unwrap() });
    g.set_children(parent, &e).unwrap();
}

fn child_by(g: &MemGraph, parent: PosId, uci: &str) -> Option<PosId> {
    let mut e = Vec::new();
    g.children(parent, &mut e);
    e.iter().find(|e| e.mv == Move::parse(uci).unwrap()).map(|e| e.child)
}

fn closed(c: &mut Core, s: Status, cl: Closure, p: Proof, mate: Option<u16>) {
    c.set_status(s, cl, p);
    c.mate_in = mate.unwrap_or(NO_MATE);
}

// ---------------------------------------------------------------- MPV-5

const CHAIN_FEN: &str = "7k/6p1/8/8/8/8/8/3QK3 w - - 0 1";

/// `MaterialiseWonLineTests._line`: a real winning line of the fixture.
fn winning_line() -> Vec<String> {
    let fen = chess::canonical_fen(CHAIN_FEN);
    for first in chess::legal_moves(&fen).unwrap() {
        let after = chess::apply_move(&fen, &first).unwrap();
        if chess::terminal_status(&after).unwrap() == Some(Status::WhiteWin) {
            return vec![first];
        }
        for second in chess::legal_moves(&after).unwrap() {
            let mid = chess::apply_move(&after, &second).unwrap();
            for third in chess::legal_moves(&mid).unwrap() {
                let end = chess::apply_move(&mid, &third).unwrap();
                let line = [first.as_str(), second.as_str(), third.as_str()];
                if chess::terminal_status(&end).unwrap() == Some(Status::WhiteWin)
                    && chess::mate::verify_mate_pv(&fen, &line, true, &mut chess::mate::Steps::unlimited()).unwrap()
                {
                    return line.iter().map(|s| s.to_string()).collect();
                }
            }
        }
    }
    panic!("no winning line in the fixture")
}

fn closed_owner(g: &mut MemGraph, line: &[String], proof: Proof, slack: u8) -> PosId {
    let p = pos(g, CHAIN_FEN);
    let mut c = g.core(p);
    c.set_status(Status::WhiteWin, Closure::MatePv, proof);
    c.mate_in = line.len() as u16;
    c.best_move = Move::parse(&line[0]).unwrap();
    c.clock_slack = slack;
    g.put_core(p, c).unwrap();
    set_line(g, p, &line.join(" "));
    p
}

/// test_won_line_chain.py::MaterialiseWonLineTests::test_the_whole_chain_becomes_navigable
/// and ::test_the_distance_shrinks_one_ply_at_a_time
#[test]
fn the_whole_chain_becomes_navigable() {
    let line = winning_line();
    let mut g = MemGraph::new();
    let p = closed_owner(&mut g, &line, Proof::AndOr, 90);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let r = materialise_won_line(&mut g, &mut env, out, p, false, None).unwrap();
    assert_eq!(r.plies, line.len());
    let mut node = p;
    let mut distances = vec![];
    for (i, uci) in line.iter().enumerate() {
        let child = child_by(&g, node, uci).unwrap();
        let c = g.core(child);
        let suffix = &line[i + 1..];
        assert_eq!(c.status(), Status::WhiteWin);
        if suffix.is_empty() {
            assert_eq!(c.closure(), Closure::Terminal);
        } else {
            assert_eq!(c.closure(), Closure::MatePv);
            assert_eq!(c.mate(), Some(suffix.len() as u16));
            assert_eq!(won_line_text(&g, child), suffix.join(" "));
            assert_eq!(c.best_move.to_uci(), suffix[0]);
        }
        distances.push(c.mate().unwrap());
        node = child;
    }
    let want: Vec<u16> = (0..line.len() as u16).rev().collect();
    assert_eq!(distances, want);
    assert_eq!(h.rec.closed.len(), line.len() - 1, "one NODE_CLOSED per link the call closed");
}

/// ...::test_andor_keeps_its_grade_down_the_chain, ::test_engine_stays_engine_down_the_chain,
/// ::test_slack_is_inherited_conservatively, ::test_the_chain_is_not_expanded
#[test]
fn grade_and_slack_are_inherited_and_the_chain_is_not_expanded() {
    let line = winning_line();
    for (proof, slack) in [(Proof::AndOr, 90), (Proof::Engine, 88)] {
        let mut g = MemGraph::new();
        let p = closed_owner(&mut g, &line, proof, slack);
        let mut h = H::new();
        let (mut env, out) = h.parts();
        materialise_won_line(&mut g, &mut env, out, p, false, None).unwrap();
        let child = child_by(&g, p, &line[0]).unwrap();
        assert_eq!(g.core(child).proof(), proof);
        assert_eq!(g.core(child).clock_slack, slack);
        assert!(!g.core(child).expanded());
        let mut e = Vec::new();
        g.children(child, &mut e);
        assert_eq!(e.len(), 1);
    }
}

/// ...::test_a_disputed_witness_materialises_nothing
#[test]
fn a_disputed_witness_materialises_nothing() {
    let line = winning_line();
    let mut g = MemGraph::new();
    let p = closed_owner(&mut g, &line, Proof::Disputed, 90);
    assert!(!won_line_materialisable(&g, p));
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let r = materialise_won_line(&mut g, &mut env, out, p, false, None).unwrap();
    assert_eq!(r.created_edges, 0);
    assert!(child_by(&g, p, &line[0]).is_none());
}

/// ...::test_a_transposition_into_the_line_inherits_the_closure
#[test]
fn a_transposition_into_the_line_inherits_the_closure() {
    let line = winning_line();
    let mut g = MemGraph::new();
    let p = closed_owner(&mut g, &line, Proof::AndOr, 90);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    materialise_won_line(&mut g, &mut env, out, p, false, None).unwrap();
    let middle = chess::apply_move(&chess::canonical_fen(CHAIN_FEN), &line[0]).unwrap();
    let landed = pos(&mut g, &middle);
    assert_eq!(g.core(landed).status(), Status::WhiteWin);
    assert_eq!(g.core(landed).mate(), Some(line.len() as u16 - 1));
}

/// ...::test_an_existing_better_closure_is_not_overwritten
#[test]
fn an_existing_better_closure_is_not_overwritten() {
    let line = winning_line();
    let mut g = MemGraph::new();
    let p = closed_owner(&mut g, &line, Proof::AndOr, 90);
    let middle = pos(&mut g, &chess::apply_move(&chess::canonical_fen(CHAIN_FEN), &line[0]).unwrap());
    let mut c = g.core(middle);
    closed(&mut c, Status::WhiteWin, Closure::Solve, Proof::AndOr, Some(1));
    g.put_core(middle, c).unwrap();
    let mut h = H::new();
    let (mut env, out) = h.parts();
    materialise_won_line(&mut g, &mut env, out, p, false, None).unwrap();
    assert_eq!(g.core(middle).closure(), Closure::Solve);
    assert_eq!(g.core(middle).mate(), Some(1));
}

/// ...::test_a_witness_that_no_longer_verifies_is_refused
#[test]
fn a_witness_that_no_longer_verifies_is_refused() {
    let mut g = MemGraph::new();
    let p = closed_owner(&mut g, &["d1d2".into(), "h8h7".into()], Proof::AndOr, 90);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let r = materialise_won_line(&mut g, &mut env, out, p, true, None).unwrap();
    assert_eq!(r.rejected, Some("witness-does-not-verify"));
    assert!(child_by(&g, p, "d1d2").is_none());
}

/// test_won_line_chain.py::ChainRevocationTests::test_revoking_a_link_takes_the_whole_chain_above_it
#[test]
fn revoking_a_link_takes_the_whole_chain_above_it() {
    let line = winning_line();
    let mut g = MemGraph::new();
    let p = closed_owner(&mut g, &line, Proof::Engine, NO_SLACK);
    let mut h = H::new();
    {
        let (mut env, out) = h.parts();
        materialise_won_line(&mut g, &mut env, out, p, false, None).unwrap();
    }
    let middle = child_by(&g, p, &line[0]).unwrap();
    let (mut env, out) = h.parts();
    let r = revoke_closure(&mut g, &mut env, out, middle, "test", true, true).unwrap();
    assert!(r.revoked.contains(&middle));
    assert!(r.revoked.contains(&p));
    assert_eq!(g.core(p).status(), Status::Unknown);
    assert_eq!(h.events("CLOSURE_REVOKED").len(), 1);
}

/// ...::test_a_witness_that_does_not_run_through_the_node_survives
#[test]
fn a_witness_that_does_not_run_through_the_node_survives() {
    let mut g = MemGraph::new();
    let p = pos(&mut g, CHAIN_FEN);
    let mut c = g.core(p);
    closed(&mut c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(1));
    c.best_move = Move::parse("d1g4").unwrap();
    g.put_core(p, c).unwrap();
    set_line(&mut g, p, "d1g4");
    let other = pos(&mut g, &chess::apply_move(&chess::canonical_fen(CHAIN_FEN), "d1d2").unwrap());
    let mut c = g.core(other);
    closed(&mut c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(5));
    g.put_core(other, c).unwrap();
    edge(&mut g, p, "d1d2", other);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    revoke_closure(&mut g, &mut env, out, other, "test", true, false).unwrap();
    assert_eq!(g.core(p).status(), Status::WhiteWin);
}

// ---------------------------------------------------------------- REV-1

/// `RevokeClosureTests._chain`: grand(w) -> parent(b) -> leaf(w), all WHITE_WIN.
fn rev_chain(g: &mut MemGraph) -> (PosId, PosId, PosId) {
    let leaf = raw(g, "8/8/8/8/8/8/1k6/K6Q w - - 0 1", |c| closed(c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(1)));
    set_line(g, leaf, "h1h8");
    let parent = raw(g, "8/8/8/8/8/8/1k6/K6Q b - - 0 1", |c| {
        closed(c, Status::WhiteWin, Closure::Minimax, Proof::Engine, Some(2));
        c.set_flag(F_EXPANDED, true);
        c.best_move = Move::parse("b2b3").unwrap();
    });
    let grand = raw(g, "8/8/8/8/8/8/1k6/K5Q1 w - - 0 1", |c| {
        closed(c, Status::WhiteWin, Closure::Minimax, Proof::Engine, Some(3));
        c.set_flag(F_EXPANDED, true);
        c.best_move = Move::parse("g1h1").unwrap();
    });
    edge(g, parent, "b2b3", leaf);
    edge(g, grand, "g1h1", parent);
    (grand, parent, leaf)
}

/// test_revocation.py::RevokeClosureTests::test_three_level_chain_collapses_entirely
#[test]
fn three_level_chain_collapses_entirely() {
    let mut g = MemGraph::new();
    let (grand, parent, leaf) = rev_chain(&mut g);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let r = revoke_closure(&mut g, &mut env, out, leaf, "test", true, false).unwrap();
    let mut got = r.revoked.clone();
    got.sort();
    let mut want = vec![leaf, parent, grand];
    want.sort();
    assert_eq!(got, want);
    for n in [grand, parent, leaf] {
        assert_eq!(g.core(n).status(), Status::Unknown);
        assert_eq!(g.core(n).closure(), Closure::None);
        assert_eq!(g.core(n).mate(), None);
    }
    assert_eq!(g.core(leaf).proof(), Proof::None);
    assert_eq!(won_line_text(&g, leaf), "");
    let ev = &h.events("CLOSURE_REVOKED")[0];
    assert_eq!(ev["reason"], "test");
    assert_eq!(ev["revoked"], 3);
    assert_eq!(ev["truncated"], false);
    assert!(h.out.intents.contains(&Intent::DisputedReanalysis { pos: leaf }));
}

/// ...::test_seed_can_keep_its_disputed_trace
#[test]
fn seed_can_keep_its_disputed_trace() {
    let mut g = MemGraph::new();
    let (_, _, leaf) = rev_chain(&mut g);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    revoke_closure(&mut g, &mut env, out, leaf, "test", true, true).unwrap();
    assert_eq!(g.core(leaf).status(), Status::Unknown);
    assert_eq!(g.core(leaf).proof(), Proof::Disputed);
    assert_eq!(won_line_text(&g, leaf), "h1h8");
}

/// ...::test_or_node_survives_when_another_winning_edge_remains
#[test]
fn or_node_survives_when_another_winning_edge_remains() {
    let mut g = MemGraph::new();
    let good = raw(&mut g, "8/8/8/8/8/8/1k6/K6Q w - - 0 1", |c| closed(c, Status::WhiteWin, Closure::MatePv, Proof::AndOr, Some(1)));
    set_line(&mut g, good, "h1h8");
    let doubtful = raw(&mut g, "8/8/8/8/8/8/1k6/K5Q1 w - - 0 1", |c| closed(c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(7)));
    set_line(&mut g, doubtful, "g1g8");
    let parent = raw(&mut g, "8/8/8/8/8/8/1k6/K4Q2 w - - 0 1", |c| {
        closed(c, Status::WhiteWin, Closure::Minimax, Proof::Engine, Some(8));
        c.set_flag(F_EXPANDED, true);
        c.best_move = Move::parse("f1g1").unwrap();
    });
    edge(&mut g, parent, "f1h1", good);
    edge(&mut g, parent, "f1g1", doubtful);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let r = revoke_closure(&mut g, &mut env, out, doubtful, "test", true, false).unwrap();
    assert_eq!(r.revoked, vec![doubtful]);
    let c = g.core(parent);
    assert_eq!(c.status(), Status::WhiteWin);
    assert_eq!(c.best_move.to_uci(), "f1h1");
    assert_eq!(c.mate(), Some(2));
    assert_eq!(c.proof(), Proof::AndOr);
}

/// ...::test_intermediate_andor_cuts_the_cascade
#[test]
fn intermediate_andor_cuts_the_cascade() {
    let mut g = MemGraph::new();
    let leaf = raw(&mut g, "8/8/8/8/8/8/1k6/K6Q w - - 0 1", |c| closed(c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(1)));
    set_line(&mut g, leaf, "h1h8");
    let proven = raw(&mut g, "8/8/8/8/8/8/1k6/K6Q b - - 0 1", |c| {
        closed(c, Status::WhiteWin, Closure::MatePv, Proof::AndOr, Some(2));
        c.set_flag(F_EXPANDED, true);
    });
    set_line(&mut g, proven, "b2b3 h1h8");
    let above = raw(&mut g, "8/8/8/8/8/8/1k6/K5Q1 w - - 0 1", |c| {
        closed(c, Status::WhiteWin, Closure::Minimax, Proof::AndOr, Some(3));
        c.set_flag(F_EXPANDED, true);
    });
    edge(&mut g, proven, "b2b3", leaf);
    edge(&mut g, above, "g1h1", proven);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let r = revoke_closure(&mut g, &mut env, out, leaf, "test", true, false).unwrap();
    assert_eq!(r.revoked, vec![leaf]);
    assert_eq!(g.core(proven).status(), Status::WhiteWin);
    assert_eq!(g.core(proven).proof(), Proof::AndOr);
    assert_eq!(g.core(above).status(), Status::WhiteWin);
}

/// ...::test_terminal_closure_is_never_revoked
#[test]
fn terminal_closure_is_never_revoked() {
    let mut g = MemGraph::new();
    let t = raw(&mut g, "8/8/8/8/8/8/1k6/K6Q w - - 0 1", |c| closed(c, Status::Draw, Closure::Terminal, Proof::None, Some(0)));
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let r = revoke_closure(&mut g, &mut env, out, t, "test", true, false).unwrap();
    assert!(r.revoked.is_empty());
    assert_eq!(g.core(t).status(), Status::Draw);
    assert!(h.out.events.is_empty());
}

// ---------------------------------------------------------------- MPV-2.6/2.7/3.1/4.1

const WHITE_FORCED_FEN: &str = "4p3/8/8/7k/n7/Kp2n3/3p4/1Q6 w - - 0 1";
const WHITE_FORCED_PV: &[&str] = &["b1g6", "h5h4", "g6g4"];

fn landing_child(g: &mut MemGraph, parent_fen: &str, mv: &str) -> (PosId, PosId) {
    let parent = pos(g, parent_fen);
    let prepared = av2_expand::prepare(&g.fen(parent).unwrap()).unwrap();
    av2_expand::expand(g, parent, &prepared).unwrap();
    let child = child_by(g, parent, mv).unwrap();
    (parent, child)
}

fn prepared(parent_fen: &str, pv: &[&str], mate: i64) -> PreparedLine {
    let line = json!({"move": pv[0], "eval_cp": if mate > 0 { 9999 } else { -9999 }, "mate": mate, "pv": pv});
    prepare_mate_proofs(&chess::canonical_fen(parent_fen), &[line], 200_000, None, None).unwrap().lines[&0].clone()
}

/// test_mate_sign.py::MateWinnerPerspectiveTests::test_white_parent_white_winner
/// and test_clock_slack.py::ClosureSlackTests (a proven mate takes its run)
#[test]
fn a_proven_line_closes_the_child_and_its_chain() {
    let mut g = MemGraph::new();
    let (parent, child) = landing_child(&mut g, WHITE_FORCED_FEN, WHITE_FORCED_PV[0]);
    let p = prepared(WHITE_FORCED_FEN, WHITE_FORCED_PV, 2);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let o = apply_prepared_line(&mut g, &mut env, out, parent, child, &p, false, None).unwrap();
    assert!(o.closed);
    let c = g.core(child);
    assert_eq!((c.status(), c.closure(), c.proof()), (Status::WhiteWin, Closure::MatePv, Proof::AndOr));
    assert_eq!(won_line_text(&g, child), "h5h4 g6g4");
    assert_eq!(c.mate(), Some(2));
    assert_eq!(c.best_move.to_uci(), "h5h4");
    // Two quiet plies in the proven tree: slack 100 - 2.
    assert_eq!(c.slack(), Some(98));
    assert_eq!(o.closed_keys[0], child);
    assert!(o.closed_keys.len() >= 2, "the chain closed its link: {:?}", o.closed_keys);
    assert_eq!(h.rec.closed[0].pos, child);
}

/// test_closure_trust.py::CooperativeMateTests (the gate): an unproven line
/// from an untrusted account closes nothing and becomes a pending claim.
#[test]
fn an_untrusted_unproven_line_is_a_pending_claim() {
    let mut g = MemGraph::new();
    let (parent, child) = landing_child(&mut g, WHITE_FORCED_FEN, WHITE_FORCED_PV[0]);
    let p = PreparedLine::Mate {
        winner_white: true,
        pv_rest: vec!["h5h4".into(), "g6g4".into()],
        verdict: chess::mate::Verdict::Inconclusive,
        worst_run: None,
    };
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let o = apply_prepared_line(&mut g, &mut env, out, parent, child, &p, false, None).unwrap();
    assert!(!o.closed);
    assert!(g.core(child).is_open());
    assert!(matches!(&h.out.intents[0], Intent::RecordPendingClaim { winner_white: true, tb_line: false, .. }));
    // The same line from a trusted account closes with grade ENGINE and the
    // crude length bound.
    let mut h = H::new();
    let (mut env, out) = h.parts();
    apply_prepared_line(&mut g, &mut env, out, parent, child, &p, true, None).unwrap();
    assert_eq!(g.core(child).proof(), Proof::Engine);
    assert_eq!(g.core(child).slack(), Some(98));
}

/// test_proofs.py::NewDisputedMateTests::test_new_dispute_does_not_close_and_queues_max_budget
#[test]
fn a_new_dispute_does_not_close_and_queues_the_deep_reanalysis() {
    let mut g = MemGraph::new();
    let (parent, child) = landing_child(&mut g, WHITE_FORCED_FEN, WHITE_FORCED_PV[0]);
    let p = PreparedLine::Mate {
        winner_white: true,
        pv_rest: vec!["h5h4".into(), "g6g4".into()],
        verdict: chess::mate::Verdict::NoMate,
        worst_run: None,
    };
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let o = apply_prepared_line(&mut g, &mut env, out, parent, child, &p, true, None).unwrap();
    assert!(o.skip_best_eval);
    assert!(g.core(child).is_open());
    assert_eq!(g.core(child).proof(), Proof::Disputed);
    assert_eq!(won_line_text(&g, child), "h5h4 g6g4");
    let ev = &h.events("MATE_PROOF_DISPUTED")[0];
    assert_eq!(ev["winner"], "WHITE");
    assert_eq!(ev["max_plies"], 4);
    assert!(h.out.intents.contains(&Intent::DisputedReanalysis { pos: child }));
    assert!(h.out.intents.iter().any(|i| matches!(i, Intent::RefutePendingClaims { .. })));
}

/// test_revocation.py::OnlineDisputeRevokesTests::test_refuted_witness_on_an_already_closed_child_is_withdrawn
/// and ::test_a_deeper_claim_than_the_search_is_left_alone
#[test]
fn a_refuted_witness_is_withdrawn_only_within_the_search() {
    for (claimed, revoked) in [(2u16, true), (9u16, false)] {
        let mut g = MemGraph::new();
        let (parent, child) = landing_child(&mut g, WHITE_FORCED_FEN, WHITE_FORCED_PV[0]);
        let mut c = g.core(child);
        closed(&mut c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(claimed));
        g.put_core(child, c).unwrap();
        set_line(&mut g, child, "h5h4 g6g4");
        let p = PreparedLine::Mate {
            winner_white: true,
            pv_rest: vec!["h5h4".into(), "g6g4".into()],
            verdict: chess::mate::Verdict::NoMate,
            worst_run: None,
        };
        let mut h = H::new();
        let (mut env, out) = h.parts();
        let o = apply_prepared_line(&mut g, &mut env, out, parent, child, &p, true, None).unwrap();
        assert_eq!(!o.revoked.is_empty(), revoked, "claimed {claimed}");
        assert_eq!(g.core(child).is_open(), revoked);
        if revoked {
            let ev = h.events("MATE_PROOF_DISPUTED");
            // v1 writes two events here (13.2 in the spec): the revocation's and the new dispute's.
            assert_eq!(ev.len(), 2);
            assert_eq!(ev[0]["was_closed"], true);
            assert_eq!(ev[0]["claimed_mate_in"], 2);
        }
    }
}

/// test_mate_distance.py::CertifiedLineAdoptionTests: a certificate replaces
/// an uncertified witness, in either direction.
#[test]
fn a_certified_line_is_adopted() {
    let mut g = MemGraph::new();
    let (parent, child) = landing_child(&mut g, WHITE_FORCED_FEN, WHITE_FORCED_PV[0]);
    let mut c = g.core(child);
    closed(&mut c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(6));
    g.put_core(child, c).unwrap();
    set_line(&mut g, child, "a1a1 a1a1 a1a1 a1a1 a1a1 a1a1");
    let p = prepared(WHITE_FORCED_FEN, WHITE_FORCED_PV, 2);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let o = apply_prepared_line(&mut g, &mut env, out, parent, child, &p, false, None).unwrap();
    assert!(o.certified);
    let c = g.core(child);
    assert_eq!(c.proof(), Proof::AndOr);
    assert_eq!(c.mate(), Some(2));
    assert_eq!(won_line_text(&g, child), "h5h4 g6g4");
    let ev = &h.events("MATE_WITNESS_CERTIFIED")[0];
    assert_eq!(ev["was_mate_in"], 6);
    assert_eq!(ev["was_proof"], "ENGINE");
    assert_eq!(ev["line_changed"], true);
    assert_eq!(o.closed_keys[0], child);
    // An ANDOR witness is never replaced.
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let o = apply_prepared_line(&mut g, &mut env, out, parent, child, &p, false, None).unwrap();
    assert!(!o.certified);
}

// ---------------------------------------------------------------- TB-2.4, TB-5.1

/// Close the five-man win `4k3/8/8/8/8/8/8/QK6 w` (or `fen`) through
/// `tables` with the worker's `dtz`; the closed core and whether the closure
/// event says the DTZ was the server's.
fn tb_close(tables: &ServerTables, fen: &str, wdl: i64, dtz: Option<i64>) -> (av2_model::Core, bool) {
    let mut g = MemGraph::new();
    let p = pos(&mut g, fen);
    let mut ev = vec![];
    let d = dtz.map(|x: i64| json!(x));
    let prepared = tables.prepare_tb_closure(&g.fen(p).unwrap(), true, &json!(wdl), None, d.as_ref(), &mut ev).unwrap();
    assert!(ev.is_empty());
    let mut h = H::new();
    let (mut env, out) = h.parts();
    assert!(apply_prepared_tb(&mut g, &mut env, out, p, &prepared).unwrap().is_some());
    let c = g.core(p);
    assert_eq!(c.closure(), Closure::Tb);
    let verified = h.rec.closed[0].extra.iter().any(|(k, v)| k == "dtz_verified" && v == &json!(true));
    // A second application finds it closed and writes nothing.
    let (mut env, out) = h.parts();
    assert!(apply_prepared_tb(&mut g, &mut env, out, p, &prepared).unwrap().is_none());
    (c, verified)
}

const FIVE_WIN: &str = "4k3/8/8/8/8/8/8/QK6 w - - 0 1";

/// Tables that answer WDL `wdl` and DTZ `dtz` for every position.
struct WdlDtz {
    wdl: i32,
    dtz: Option<i32>,
}

impl av2_prepare::tb::WdlProbe for WdlDtz {
    fn probe_wdl(&self, _fen: &str, _max: usize) -> Option<i32> {
        Some(self.wdl)
    }
    fn probe_dtz(&self, _fen: &str, _max: usize) -> Option<i32> {
        self.dtz
    }
}

/// test_clock_slack.py::TablebaseDtzTests and test_tb_integration's closure
/// write, under v1's rule (`AV2_SERVER_DTZ=0`): the margin is the worker's DTZ.
#[test]
fn a_tablebase_closure_and_its_slack() {
    let t = ServerTables::new(|_: &str, _: usize| Some(2), 5).with_worker_dtz();
    for (dtz, slack) in [(Some(7), Some(92u8)), (None, Some(0u8))] {
        let (c, verified) = tb_close(&t, FIVE_WIN, 2, dtz);
        assert_eq!((c.status(), c.slack(), verified), (Status::WhiteWin, slack, false));
    }
}

/// Finding 2 of the 20-Dec second opinion (GPT 6.3 Astra), rule 2(a)
/// approved by jean on 21 Dec.  Under v1's rule the server re-probes the
/// worker's WDL, but the margin comes from the worker's DTZ as sent: a worker
/// that sends `dtz: 0` for a win whose real DTZ is near 100 gives the
/// position a slack of 99, and every parent above it through quiet moves
/// inherits it (CAS-1.2, DTM-5.2).  Now the margin is the server's own DTZ,
/// whatever the worker sent; tables that know no DTZ (here: WDL only) give
/// the slack of a bare WDL, 0.
#[test]
fn a_worker_dtz_the_server_cannot_check_gives_no_clock_margin() {
    let t = ServerTables::new(|_: &str, _: usize| Some(2), 5);
    let (c, verified) = tb_close(&t, FIVE_WIN, 2, Some(0));
    assert_eq!((c.status(), c.slack(), verified), (Status::WhiteWin, Some(0), true));
}

/// Rule 2(a): the server's DTZ decides the margin, in both directions: a
/// worker DTZ that is too short buys nothing, and a server closure that
/// carries no DTZ at all (the TB sweep) gets its margin back.
#[test]
fn the_server_dtz_decides_the_margin() {
    let t = ServerTables::new(WdlDtz { wdl: 2, dtz: Some(95) }, 5);
    for worker in [Some(0), Some(7), None] {
        let (c, verified) = tb_close(&t, FIVE_WIN, 2, worker);
        assert_eq!((c.status(), c.slack(), verified), (Status::WhiteWin, Some(4), true), "worker dtz {worker:?}");
    }
    let t = ServerTables::new(WdlDtz { wdl: 2, dtz: Some(7) }, 5);
    assert_eq!(tb_close(&t, FIVE_WIN, 2, None).0.slack(), Some(92));
    // A loss for the side to move: a negative DTZ, the same margin.
    let t = ServerTables::new(WdlDtz { wdl: -2, dtz: Some(-7) }, 5);
    let (c, _) = tb_close(&t, FIVE_WIN, -2, Some(-90));
    assert_eq!((c.status(), c.slack()), (Status::BlackWin, Some(92)));
}

/// Rule 2(a), the fail-closed edges: beyond the server's DTZ tables (six men
/// on production, where the tables are WDL only), a failed probe, or a DTZ
/// whose sign contradicts the WDL, the closure stands with no margin.  A
/// draw (cursed and blessed results included) carries no margin at all.
#[test]
fn no_server_dtz_no_margin() {
    let six = "4k3/8/8/8/8/8/PPP5/KQ6 w - - 0 1";
    let t = ServerTables::new(WdlDtz { wdl: 2, dtz: Some(3) }, 6);
    assert_eq!(tb_close(&t, six, 2, Some(3)).0.slack(), Some(0));
    assert_eq!(tb_close(&t, FIVE_WIN, 2, Some(3)).0.slack(), Some(96));
    let t = ServerTables::new(WdlDtz { wdl: 2, dtz: None }, 5);
    assert_eq!(tb_close(&t, FIVE_WIN, 2, Some(3)).0.slack(), Some(0));
    let t = ServerTables::new(WdlDtz { wdl: 2, dtz: Some(-3) }, 5);
    assert_eq!(tb_close(&t, FIVE_WIN, 2, Some(3)).0.slack(), Some(0));
    for wdl in [1, 0, -1] {
        let t = ServerTables::new(WdlDtz { wdl, dtz: Some(101 * wdl) }, 5);
        let (c, _) = tb_close(&t, FIVE_WIN, i64::from(wdl), Some(1));
        assert_eq!((c.status(), c.slack()), (Status::Draw, None));
    }
}

/// test_tb_on_pick.py::TablesSettleQueuedPositionsTests (the plan half): the
/// sweep takes the covered positions of PENDING tasks, all their tasks, in
/// task order, and the attribution of the first task.
#[test]
fn the_tb_sweep_plan() {
    let mut g = MemGraph::new();
    let five = pos(&mut g, "4k3/8/8/8/8/8/8/QK6 w - - 0 1");
    let open = pos(&mut g, &chess::start_fen());
    let t = ServerTables::new(|_: &str, _: usize| Some(2), 5);
    let pending = [
        PendingTask { task: 1, pos: open, source: ClosureSource::Auto },
        PendingTask { task: 2, pos: five, source: ClosureSource::User },
        PendingTask { task: 3, pos: five, source: ClosureSource::Auto },
    ];
    let mut ev = vec![];
    let plan = plan_tb_sweep(&g, &pending, &t, &mut ev);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].pos, five);
    assert_eq!(plan[0].tasks, vec![2, 3]);
    assert_eq!(plan[0].source, ClosureSource::User);
}

// ---------------------------------------------------------------- SOL-2

fn solve_result(task_pos: PosId, outcome: &str, v: Verification, trusted: bool) -> SolveResult<'static> {
    SolveResult {
        task: 7,
        pos: task_pos,
        goal: Status::WhiteWin,
        outcome: if outcome == "PROVED" {
            "PROVED"
        } else if outcome == "DISPROVED" {
            "DISPROVED"
        } else {
            "UNKNOWN"
        },
        verification: v,
        trusted_submitter: trusted,
        machine: "m1",
        certificate_bytes: 100,
        budget_stage: serde_json::Value::Null,
        solver_seconds: 1.0,
        verify_seconds: 0.01,
    }
}

const MATE_IN_ONE_FEN: &str = "7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1";
const MATE_IN_ONE_CERT: &str = "# atomicdb-proof/1\nruleset atomic-fide-claim-v1\ngoal WHITE_WIN\nroot 7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1\nnodes 2\n---\nO a1g7\nT explosion\n";

/// test_solve.py::SolveProtocolTests::test_acquire_leases_and_submit_closes (the tree half),
/// test_adversarial_explorer.py::ClosureAttributionTests::test_a_certificate_closure_emits_one_event_not_two
#[test]
fn a_verified_certificate_closes_an_open_position() {
    let mut g = MemGraph::new();
    let p = pos(&mut g, MATE_IN_ONE_FEN);
    let rep = av2_prepare::solve::verify_certificate(MATE_IN_ONE_CERT, Some(MATE_IN_ONE_FEN), Some("WHITE_WIN")).unwrap();
    assert_eq!((rep.nodes, rep.depth, rep.worst_reversible_run, rep.clock_slack), (2, 1, 0, 100));
    let mut h = H::new();
    h.attr.source = ClosureSource::Solve;
    let (mut env, out) = h.parts();
    let s = apply_solve_result(&mut g, &mut env, out, &solve_result(p, "PROVED", Verification::Proof(rep), false)).unwrap();
    assert!(s.verified && s.closed && !s.upgraded);
    let c = g.core(p);
    assert_eq!((c.status(), c.closure(), c.proof()), (Status::WhiteWin, Closure::Solve, Proof::AndOr));
    assert_eq!(c.slack(), Some(100));
    let closures: Vec<_> = h.rec.closed.iter().filter(|n| n.pos == p).collect();
    assert_eq!(closures.len(), 1);
    assert_eq!(closures[0].source, ClosureSource::Solve);
    assert_eq!(h.events("SOLVE_VERIFIED").len(), 1);
}

/// test_engine_debt.py::UpgradeNotRecloseTests: a closed position only rises in grade.
#[test]
fn a_certificate_upgrades_a_closed_position() {
    let mut g = MemGraph::new();
    let p = pos(&mut g, MATE_IN_ONE_FEN);
    let mut c = g.core(p);
    closed(&mut c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(1));
    c.clock_slack = 40;
    g.put_core(p, c).unwrap();
    let rep = av2_prepare::solve::verify_certificate(MATE_IN_ONE_CERT, None, None).unwrap();
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let s = apply_solve_result(&mut g, &mut env, out, &solve_result(p, "PROVED", Verification::Proof(rep), false)).unwrap();
    assert!(s.upgraded && !s.closed);
    let c = g.core(p);
    assert_eq!((c.closure(), c.proof(), c.clock_slack), (Closure::MatePv, Proof::AndOr, 100));
    assert_eq!(h.events("PROOF_UPGRADED")[0]["closure"], "MATE_PV");
    assert!(h.rec.closed.iter().all(|n| n.pos != p), "an upgrade is not a closure");
}

/// test_engine_debt.py::DisputeFromSolverTests: a trusted DISPROVED revokes an
/// uncertified closure; an untrusted one only signals.
#[test]
fn a_solver_disproof() {
    for trusted in [false, true] {
        let mut g = MemGraph::new();
        let p = pos(&mut g, MATE_IN_ONE_FEN);
        let mut c = g.core(p);
        closed(&mut c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(1));
        g.put_core(p, c).unwrap();
        set_line(&mut g, p, "a1g7");
        let mut h = H::new();
        let (mut env, out) = h.parts();
        let s = apply_solve_result(&mut g, &mut env, out, &solve_result(p, "DISPROVED", Verification::None, trusted)).unwrap();
        assert_eq!(s.disputed, trusted);
        assert_eq!(h.events("SOLVE_DISPUTE_SIGNAL").len(), 1);
        assert_eq!(g.core(p).is_open(), trusted);
        if trusted {
            assert_eq!(g.core(p).proof(), Proof::Disputed);
        }
    }
}

/// test_solve.py::SolveProtocolTests::test_a_false_certificate_fails_the_task_and_mutates_nothing
#[test]
fn a_rejected_certificate_mutates_nothing() {
    let mut g = MemGraph::new();
    let p = pos(&mut g, MATE_IN_ONE_FEN);
    let before = g.core(p);
    let mut h = H::new();
    let (mut env, out) = h.parts();
    let s = apply_solve_result(&mut g, &mut env, out, &solve_result(p, "PROVED", Verification::Rejected("bad".into()), false)).unwrap();
    assert_eq!(s.rejected.as_deref(), Some("bad"));
    assert_eq!(g.core(p), before);
    assert_eq!(h.events("SOLVE_REJECTED")[0]["machine"], "m1");
}
