//! The write depth threshold (owner, 6-Dec-2026; MoKy on
//! `ddec65f414daaa4834f11da0e933b08e2dafe49dd6ddf4459f8f107a65e3042b`): a
//! line searched to fewer plies than `LandEnv::min_line_depth` (the MultiPV
//! side lines of a search the mate stop cut short) writes no value: no
//! claim, no eval, no showcase, and a pass with nothing else adds no nodes,
//! so it cannot make a claim count as searched.  Mate proofs still close.

use av2_chess as chess;
use av2_expand::{self as ex, NewPosition};
use av2_landing::apply::{DEFAULT_MIN_LINE_DEPTH, is_bound, is_shallow, line_depth, min_line_depth_setting, non_writing};
use av2_landing::prepare::{PrepareCtx, ProofBudget};
use av2_landing::{ClaimMode, LandEnv, LandOutcome, Search, TaskContext, land, prepare};
use av2_model::{Edge, GraphRead, GraphWrite, Move, PosId, Status};
use av2_rules::climb::{ClimbEnv, climb};
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Attribution, Recorder};
use av2_rules::exact::BoardZeroing;
use av2_rules::loops::V1Loops;
use av2_rules::purchase::NoPurchases;
use av2_store::mem::MemGraph;
use serde_json::{Value, json};

const MIN: u32 = DEFAULT_MIN_LINE_DEPTH;
/// A task budget: a mate stop arbitrates with it (EXP-5.1).
const BUDGET: i64 = 128_000_000;

fn graph(mode: ClaimMode) -> MemGraph {
    let mut g = MemGraph::new();
    g.set_claims_on_edges(mode == ClaimMode::Edge).unwrap();
    g
}

fn expanded(g: &mut MemGraph, fen: &str) -> PosId {
    let p = ex::get_or_create_position(g, &NewPosition::from_fen(fen).unwrap(), None).unwrap().0;
    let prep = ex::prepare(&g.fen(p).unwrap()).unwrap();
    ex::expand(g, p, &prep).unwrap();
    p
}

fn edge(g: &MemGraph, p: PosId, uci: &str) -> Edge {
    let mut e = Vec::new();
    g.children(p, &mut e);
    *e.iter().find(|e| e.mv == Move::parse(uci).unwrap()).unwrap_or_else(|| panic!("no edge {uci}"))
}

/// The value a parent reads through `uci` (the claim on the edge or the
/// child's own eval, as every reader reads it).
fn read(g: &MemGraph, p: PosId, uci: &str) -> Option<i16> {
    g.edge_core(p, &edge(g, p, uci)).eval()
}

/// A worker line (White's view) with its raw `info` line at `depth`.
fn line(mv: &str, white_cp: i64, depth: u32, white_to_move: bool) -> Value {
    let stm = if white_to_move { white_cp } else { -white_cp };
    json!({"move": mv, "eval_cp": white_cp, "mate": null, "pv": [mv],
           "raw": format!("info depth {depth} seldepth {depth} multipv 1 score cp {stm} nodes 288 nps 1000 hashfull 0 tbhits 0 time 1 pv {mv}")})
}

fn ingest(g: &mut MemGraph, p: PosId, lines: Vec<Value>, nodes: u64, min: u32) -> LandOutcome {
    ingest_task(g, p, lines, nodes, min, None)
}

fn ingest_task(g: &mut MemGraph, p: PosId, lines: Vec<Value>, nodes: u64, min: u32, budget: Option<i64>) -> LandOutcome {
    let search = Search { lines, nodes, ..Search::default() };
    let ctx = PrepareCtx {
        tables: None,
        trusted: false,
        submitter_trusted_beyond_tables: false,
        budget: ProofBudget::Steps(None),
        recorded_tb: None,
        now: 1_795_851_829_000_000,
    };
    let task = TaskContext { budget_nodes: budget, ..TaskContext::default() };
    let prep = prepare(&*g, p, &search, &task, &ctx).unwrap();
    let mut env = LandEnv { claims: ClaimMode::of(&*g), min_line_depth: min, tables: None, races: Default::default(), own_mate: false };
    let cfg = RulesConfig::default();
    let mut rec = Recorder::default();
    let (mut z, mut t, mut loops) = (BoardZeroing, NoPurchases, V1Loops::default());
    let a = prep.attribution.clone();
    let out = {
        let mut cenv = ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
        land(g, &prep, &mut env, &mut cenv).unwrap()
    };
    if let Some(l) = &out.landing {
        let a = Attribution::default();
        let mut cenv = ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
        climb(g, &l.cascade_seeds(), &l.backed_seeds(), &mut cenv).unwrap();
    }
    out
}

