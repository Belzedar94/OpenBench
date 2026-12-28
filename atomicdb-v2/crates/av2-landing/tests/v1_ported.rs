//! v1 tests ported to av2-landing (rules EXP-2, EXP-5, EXP-6, CLM-1..3,
//! POS-3, and the mate-line doors the landing calls), over the in-memory
//! graph.  Each test names the v1 test it ports (`docs/test-map.csv`).
//!
//! `ingest(...)` is v1's `ingest.ingest_analysis` called directly (no
//! deferral): prepare (D1 budget), land, then the inline climb.

use av2_chess as chess;
use av2_expand::{self as ex, NewPosition};
use av2_landing::landing::Landing;
use av2_landing::link::{self, LinkConfig};
use av2_landing::prepare::{PrepareCtx, ProofBudget};
use av2_landing::{ClaimMode, LandEnv, LandOutcome, Search, TaskContext, land, prepare};
use av2_model::{Closure, Ext, GraphRead, GraphWrite, Move, PosId, Proof, Status};
use av2_rules::climb::{ClimbEnv, climb};
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Attribution, Recorder};
use av2_rules::exact::BoardZeroing;
use av2_rules::loops::V1Loops;
use av2_rules::purchase::NoPurchases;
use av2_store::mem::MemGraph;
use serde_json::{Value, json};

// ------------------------------------------------------------ helpers

fn pos(g: &mut MemGraph, fen: &str) -> PosId {
    ex::get_or_create_position(g, &NewPosition::from_fen(fen).unwrap(), None).unwrap().0
}

fn expand(g: &mut MemGraph, id: PosId) {
    let p = ex::prepare(&g.fen(id).unwrap()).unwrap();
    ex::expand(g, id, &p).unwrap();
}

fn root(g: &mut MemGraph) -> PosId {
    let r = pos(g, &chess::start_fen());
    expand(g, r);
    r
}

/// `Edge.objects.filter(parent=pos).order_by('move_uci')`.
fn edges_by_move(g: &MemGraph, p: PosId) -> Vec<(String, PosId)> {
    let mut e = Vec::new();
    g.children(p, &mut e);
    let mut v: Vec<(String, PosId)> = e.iter().map(|e| (e.mv.to_uci(), e.child)).collect();
    v.sort();
    v
}

fn child(g: &MemGraph, p: PosId, uci: &str) -> PosId {
    let mut e = Vec::new();
    g.children(p, &mut e);
    e.iter().find(|e| e.mv == Move::parse(uci).unwrap()).unwrap().child
}

/// `_lines(pos, values)` of test_backed_eval.py: the first edges by move name.
fn lines(g: &MemGraph, p: PosId, values: &[i64]) -> Vec<Value> {
    edges_by_move(g, p).iter().zip(values).map(|((mv, _), v)| json!({"move": mv, "eval_cp": v, "pv": [mv]})).collect()
}

fn eval(g: &MemGraph, id: PosId) -> Option<i16> {
    g.core(id).eval()
}

fn ext(g: &MemGraph, id: PosId) -> Ext {
    g.ext(id).unwrap_or_default()
}

fn last_analysis(g: &MemGraph, id: PosId) -> Vec<Value> {
    let e = ext(g, id);
    if e.analysis.is_none() {
        return Vec::new();
    }
    serde_json::from_slice::<Value>(&g.blob(e.analysis).unwrap()).unwrap().as_array().unwrap().clone()
}

fn passes(g: &MemGraph, id: PosId) -> Vec<Value> {
    let e = ext(g, id);
    if e.passes.is_none() {
        return Vec::new();
    }
    serde_json::from_slice::<Value>(&g.blob(e.passes).unwrap()).unwrap().as_array().unwrap().clone()
}

fn current(la: &[Value]) -> Vec<Value> {
    la.iter().filter(|l| l.get("prior_pass").and_then(Value::as_bool) != Some(true)).cloned().collect()
}

fn prior(la: &[Value]) -> Vec<Value> {
    la.iter().filter(|l| l.get("prior_pass").and_then(Value::as_bool) == Some(true)).cloned().collect()
}

fn evals(la: &[Value]) -> Vec<i64> {
    la.iter().map(|l| l["eval_cp"].as_i64().unwrap()).collect()
}

#[derive(Clone)]
struct Opts {
    restricted: bool,
    arbiter: Option<u64>,
    trusted: bool,
    climb: bool,
    engine: &'static str,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { restricted: false, arbiter: None, trusted: true, climb: true, engine: "" }
    }
}

fn won_line_text(g: &MemGraph, id: PosId) -> Option<String> {
    let t = av2_closure::won_line_text(g, id);
    (!t.is_empty()).then_some(t)
}

fn ingest_with(g: &mut MemGraph, p: PosId, ls: Vec<Value>, nodes: u64, o: Opts) -> LandOutcome {
    ingest_rec(g, p, ls, nodes, o).0
}

/// [`ingest_with`], also returning the closures stage (a) reported.
fn ingest_rec(g: &mut MemGraph, p: PosId, ls: Vec<Value>, nodes: u64, o: Opts) -> (LandOutcome, Recorder) {
    let search = Search { lines: ls, nodes, restricted: o.restricted, ..Search::default() };
    let ctx = PrepareCtx {
        tables: None,
        trusted: o.trusted,
        submitter_trusted_beyond_tables: false,
        budget: ProofBudget::Steps(None),
        recorded_tb: None,
        now: 1_795_851_829_000_000,
    };
    let mut prep = prepare(&*g, p, &search, &TaskContext { engine_sha: o.engine.into(), ..TaskContext::default() }, &ctx).unwrap();
    if let Some(a) = o.arbiter {
        prep.arbiter = prep.nodes.max(a);
    }
    let mut env = LandEnv { claims: ClaimMode::Child, min_line_depth: 0, tables: None, races: Default::default(), own_mate: false };
    let cfg = RulesConfig::default();
    let mut rec = Recorder::default();
    let mut z = BoardZeroing;
    let mut t = NoPurchases;
    let mut loops = V1Loops::default();
    let a = prep.attribution.clone();
    let out = {
        let mut cenv = ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
        land(g, &prep, &mut env, &mut cenv).unwrap()
    };
    if o.climb
        && let Some(l) = &out.landing
    {
        run_climb(g, &l.cascade_seeds(), &l.backed_seeds());
    }
    (out, rec)
}

