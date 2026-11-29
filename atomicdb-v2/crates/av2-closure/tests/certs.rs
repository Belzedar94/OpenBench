//! Revocation, trust, disputes, certificate closures and the command
//! halves through the graph, v1's tests one by one: `test_revocation.py`
//! (REV-1, CMD-1/2), `test_engine_debt.py` (SOL-2.3, SOL-2.4),
//! `test_solve.py` / `test_adversarial_explorer.py` / `test_survive_fleet.py`
//! (SOL-2), `test_won_line_chain.py` (REV-1.3), `test_clock_slack.py`,
//! `test_mate_distance.py`, `test_mate_clamp.py`, `test_multipv_policy.py`,
//! `test_arm_rate_budget.py` (REV-3), `test_closure_trust.py` (CLM-4).

mod common;

use av2_closure::claims::{ClaimBook, Resolution};
use av2_closure::regrade::{
    MateRegrade, MateVerdict, RegradeKind, RegradeOutcome, Snapshot, apply_mate_regrade, budget_for_witness, recover_witness,
};
use av2_closure::revoke::{revoke_closure, revoke_closure_guarded};
use av2_closure::solve::{SolveResult, SolveSummary, Verification, apply_solve_result};
use av2_closure::{Intent, won_line_text};
use av2_model::record::{F_EXPANDED, NO_MATE, NO_SLACK};
use av2_model::{Closure, GraphRead, PosId, Proof, Status};
use av2_prepare::container::compress;
use av2_prepare::verdict::{Prepared, prepare_solve};
use av2_rules::effects::{Attribution, ClosureSource, Provenance};
use av2_rules::testkit::{after, mv};
use common::*;
use serde_json::json;

const MATE_IN_ONE_FEN: &str = "7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1";
const MATE_IN_ONE_CERT: &str = "# atomicdb-proof/1\nruleset atomic-fide-claim-v1\ngoal WHITE_WIN\nroot 7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1\nnodes 2\n---\nO a1g7\nT explosion\n";
const KING_WALK_ROOT: &str = "6r1/k7/8/8/8/8/8/7K w - - 0 1";
const FORCED_MATE_FEN: &str = "4p3/8/8/7k/n7/Kp2n3/3p4/1Q6 w - - 0 1";
const COOPERATIVE_FEN: &str = "4p1K1/8/4Q1k1/2p5/8/8/n7/8 b - - 0 1";

impl W {
    #[allow(clippy::too_many_arguments)]
    fn position(
        &mut self,
        fen: &str,
        s: Status,
        c: Closure,
        p: Proof,
        won_line: Option<&str>,
        mate_in: Option<u16>,
        expanded: bool,
        best: &str,
    ) -> PosId {
        let id = self.f.pos(fen);
        self.f.closed(id, s, c, p, mate_in, None, best);
        if expanded {
            self.f.set(id, |core| core.set_flag(F_EXPANDED, true));
        }
        if let Some(l) = won_line {
            self.f.set_won_line(id, l);
        }
        id
    }

    fn revoke(&mut self, seed: PosId, reason: &str, requeue: bool, mark: bool) -> av2_closure::revoke::RevokeReport {
        self.door(|g, env, out| revoke_closure(g, env, out, seed, reason, requeue, mark).unwrap())
    }

    fn won(&self, id: PosId) -> String {
        won_line_text(&self.f.g, id)
    }

    /// `ingest.apply_solve_result(task, outcome, blob, ...)` as v2 runs it:
    /// the preparer, then (unless refused) the tree half under `SOLVE`.
    fn apply_solve(
        &mut self,
        pos: PosId,
        goal: Status,
        outcome: &str,
        blob: Option<Vec<u8>>,
        trusted: bool,
        stage: &str,
    ) -> (SolveSummary, Prepared) {
        let fen = self.f.g.fen(pos).unwrap();
        let p = prepare_solve(outcome, blob.as_deref(), &fen, goal.v1(), false);
        if p.rejected().is_some() {
            return (SolveSummary { rejected: p.rejected().map(str::to_string), ..Default::default() }, p);
        }
        let r = SolveResult {
            task: 1,
            pos,
            goal,
            outcome,
            verification: p.verification.clone(),
            trusted_submitter: trusted,
            machine: "m1",
            certificate_bytes: p.certificate_bytes,
            budget_stage: json!(stage),
            solver_seconds: 1.0,
            verify_seconds: p.verify_seconds,
        };
        self.attribution = Attribution { source: ClosureSource::Solve, provenance: None };
        let s = self.door(|g, env, out| apply_solve_result(g, env, out, &r).unwrap());
        (s, p)
    }
}

// ---------------------------------------------------------------- RevokeClosureTests