fn showcase_moves(g: &MemGraph, p: PosId) -> Vec<String> {
    let ext = g.ext(p).unwrap_or_default();
    if ext.analysis.is_none() {
        return Vec::new();
    }
    let v: Value = serde_json::from_slice(&g.blob(ext.analysis).unwrap()).unwrap();
    v.as_array().unwrap().iter().filter(|l| l.get("prior_pass").is_none()).map(|l| l["move"].as_str().unwrap().to_string()).collect()
}

#[test]
fn the_depth_of_a_line_is_its_raw_info_depth() {
    assert_eq!(line_depth(&line("e2e4", 30, 1, true)), Some(1));
    assert_eq!(line_depth(&json!({"move": "e2e4", "eval_cp": 30})), None);
    assert!(is_shallow(&line("e2e4", 30, MIN - 1, true), MIN));
    assert!(!is_shallow(&line("e2e4", 30, MIN, true), MIN), "at the threshold is deep enough");
    assert!(!is_shallow(&json!({"move": "e2e4", "eval_cp": 30}), MIN), "no raw line: never judged shallow");
    assert!(!is_shallow(&line("e2e4", 30, 1, true), 0), "0 turns it off");
    assert_eq!(min_line_depth_setting(None, None), DEFAULT_MIN_LINE_DEPTH);
    assert_eq!(min_line_depth_setting(None, Some("9")), 9);
    assert_eq!(min_line_depth_setting(Some("0"), Some("9")), 0, "the command line wins");
    assert_eq!(min_line_depth_setting(None, Some("x")), DEFAULT_MIN_LINE_DEPTH);
}

/// A shallow line seeds no claim; a deep line of the same pass does.
#[test]
fn a_shallow_line_writes_no_claim_and_a_deep_one_does() {
    for mode in [ClaimMode::Child, ClaimMode::Edge] {
        let mut g = graph(mode);
        let r = expanded(&mut g, &chess::start_fen());
        ingest(&mut g, r, vec![line("e2e4", 30, 20, true), line("d2d4", 181, 1, true)], 128_000_000, MIN);
        assert_eq!(read(&g, r, "e2e4"), Some(30), "{mode:?}");
        assert_eq!(read(&g, r, "d2d4"), None, "{mode:?}: the depth-1 line wrote nothing");
        // It did not compete for the eval either, though it was better.
        assert_eq!((g.core(r).eval(), g.core(r).best_move.to_uci()), (Some(30), "e2e4".to_string()), "{mode:?}");
        assert_eq!(showcase_moves(&g, r), vec!["e2e4"], "{mode:?}: the showcase holds the deep line only");
        // With the threshold off, v1: the depth-1 line is written and wins.
        let mut g = graph(mode);
        let r = expanded(&mut g, &chess::start_fen());
        ingest(&mut g, r, vec![line("e2e4", 30, 20, true), line("d2d4", 181, 1, true)], 128_000_000, 0);
        assert_eq!(read(&g, r, "d2d4"), Some(181), "{mode:?}");
        assert_eq!(g.core(r).eval(), Some(181), "{mode:?}");
    }
}

/// A shallow line of an arbitrating pass does not overwrite a deeper claim,
/// nor the deep showcase it would otherwise have replaced.
#[test]
fn a_shallow_line_does_not_overwrite_a_deeper_value() {
    for mode in [ClaimMode::Child, ClaimMode::Edge] {
        let mut g = graph(mode);
        let r = expanded(&mut g, &chess::start_fen());
        ingest(&mut g, r, vec![line("e2e4", 30, 30, true), line("d2d4", 20, 30, true), line("c2c4", 10, 30, true)], 128_000_000, MIN);
        // The mate stop of the report: few nodes, arbitrating with the
        // task's budget, every line at depth 1 (its first one a mate).
        let stop = vec![
            json!({"move": "g1f3", "eval_cp": -9996, "mate": -2, "pv": ["g1f3"],
                   "raw": "info depth 1 seldepth 1 multipv 1 score mate -2 nodes 288 nps 1000 hashfull 0 tbhits 0 time 1 pv g1f3"}),
            line("d2d4", 181, 1, true),
            line("c2c4", 150, 1, true),
        ];
        ingest_task(&mut g, r, stop, 288, MIN, Some(BUDGET));
        assert_eq!(read(&g, r, "d2d4"), Some(20), "{mode:?}");
        assert_eq!(read(&g, r, "c2c4"), Some(10), "{mode:?}");
        assert_eq!(read(&g, r, "g1f3"), None, "{mode:?}: an unproved shallow mate line writes nothing either");
        assert_eq!(g.core(r).eval(), Some(30), "{mode:?}");
        assert_eq!(showcase_moves(&g, r), vec!["e2e4", "d2d4", "c2c4"], "{mode:?}: the 128M showcase stays");
        assert_eq!(g.ext(r).unwrap().nodes_invested, 128_000_000, "{mode:?}: the stop added no nodes");
        // A later full search still decides.
        ingest(&mut g, r, vec![line("e2e4", 95, 30, true), line("d2d4", 20, 30, true), line("c2c4", 10, 30, true)], 128_000_000, MIN);
        assert_eq!(g.core(r).eval(), Some(95), "{mode:?}");
    }
}

