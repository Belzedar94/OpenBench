//! `av2_landing::line` through the writer: a landing writes the positions of
//! its best line, each with the line's value and no search, and the first
//! search of any of them replaces that value.

use av2_expand::NewPosition;
use av2_landing::line::{is_below, prepare_line};
use av2_landing::{PrepareCtx, ProofBudget, Search, TaskContext};
use av2_model::{GraphRead, GraphWrite, Move, PosId, Status};
use av2_rules::Rules;
use av2_server::landing::Door;
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_store::mem::MemGraph;
use serde_json::{Value, json};

const LINE: [&str; 9] = ["g1f3", "f7f6", "b1c3", "c7c6", "c3d5", "c6d5", "e2e4", "d7d6", "f3g5"];

fn start() -> (MemGraph, PipelineRules) {
    let mut g = MemGraph::new();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    let new = NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
    let door = Door::Create { now: 1, new, campaign: None, moves: Vec::new() };
    rules.apply(&mut g, &[PipelineInput::Door(Box::new(door))], &mut Vec::new()).unwrap();
    (g, rules)
}

fn line(pv: &[&str], cp: i64, depth: u32) -> Value {
    json!({"move": pv[0], "eval_cp": cp, "mate": null, "pv": pv, "raw": format!("info depth {depth} score cp {cp} nodes 1")})
}

/// Land a search of `pos`; with `write` its line is prepared too.
fn search(g: &mut MemGraph, rules: &mut PipelineRules, pos: PosId, lines: Vec<Value>, nodes: u64, write: bool) {
    let search = Search { lines, nodes, elapsed: 10.0, ..Default::default() };
    let ctx = PrepareCtx {
        tables: None,
        trusted: true,
        submitter_trusted_beyond_tables: false,
        budget: ProofBudget::Default,
        recorded_tb: None,
        now: 3_000_000,
    };
    let mut p = av2_landing::prepare(&*g, pos, &search, &TaskContext::default(), &ctx).unwrap();
    if write {
        p.line = prepare_line(&p).unwrap().map(Box::new);
    }
    let out = rules.apply(g, &[PipelineInput::Search(Box::new(p))], &mut Vec::new()).unwrap();
    assert!(matches!(&out[0], PipelineOutput::Searched(_)), "{out:?}");
}

fn child(g: &MemGraph, p: PosId, uci: &str) -> Option<PosId> {
    let mut e = Vec::new();
    g.children(p, &mut e);
    e.iter().find(|e| e.mv == Move::parse(uci).unwrap()).map(|e| e.child)
}

/// The positions after each move of `pv` that the tree has.
fn walk(g: &MemGraph, pv: &[&str]) -> Vec<PosId> {
    let mut node = PosId(0);
    pv.iter().map_while(|m| child(g, node, m).inspect(|c| node = *c)).collect()
}

fn invested(g: &MemGraph, p: PosId) -> u64 {
    g.ext(p).unwrap_or_default().nodes_invested
}

#[test]
fn a_search_writes_its_line_and_requests_nothing() {
    let (mut g, mut rules) = start();
    search(&mut g, &mut rules, PosId(0), vec![line(&LINE, 700, 40)], 128_000_000, true);
    let at = walk(&g, &LINE);
    assert_eq!(at.len(), 7, "seven moves at most");
    for &p in &at {
        let c = g.core(p);
        assert_eq!((c.eval(), c.status(), c.expanded()), (Some(700), Status::Unknown, false));
        assert_eq!(c.backed(), None, "a value from the line only is not a backed one");
        assert_eq!(invested(&g, p), 0);
        assert!(rules.queue.live_tasks_of(p.0).is_empty(), "no search is requested");
    }
    let metrics = rules.line_counts.metrics_text();
    assert!(metrics.contains("av2_line_searches_total 1\n"), "{metrics}");
    assert!(metrics.contains("av2_line_positions_valued_total 6\n"), "{metrics}");
}

#[test]
fn without_the_switch_only_the_first_move_is_written() {
    let (mut g, mut rules) = start();
    search(&mut g, &mut rules, PosId(0), vec![line(&LINE, 700, 40)], 128_000_000, false);
    assert_eq!(walk(&g, &LINE).len(), 1);
}

#[test]
fn the_line_ends_at_depth_24() {
    for (depth, plies) in [(24, 1), (25, 2), (28, 5), (60, 7)] {
        let (mut g, mut rules) = start();
        search(&mut g, &mut rules, PosId(0), vec![line(&LINE, 700, depth)], 128_000_000, true);
        assert_eq!(walk(&g, &LINE).len(), plies, "depth {depth}");
    }
}

/// The first real search of a position of the line replaces the value, and a
/// later search from above neither puts its own back nor writes past it.
#[test]
fn a_search_replaces_the_value_and_later_lines_leave_it() {
    let (mut g, mut rules) = start();
    search(&mut g, &mut rules, PosId(0), vec![line(&LINE, 700, 40)], 128_000_000, true);
    let third = walk(&g, &LINE)[2];
    search(&mut g, &mut rules, third, vec![line(&["e7e5", "c3e4"], 250, 40)], 128_000_000, false);
    assert_eq!((g.core(third).eval(), invested(&g, third)), (Some(250), 128_000_000));
    // The defender's other replies are all there now, and the value climbed.
    assert!(g.core(third).expanded());
    assert_eq!(g.core(walk(&g, &LINE)[1]).backed(), Some(700), "one searched reply of many: the claim still stands");
    search(&mut g, &mut rules, PosId(0), vec![line(&LINE, 900, 44)], 256_000_000, true);
    assert_eq!(g.core(third).eval(), Some(250));
    let written = |g: &MemGraph, i: usize| g.core(walk(g, &LINE)[i]).eval();
    assert_eq!((written(&g, 1), written(&g, 3)), (Some(700), Some(700)), "a value already there is kept");
}