/// grand(w) -> parent(b) -> leaf(w), all closed WHITE_WIN.
fn chain(w: &mut W) -> (PosId, PosId, PosId) {
    let leaf =
        w.position("8/8/8/8/8/8/1k6/K6Q w - - 0 1", Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("h1h8"), Some(1), false, "");
    let parent =
        w.position("8/8/8/8/8/8/1k6/K6Q b - - 0 1", Status::WhiteWin, Closure::Minimax, Proof::Engine, None, Some(2), true, "b2b3");
    let grand =
        w.position("8/8/8/8/8/8/1k6/K5Q1 w - - 0 1", Status::WhiteWin, Closure::Minimax, Proof::Engine, None, Some(3), true, "g1h1");
    w.f.edge(parent, "b2b3", leaf);
    w.f.edge(grand, "g1h1", parent);
    (grand, parent, leaf)
}

#[test]
fn test_three_level_chain_collapses_entirely() {
    let mut w = W::new();
    let (grand, parent, leaf) = chain(&mut w);
    let out = w.revoke(leaf, "test", true, false);
    assert_eq!(out.revoked, vec![leaf, parent, grand]);
    for n in [grand, parent, leaf] {
        let c = w.f.core(n);
        assert_eq!((c.status(), c.closure(), c.mate_in), (Status::Unknown, Closure::None, NO_MATE));
    }
    assert_eq!(w.f.core(leaf).proof(), Proof::None);
    assert_eq!(w.won(leaf), "");
}

#[test]
fn test_seed_can_keep_its_disputed_trace() {
    let mut w = W::new();
    let (_, _, leaf) = chain(&mut w);
    w.revoke(leaf, "test", true, true);
    assert_eq!((w.status(leaf), w.f.core(leaf).proof()), (Status::Unknown, Proof::Disputed));
    assert_eq!(w.won(leaf), "h1h8");
}

#[test]
fn test_surviving_ancestor_is_not_revoked_and_recomputes_its_dtm() {
    let mut w = W::new();
    let (_, parent, leaf) = chain(&mut w);
    let spare =
        w.position("8/8/8/8/8/8/2k5/K6Q w - - 0 1", Status::WhiteWin, Closure::MatePv, Proof::AndOr, Some("h1h7 x"), Some(5), false, "");
    w.f.edge(parent, "b2c2", spare);
    let out = w.revoke(leaf, "test", true, false);
    assert!(out.revoked.contains(&leaf));
    let c = w.f.core(spare);
    assert_eq!((c.status(), c.closure(), c.proof()), (Status::WhiteWin, Closure::MatePv, Proof::AndOr));
}

#[test]
fn test_or_node_survives_when_another_winning_edge_remains() {
    let mut w = W::new();
    let good =
        w.position("8/8/8/8/8/8/1k6/K6Q w - - 0 1", Status::WhiteWin, Closure::MatePv, Proof::AndOr, Some("h1h8"), Some(1), false, "");
    let doubtful =
        w.position("8/8/8/8/8/8/1k6/K5Q1 w - - 0 1", Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("g1g8"), Some(7), false, "");
    let parent =
        w.position("8/8/8/8/8/8/1k6/K4Q2 w - - 0 1", Status::WhiteWin, Closure::Minimax, Proof::Engine, None, Some(8), true, "f1g1");
    w.f.edge(parent, "f1h1", good);
    w.f.edge(parent, "f1g1", doubtful);
    let out = w.revoke(doubtful, "test", true, false);
    assert_eq!(out.revoked, vec![doubtful]);
    let c = w.f.core(parent);
    assert_eq!((c.status(), c.best_move, c.mate_in, c.proof()), (Status::WhiteWin, mv("f1h1"), 2, Proof::AndOr));
}

#[test]
fn test_intermediate_andor_cuts_the_cascade() {
    let mut w = W::new();
    let leaf =
        w.position("8/8/8/8/8/8/1k6/K6Q w - - 0 1", Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("h1h8"), Some(1), false, "");
    let proven =
        w.position("8/8/8/8/8/8/1k6/K6Q b - - 0 1", Status::WhiteWin, Closure::MatePv, Proof::AndOr, Some("b2b3 h1h8"), Some(2), true, "");
    let above = w.position("8/8/8/8/8/8/1k6/K5Q1 w - - 0 1", Status::WhiteWin, Closure::Minimax, Proof::AndOr, None, Some(3), true, "");
    w.f.edge(proven, "b2b3", leaf);
    w.f.edge(above, "g1h1", proven);
    let out = w.revoke(leaf, "test", true, false);
    assert_eq!(out.revoked, vec![leaf]);
    assert_eq!((w.status(proven), w.f.core(proven).proof()), (Status::WhiteWin, Proof::AndOr));
    assert_eq!(w.status(above), Status::WhiteWin);
}

#[test]
fn test_terminal_closure_is_never_revoked() {
    let mut w = W::new();
    let t = w.position("8/8/8/8/8/8/1k6/K6Q w - - 0 1", Status::Draw, Closure::Terminal, Proof::None, None, Some(0), false, "");
    let out = w.revoke(t, "test", true, false);
    assert!(out.revoked.is_empty());
    assert_eq!((w.status(t), w.f.core(t).closure()), (Status::Draw, Closure::Terminal));
    assert!(w.out.events.is_empty() && w.out.intents.is_empty());
}

