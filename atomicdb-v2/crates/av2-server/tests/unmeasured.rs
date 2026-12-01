//! Owner, 1-Dec-2026 (seaside_cliff): a win proven with no mate distance (a
//! tablebase line, or a closure standing on one) can still be analysed on a
//! user's request, and a proven mate line then measures it, without ever
//! changing a status.

use av2_chess::mate::Verdict;
use av2_expand::NewPosition;
use av2_landing::PreparedLine;
use av2_model::{Closure, GraphRead, GraphWrite, PosId, Proof, Status};
use av2_rules::Rules;
use av2_server::landing::Door;
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use std::collections::BTreeMap;

const PV: [&str; 3] = ["e7e5", "g1f3", "b8c6"];

fn setup() -> (av2_store::mem::MemGraph, PipelineRules, PosId) {
    let mut g = av2_store::mem::MemGraph::new();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    let mut facts = Vec::new();
    let start = NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
    rules
        .apply(&mut g, &[PipelineInput::Door(Box::new(Door::Create { now: 1, new: start, campaign: None, moves: Vec::new() }))], &mut facts)
        .unwrap();
    let root = PosId(0);
    // The root as a tablebase-line win: closed, no distance.
    let mut c = g.core(root);
    c.set_status(Status::WhiteWin, Closure::MatePv, Proof::TbLine);
    c.mate_in = av2_model::record::NO_MATE;
    g.put_core(root, c).unwrap();
    (g, rules, root)
}

fn request(rules: &mut PipelineRules, g: &mut av2_store::mem::MemGraph, pos: PosId) -> String {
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
        improve: false,
        with_place: false,
    };
    let mut facts = Vec::new();
    let out = rules.apply(g, &[PipelineInput::Queue(Box::new(av2_queue::Input::Request(req)))], &mut facts).unwrap();
    match &out[0] {
        PipelineOutput::Queue(av2_queue::Output::Request(r)) => r.status.clone(),
        o => panic!("{o:?}"),
    }
}

fn land_proven_line(rules: &mut PipelineRules, g: &mut av2_store::mem::MemGraph, root: PosId) {
    let mut line = vec!["e2e4"];
    line.extend(PV);
    let search = av2_landing::Search {
        lines: vec![serde_json::json!({"move": "e2e4", "eval_cp": 9996, "mate": 2, "pv": line})],
        nodes: 1_000_000,
        elapsed: 1.0,
        ..Default::default()
    };
    let mut proofs = BTreeMap::new();
    proofs.insert(
        0usize,
        PreparedLine::Mate {
            winner_white: true,
            pv_rest: PV.iter().map(|s| s.to_string()).collect(),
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
    let p = av2_landing::prepare(&*g, root, &search, &av2_landing::TaskContext::default(), &ctx).unwrap();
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
fn a_user_may_ask_for_an_unmeasured_win_but_not_a_measured_one() {
    let (mut g, mut rules, root) = setup();
    assert_eq!(request(&mut rules, &mut g, root), "queued");
    assert_eq!(rules.queue.live_tasks_of(root.0).len(), 1);
    // Measured: the request door is shut as before.
    let (mut g2, mut rules2, root2) = setup();
    let mut c2 = g2.core(root2);
    c2.mate_in = 7;
    g2.put_core(root2, c2).unwrap();
    assert_eq!(request(&mut rules2, &mut g2, root2), "already-solved");
}

#[test]
fn a_proven_line_measures_an_unmeasured_win_and_keeps_its_status() {
    let (mut g, mut rules, root) = setup();
    land_proven_line(&mut rules, &mut g, root);
    let c = child(&g, root, "e2e4").expect("the expansion made the child");
    let cc = g.core(c);
    assert_eq!((cc.status(), cc.closure(), cc.proof()), (Status::WhiteWin, Closure::MatePv, Proof::AndOr));
    assert_eq!(cc.mate(), Some(3));
    let r = g.core(root);
    assert_eq!(r.status(), Status::WhiteWin, "the status never changes");
    assert_eq!(r.mate(), Some(4), "the distance climbs from the measured child");
}

#[test]
fn a_closed_child_without_distance_is_measured_and_a_flipped_one_is_left() {
    for (status, measured) in [(Status::WhiteWin, true), (Status::BlackWin, false)] {
        let (mut g, mut rules, root) = setup();
        // Expand the root first (the request path's expansion), then close
        // e2e4 by MINIMAX without a distance.
        land_nothing(&mut rules, &mut g, root);
        let c = child(&g, root, "e2e4").unwrap();
        let mut cc = g.core(c);
        cc.set_status(status, Closure::Minimax, Proof::Engine);
        cc.mate_in = av2_model::record::NO_MATE;
        g.put_core(c, cc).unwrap();
        land_proven_line(&mut rules, &mut g, root);
        let after = g.core(c);
        assert_eq!(after.status(), status, "never a flip");
        if measured {
            assert_eq!((after.closure(), after.proof(), after.mate()), (Closure::MatePv, Proof::AndOr, Some(3)));
            assert_eq!(g.core(root).mate(), Some(4));
        } else {
            assert_eq!((after.closure(), after.mate()), (Closure::Minimax, None));
        }
    }
}

/// A landing with no mate line: expands the root, measures nothing.
fn land_nothing(rules: &mut PipelineRules, g: &mut av2_store::mem::MemGraph, root: PosId) {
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
    let p = av2_landing::prepare(&*g, root, &search, &av2_landing::TaskContext::default(), &ctx).unwrap();
    let mut facts = Vec::new();
    rules.apply(g, &[PipelineInput::Search(Box::new(p))], &mut facts).unwrap();
    let r = g.core(root);
    assert_eq!((r.status(), r.mate()), (Status::WhiteWin, None), "a line without a mate measures nothing");
}
