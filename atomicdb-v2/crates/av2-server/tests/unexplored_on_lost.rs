//! seaside_cliff, 2-Dec-2026: on a position proven lost for its side to
//! move, "Request N unanalysed" queues a search of every reply no engine has
//! looked at, so each defence gets its own mate distance.  Only those
//! children are queued; the closed parent never is.  A position won for its
//! side to move, or a terminal one, stays shut as before.

use av2_expand::NewPosition;
use av2_model::{Closure, GraphRead, GraphWrite, PosId, Proof, Status};
use av2_rules::Rules;
use av2_server::door::{DoorInput, DoorOutput};
use av2_server::landing::Door;
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::site_door::{SiteUnexplored, UnexploredOut};
use std::collections::BTreeMap;

/// The start position (White to move), expanded by a search while open,
/// then closed with `status` (mate in 9 plies) as `closure`.
fn setup(status: Status, closure: Closure) -> (av2_store::mem::MemGraph, PipelineRules, PosId) {
    let mut g = av2_store::mem::MemGraph::new();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    let mut facts = Vec::new();
    let start = NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
    rules
        .apply(&mut g, &[PipelineInput::Door(Box::new(Door::Create { now: 1, new: start, campaign: None, moves: Vec::new() }))], &mut facts)
        .unwrap();
    let root = PosId(0);
    expand(&mut rules, &mut g, root);
    let mut c = g.core(root);
    c.set_status(status, closure, Proof::AndOr);
    c.mate_in = if closure == Closure::Terminal { 0 } else { 9 };
    g.put_core(root, c).unwrap();
    (g, rules, root)
}

/// A landing with no mate line: expands the root, proves nothing.
fn expand(rules: &mut PipelineRules, g: &mut av2_store::mem::MemGraph, root: PosId) {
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
}

fn unexplored(rules: &mut PipelineRules, g: &mut av2_store::mem::MemGraph, pos: PosId) -> UnexploredOut {
    unexplored_up_to(rules, g, pos, None)
}

fn unexplored_up_to(rules: &mut PipelineRules, g: &mut av2_store::mem::MemGraph, pos: PosId, limit: Option<usize>) -> UnexploredOut {
    let site =
        SiteUnexplored { now: 3_000_000, account: "sea".into(), ip: "127.0.0.1".into(), pos, route: String::new(), limit, missing: None };
    let mut facts = Vec::new();
    let out = rules.apply(g, &[PipelineInput::Api(Box::new(DoorInput::SiteUnexplored(Box::new(site))))], &mut facts).unwrap();
    match &out[0] {
        PipelineOutput::Api(d) => match &**d {
            DoorOutput::SiteUnexplored(o) => o.clone(),
            o => panic!("{o:?}"),
        },
        o => panic!("{o:?}"),
    }
}

fn children(g: &av2_store::mem::MemGraph, parent: PosId) -> Vec<(String, PosId)> {
    let mut es = Vec::new();
    g.children(parent, &mut es);
    es.iter().map(|e| (e.mv.to_uci(), e.child)).collect()
}

fn tasked(rules: &PipelineRules, kids: &[(String, PosId)]) -> Vec<String> {
    kids.iter().filter(|(_, c)| !rules.queue.live_tasks_of(c.0).is_empty()).map(|(m, _)| m.clone()).collect()
}