#[test]
fn test_tombstones_are_revived_for_reopened_nodes_and_children() {
    let mut w = W::new();
    let (_, parent, leaf) = chain(&mut w);
    let below = w.f.pos("8/8/8/8/8/8/3k4/K6Q w - - 0 1");
    w.f.edge(leaf, "h1h2", below);
    w.q.borrow_mut().dead.extend([leaf, parent, below]);
    let out = w.revoke(leaf, "test", true, false);
    assert!(w.q.borrow().dead.is_empty());
    assert!(w.events("CLOSURE_REVOKED")[0]["revived"].as_u64().unwrap() >= 3);
    // v1 updates the revoked keys, then their children
    let Intent::Revive { positions } = &w.out.intents[0] else { panic!() };
    assert_eq!(&positions[..3], &out.revoked[..]);
    assert!(positions.contains(&below));
}

#[test]
fn test_reopened_seed_is_requeued_at_the_maximum_budget() {
    let mut w = W::new();
    let (_, _, leaf) = chain(&mut w);
    let out = w.revoke(leaf, "test", true, false);
    assert!(out.requeued);
    let id = w.events("CLOSURE_REVOKED")[0]["requeued"].as_u64().unwrap();
    let t = w.q.borrow().tasks[&id].clone();
    assert_eq!((t.pos, t.pending, t.budget, t.multipv, t.source), (leaf, true, 2_000_000_000, 2, "AUTO"));
}

#[test]
fn test_event_records_the_affected_chain() {
    let mut w = W::new();
    let (grand, parent, leaf) = chain(&mut w);
    w.revoke(leaf, "mate-witness-refuted", true, false);
    let e = &w.events("CLOSURE_REVOKED")[0];
    let k = |id| av2_closure::key_hex(&w.f.g, id);
    assert_eq!(e["key"], json!(k(leaf)));
    assert_eq!(e["reason"], json!("mate-witness-refuted"));
    assert_eq!(e["revoked"], json!(3));
    assert_eq!(e["truncated"], json!(false));
    assert_eq!(e["chain"], json!([k(leaf), k(parent), k(grand)]));
}

#[test]
fn test_revoking_an_open_position_is_a_no_op() {
    let mut w = W::new();
    let leaf = w.f.pos("8/8/8/8/8/8/1k6/K6Q w - - 0 1");
    let out = w.revoke(leaf, "test", true, false);
    assert!(out.revoked.is_empty() && !out.requeued);
    assert!(w.out.events.is_empty() && w.out.intents.is_empty());
}

#[test]
fn the_default_reason_and_the_guard() {
    let mut w = W::new();
    let (_, _, leaf) = chain(&mut w);
    let out = w.door(|g, env, o| revoke_closure_guarded(g, env, o, leaf, "", true, false, 2).unwrap());
    assert_eq!(out.revoked.len(), 2);
    assert_eq!(w.kinds(), vec!["CLOSURE_REVOKED", "REVOKE_GUARD"]);
    assert_eq!(w.events("CLOSURE_REVOKED")[0]["reason"], json!("evidence-withdrawn"));
    let g = &w.events("REVOKE_GUARD")[0];
    assert_eq!((g["iterations"].as_u64(), g["remaining"].as_u64()), (Some(2), Some(1)));
}

#[test]
fn a_parent_with_two_moves_into_the_child_is_queued_twice() {
    // v1 lists `Edge(child=pos)` once per edge: the guard counts both.
    let mut w = W::new();
    let leaf =
        w.position("8/8/8/8/8/8/1k6/K6Q w - - 0 1", Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("h1h8"), Some(1), false, "");
    let parent =
        w.position("8/8/8/8/8/8/1k6/K6Q b - - 0 1", Status::WhiteWin, Closure::Minimax, Proof::Engine, None, Some(2), true, "b2b3");
    w.f.edge(parent, "b2b3", leaf);
    w.f.edge(parent, "b2a3", leaf);
    w.door(|g, env, o| revoke_closure_guarded(g, env, o, leaf, "", false, false, 3).unwrap());
    let g = &w.events("REVOKE_GUARD")[0];
    assert_eq!((g["iterations"].as_u64(), g["remaining"].as_u64()), (Some(3), Some(0)));
}

// ---------------------------------------------------------------- test_clock_slack.py, test_won_line_chain.py

#[test]
fn test_revoking_a_closure_also_withdraws_its_slack() {
    let mut w = W::new();
    let p = w.position("8/8/8/8/8/8/1k6/K6Q w - - 0 1", Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("h1h8"), Some(1), false, "");
    w.f.set(p, |c| c.clock_slack = 90);
    w.revoke(p, "test", true, false);
    assert_eq!(w.f.core(p).clock_slack, NO_SLACK);
}

