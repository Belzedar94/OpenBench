//! MPV-6 through the writer: `Door::VerifyPv` walks the line, writes its
//! positions and edges, and the purchases land in the queue as logged
//! inputs (`av2_queue::Input::VerifyBuy`).

use av2_expand::NewPosition;
use av2_model::{GraphRead, GraphWrite, PosId};
use av2_rules::Rules;
use av2_server::landing::Door;
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};

const LINE: [&str; 4] = ["e2e4", "e7e5", "g1f3", "b8c6"];

#[test]
fn the_verify_door_walks_the_line_and_buys_through_the_queue() {
    let mut g = av2_store::mem::MemGraph::new();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    let mut facts = Vec::new();
    let start = NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
    rules
        .apply(&mut g, &[PipelineInput::Door(Box::new(Door::Create { now: 1, new: start, campaign: None, moves: Vec::new() }))], &mut facts)
        .unwrap();
    let root = PosId(0);
    let line = serde_json::json!([{"move": LINE[0], "eval_cp": 42, "mate": null, "pv": LINE}]);
    let r = g.put_blob(line.to_string().as_bytes()).unwrap();
    let mut e = g.ext(root).unwrap_or_default();
    e.analysis = r;
    g.put_ext(root, e).unwrap();

    let prepared = Box::new(av2_landing::verify::prepare_walk(&g, root, 0).unwrap());
    facts.clear();
    let door = Door::VerifyPv { now: 2, pos: root, account: "ana".into(), route: String::new(), line: 0, prepared };
    let out = rules.apply(&mut g, &[PipelineInput::Door(Box::new(door))], &mut facts).unwrap();
    let PipelineOutput::Verified(v) = &out[0] else { panic!("{out:?}") };
    assert_eq!((v.queued, v.line, v.plies), (4, 1, 4));
    // The positions of the line, each with its USER task.
    let mut node = root;
    for uci in LINE {
        let mut edges = Vec::new();
        g.children(node, &mut edges);
        node = edges.iter().find(|e| e.mv.to_uci() == uci).expect("the edge").child;
        let tasks = rules.queue.live_tasks_of(node.0);
        assert_eq!(tasks.len(), 1);
        assert_eq!((tasks[0].source, tasks[0].requested_by.as_str()), (av2_queue::Source::User, "ana"));
    }
    // The purchases travel in the log.
    assert!(!facts.is_empty());
}