#[test]
fn a_lost_position_queues_its_unanalysed_replies_only() {
    // White to move and Black wins: lost for the side to move.
    let (mut g, mut rules, root) = setup(Status::BlackWin, Closure::MatePv);
    assert!(g.core(root).lost_to_move());
    let kids = children(&g, root);
    assert!(kids.len() >= 2, "the search expanded the root: {kids:?}");
    // One reply already proven: not unanalysed, so not queued.
    let (closed_uci, closed) = kids.iter().find(|(m, _)| m != "e2e4").cloned().unwrap();
    let mut cc = g.core(closed);
    cc.set_status(Status::BlackWin, Closure::MatePv, Proof::AndOr);
    cc.mate_in = 8;
    g.put_core(closed, cc).unwrap();

    let out = unexplored(&mut rules, &mut g, root);
    assert_eq!(out.status, "queued", "{out:?}");
    assert!(out.candidates > 0);
    assert_eq!(out.queued, out.candidates, "{out:?}");
    let queued = tasked(&rules, &kids);
    assert_eq!(queued.len(), out.queued, "one search per unanalysed reply: {queued:?}");
    assert!(!queued.contains(&closed_uci), "a proven reply is not queued");
    for (m, c) in &kids {
        if queued.contains(m) {
            assert_eq!(g.core(*c).status(), Status::Unknown, "{m}: only open children are queued");
            let t = &rules.queue.live_tasks_of(c.0)[0];
            assert_eq!((t.source, t.requested_by.as_str()), (av2_queue::Source::User, "sea"));
        }
    }
    assert!(rules.queue.live_tasks_of(root.0).is_empty(), "the closed parent itself is never queued");
    let r = g.core(root);
    assert_eq!((r.status(), r.closure(), r.mate()), (Status::BlackWin, Closure::MatePv, Some(9)), "nothing about the parent changes");

    // A second click queues nothing new, and still not the parent.
    let again = unexplored(&mut rules, &mut g, root);
    assert_eq!(again.queued, 0, "{again:?}");
    assert_eq!((again.moved, again.waiting), (out.queued, 0), "the account's own waiting ones go to the front: {again:?}");
    assert!(rules.queue.live_tasks_of(root.0).is_empty());
}

/// seaside_cliff, 9-Dec-2026: the account's default asks for the first N
/// unanalysed replies only; the next click takes the next N.
#[test]
fn the_default_count_queues_that_many_replies() {
    let (mut g, mut rules, root) = setup(Status::BlackWin, Closure::MatePv);
    let kids = children(&g, root);
    assert!(kids.len() >= 4, "{kids:?}");
    let out = unexplored_up_to(&mut rules, &mut g, root, Some(2));
    assert_eq!((out.status.as_str(), out.queued), ("queued", 2), "{out:?}");
    assert_eq!(out.candidates, kids.len(), "every reply was a candidate: {out:?}");
    assert_eq!(tasked(&rules, &kids).len(), 2);
    let next = unexplored_up_to(&mut rules, &mut g, root, Some(2));
    assert_eq!(next.queued, 2, "the next two: {next:?}");
    assert_eq!(tasked(&rules, &kids).len(), 4);
    // A limit above what is left is every reply left.
    let rest = unexplored_up_to(&mut rules, &mut g, root, Some(500));
    assert_eq!(tasked(&rules, &kids).len(), kids.len(), "{rest:?}");
}

#[test]
fn a_won_or_terminal_position_stays_shut() {
    for (status, closure) in [(Status::WhiteWin, Closure::MatePv), (Status::BlackWin, Closure::Terminal), (Status::Draw, Closure::Minimax)]
    {
        let (mut g, mut rules, root) = setup(status, closure);
        assert!(!g.core(root).lost_to_move(), "{status:?} {closure:?}");
        let kids = children(&g, root);
        let out = unexplored(&mut rules, &mut g, root);
        assert_eq!(out.status, "already-solved", "{status:?} {closure:?}: {out:?}");
        assert!(tasked(&rules, &kids).is_empty(), "{status:?} {closure:?}: nothing queued below");
        assert!(rules.queue.live_tasks_of(root.0).is_empty(), "{status:?} {closure:?}: nor the parent");
    }
}

#[test]
fn the_request_door_of_the_lost_position_itself_stays_shut() {
    let (mut g, mut rules, root) = setup(Status::BlackWin, Closure::MatePv);
    let req = av2_queue::RequestReq {
        now: 3_000_000,
        account: "sea".into(),
        pos: root.0,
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
    let out = rules.apply(&mut g, &[PipelineInput::Queue(Box::new(av2_queue::Input::Request(req)))], &mut facts).unwrap();
    match &out[0] {
        PipelineOutput::Queue(av2_queue::Output::Request(r)) => assert_eq!(r.status, "already-solved"),
        o => panic!("{o:?}"),
    }
    assert!(rules.queue.live_tasks_of(root.0).is_empty());
}