#[test]
fn test_revoking_a_link_takes_the_whole_chain_above_it() {
    let mut w = W::new();
    let pos = w.position(FORCED_MATE_FEN, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("b1g6 h5h4 g6g4"), Some(3), false, "b1g6");
    let middle = w.f.child(pos, "b1g6");
    w.f.closed(middle, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(2), None, "h5h4");
    w.f.set_won_line(middle, "h5h4 g6g4");
    let low = w.f.child(middle, "h5h4");
    w.f.closed(low, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(1), None, "g6g4");
    w.f.set_won_line(low, "g6g4");
    let out = w.revoke(middle, "test", true, true);
    assert!(out.revoked.contains(&middle) && out.revoked.contains(&pos) && !out.revoked.contains(&low));
    assert_eq!(w.status(pos), Status::Unknown);
    assert_eq!(w.events("CLOSURE_REVOKED").len(), 1);
}

#[test]
fn test_a_witness_that_does_not_run_through_the_node_survives() {
    let mut w = W::new();
    let pos = w.position(FORCED_MATE_FEN, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("d1g4"), Some(1), false, "d1g4");
    let other = w.f.child(pos, "d1d2");
    w.f.closed(other, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(5), None, "");
    w.revoke(other, "test", true, false);
    assert_eq!(w.status(pos), Status::WhiteWin);
}

// ---------------------------------------------------------------- test_mate_distance.py

#[test]
fn test_the_witness_comes_back_when_the_short_child_goes_away() {
    let mut w = W::new();
    let parent = w.f.pos(&after(&["g1f3", "d7d5"]));
    let fen = w.f.g.fen(parent).unwrap();
    let moves = av2_chess::legal_moves(&fen).unwrap();
    w.f.expand_with(parent, &moves);
    w.f.closed(parent, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(3), Some(90), "f3e5");
    w.f.set_won_line(parent, "f3e5 d8d6 e5f7");
    let child = w.f.edge_child(parent, "e2e4");
    w.f.closed(child, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(1), Some(90), "");
    w.f.cascade(&[child]);
    assert_eq!(w.f.core(parent).mate_in, 2);
    w.revoke(child, "test", false, false);
    let c = w.f.core(parent);
    assert_eq!((c.status(), c.mate_in, c.best_move), (Status::WhiteWin, 3, mv("f3e5")));
    assert!(w.q.borrow().tasks.is_empty());
}

// ---------------------------------------------------------------- REV-3.1

#[test]
fn test_a_refuted_witness_still_buys_the_deep_revisit() {
    // test_mate_clamp.py, test_multipv_policy.py, test_arm_rate_budget.py
    let mut q = MemQueue::default();
    let id = q.disputed_reanalysis(PosId(3), 0);
    let t = &q.tasks[&id];
    assert_eq!((t.budget, t.multipv, t.generation, t.source), (2_000_000_000, 2, 0, "AUTO"));
}

#[test]
fn test_it_promotes_a_clamped_task_upwards() {
    let mut q = MemQueue::default();
    let clamped = q.add_task(PosId(3), 0, 8_000_000, 1, true, "AUTO");
    let id = q.disputed_reanalysis(PosId(3), 0);
    assert_eq!(id, clamped);
    assert_eq!((q.tasks[&id].budget, q.tasks[&id].multipv), (2_000_000_000, 2));
    let mut q = MemQueue::default();
    q.add_task(PosId(3), 2, 8_000_000, 1, false, "FILL");
    q.add_task(PosId(3), 3, 8_000_000, 1, false, "FILL");
    let id = q.disputed_reanalysis(PosId(3), 2);
    assert_eq!(q.tasks[&id].generation, 4);
    let id = q.disputed_reanalysis(PosId(4), -5);
    assert_eq!(q.tasks[&id].generation, 0);
}

// ---------------------------------------------------------------- CMD-1 / CMD-2

#[test]
fn test_disputed_now_reopens_the_position() {
    let mut w = W::new();
    let pos = w.position(COOPERATIVE_FEN, Status::WhiteWin, Closure::MatePv, Proof::None, Some("g6f7 e6e8"), None, false, "");
    let r = MateRegrade {
        pos,
        snapshot: Snapshot::of(&w.f.g, pos),
        verdict: MateVerdict::NoMate,
        max_plies: 4,
        kind: RegradeKind::VerifyMates,
    };
    let out = w.door(|g, env, o| apply_mate_regrade(g, env, o, &r).unwrap());
    let RegradeOutcome::Revoked(rep) = out else { panic!() };
    assert_eq!(rep.revoked, vec![pos]);
    let c = w.f.core(pos);
    assert_eq!((c.status(), c.closure(), c.proof()), (Status::Unknown, Closure::None, Proof::Disputed));
    assert_eq!(w.won(pos), "g6f7 e6e8");
    assert_eq!(w.kinds(), vec!["MATE_PROOF_DISPUTED", "CLOSURE_REVOKED"]);
    assert_eq!(w.door(|g, env, o| apply_mate_regrade(g, env, o, &r).unwrap()), RegradeOutcome::Skipped);
}