fn ingest(g: &mut MemGraph, p: PosId, ls: Vec<Value>, nodes: u64) -> LandOutcome {
    ingest_with(g, p, ls, nodes, Opts::default())
}

fn run_climb(g: &mut MemGraph, cascade: &[PosId], backed: &[PosId]) {
    let cfg = RulesConfig::default();
    let mut rec = Recorder::default();
    let mut z = BoardZeroing;
    let mut t = NoPurchases;
    let mut loops = V1Loops::default();
    let a = Attribution::default();
    let mut env = ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
    climb(g, cascade, backed, &mut env).unwrap();
}

fn set_core(g: &mut MemGraph, id: PosId, f: impl FnOnce(&mut av2_model::Core)) {
    let mut c = g.core(id);
    f(&mut c);
    g.put_core(id, c).unwrap();
}

fn set_ext(g: &mut MemGraph, id: PosId, f: impl FnOnce(&mut Ext)) {
    let mut e = ext(g, id);
    f(&mut e);
    g.put_ext(id, e).unwrap();
}

fn seed(g: &mut MemGraph, child: PosId, ev: i16) -> bool {
    // `_seed_child_eval(child, ev)` (refresh=True), called on a child whose
    // status is open.
    let r = av2_landing::claims::seed_claim(g, ClaimMode::Child, PosId(0), Move::NONE, child, ev, true, false).unwrap();
    r != av2_landing::claims::ClaimOutcome::Refused
}

/// The net that gave an eval is kept with it: for the position, and for the
/// moves a search named (jean_heibig and math_god, 28-Dec-2026).
#[test]
fn each_eval_says_whether_the_new_net_gave_it() {
    const OLD: &str = "e273e31ff99daf0bbed4638de8bb1f2f763768e0a185f174843d3849f8d08424";
    const NEW: &str = "c59c0bebe8a2575c3d798c5af6224dbe2b0a43c0658b12f75590d1b9441b7ea8";
    let new = |g: &MemGraph, id: PosId| g.core(id).flag(av2_model::record::F_NEW_NET);
    let by = |engine| Opts { engine, ..Opts::default() };
    let mut g = MemGraph::new();
    let r = root(&mut g);
    let e = edges_by_move(&g, r);
    let state = |g: &MemGraph| (eval(g, r), new(g, r), [0, 1, 2].map(|i: usize| (eval(g, e[i].1), new(g, e[i].1))));
    let new_lines = |g: &MemGraph| g.core(r).flag(av2_model::record::F_NEW_LINES);

    let l = lines(&g, r, &[900, 800, 700]);
    ingest_with(&mut g, r, l, 1_000, by(OLD));
    assert_eq!(state(&g), (Some(900), false, [(Some(900), false), (Some(800), false), (Some(700), false)]));

    // A shorter search changes no eval, so it changes no owner either.
    let l = lines(&g, r, &[600, 500]);
    ingest_with(&mut g, r, l, 500, by(NEW));
    assert_eq!(state(&g), (Some(900), false, [(Some(900), false), (Some(800), false), (Some(700), false)]));

    // The new net gives the position and the moves it names, one with the
    // same number as before; the third move keeps the old net's.  With fewer
    // lines than the old net's search, that one keeps the place.
    let l = lines(&g, r, &[750, 800]);
    ingest_with(&mut g, r, l, 1_000, by(NEW));
    assert_eq!(state(&g), (Some(800), true, [(Some(750), true), (Some(800), true), (Some(700), false)]));
    assert!(!new_lines(&g));
    let l = lines(&g, r, &[750, 800, 700]);
    ingest_with(&mut g, r, l, 1_000, by(NEW));
    assert!(new_lines(&g) && new(&g, e[2].1));

    // An old engine somebody still runs takes it back.
    let l = lines(&g, r, &[900]);
    ingest_with(&mut g, r, l, 2_000, by(OLD));
    assert_eq!(state(&g), (Some(900), false, [(Some(900), false), (Some(800), true), (Some(700), true)]));
    assert!(!new_lines(&g));
}

// ------------------------------------------------ test_backed_eval.py::BackedIngestTests

/// test_backed_eval.py::BackedIngestTests::test_analysis_of_a_grandchild_reaches_the_root
#[test]
fn analysis_of_a_grandchild_reaches_the_root() {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    let c = edges_by_move(&g, r)[0].1;
    expand(&mut g, c);
    let gc = edges_by_move(&g, c)[0].1;
    expand(&mut g, gc);
    let l = lines(&g, c, &[-60, -10, -10, -10, -10]);
    ingest(&mut g, c, l, 1_000);
    let l = lines(&g, gc, &[-900; 5]);
    ingest(&mut g, gc, l, 5_000_000);
    assert_eq!(g.core(gc).backed(), Some(-900));
    assert_eq!(g.core(c).backed(), Some(-900));
    assert_eq!(g.core(r).backed(), Some(-900));
}

/// test_backed_eval.py::BackedIngestTests::test_seed_lost_race_keeps_the_childs_own_analysis
#[test]
fn seed_lost_race_keeps_the_childs_own_analysis() {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    let c = edges_by_move(&g, r)[0].1;
    set_core(&mut g, c, |c| c.eval_cp = 731);
    set_ext(&mut g, c, |e| e.nodes_invested = 8_000_000);
    assert!(!seed(&mut g, c, 865));
    assert_eq!(eval(&g, c), Some(731));
}

/// test_backed_eval.py::BackedIngestTests::test_seed_never_overwrites_a_value_the_subtree_backs
#[test]
fn seed_never_overwrites_a_value_the_subtree_backs() {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    let c = edges_by_move(&g, r)[0].1;
    set_core(&mut g, c, |c| {
        c.eval_cp = 731;
        c.backed_eval = 742;
        c.backed_plies = 4;
    });
    set_ext(&mut g, c, |e| e.backed_nodes = 128_000_000);
    assert!(!seed(&mut g, c, 865));
    assert_eq!(eval(&g, c), Some(731));
}

/// test_backed_eval.py::BackedIngestTests::test_seed_fresh_child_still_takes_the_parents_line_eval
/// and ::test_a_seed_refreshes_an_older_seed_because_neither_is_a_search
#[test]
fn seeds_fill_and_refresh_seeds() {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    let c = edges_by_move(&g, r)[0].1;
    assert!(seed(&mut g, c, 123));
    assert_eq!(eval(&g, c), Some(123));
    assert!(seed(&mut g, c, -456));
    assert_eq!(eval(&g, c), Some(-456));
}