/// One known reply is not all of them: the defender's position stays open
/// when that reply is closed, and closes only once every reply is written.
#[test]
fn a_line_never_closes_the_defender() {
    let (mut g, mut rules) = start();
    search(&mut g, &mut rules, PosId(0), vec![line(&LINE, 700, 40)], 128_000_000, true);
    let at = walk(&g, &LINE);
    let (black, reply) = (at[0], at[1]);
    let mut c = g.core(reply);
    c.set_status(Status::WhiteWin, av2_model::Closure::Terminal, av2_model::Proof::None);
    c.mate_in = 0;
    g.put_core(reply, c).unwrap();
    // Any search landing below runs the cascade over the line again.
    search(&mut g, &mut rules, black, vec![line(&["f7f6", "b1c3"], 700, 30)], 1_000_000, true);
    assert!(g.core(black).is_open());
    assert!(g.core(PosId(0)).is_open());
}

#[test]
fn lines_that_write_nothing() {
    let mate = json!({"move": "g1f3", "eval_cp": null, "mate": 9, "pv": LINE, "raw": "info depth 40 score mate 9"});
    let band = line(&LINE, 29_500, 40);
    let no_depth = json!({"move": "g1f3", "eval_cp": 700, "mate": null, "pv": LINE});
    let illegal = line(&["g1f3", "f7f3", "b1c3"], 700, 40);
    for (name, l) in [("mate", mate), ("mate band", band), ("no depth", no_depth), ("illegal second move", illegal)] {
        let (mut g, mut rules) = start();
        search(&mut g, &mut rules, PosId(0), vec![l], 128_000_000, true);
        assert!(walk(&g, &LINE).len() <= 1, "{name}");
        assert!(rules.line_counts.metrics_text().contains("av2_line_searches_total 0\n"), "{name}");
    }
}

#[test]
fn below_follows_every_parent_up_to_a_limit() {
    // 0 -> 1 -> 2 -> 3, 4 -> 3 (a transposition), 5 apart.
    let parents = |p: PosId| match p.0 {
        3 => vec![PosId(4), PosId(2)],
        n @ (1 | 2) => vec![PosId(n - 1)],
        _ => vec![],
    };
    assert!(is_below(PosId(3), PosId(3), 10, parents));
    assert!(is_below(PosId(3), PosId(1), 10, parents));
    assert!(!is_below(PosId(1), PosId(3), 10, parents));
    assert!(!is_below(PosId(5), PosId(1), 10, parents));
    assert!(!is_below(PosId(3), PosId(0), 3, parents), "out of the limit counts as no");
    // A cycle ends.
    assert!(!is_below(PosId(0), PosId(9), 10, |p| vec![PosId((p.0 + 1) % 3)]));
}

/// The position searched, and every number its parents read of its moves, are
/// the same whether the line is written or not.
#[test]
fn the_position_above_reads_the_same_with_and_without_the_line() {
    let of = |write: bool| {
        let (mut g, mut rules) = start();
        let lines = vec![line(&LINE, 700, 40), line(&["e2e4", "e7e5"], 500, 40), line(&["d2d4", "e7e5"], 400, 40)];
        search(&mut g, &mut rules, PosId(0), lines, 128_000_000, write);
        let (root, first) = (g.core(PosId(0)), g.core(walk(&g, &LINE)[0]));
        (
            root.eval(),
            root.backed(),
            root.backed_move,
            root.backed_plies,
            first.eval(),
            first.backed(),
            first.expanded(),
            walk(&g, &LINE).len(),
        )
    };
    let (without, with) = (of(false), of(true));
    assert_eq!((without.7, with.7), (1, 7));
    assert_eq!((without.0, without.1, without.2, without.3), (with.0, with.1, with.2, with.3));
    assert_eq!((without.4, without.5, without.6), (with.4, with.5, with.6));
    assert_eq!(with.2.to_uci(), "g1f3");
}

/// Another move order reaches a position the line wrote (1.Nc3 f6 2.Nf3).
/// The line's value there (+7) says more than that position's own search
/// (+5): the rule for every value nobody searched holds (BKD-5.2).  It is not
/// taken, and one search is asked to check it.
#[test]
fn another_move_order_checks_the_value_before_it_counts() {
    let of = |write: bool| {
        let (mut g, mut rules) = start();
        let lines = vec![line(&LINE, 700, 40), line(&["b1c3", "f7f6"], 500, 40), line(&["d2d4", "e7e5"], 400, 40)];
        search(&mut g, &mut rules, PosId(0), lines, 128_000_000, write);
        let knight = child(&g, PosId(0), "b1c3").unwrap();
        search(&mut g, &mut rules, knight, vec![line(&["f7f6", "e2e4"], 500, 38), line(&["e7e5", "e2e4"], 520, 38)], 128_000_000, false);
        let other = child(&g, knight, "f7f6").unwrap();
        let own = vec![line(&["e2e4", "e7e5"], 500, 38), line(&["d2d4", "e7e5"], 450, 38)];
        search(&mut g, &mut rules, other, own, 128_000_000, false);
        let shared = child(&g, other, "g1f3").unwrap();
        let o = g.core(other);
        (g.core(shared).eval(), rules.queue.live_tasks_of(shared.0).len(), (o.eval(), o.backed(), o.backed_move))
    };
    let (without, with) = (of(false), of(true));
    assert_eq!((without.0, without.1), (None, 0));
    assert_eq!((with.0, with.1), (Some(700), 1));
    assert_eq!(without.2, with.2, "the unchecked value moves nothing");
}