#[test]
fn test_engine_closure_is_upgraded_to_andor() {
    let mut w = W::new();
    let pos = w.position(FORCED_MATE_FEN, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("b1g6 h5h4 g6g4"), Some(3), false, "");
    let r = MateRegrade {
        pos,
        snapshot: Snapshot::of(&w.f.g, pos),
        verdict: MateVerdict::Proven,
        max_plies: 5,
        kind: RegradeKind::Recertify { budget: budget_for_witness(3, None), recovered: None },
    };
    assert_eq!(w.door(|g, env, o| apply_mate_regrade(g, env, o, &r).unwrap()), RegradeOutcome::Graded(Proof::AndOr));
    assert_eq!(w.f.core(pos).proof(), Proof::AndOr);
    assert_eq!(w.events("MATE_RECERTIFIED")[0]["budget"], json!(2_000_000));
}

#[test]
fn test_budget_tiers_follow_the_witness_length() {
    assert_eq!(budget_for_witness(20, None), 2_000_000);
    assert_eq!(budget_for_witness(21, None), 20_000_000);
    assert_eq!(budget_for_witness(21, Some(7)), 7);
}

#[test]
fn test_refuted_witness_is_revoked_with_its_ancestors() {
    let mut w = W::new();
    let leaf = w.position(COOPERATIVE_FEN, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("g6f7 e6e8"), Some(2), false, "");
    let parent = w.position("8/8/8/8/8/8/1k6/K5Q1 w - - 0 1", Status::WhiteWin, Closure::Minimax, Proof::Engine, None, Some(3), true, "");
    w.f.edge(parent, "g1h1", leaf);
    let r = MateRegrade {
        pos: leaf,
        snapshot: Snapshot::of(&w.f.g, leaf),
        verdict: MateVerdict::NoMate,
        max_plies: 4,
        kind: RegradeKind::Recertify { budget: 2_000_000, recovered: None },
    };
    let RegradeOutcome::Revoked(rep) = w.door(|g, env, o| apply_mate_regrade(g, env, o, &r).unwrap()) else { panic!() };
    assert_eq!(rep.revoked.len(), 2);
    assert_eq!((w.status(leaf), w.f.core(leaf).proof(), w.status(parent)), (Status::Unknown, Proof::Disputed, Status::Unknown));
    assert_eq!(w.kinds(), vec!["MATE_PROOF_DISPUTED", "CLOSURE_REVOKED", "MATE_RECERTIFIED"]);
}

#[test]
fn test_unwitnessed_row_is_recovered_from_its_own_analysis() {
    let analysis = json!([{"move": "b1g6", "mate": 2, "pv": ["b1g6", "h5h4", "g6g4"]}]);
    let got = recover_witness(Status::WhiteWin, &analysis, |pv, white| white && pv[0] == "b1g6");
    assert_eq!(got, Some(vec!["b1g6".to_string(), "h5h4".into(), "g6g4".into()]));
    // test_recovery_rejects_a_pv_that_no_longer_verifies
    assert_eq!(recover_witness(Status::BlackWin, &analysis, |_, _| true), None);
    assert_eq!(recover_witness(Status::WhiteWin, &analysis, |_, _| false), None);
    assert_eq!(recover_witness(Status::WhiteWin, &serde_json::Value::Null, |_, _| true), None);
    let two = json!([{"mate": 3, "pv": ["a", "b", "c"]}, {"mate": 1, "pv": ["x"]}]);
    let mut seen = Vec::new();
    recover_witness(Status::WhiteWin, &two, |pv, _| {
        seen.push(pv.len());
        false
    });
    assert_eq!(seen, vec![1, 3], "shortest first");
    let mut w = W::new();
    let pos = w.position(FORCED_MATE_FEN, Status::WhiteWin, Closure::MatePv, Proof::None, None, None, false, "");
    let r = MateRegrade {
        pos,
        snapshot: Snapshot::of(&w.f.g, pos),
        verdict: MateVerdict::Proven,
        max_plies: 5,
        kind: RegradeKind::Recertify { budget: 2_000_000, recovered: got },
    };
    w.door(|g, env, o| apply_mate_regrade(g, env, o, &r).unwrap());
    assert_eq!((w.f.core(pos).proof(), w.f.core(pos).mate_in), (Proof::AndOr, 3));
    assert_eq!(w.won(pos), "b1g6 h5h4 g6g4");
}

#[test]
fn test_unwitnessed_row_is_revoked_on_request() {
    let mut w = W::new();
    let pos = w.position(FORCED_MATE_FEN, Status::WhiteWin, Closure::MatePv, Proof::None, None, None, false, "");
    w.revoke(pos, "mate-witness-unrecoverable", true, false);
    assert_eq!((w.status(pos), w.f.core(pos).closure()), (Status::Unknown, Closure::None));
}