/// test_backed_eval.py::BackedIngestTests::test_a_new_pass_refreshes_the_seed_the_old_one_left_behind
#[test]
fn a_new_pass_refreshes_the_seed_the_old_one_left_behind() {
    let mut g = MemGraph::new();
    let p = root(&mut g);
    let top = edges_by_move(&g, p)[0].1;
    let l = lines(&g, p, &[50, 40, 30, 20, 10]);
    ingest(&mut g, p, l, 128_000_000);
    assert_eq!(eval(&g, top), Some(50));
    let l = lines(&g, p, &[500, 400, 300, 200, 100]);
    ingest(&mut g, p, l, 512_000_000);
    assert_eq!(eval(&g, top), Some(500));
    assert_eq!(last_analysis(&g, p)[0]["eval_cp"], json!(500));
}

/// test_backed_eval.py::BackedIngestTests::test_a_shallower_pass_does_not_refresh_the_seed_either
#[test]
fn a_shallower_pass_does_not_refresh_the_seed_either() {
    let mut g = MemGraph::new();
    let p = root(&mut g);
    let top = edges_by_move(&g, p)[0].1;
    let l = lines(&g, p, &[50, 40, 30, 20, 10]);
    ingest(&mut g, p, l, 512_000_000);
    let l = lines(&g, p, &[900, 800, 700, 600, 500]);
    ingest(&mut g, p, l, 8_000_000);
    assert_eq!(last_analysis(&g, p)[0]["eval_cp"], json!(50));
    assert_eq!(eval(&g, p), Some(50));
    assert_eq!(eval(&g, top), Some(50));
}

/// test_backed_eval.py::BackedIngestTests::test_a_shallower_pass_still_seeds_the_children_nobody_had_named
#[test]
fn a_shallower_pass_still_seeds_the_children_nobody_had_named() {
    let mut g = MemGraph::new();
    let p = root(&mut g);
    let edges = edges_by_move(&g, p);
    let l = lines(&g, p, &[50, 40, 30, 20, 10]);
    ingest(&mut g, p, l, 512_000_000);
    let (mv, forgotten) = edges[7].clone();
    assert_eq!(eval(&g, forgotten), None);
    ingest(&mut g, p, vec![json!({"move": mv, "eval_cp": 900, "pv": [mv]})], 8_000_000);
    assert_eq!(eval(&g, forgotten), Some(900));
}

/// test_backed_eval.py::BackedIngestTests::test_a_narrow_shallow_pass_does_not_clobber_the_wide_snapshot
#[test]
fn a_narrow_shallow_pass_does_not_clobber_the_wide_snapshot() {
    let mut g = MemGraph::new();
    let p = root(&mut g);
    let l = lines(&g, p, &[50, 40, 30, 20, 10]);
    ingest(&mut g, p, l, 128_000_000);
    assert_eq!(last_analysis(&g, p).len(), 5);
    let l = lines(&g, p, &[90, 80]);
    ingest(&mut g, p, l, 8_000_000);
    assert_eq!(last_analysis(&g, p).len(), 5);
    assert_eq!(eval(&g, p), Some(50));
    let l = lines(&g, p, &[70, 60]);
    ingest(&mut g, p, l, 512_000_000);
    let la = last_analysis(&g, p);
    assert_eq!(current(&la).len(), 2);
    assert_eq!(prior(&la).len(), 5);
    let l = lines(&g, p, &[55, 45, 35, 25, 15]);
    ingest(&mut g, p, l, 512_000_000);
    let la = last_analysis(&g, p);
    assert_eq!(la.len(), 5);
    assert!(prior(&la).is_empty());
}

/// test_backed_eval.py::BackedIngestTests::test_a_third_deeper_narrow_pass_keeps_the_wide_lines
#[test]
fn a_third_deeper_narrow_pass_keeps_the_wide_lines() {
    let mut g = MemGraph::new();
    let p = root(&mut g);
    for (vals, nodes) in [(&[50, 40, 30, 20, 10][..], 128_000_000), (&[70, 60][..], 512_000_000), (&[75, 65][..], 2_000_000_000)] {
        let l = lines(&g, p, vals);
        ingest(&mut g, p, l, nodes);
    }
    let la = last_analysis(&g, p);
    assert_eq!(evals(&current(&la)), vec![75, 65]);
    assert_eq!(evals(&prior(&la)), vec![50, 40, 30, 20, 10]);
    let l = lines(&g, p, &[80, 70, 60, 50, 40]);
    ingest(&mut g, p, l, 2_000_000_000);
    let la = last_analysis(&g, p);
    assert_eq!(evals(&la), vec![80, 70, 60, 50, 40]);
    assert!(prior(&la).is_empty());
}

/// test_backed_eval.py::BackedIngestTests::test_a_shallow_repeat_never_undoes_a_deeper_search
#[test]
fn a_shallow_repeat_never_undoes_a_deeper_search() {
    let mut g = MemGraph::new();
    let p = root(&mut g);
    let deep_move = edges_by_move(&g, p)[4].0.clone();
    let l = lines(&g, p, &[10, 20, 30, 40, 50]);
    ingest(&mut g, p, l, 512_000_000);
    let l = lines(&g, p, &[90, 80, 70, 60, 55]);
    ingest(&mut g, p, l, 128_000_000);
    assert_eq!(evals(&last_analysis(&g, p)), vec![10, 20, 30, 40, 50]);
    assert_eq!(eval(&g, p), Some(50));
    assert_eq!(g.core(p).best_move.to_uci(), deep_move);
    assert_eq!(ext(&g, p).nodes_invested, 640_000_000);
    assert_eq!(ext(&g, p).visits, 2);
}

/// test_backed_eval.py::BackedIngestTests::test_at_the_same_budget_the_width_rule_still_decides
#[test]
fn at_the_same_budget_the_width_rule_still_decides() {
    let mut g = MemGraph::new();
    let p = root(&mut g);
    let l = lines(&g, p, &[50, 40, 30, 20, 10]);
    ingest(&mut g, p, l, 128_000_000);
    let l = lines(&g, p, &[60, 45, 35, 25, 15]);
    ingest(&mut g, p, l, 128_000_000);
    assert_eq!(evals(&last_analysis(&g, p)), vec![60, 45, 35, 25, 15]);
    assert_eq!(eval(&g, p), Some(60));
    let l = lines(&g, p, &[95, 85]);
    ingest(&mut g, p, l, 128_000_000);
    assert_eq!(current(&last_analysis(&g, p)).len(), 5);
    assert_eq!(eval(&g, p), Some(95));
}