/// A pass of nothing but shallow lines adds no nodes: the position keeps
/// the claim it was given, unsearched, so the claim can still be refreshed
/// and climbs with no search weight (no "searched" flag from it).
#[test]
fn an_only_shallow_pass_does_not_mark_the_position_searched() {
    let mut g = graph(ClaimMode::Child);
    let r = expanded(&mut g, &chess::start_fen());
    ingest(&mut g, r, vec![line("e2e4", 30, 20, true), line("d2d4", 20, 20, true)], 128_000_000, MIN);
    let c = edge(&g, r, "e2e4").child;
    assert_eq!(g.core(c).eval(), Some(30), "the claim (borrowed value)");
    // The child's own search, cut by the mate stop at depth 1.
    let prep = ex::prepare(&g.fen(c).unwrap()).unwrap();
    ex::expand(&mut g, c, &prep).unwrap();
    ingest_task(&mut g, c, vec![line("e7e5", 181, 1, false), line("d7d5", 150, 1, false)], 288, MIN, Some(BUDGET));
    let x = g.ext(c).unwrap_or_default();
    assert_eq!((x.nodes_invested, x.backed_nodes), (0, 0), "not searched");
    assert_eq!(g.core(c).eval(), Some(30));
    assert_eq!(read(&g, c, "e7e5"), None);
    assert!(showcase_moves(&g, c).is_empty());
    // The parent's value stands on an unsearched child.
    assert_eq!(g.ext(r).unwrap().backed_nodes, 0);
    // An arbitrating parent pass still refreshes the claim (CLM-2).
    ingest(&mut g, r, vec![line("e2e4", 60, 25, true), line("d2d4", 20, 25, true)], 512_000_000, MIN);
    assert_eq!(g.core(c).eval(), Some(60));
}

/// A deep line whose raw score is a fail-high / fail-low `bound`.
fn bound_line(mv: &str, white_cp: i64, depth: u32, bound: &str) -> Value {
    json!({"move": mv, "eval_cp": white_cp, "mate": null, "pv": [mv],
           "raw": format!("info depth {depth} seldepth {depth} multipv 2 score cp {white_cp} {bound} nodes 288 nps 1000 hashfull 0 tbhits 0 time 1 pv {mv}")})
}

#[test]
fn a_bound_line_is_recognised_by_its_raw_word() {
    assert!(is_bound(&bound_line("e2e4", 30, 20, "upperbound")));
    assert!(is_bound(&bound_line("e2e4", 30, 20, "lowerbound")));
    assert!(!is_bound(&line("e2e4", 30, 20, true)));
    assert!(!is_bound(&json!({"move": "e2e4", "eval_cp": 30})), "no raw line: not a bound");
    let lines = vec![line("e2e4", 30, 20, true), bound_line("d2d4", 20, 20, "upperbound"), line("c2c4", 10, 19, true)];
    assert_eq!(non_writing(&lines, MIN), vec![false, true, true], "the bound line and every line after it");
    assert_eq!(non_writing(&lines, 0), vec![false, false, false], "0 turns it off (v1, the golden replays)");
}

/// jean, 13-Dec-2026 (Eclipsia on 97a4536d): a bound score is not the
/// line's value.  The pass keeps its exact prefix: the bound line and the
/// lines after it write no claim, do not compete for the eval and stay out
/// of the showcase, so the last exact line is the showcase bound.
#[test]
fn a_bound_line_and_the_lines_after_it_write_nothing() {
    for mode in [ClaimMode::Child, ClaimMode::Edge] {
        let mut g = graph(mode);
        let r = expanded(&mut g, &chess::start_fen());
        let lines = vec![line("e2e4", 30, 24, true), bound_line("d2d4", 383, 24, "lowerbound"), line("c2c4", 10, 23, true)];
        ingest(&mut g, r, lines, 128_000_000, MIN);
        assert_eq!(read(&g, r, "e2e4"), Some(30), "{mode:?}");
        assert_eq!(read(&g, r, "d2d4"), None, "{mode:?}: the fail-high wrote no claim");
        assert_eq!(read(&g, r, "c2c4"), None, "{mode:?}: nor the line after it");
        assert_eq!((g.core(r).eval(), g.core(r).best_move.to_uci()), (Some(30), "e2e4".to_string()), "{mode:?}");
        assert_eq!(showcase_moves(&g, r), vec!["e2e4"], "{mode:?}");
        assert_eq!(g.ext(r).unwrap().nodes_invested, 128_000_000, "{mode:?}: the exact prefix is a search");
    }
}