#[test]
fn the_skip_by_history_reads_the_largest_budget() {
    use av2_closure::regrade::already_certified_budget;
    let p =
        [json!({"budget": 2_000_000}), json!({"budget": "20000000"}), json!({"budget": null}), json!({"x": 1}), json!({"budget": "junk"})];
    assert_eq!(already_certified_budget(p.iter()), 20_000_000);
}

// ---------------------------------------------------------------- SOL-2 (test_engine_debt.py)

fn engine_debt(w: &mut W, proof: Proof, slack: u8) -> PosId {
    let p = w.position(MATE_IN_ONE_FEN, Status::WhiteWin, Closure::MatePv, proof, Some("a1g7"), Some(1), false, "");
    w.f.set(p, |c| c.clock_slack = slack);
    p
}

fn cert() -> Option<Vec<u8>> {
    Some(compress(MATE_IN_ONE_CERT.as_bytes()))
}

#[test]
fn test_a_certificate_upgrades_the_proof_without_reclosing() {
    let mut w = W::new();
    let pos = engine_debt(&mut w, Proof::Engine, 50);
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "PROVED", cert(), false, "F0");
    assert!(s.upgraded && !s.closed);
    let c = w.f.core(pos);
    assert_eq!((c.proof(), c.status(), c.closure(), c.clock_slack), (Proof::AndOr, Status::WhiteWin, Closure::MatePv, 100));
    assert_eq!(w.events("PROOF_UPGRADED").len(), 1);
}

#[test]
fn test_an_already_certified_row_is_not_upgraded_twice() {
    let mut w = W::new();
    let pos = engine_debt(&mut w, Proof::AndOr, 99);
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "PROVED", cert(), false, "F0");
    assert!(!s.upgraded);
    assert!(w.events("PROOF_UPGRADED").is_empty());
}

#[test]
fn test_an_open_position_still_takes_the_closing_path() {
    let mut w = W::new();
    let pos = w.f.pos(MATE_IN_ONE_FEN);
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "PROVED", cert(), false, "F0");
    assert!(s.closed && !s.upgraded);
    assert_eq!(w.f.core(pos).closure(), Closure::Solve);
}

#[test]
fn test_a_certificate_for_another_goal_still_gets_rejected() {
    let mut w = W::new();
    let pos = engine_debt(&mut w, Proof::Engine, 99);
    let (s, _) = w.apply_solve(pos, Status::BlackWin, "PROVED", cert(), false, "F0");
    assert_eq!(s.rejected.as_deref(), Some("certificate proves a different goal"));
    assert_eq!(w.f.core(pos).proof(), Proof::Engine);
}

#[test]
fn test_an_untrusted_disproof_is_recorded_and_changes_nothing() {
    let mut w = W::new();
    let pos = engine_debt(&mut w, Proof::Engine, 99);
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "DISPROVED", None, false, "F0");
    assert!(!s.disputed);
    assert_eq!(w.status(pos), Status::WhiteWin);
    assert_eq!(w.events("SOLVE_DISPUTE_SIGNAL")[0]["trusted"], json!(false));
}

#[test]
fn test_a_trusted_disproof_revokes_the_closure() {
    let mut w = W::new();
    let pos = engine_debt(&mut w, Proof::Engine, 99);
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "DISPROVED", None, true, "F0");
    assert!(s.disputed);
    assert_eq!((w.status(pos), w.f.core(pos).proof()), (Status::Unknown, Proof::Disputed));
    assert_eq!(w.events("CLOSURE_REVOKED")[0]["reason"], json!("solver-disproved-the-goal"));
}

#[test]
fn test_a_certified_closure_is_never_disputed_this_way() {
    let mut w = W::new();
    let pos = engine_debt(&mut w, Proof::AndOr, 99);
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "DISPROVED", None, true, "F0");
    assert!(!s.disputed);
    assert_eq!(w.status(pos), Status::WhiteWin);
}

#[test]
fn test_a_disproof_of_a_different_goal_is_not_a_dispute() {
    let mut w = W::new();
    let pos = engine_debt(&mut w, Proof::Engine, 99);
    let (s, _) = w.apply_solve(pos, Status::BlackWin, "DISPROVED", None, true, "F0");
    assert!(!s.disputed);
    assert_eq!(w.status(pos), Status::WhiteWin);
    assert!(w.out.events.is_empty());
}

#[test]
fn test_a_disproved_answer_still_closes_nothing() {
    // test_adversarial_explorer.py::FragileMateClaimTests (Q10: no signal)
    let mut w = W::new();
    let pos = w.f.pos(MATE_IN_ONE_FEN);
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "DISPROVED", None, true, "F0");
    assert!(!s.disputed && !s.closed);
    assert_eq!(w.status(pos), Status::Unknown);
    assert!(w.out.events.is_empty() && w.sink.log.is_empty());
}