// ------------------------------------------------ test_mate_stop.py::ShowcaseTests

fn mate_stop_lines(g: &MemGraph, p: PosId, mate: Option<i64>) -> Vec<Value> {
    let mut ls: Vec<Value> =
        edges_by_move(g, p).iter().take(3).map(|(mv, _)| json!({"move": mv, "eval_cp": -320, "mate": null, "pv": [mv]})).collect();
    if let Some(m) = mate {
        ls[0]["eval_cp"] = json!((10_000 - m.abs()) * m.signum());
        ls[0]["mate"] = json!(m);
    }
    ls
}

fn mate_stop_target() -> (MemGraph, PosId) {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    let t = edges_by_move(&g, r)[0].1;
    expand(&mut g, t);
    let l = mate_stop_lines(&g, t, None);
    ingest(&mut g, t, l, 512_000_000);
    (g, t)
}

/// test_mate_stop.py::ShowcaseTests::test_a_mate_stop_takes_the_showcase
#[test]
fn a_mate_stop_takes_the_showcase() {
    let (mut g, t) = mate_stop_target();
    let l = mate_stop_lines(&g, t, Some(-5));
    ingest_with(&mut g, t, l, 2_432, Opts { arbiter: Some(512_000_000), ..Opts::default() });
    let sc = current(&last_analysis(&g, t));
    assert_eq!(sc[0]["mate"], json!(-5));
    assert_eq!(sc[0]["_budget"], json!(512_000_000));
    assert_eq!(ext(&g, t).nodes_invested, 512_000_000 + 2_432);
    assert_eq!(passes(&g, t)[0]["budget"], json!(2_432));
}

/// test_mate_stop.py::ShowcaseTests::test_without_the_budget_it_would_have_lost_to_the_older_pass
#[test]
fn without_the_budget_it_would_have_lost_to_the_older_pass() {
    let (mut g, t) = mate_stop_target();
    let l = mate_stop_lines(&g, t, Some(-5));
    ingest(&mut g, t, l, 2_432);
    assert_eq!(current(&last_analysis(&g, t))[0]["mate"], Value::Null);
}

// ------------------------------------------------ test_multipv_policy.py::RestrictedPassSemanticsTests

fn restricted_case(eval_cp: i64, restricted: bool) -> (MemGraph, PosId) {
    let mut g = MemGraph::new();
    let p = root(&mut g);
    set_core(&mut g, p, |c| c.eval_cp = 300);
    let l = vec![json!({"move": "g1f3", "eval_cp": eval_cp, "mate": null, "pv": ["g1f3"]})];
    ingest_with(&mut g, p, l, 8_000_000, Opts { restricted, ..Opts::default() });
    (g, p)
}

/// test_multipv_policy.py::RestrictedPassSemanticsTests::test_a_restricted_pass_does_not_talk_down_the_position
#[test]
fn a_restricted_pass_does_not_talk_down_the_position() {
    let (g, p) = restricted_case(-50, true);
    assert_eq!(eval(&g, p), Some(300));
}

/// test_multipv_policy.py::RestrictedPassSemanticsTests::test_a_restricted_pass_may_still_talk_it_up
#[test]
fn a_restricted_pass_may_still_talk_it_up() {
    let (g, p) = restricted_case(900, true);
    assert_eq!(eval(&g, p), Some(900));
    assert_eq!(g.core(p).best_move.to_uci(), "g1f3");
}

/// test_multipv_policy.py::RestrictedPassSemanticsTests::test_a_complete_pass_is_believed_in_both_directions
#[test]
fn a_complete_pass_is_believed_in_both_directions() {
    let (g, p) = restricted_case(-50, false);
    assert_eq!(eval(&g, p), Some(-50));
}

/// test_multipv_policy.py::RestrictedPassSemanticsTests::test_black_to_move_reads_improvement_the_other_way
#[test]
fn black_to_move_reads_improvement_the_other_way() {
    let mut g = MemGraph::new();
    let b = pos(&mut g, &chess::apply_move(&chess::start_fen(), "g1f3").unwrap());
    expand(&mut g, b);
    set_core(&mut g, b, |c| c.eval_cp = -300);
    let l = vec![json!({"move": "g8f6", "eval_cp": 100, "mate": null, "pv": ["g8f6"]})];
    ingest_with(&mut g, b, l, 8_000_000, Opts { restricted: true, ..Opts::default() });
    assert_eq!(eval(&g, b), Some(-300));
}

/// test_multipv_policy.py::RestrictedPassSemanticsTests::test_a_position_without_an_eval_yet_takes_what_it_can_get
#[test]
fn a_position_without_an_eval_yet_takes_what_it_can_get() {
    let mut g = MemGraph::new();
    let b = pos(&mut g, &chess::apply_move(&chess::start_fen(), "e2e4").unwrap());
    expand(&mut g, b);
    let l = vec![json!({"move": "e7e5", "eval_cp": -40, "mate": null, "pv": ["e7e5"]})];
    ingest_with(&mut g, b, l, 8_000_000, Opts { restricted: true, ..Opts::default() });
    assert_eq!(eval(&g, b), Some(-40));
}

// ------------------------------------------------ test_scale_prep.py::IngestStoresCappedAnalysisTests

/// test_scale_prep.py::IngestStoresCappedAnalysisTests::test_the_cap_applies_to_what_is_persisted
/// and ::test_the_child_still_gets_its_eval_from_the_full_line
#[test]
fn the_cap_applies_to_what_is_persisted_and_the_child_still_gets_its_eval() {
    let mut g = MemGraph::new();
    let p = root(&mut g);
    // A long legal PV: knights back and forth.
    let pv: Vec<&str> = ["g1f3", "g8f6", "f3g1", "f6g8"].iter().cycle().take(40).copied().collect();
    ingest(&mut g, p, vec![json!({"move": "g1f3", "eval_cp": 133, "mate": null, "pv": pv})], 1_000);
    let la = last_analysis(&g, p);
    assert_eq!(la[0]["pv"].as_array().unwrap().len(), 24);
    assert_eq!(la[0]["pv_truncated"], json!(true));
    assert_eq!(eval(&g, child(&g, p, "g1f3")), Some(133));
}

// ------------------------------------------------ test_tb_distance.py::IngestTests