/// A pass whose line 1 is already a bound has no exact line: it writes
/// nothing and adds no nodes, so the stored showcase and values stand.
#[test]
fn a_pass_with_a_bound_first_line_writes_nothing() {
    let mut g = graph(ClaimMode::Child);
    let r = expanded(&mut g, &chess::start_fen());
    ingest(&mut g, r, vec![line("e2e4", 30, 24, true), line("d2d4", 20, 24, true)], 128_000_000, MIN);
    ingest(&mut g, r, vec![bound_line("d2d4", 400, 30, "lowerbound"), line("e2e4", 25, 29, true)], 512_000_000, MIN);
    assert_eq!(g.core(r).eval(), Some(30));
    assert_eq!(read(&g, r, "d2d4"), Some(20));
    assert_eq!(showcase_moves(&g, r), vec!["e2e4", "d2d4"]);
    assert_eq!(g.ext(r).unwrap().nodes_invested, 128_000_000, "no nodes from the bound-only pass");
}

/// The forced mate in 2 the prover proves (`test_proofs.FORCED_MATE_FEN`).
const FORCED_MATE_FEN: &str = "4p3/8/8/7k/n7/Kp2n3/3p4/1Q6 w - - 0 1";
const FORCED_MATE_PV: [&str; 3] = ["b1g6", "h5h4", "g6g4"];

/// A search the mate stop cut at depth 1: only the proved move is written
/// (by its closure); the side lines write nothing; the mate still closes.
#[test]
fn a_mate_stopped_search_writes_only_its_proved_move() {
    for mode in [ClaimMode::Child, ClaimMode::Edge] {
        let mut g = graph(mode);
        let p = expanded(&mut g, FORCED_MATE_FEN);
        let fen = g.fen(p).unwrap();
        let others: Vec<String> = chess::legal_moves(&fen).unwrap().into_iter().filter(|m| m != FORCED_MATE_PV[0]).take(3).collect();
        let mut lines = vec![json!({"move": FORCED_MATE_PV[0], "eval_cp": 9_998, "mate": 2, "pv": FORCED_MATE_PV,
            "raw": format!("info depth 1 seldepth 3 multipv 1 score mate 2 nodes 288 nps 1000 hashfull 0 tbhits 0 time 1 pv {}", FORCED_MATE_PV.join(" "))})];
        lines.extend(others.iter().map(|m| line(m, 250, 1, true)));
        let out = ingest_task(&mut g, p, lines, 288, MIN, Some(BUDGET));
        let mated = edge(&g, p, FORCED_MATE_PV[0]).child;
        assert_eq!(g.core(mated).status(), Status::WhiteWin, "{mode:?}: the proved line closed its child");
        assert_eq!(out.closed_children, 1, "{mode:?}");
        assert_eq!(g.core(p).status(), Status::WhiteWin, "{mode:?}: and the climb the position");
        for m in &others {
            assert_eq!(read(&g, p, m), None, "{mode:?}: {m} got no value");
        }
    }
}

/// The same mate with the threshold off closes the same way (closures do
/// not depend on it), and with a deep side line that line is written.
#[test]
fn verified_mates_close_with_or_without_the_threshold() {
    for min in [0, MIN] {
        let mut g = graph(ClaimMode::Child);
        let p = expanded(&mut g, FORCED_MATE_FEN);
        let other = chess::legal_moves(&g.fen(p).unwrap()).unwrap().into_iter().find(|m| m != FORCED_MATE_PV[0]).unwrap();
        let lines = vec![
            json!({"move": FORCED_MATE_PV[0], "eval_cp": 9_998, "mate": 2, "pv": FORCED_MATE_PV,
                   "raw": format!("info depth 12 seldepth 12 multipv 1 score mate 2 nodes 9000 nps 1000 hashfull 0 tbhits 0 time 1 pv {}", FORCED_MATE_PV.join(" "))}),
            line(&other, 250, 11, true),
        ];
        ingest_task(&mut g, p, lines, 9_000, min, Some(BUDGET));
        assert_eq!(g.core(edge(&g, p, FORCED_MATE_PV[0]).child).status(), Status::WhiteWin, "min {min}");
        assert_eq!(g.core(p).status(), Status::WhiteWin, "min {min}");
        assert_eq!(read(&g, p, &other), Some(250), "min {min}: a deep side line is written");
    }
}