#[test]
fn test_unknown_is_recorded_and_closes_nothing() {
    let mut w = W::new();
    let pos = w.f.pos(MATE_IN_ONE_FEN);
    let (s, p) = w.apply_solve(pos, Status::WhiteWin, "UNKNOWN", None, false, "F0");
    assert!(!s.verified && !p.task_fields().verified && p.rejected().is_none());
    assert_eq!(w.status(pos), Status::Unknown);
    assert!(w.out.events.is_empty());
}

#[test]
fn test_proved_without_a_certificate_is_refused() {
    let mut w = W::new();
    let pos = w.f.pos(MATE_IN_ONE_FEN);
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "PROVED", None, false, "F0");
    assert_eq!(s.rejected.as_deref(), Some("PROVED without a certificate"));
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "PROVED", Some(Vec::new()), false, "F0");
    assert!(s.rejected.is_some(), "an empty upload is no certificate (`blob or None`)");
}

#[test]
fn test_a_false_certificate_fails_the_task_and_mutates_nothing() {
    let mut w = W::new();
    let pos = w.f.pos(MATE_IN_ONE_FEN);
    let forged = MATE_IN_ONE_CERT.replace("O a1g7", "O a1a2");
    let (s, p) = w.apply_solve(pos, Status::WhiteWin, "PROVED", Some(compress(forged.as_bytes())), false, "F0");
    assert!(s.rejected.unwrap().contains("not terminal") && !p.task_fields().verified);
    assert_eq!(w.status(pos), Status::Unknown);
}

#[test]
fn test_a_solve_closure_backs_up_like_any_other() {
    let mut w = W::new();
    let parent = w.f.pos("7k/6p1/8/8/8/8/Q7/4K3 w - - 0 1");
    let child = w.f.pos(MATE_IN_ONE_FEN);
    w.f.edge(parent, "a2a1", child);
    let (s, _) = w.apply_solve(child, Status::WhiteWin, "PROVED", cert(), false, "F0");
    assert!(s.verified);
    assert_eq!((w.f.core(child).closure(), w.f.core(child).clock_slack), (Closure::Solve, 100));
    let v = &w.events("SOLVE_VERIFIED")[0];
    assert_eq!((v["nodes"].as_u64(), v["depth"].as_u64()), (Some(2), Some(1)));
    assert!(w.sink.log.iter().any(|l| matches!(l, Logged::ProofRefresh(_))), "the climb ran");
}

#[test]
fn test_a_certificate_closure_is_stamped_solve_and_emits_one_event() {
    let mut w = W::new();
    let pos = w.f.pos(MATE_IN_ONE_FEN);
    w.apply_solve(pos, Status::WhiteWin, "PROVED", cert(), false, "F0");
    let closed: Vec<_> = w.closed().into_iter().filter(|c| c.pos == pos).collect();
    assert_eq!(closed.len(), 1);
    assert_eq!((closed[0].source, closed[0].provenance.clone()), (ClosureSource::Solve, None));
    let keys: Vec<&str> = closed[0].extra.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, vec!["certificate_nodes", "depth", "clock_slack", "task"]);
}

// ---------------------------------------------------------------- SOL-3.4 (test_survive_fleet.py)

fn king_walk_blob() -> Vec<u8> {
    let text =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/king_walk.cert")).unwrap().replace("\r\n", "\n");
    compress(text.as_bytes())
}

#[test]
fn test_a_verified_survival_is_stored_as_its_own_typed_result() {
    let mut w = W::new();
    let pos = w.f.pos(KING_WALK_ROOT);
    let (s, p) = w.apply_solve(pos, Status::WhiteWin, "DISPROVED_WHITE_WIN", Some(king_walk_blob()), false, "F1");
    assert!(s.verified);
    let t = p.task_fields();
    assert!(t.verified);
    assert_eq!(t.certificate_format, "atomic-survival-threshold-v1");
    assert_eq!((t.survival_tau, t.survival_states, t.certificate_nodes), (Some(0), Some(14), 14));
    assert!(t.certificate_bytes > 0);
    assert_eq!(s.certificate_nodes, 0, "the summary reads 'nodes', which a survival report has not");
}

#[test]
fn test_a_verified_survival_does_not_close_the_position() {
    let mut w = W::new();
    let pos = w.f.pos(KING_WALK_ROOT);
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "DISPROVED_WHITE_WIN", Some(king_walk_blob()), false, "F1");
    assert!(s.verified && !s.closed && !s.upgraded);
    assert_eq!(w.status(pos), Status::Unknown);
    assert!(w.closed().is_empty());
}

#[test]
fn test_it_lands_in_the_event_log_for_the_orchestrator() {
    let mut w = W::new();
    let pos = w.f.pos(KING_WALK_ROOT);
    w.apply_solve(pos, Status::WhiteWin, "DISPROVED_WHITE_WIN", Some(king_walk_blob()), false, "F1");
    let e = &w.events("SURVIVE_VERIFIED")[0];
    assert_eq!(e["key"], json!(av2_closure::key_hex(&w.f.g, pos)));
    assert_eq!((e["tau"].as_i64(), e["states"].as_u64(), e["stage"].as_str()), (Some(0), Some(14), Some("F1")));
    assert!(e["verifier"] == json!("reference") || e["verifier"] == json!("native"));
}