fn raw(cp: i64, mv: &str, multipv: u32) -> String {
    format!(
        "info depth 30 seldepth 41 multipv {multipv} score cp {cp} nodes 128000000 nps 6000000 hashfull 400 tbhits 12 time 21000 pv {mv}"
    )
}

fn tb_line(mv: &str, cp: i64, multipv: u32) -> Value {
    json!({"move": mv, "mate": null, "pv": [mv], "eval_cp": av2_rules::bands::legacy_value(cp), "raw": raw(cp, mv, multipv)})
}

/// test_tb_distance.py::IngestTests::test_a_tablebase_line_keeps_its_distance
#[test]
fn a_tablebase_line_keeps_its_distance() {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    ingest(&mut g, r, vec![tb_line("d2d4", 19_970, 1), tb_line("e2e4", 19_981, 2), tb_line("g1f3", 12_000, 3)], 1_000);
    assert_eq!(eval(&g, r), Some(9_481));
    assert_eq!(g.core(r).best_move.to_uci(), "e2e4");
    let la = last_analysis(&g, r);
    assert_eq!(evals(&la), vec![9_470, 9_481, 9_120]);
    assert!(la[1]["raw"].as_str().unwrap().contains("score cp 19981"));
    assert_eq!(
        (eval(&g, child(&g, r, "e2e4")), eval(&g, child(&g, r, "d2d4")), eval(&g, child(&g, r, "g1f3"))),
        (Some(9_481), Some(9_470), Some(9_120))
    );
    assert_eq!(passes(&g, r)[0]["eval_cp"], json!(9_481));
    assert_eq!(g.core(r).status(), Status::Unknown);
}

/// test_tb_distance.py::IngestTests::test_black_to_move
#[test]
fn tablebase_line_black_to_move() {
    let mut g = MemGraph::new();
    let p = pos(&mut g, &chess::apply_move(&chess::start_fen(), "e2e4").unwrap());
    expand(&mut g, p);
    ingest(&mut g, p, vec![json!({"move": "e7e5", "mate": null, "pv": ["e7e5"], "eval_cp": -9_500, "raw": raw(19_990, "e7e5", 1)})], 1_000);
    assert_eq!(eval(&g, p), Some(-9_490));
}

/// test_tb_distance.py::IngestTests::test_a_line_without_raw_keeps_its_value
#[test]
fn a_line_without_raw_keeps_its_value() {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    ingest(&mut g, r, vec![json!({"move": "e2e4", "eval_cp": 9_500, "mate": null, "pv": ["e2e4"]})], 1_000);
    assert_eq!(eval(&g, r), Some(9_500));
}

// ------------------------------------------------ tests.py

/// tests.py::BackupTests::test_synthetic_fortress_does_not_close
#[test]
fn synthetic_fortress_does_not_close() {
    let mut g = MemGraph::new();
    let p = pos(&mut g, "4k3/8/8/8/8/8/4P3/4K3 w - - 0 1");
    expand(&mut g, p);
    ingest(&mut g, p, vec![json!({"move": "e2e4", "eval_cp": 900, "mate": null, "pv": ["e2e4"]})], 1_000);
    assert_eq!(g.core(p).status(), Status::Unknown);
}

/// tests.py::IngestTests::test_ingest_idempotent_when_closed (EXP-2.7)
#[test]
fn ingest_skips_a_closed_position() {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    // A measured closure (owner, 1-Dec-2026: an unmeasured win, with no
    // mate distance, is no longer skipped; see av2-server tests/unmeasured.rs).
    set_core(&mut g, r, |c| {
        c.set_status(Status::WhiteWin, Closure::MatePv, Proof::Engine);
        c.mate_in = 5;
    });
    let before = (g.core(r), g.ext(r));
    let o = ingest_with(&mut g, r, vec![json!({"move": "e2e4", "eval_cp": 10, "pv": ["e2e4"]})], 1_000, Opts::default());
    assert!(o.skipped);
    assert_eq!(av2_landing::apply::summary(&o, 0), json!({"skipped": "already-closed"}));
    assert_eq!((g.core(r), g.ext(r)), before);
}

/// tests.py::SeedNotStompTests::test_parent_lines_do_not_overwrite_child_eval
#[test]
fn parent_lines_do_not_overwrite_child_eval() {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    let deep = child(&g, r, "g1f3");
    set_core(&mut g, deep, |c| c.eval_cp = 441);
    set_ext(&mut g, deep, |e| e.nodes_invested = 128_000_000);
    ingest(
        &mut g,
        r,
        vec![
            json!({"move": "g1f3", "eval_cp": 306, "mate": null, "pv": ["g1f3"]}),
            json!({"move": "e2e4", "eval_cp": 150, "mate": null, "pv": ["e2e4"]}),
        ],
        1_000,
    );
    assert_eq!(eval(&g, deep), Some(441));
    assert_eq!(eval(&g, child(&g, r, "e2e4")), Some(150));
}

const FORCED_MATE_FEN: &str = "4p3/8/8/7k/n7/Kp2n3/3p4/1Q6 w - - 0 1";
const FORCED_MATE_PV: [&str; 3] = ["b1g6", "h5h4", "g6g4"];
const TRANSPOSED_FEN: &str = "4p3/8/8/7k/n7/Kp2n3/2Qp4/8 w - - 0 1";

fn mate_lines() -> Vec<Value> {
    vec![json!({"move": FORCED_MATE_PV[0], "eval_cp": 9_998, "mate": 2, "pv": FORCED_MATE_PV})]
}

/// tests.py::IngestTests::test_mate_pv_closure_emits_event (and the closure
/// through the won line: MPV-2.6, MPV-5).
#[test]
fn mate_pv_closure_emits_its_event_and_materialises_the_line() {
    let mut g = MemGraph::new();
    let p = pos(&mut g, FORCED_MATE_FEN);
    let (o, rec) = ingest_rec(&mut g, p, mate_lines(), 1_000, Opts { climb: false, ..Opts::default() });
    let c = child(&g, p, FORCED_MATE_PV[0]);
    assert_eq!(o.closed_children, 1);
    assert_eq!(rec.closed[0].pos, c);
    assert_eq!((g.core(c).status(), g.core(c).closure(), g.core(c).proof()), (Status::WhiteWin, Closure::MatePv, Proof::AndOr));
    assert_eq!(won_line_text(&g, c).as_deref(), Some("h5h4 g6g4"));
    assert_eq!(g.core(c).mate(), Some(2));
    // The chain: c -h5h4-> link (closed MATE_PV, mate 1) -g6g4-> terminal.
    let link = child(&g, c, "h5h4");
    assert_eq!((g.core(link).status(), g.core(link).closure(), g.core(link).mate()), (Status::WhiteWin, Closure::MatePv, Some(1)));
    assert_eq!(won_line_text(&g, link).as_deref(), Some("g6g4"));
    let end = child(&g, link, "g6g4");
    assert_eq!(g.core(end).closure(), Closure::Terminal);
    assert!(!g.core(c).expanded() && !g.core(link).expanded());
    let l = o.landing.unwrap();
    assert_eq!(l.closed, vec![c, link]);
}

