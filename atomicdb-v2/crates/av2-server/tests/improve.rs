//! The "improve distance" request (owner, 1-Dec-2026, behind the writer's
//! switch, off by default): a user's search of a measured win, after which a
//! shorter proven line replaces the distance, the position's own AND/OR line
//! included.  Never a flip, never a change of status.

use av2_chess::mate::Verdict;
use av2_expand::NewPosition;
use av2_landing::PreparedLine;
use av2_model::{Closure, GraphRead, GraphWrite, PosId, Proof, Status};
use av2_rules::Rules;
use av2_server::door::{DoorInput, DoorOutput};
use av2_server::landing::Door;
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::site_door::SiteRequest;
use std::collections::BTreeMap;

const PV: [&str; 3] = ["e7e5", "g1f3", "b8c6"];

/// The start position as a measured win: MATE_PV, AND/OR, mate in 9 plies,
/// with a line of its own.
fn setup() -> (av2_store::mem::MemGraph, PipelineRules, PosId) {
    let mut g = av2_store::mem::MemGraph::new();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    let mut facts = Vec::new();
    let start = NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
    rules
        .apply(&mut g, &[PipelineInput::Door(Box::new(Door::Create { now: 1, new: start, campaign: None, moves: Vec::new() }))], &mut facts)
        .unwrap();
    let root = PosId(0);
    let mut c = g.core(root);
    c.set_status(Status::WhiteWin, Closure::MatePv, Proof::AndOr);
    c.mate_in = 9;
    g.put_core(root, c).unwrap();
    av2_closure::set_won_line(&mut g, root, Some("d2d4 d7d5 c1f4 c8f5 e2e3 e7e6 f1b5 c7c6 b5c6")).unwrap();
    (g, rules, root)
}

fn site_request(rules: &mut PipelineRules, g: &mut av2_store::mem::MemGraph, pos: PosId, improve: bool) -> String {
    let req = av2_queue::RequestReq {
        now: 2,
        account: "sea".into(),
        pos: pos.0,
        ip: "127.0.0.1".into(),
        route: String::new(),
        budget_floor: None,
        only_if_missing: false,
        one_search: false,
        only_unexplored: false,
        background: false,
        then_verify: false,
        improve,
        with_place: false,
    };
    let mut facts = Vec::new();
    let input = PipelineInput::Api(Box::new(DoorInput::SiteRequest(Box::new(SiteRequest { req, target: None }))));
    let out = rules.apply(g, &[input], &mut facts).unwrap();
    match &out[0] {
        PipelineOutput::Api(d) => match &**d {
            DoorOutput::SiteRequest(o) => o.out.status.clone(),
            o => panic!("{o:?}"),
        },
        o => panic!("{o:?}"),
    }
}

/// A landing of an `improve` task with one PROVEN mate line `e2e4` + `pv`.
fn land(rules: &mut PipelineRules, g: &mut av2_store::mem::MemGraph, root: PosId, pv: &[&str]) {
    let mut line = vec!["e2e4"];
    line.extend(pv);
    let search = av2_landing::Search {
        lines: vec![serde_json::json!({"move": "e2e4", "eval_cp": 9990, "mate": 2, "pv": line})],
        nodes: 1_000_000,
        elapsed: 1.0,
        ..Default::default()
    };
    let mut proofs = BTreeMap::new();
    proofs.insert(
        0usize,
        PreparedLine::Mate {
            winner_white: true,
            pv_rest: pv.iter().map(|s| s.to_string()).collect(),
            verdict: Verdict::Proven,
            worst_run: Some(3),
        },
    );
    let ctx = av2_landing::PrepareCtx {
        tables: None,
        trusted: false,
        submitter_trusted_beyond_tables: false,
        budget: av2_landing::ProofBudget::Recorded(proofs),
        recorded_tb: None,
        now: 3_000_000,
    };
    let task = av2_landing::TaskContext { improve: true, requested_by: "sea".into(), ..Default::default() };
    let p = av2_landing::prepare(&*g, root, &search, &task, &ctx).unwrap();
    let mut facts = Vec::new();
    let out = rules.apply(g, &[PipelineInput::Search(Box::new(p))], &mut facts).unwrap();
    assert!(matches!(&out[0], PipelineOutput::Searched(_)), "{out:?}");
}

fn child(g: &av2_store::mem::MemGraph, parent: PosId, uci: &str) -> Option<PosId> {
    let mut es = Vec::new();
    g.children(parent, &mut es);
    es.iter().find(|e| e.mv.to_uci() == uci).map(|e| e.child)
}

#[test]
fn the_request_needs_the_switch() {
    let (mut g, mut rules, root) = setup();
    assert_eq!(site_request(&mut rules, &mut g, root, true), "already-solved", "off by default");
    rules.improve_distance = true;
    assert_eq!(site_request(&mut rules, &mut g, root, false), "already-solved", "only an improve request");
    assert_eq!(site_request(&mut rules, &mut g, root, true), "queued");
    let tasks = rules.queue.live_tasks_of(root.0);
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].improve && tasks[0].source == av2_queue::Source::User);
}