#[test]
fn test_a_survival_claim_without_a_certificate_is_refused() {
    let mut w = W::new();
    let pos = w.f.pos(KING_WALK_ROOT);
    let (s, p) = w.apply_solve(pos, Status::WhiteWin, "DISPROVED_WHITE_WIN", None, false, "F1");
    assert!(s.rejected.is_some() && p.task_fields().reject_reason.contains("without a certificate"));
}

#[test]
fn test_a_tampered_survival_certificate_is_refused() {
    let mut w = W::new();
    let pos = w.f.pos(KING_WALK_ROOT);
    let text =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/king_walk.cert")).unwrap().replace("\r\n", "\n");
    let victim = text.split('\n').find(|l| l.starts_with("W ")).unwrap().to_string();
    let broken = text.replacen(&format!("{victim}\n"), "", 1).replacen("edges 19", "edges 18", 1);
    let (s, p) = w.apply_solve(pos, Status::WhiteWin, "DISPROVED_WHITE_WIN", Some(compress(broken.as_bytes())), false, "F1");
    assert!(s.rejected.is_some());
    assert_eq!(p.task_fields().survival_tau, None);
    assert!(w.out.events.is_empty());
    assert_eq!(w.status(pos), Status::Unknown);
}

#[test]
fn test_a_certificate_for_another_position_is_refused() {
    let mut w = W::new();
    let pos = w.f.pos(&av2_chess::start_fen());
    let (s, _) = w.apply_solve(pos, Status::WhiteWin, "DISPROVED_WHITE_WIN", Some(king_walk_blob()), false, "F1");
    assert!(s.rejected.is_some());
}

#[test]
fn test_the_ordinary_proof_path_still_records_its_own_format() {
    let mut w = W::new();
    let pos = w.f.pos(MATE_IN_ONE_FEN);
    let (_, p) = w.apply_solve(pos, Status::WhiteWin, "PROVED", cert(), false, "F1");
    assert!(p.task_fields().verified);
    assert_eq!(p.task_fields().certificate_format, "atomicdb-proof/1");
    let _ = Verification::None;
}

// ---------------------------------------------------------------- CLM-4 (test_closure_trust.py)

#[test]
fn test_the_same_delivery_twice_is_one_claim() {
    let mut b = ClaimBook::new();
    let p = Provenance::clean(Some(7), "stranger", "sha1");
    let i = Intent::RecordPendingClaim {
        child: PosId(1),
        parent: PosId(0),
        winner_white: true,
        pv: vec!["f3g5".into(), "a6a5".into()],
        tb_line: false,
    };
    assert_eq!(b.apply_intent(&i, Some(&p), 10), 1);
    assert_eq!(b.apply_intent(&i, Some(&p), 11), 0);
    assert_eq!(b.claims.len(), 1);
    assert_eq!(b.apply_intent(&i, Some(&Provenance::clean(None, "other", "")), 12), 1);
    let c = &b.claims[&1];
    assert_eq!((c.task, c.account.as_str(), c.engine_sha.as_str(), c.pv.as_str()), (Some(7), "stranger", "sha1", "f3g5 a6a5"));
}

#[test]
fn test_a_pending_claim_resolves_when_the_position_closes_and_says_when_contradicted() {
    let mut b = ClaimBook::new();
    let rec = |w: bool, tb: bool| Intent::RecordPendingClaim {
        child: PosId(1),
        parent: PosId(0),
        winner_white: w,
        pv: vec![format!("{w}{tb}")],
        tb_line: tb,
    };
    b.apply_intent(&rec(true, false), None, 1);
    b.apply_intent(&rec(false, true), None, 1);
    assert_eq!(b.resolve(PosId(1), Status::WhiteWin, 5), 2);
    assert_eq!(b.claims[&1].resolution, Some(Resolution::Confirmed));
    assert_eq!(b.claims[&2].resolution, Some(Resolution::Contradicted));
}

#[test]
fn test_a_refuted_line_resolves_its_claim() {
    let mut b = ClaimBook::new();
    b.apply_intent(
        &Intent::RecordPendingClaim { child: PosId(2), parent: PosId(0), winner_white: true, pv: vec!["c".into()], tb_line: false },
        None,
        1,
    );
    assert_eq!(b.apply_intent(&Intent::RefutePendingClaims { child: PosId(2), pv: vec!["d".into()] }, None, 2), 0);
    assert_eq!(b.apply_intent(&Intent::RefutePendingClaims { child: PosId(2), pv: vec!["c".into()] }, None, 2), 1);
    assert_eq!(b.claims[&1].resolution, Some(Resolution::Refuted));
}