/// test_mate_sign.py::MateWinnerPerspectiveTests (4 tests).
#[test]
fn mate_winner_perspective() {
    let white_fen = "4p3/8/8/7k/n7/Kp2n3/3p4/1Q6 w - - 0 1";
    let white_pv = ["b1g6", "h5h4", "g6g4"];
    let black_fen = "6q1/4P3/3N2Pk/7N/K7/8/8/3P4 b - - 0 1";
    let black_pv = ["g8b3", "a4a5", "b3b5"];
    let cases: Vec<(&str, Vec<&str>, i64, Status)> = vec![
        (white_fen, white_pv.to_vec(), 2, Status::WhiteWin),
        (black_fen, black_pv.to_vec(), -2, Status::BlackWin),
        ("6q1/4P3/3N2Pk/7N/8/K7/8/3P4 w - - 0 1", [&["a3a4"][..], &black_pv].concat(), -2, Status::BlackWin),
        ("4p3/8/7k/8/n7/Kp2n3/3p4/1Q6 b - - 0 1", [&["h6h5"][..], &white_pv].concat(), 2, Status::WhiteWin),
    ];
    for (fen, pv, mate, want) in cases {
        let mut g = MemGraph::new();
        let p = pos(&mut g, fen);
        let l = vec![json!({"move": pv[0], "eval_cp": if mate > 0 { 9_999 } else { -9_999 }, "mate": mate, "pv": pv})];
        ingest(&mut g, p, l, 1_000);
        let c = child(&g, p, pv[0]);
        assert_eq!((g.core(c).status(), g.core(c).closure(), g.core(c).proof()), (want, Closure::MatePv, Proof::AndOr), "{fen}");
        assert_eq!(won_line_text(&g, c).unwrap(), pv[1..].join(" "));
    }
}

// ------------------------------------------------ test_deferred_propagation.py::StageATests

/// test_deferred_propagation.py::StageATests::test_the_search_is_stored_and_nothing_above_it_moves
#[test]
fn the_search_is_stored_and_nothing_above_it_moves() {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    let c = child(&g, r, "g1f3");
    expand(&mut g, c);
    let l = lines(&g, c, &[-40; 5]);
    ingest(&mut g, c, l, 1_000_000);
    let root_before = (g.core(r), g.ext(r));
    let l = lines(&g, c, &[-400, -350, -300, -250, -200]);
    let o = ingest_with(&mut g, c, l, 64_000_000, Opts { climb: false, ..Opts::default() });
    assert_eq!(av2_landing::apply::summary(&o, 0), json!({"closed_children": 0, "propagation": "deferred"}));
    assert_eq!((ext(&g, c).visits, ext(&g, c).nodes_invested, eval(&g, c)), (2, 65_000_000, Some(-400)));
    assert_eq!(last_analysis(&g, c)[0]["eval_cp"], json!(-400));
    assert_eq!((g.core(r), g.ext(r)), root_before);
    let l = o.landing.unwrap();
    assert_eq!(l.parents, vec![r]);
    assert_eq!(l.cascade_seeds()[0], c);
    assert_eq!(&l.backed_seeds()[..2], &[c, r]);
    run_climb(&mut g, &l.cascade_seeds(), &l.backed_seeds());
    assert_eq!(g.core(r).backed_move.to_uci(), "g1f3");
    assert_eq!(g.core(r).backed(), Some(-400));
}

/// test_deferred_propagation.py::StageATests::test_a_closure_of_its_own_child_is_stage_a_and_its_parents_are_b
/// (EXP-6.1 `others`: the transposition is a seed of the climb).
#[test]
fn a_closure_of_its_own_child_is_stage_a_and_its_parents_are_b() {
    let mut g = MemGraph::new();
    let other = pos(&mut g, TRANSPOSED_FEN);
    expand(&mut g, other);
    let analysed = pos(&mut g, FORCED_MATE_FEN);
    expand(&mut g, analysed);
    let o = ingest_with(&mut g, analysed, mate_lines(), 1_000, Opts { climb: false, ..Opts::default() });
    let c = child(&g, analysed, FORCED_MATE_PV[0]);
    assert_eq!((g.core(c).status(), g.core(c).closure()), (Status::WhiteWin, Closure::MatePv));
    assert_eq!(g.core(analysed).status(), Status::Unknown);
    assert_eq!(g.core(other).status(), Status::Unknown);
    let l: Landing = o.landing.unwrap();
    assert!(l.closed.contains(&c));
    assert_eq!(l.others, vec![other]);
    run_climb(&mut g, &l.cascade_seeds(), &l.backed_seeds());
    assert_eq!(g.core(analysed).status(), Status::WhiteWin);
    assert_eq!(g.core(other).status(), Status::WhiteWin);
}

// ------------------------------------------------ test_backprop_wakes.py::SharedChildSeedTests

/// test_backprop_wakes.py::SharedChildSeedTests::test_the_other_parent_follows_a_seed_it_did_not_write
/// (CLM-3.1: the audience of a re-seed.)
#[test]
fn the_other_parent_follows_a_seed_it_did_not_write() {
    let mut g = MemGraph::new();
    let r = root(&mut g);
    let after = |g: &mut MemGraph, p: PosId, uci: &str| {
        let c = child(g, p, uci);
        expand(g, c);
        c
    };
    let a = after(&mut g, r, "g1f3");
    let first = after(&mut g, a, "g8f6");
    let b = after(&mut g, r, "b1c3");
    let second = after(&mut g, b, "g8f6");
    let shared = child(&g, first, "b1c3");
    assert_eq!(shared, child(&g, second, "g1f3"));
    let l = |s: &[(&str, i64)]| s.iter().map(|(m, v)| json!({"move": m, "eval_cp": v, "pv": [m]})).collect::<Vec<_>>();
    ingest(&mut g, first, l(&[("b1c3", 500), ("e2e4", 400)]), 128_000_000);
    assert_eq!((g.core(first).backed(), g.core(first).backed_move.to_uci()), (Some(500), "b1c3".to_string()));
    let o = ingest(&mut g, second, l(&[("g1f3", 100), ("e2e4", 50)]), 128_000_000);
    assert_eq!(eval(&g, shared), Some(100));
    assert!(o.landing.unwrap().audience.contains(&first));
    assert_eq!((g.core(first).backed(), g.core(first).backed_move.to_uci()), (Some(400), "e2e4".to_string()));
}