#[test]
fn a_shorter_proven_line_replaces_the_own_line_and_the_distance() {
    let (mut g, mut rules, root) = setup();
    land(&mut rules, &mut g, root, &PV);
    let c = child(&g, root, "e2e4").expect("expanded");
    assert_eq!(g.core(c).mate(), Some(3));
    let r = g.core(root);
    assert_eq!((r.status(), r.closure(), r.proof()), (Status::WhiteWin, Closure::MatePv, Proof::AndOr));
    assert_eq!(r.mate(), Some(4), "the shorter line replaced the own AND/OR line");
    assert_eq!(av2_closure::won_line_text(&g, root), "e2e4 e7e5 g1f3 b8c6");
}

/// A position that a provari proof closed shows the shorter mate too, and the
/// proof keeps its own length.
#[test]
fn a_shorter_line_leaves_the_length_of_a_proof() {
    let (mut g, mut rules, root) = setup();
    let mut c = g.core(root);
    c.set_status(Status::WhiteWin, Closure::Solve, Proof::Provari);
    c.mate_in = 103;
    g.put_core(root, c).unwrap();
    av2_closure::set_won_line(&mut g, root, None).unwrap();
    land(&mut rules, &mut g, root, &PV);
    let r = g.core(root);
    assert_eq!((r.closure(), r.proof(), r.mate()), (Closure::Solve, Proof::Provari, Some(4)));
    assert_eq!(r.best_move.to_uci(), "e2e4");
    assert_eq!(av2_rules::read::proof_length(&g, root, &r), Some(103));
}

#[test]
fn a_closed_child_is_improved_only_by_a_shorter_line_of_its_own_side() {
    // (child status, child distance, line, expected child distance)
    for (status, mate, pv, expect) in
        [(Status::WhiteWin, 7u16, &PV[..], Some(3u16)), (Status::WhiteWin, 2, &PV[..], Some(2)), (Status::BlackWin, 7, &PV[..], Some(7))]
    {
        let (mut g, mut rules, root) = setup();
        // Expand first with a line that proves nothing.
        land_plain(&mut rules, &mut g, root);
        let c = child(&g, root, "e2e4").unwrap();
        let mut cc = g.core(c);
        cc.set_status(status, Closure::MatePv, Proof::AndOr);
        cc.mate_in = mate;
        g.put_core(c, cc).unwrap();
        land(&mut rules, &mut g, root, pv);
        let after = g.core(c);
        assert_eq!(after.status(), status, "never a flip");
        assert_eq!(after.mate(), expect);
        assert_eq!(g.core(root).status(), Status::WhiteWin, "never a status change");
    }
}

/// Eclipsia, 3-Dec-2026: the request also on a win with no distance yet (a
/// MINIMAX closure standing on tablebase children).  The search's proven
/// line measures the child (MATE_PV, AND/OR) and the distance climbs to the
/// position, whose status and closure never change.
#[test]
fn an_unmeasured_minimax_win_is_requested_and_measured() {
    let (mut g, mut rules, root) = setup();
    let mut c = g.core(root);
    c.set_status(Status::WhiteWin, Closure::Minimax, Proof::Engine);
    c.mate_in = av2_model::record::NO_MATE;
    g.put_core(root, c).unwrap();
    av2_closure::set_won_line(&mut g, root, None).unwrap();
    rules.improve_distance = true;
    assert_eq!(site_request(&mut rules, &mut g, root, true), "queued");
    let tasks = rules.queue.live_tasks_of(root.0);
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].improve && tasks[0].source == av2_queue::Source::User);
    land(&mut rules, &mut g, root, &PV);
    let kid = g.core(child(&g, root, "e2e4").expect("expanded"));
    assert_eq!((kid.status(), kid.closure(), kid.proof(), kid.mate()), (Status::WhiteWin, Closure::MatePv, Proof::AndOr, Some(3)));
    let r = g.core(root);
    assert_eq!((r.status(), r.closure()), (Status::WhiteWin, Closure::Minimax), "never a status change");
    assert_eq!(r.mate(), Some(4), "the distance climbs from the measured child");
}

/// A tablebase closure stays shut: nothing to search there.
#[test]
fn a_tablebase_closure_is_not_improvable() {
    let (mut g, _rules, root) = setup();
    let mut c = g.core(root);
    c.set_status(Status::WhiteWin, Closure::Tb, Proof::Engine);
    c.mate_in = av2_model::record::NO_MATE;
    g.put_core(root, c).unwrap();
    assert!(!g.core(root).improvable());
}

/// An improve landing with no mate line: expands the root, changes nothing.
fn land_plain(rules: &mut PipelineRules, g: &mut av2_store::mem::MemGraph, root: PosId) {
    let search = av2_landing::Search {
        lines: vec![serde_json::json!({"move": "e2e4", "eval_cp": 30, "mate": null, "pv": ["e2e4"]})],
        nodes: 1_000_000,
        elapsed: 1.0,
        ..Default::default()
    };
    let ctx = av2_landing::PrepareCtx {
        tables: None,
        trusted: false,
        submitter_trusted_beyond_tables: false,
        budget: av2_landing::ProofBudget::Recorded(BTreeMap::new()),
        recorded_tb: None,
        now: 2_500_000,
    };
    let task = av2_landing::TaskContext { improve: true, ..Default::default() };
    let p = av2_landing::prepare(&*g, root, &search, &task, &ctx).unwrap();
    let mut facts = Vec::new();
    rules.apply(g, &[PipelineInput::Search(Box::new(p))], &mut facts).unwrap();
    assert_eq!(g.core(root).mate(), Some(9));
}