// ------------------------------------------------ test_link_children_at_creation.py

fn after(fen: &str, ucis: &[&str]) -> String {
    let mut f = fen.to_string();
    for u in ucis {
        f = chess::apply_move(&f, u).unwrap();
    }
    f
}

/// test_link_children_at_creation.py::LinkedAtBirthTests::test_linking_twice_or_over_existing_edges_writes_no_duplicate
#[test]
fn linking_twice_or_over_existing_edges_writes_no_duplicate() {
    let mut g = MemGraph::new();
    let start = chess::start_fen();
    let node = pos(&mut g, &after(&start, &["e2e4"]));
    let c = pos(&mut g, &after(&start, &["e2e4", "e7e5"]));
    pos(&mut g, &after(&start, &["e2e4", "d7d5"]));
    g.set_children(node, &[av2_model::Edge { child: c, mv: Move::parse("e7e5").unwrap() }]).unwrap();
    let moves = link::prepare_moves(&g.fen(node).unwrap()).unwrap();
    link::link_existing_children(&mut g, LinkConfig::default(), node, &moves).unwrap();
    link::link_existing_children(&mut g, LinkConfig::default(), node, &moves).unwrap();
    let mut got: Vec<String> = edges_by_move(&g, node).into_iter().map(|(m, _)| m).collect();
    got.sort();
    assert_eq!(got, vec!["d7d5", "e7e5"]);
    expand(&mut g, node);
    assert_eq!(edges_by_move(&g, node).len(), chess::legal_moves(&g.fen(node).unwrap()).unwrap().len());
}

/// test_link_children_at_creation.py::LinkedAtBirthTests::test_a_new_route_revives_a_child_from_the_tombstone
/// (D5: no stored priority; the revival is the reached child handed to the queue.)
#[test]
fn a_new_route_reaches_the_child_for_its_revival() {
    let mut g = MemGraph::new();
    let start = chess::start_fen();
    let node = pos(&mut g, &after(&start, &["e2e4"]));
    let c = pos(&mut g, &after(&start, &["e2e4", "e7e5"]));
    let moves = link::prepare_moves(&g.fen(node).unwrap()).unwrap();
    let l = link::link_existing_children(&mut g, LinkConfig::default(), node, &moves).unwrap();
    assert_eq!(l.reached, vec![c]);
}

/// test_link_children_at_creation.py::LinkedAtBirthTests::test_a_click_links_the_new_node_to_children_that_exist
/// and ::test_missing_children_are_not_created, ::test_a_node_that_already_existed_is_not_relinked
#[test]
fn a_click_links_the_new_node_to_children_that_exist() {
    let mut g = MemGraph::new();
    let start = chess::start_fen();
    let r = pos(&mut g, &start);
    let e4 = after(&start, &["e2e4"]);
    let existing: Vec<(String, PosId)> = ["e7e5", "d7d5", "g8f6"].iter().map(|u| (u.to_string(), pos(&mut g, &after(&e4, &[u])))).collect();
    let before = g.len();
    let new = NewPosition::from_fen(&e4).unwrap();
    let moves = link::prepare_moves(&e4).unwrap();
    let o = link::materialise_child(&mut g, LinkConfig::default(), r, Move::parse("e2e4").unwrap(), &new, &moves, None).unwrap();
    let node = o.pos.unwrap();
    assert_eq!(g.len(), before + 1);
    assert!(!g.core(node).expanded());
    let mut e = Vec::new();
    g.children(node, &mut e);
    let legal = chess::legal_moves(&e4).unwrap();
    let ucis: Vec<String> = e.iter().map(|e| e.mv.to_uci()).collect();
    let mut sorted = ucis.clone();
    sorted.sort_by_key(|u| legal.iter().position(|l| l == u));
    assert_eq!(ucis, sorted, "movegen order");
    for (u, id) in &existing {
        assert_eq!(child(&g, node, u), *id);
    }
    assert_eq!(child(&g, r, "e2e4"), node);
    assert!(o.climb.is_empty());
    // A node that existed already is not relinked.
    let mut g2 = MemGraph::new();
    let r2 = pos(&mut g2, &start);
    let n2 = pos(&mut g2, &e4);
    pos(&mut g2, &after(&e4, &["e7e5"]));
    link::materialise_child(&mut g2, LinkConfig::default(), r2, Move::parse("e2e4").unwrap(), &new, &moves, None).unwrap();
    assert!(edges_by_move(&g2, n2).is_empty());
}

/// test_link_children_at_creation.py::SolvedChildClimbsTests::test_a_click_closes_the_new_node_on_its_solved_child
/// and ::test_the_climb_is_the_one_every_discovery_runs
#[test]
fn a_click_closes_the_new_node_on_its_solved_child() {
    let mut g = MemGraph::new();
    let start = chess::start_fen();
    let before_mate = after(&start, &["g1f3", "a7a6", "f3g5"]);
    let mate_in_one = after(&before_mate, &["a6a5"]);
    let parent = pos(&mut g, &before_mate);
    let won = pos(&mut g, &after(&mate_in_one, &["g5f7"]));
    assert_eq!((g.core(won).status(), g.core(won).closure()), (Status::WhiteWin, Closure::Terminal));
    let new = NewPosition::from_fen(&mate_in_one).unwrap();
    let moves = link::prepare_moves(&mate_in_one).unwrap();
    let o = link::materialise_child(&mut g, LinkConfig::default(), parent, Move::parse("a6a5").unwrap(), &new, &moves, None).unwrap();
    let node = o.pos.unwrap();
    assert_eq!(o.climb, link::Climb { cascade: vec![node], backed: vec![node, parent] });
    run_climb(&mut g, &o.climb.cascade, &o.climb.backed);
    let c = g.core(node);
    assert_eq!(
        (c.status(), c.closure(), c.best_move.to_uci(), c.mate()),
        (Status::WhiteWin, Closure::Minimax, "g5f7".to_string(), Some(1))
    );
    assert!(!c.expanded());
    assert_eq!(g.core(parent).status(), Status::Unknown);
}

/// POS-3.2 relink on view: a closed linked child settles the node with all
/// its parents.
#[test]
fn relink_on_view_settles_with_every_parent() {
    let mut g = MemGraph::new();
    let start = chess::start_fen();
    let before_mate = after(&start, &["g1f3", "a7a6", "f3g5"]);
    let mate_in_one = after(&before_mate, &["a6a5"]);
    let parent = pos(&mut g, &before_mate);
    let node = pos(&mut g, &mate_in_one);
    g.set_children(parent, &[av2_model::Edge { child: node, mv: Move::parse("a6a5").unwrap() }]).unwrap();
    pos(&mut g, &after(&mate_in_one, &["g5f7"]));
    let moves = link::prepare_moves(&mate_in_one).unwrap();
    let o = link::relink_on_view(&mut g, LinkConfig::default(), node, &moves).unwrap();
    assert_eq!(o.climb.backed, vec![node, parent]);
    // Off: nothing.
    let mut g2 = MemGraph::new();
    let n2 = pos(&mut g2, &mate_in_one);
    pos(&mut g2, &after(&mate_in_one, &["g5f7"]));
    let o2 = link::relink_on_view(&mut g2, LinkConfig { link_children_at_creation: false }, n2, &moves).unwrap();
    assert!(o2.climb.is_empty() && edges_by_move(&g2, n2).is_empty());
}

// ------------------------------------------------ EXP-1.2 (v1 #373, test_expand_complete.py)

/// A node with few legal moves (Black: Kg8, Kg7, h6, h5).
const FEW_MOVES: &str = "7k/7p/8/8/8/8/P7/K7 b - - 0 1";

/// test_expand_complete.py: a node born with every child already in the
/// tree is complete at birth (marked expanded, climbed); one child missing
/// keeps it open and unexpanded.
#[test]
fn a_node_born_with_every_child_is_complete() {
    let mut g = MemGraph::new();
    let moves = link::prepare_moves(FEW_MOVES).unwrap();
    for (mv, _) in &moves {
        pos(&mut g, &chess::apply_move(FEW_MOVES, &mv.to_uci()).unwrap());
    }
    let new = NewPosition::from_fen(FEW_MOVES).unwrap();
    let o = link::create_linked(&mut g, LinkConfig::default(), &new, None, &moves).unwrap();
    let node = o.pos.unwrap();
    assert!(o.linked.marked && g.core(node).expanded());
    assert!(!o.linked.closed.is_empty(), "v1's return value makes the caller climb");
    // One child missing: not complete.
    let mut g2 = MemGraph::new();
    for (mv, _) in moves.iter().skip(1) {
        pos(&mut g2, &chess::apply_move(FEW_MOVES, &mv.to_uci()).unwrap());
    }
    let o2 = link::create_linked(&mut g2, LinkConfig::default(), &new, None, &moves).unwrap();
    assert!(!o2.linked.marked && !g2.core(o2.pos.unwrap()).expanded());
}

/// test_relink_on_view.py::RelinkOnViewTests::test_a_node_with_every_edge_is_marked_expanded_once
#[test]
fn a_node_with_every_edge_is_marked_expanded_once() {
    let mut g = MemGraph::new();
    let node = pos(&mut g, FEW_MOVES);
    let moves = link::prepare_moves(FEW_MOVES).unwrap();
    let edges: Vec<av2_model::Edge> = moves
        .iter()
        .map(|(mv, _)| av2_model::Edge { child: pos(&mut g, &chess::apply_move(FEW_MOVES, &mv.to_uci()).unwrap()), mv: *mv })
        .collect();
    g.set_children(node, &edges).unwrap();
    let o = link::relink_on_view(&mut g, LinkConfig::default(), node, &moves).unwrap();
    assert!(o.linked.marked && g.core(node).expanded());
    assert_eq!(o.climb.cascade, vec![node]);
    let again = link::relink_on_view(&mut g, LinkConfig::default(), node, &moves).unwrap();
    assert!(!again.linked.marked && again.climb.is_empty());
}

/// test_expand_complete.py: the click on the last missing move completes the
/// parent and climbs it.
#[test]
fn the_click_on_the_last_move_completes_the_parent() {
    let mut g = MemGraph::new();
    let parent = pos(&mut g, FEW_MOVES);
    let moves = link::prepare_moves(FEW_MOVES).unwrap();
    let (last, rest) = moves.split_last().unwrap();
    let edges: Vec<av2_model::Edge> = rest
        .iter()
        .map(|(mv, _)| av2_model::Edge { child: pos(&mut g, &chess::apply_move(FEW_MOVES, &mv.to_uci()).unwrap()), mv: *mv })
        .collect();
    g.set_children(parent, &edges).unwrap();
    let child_fen = chess::apply_move(FEW_MOVES, &last.0.to_uci()).unwrap();
    let new = NewPosition::from_fen(&child_fen).unwrap();
    let child_moves = link::prepare_moves(&child_fen).unwrap();
    let o = link::materialise_child(&mut g, LinkConfig::default(), parent, last.0, &new, &child_moves, Some(&moves)).unwrap();
    assert!(g.core(parent).expanded());
    assert_eq!(o.climb, link::Climb { cascade: vec![parent], backed: vec![parent] });
}

/// EXP-2.4 / test_public_api.py::QueryApiAnalysisTests::test_a_pass_that_lost_the_arbitration_is_recorded_all_the_same
#[test]
fn a_pass_that_lost_the_arbitration_is_recorded_all_the_same() {
    let mut g = MemGraph::new();
    let p = root(&mut g);
    let l = lines(&g, p, &[50, 40, 30, 20, 10]);
    ingest(&mut g, p, l, 512_000_000);
    let l = lines(&g, p, &[90, 80]);
    ingest(&mut g, p, l, 8_000_000);
    let ps = passes(&g, p);
    assert_eq!(ps.len(), 2);
    assert_eq!(ps[0]["budget"], json!(8_000_000));
    assert_eq!(ps[0]["showcase"], json!(false));
    assert_eq!(ps[0]["eval_cp"], json!(90));
    assert_eq!(ps[1]["showcase"], json!(true));
    assert_eq!(ps[0]["at"], json!("2026-11-28T07:43:49+00:00"));
}
