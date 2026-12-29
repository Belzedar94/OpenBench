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
    let door = Door::VerifyPv { now: 2, pos: root, account: "ana".into(), route: String::new(), line: 0, one: false, prepared };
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

/// Where the pages show other evals than the stored ones, the writer leaves
/// the news of an open position to `bell.rs`, and still tells a solved one.
#[test]
fn the_bell_reads_the_evals_the_pages_show() {
    use av2_store::shown::{Entry, Shown};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shown");
    let file = Shown::create(&path, 100).unwrap();
    file.put(0, Some(Entry { eval: 130, mv: av2_model::Move::NONE, plies: 0 }));
    file.stamp(1, 0);
    file.complete();
    let bell = std::sync::Arc::new(av2_server::bell::Bell::new(std::sync::Arc::new(Shown::open(&path).unwrap())));

    let mut g = av2_store::mem::MemGraph::new();
    let mut rules = PipelineRules::with_defaults(PosId(0));
    rules.bell = Some(bell.clone());
    let start = NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
    let door = Door::Create { now: 1, new: start, campaign: None, moves: Vec::new() };
    rules.apply(&mut g, &[PipelineInput::Door(Box::new(door))], &mut Vec::new()).unwrap();
    rules.after_commit(&g, 1);
    let task = av2_landing::TaskContext { task: Some(7), source: Some("USER".into()), requested_by: "ana".into(), ..Default::default() };
    let search = av2_landing::Search {
        lines: vec![serde_json::json!({"move": LINE[0], "eval_cp": 42, "mate": null, "pv": LINE})],
        nodes: 128_000_000,
        ..Default::default()
    };
    let ctx = av2_landing::PrepareCtx {
        tables: None,
        trusted: true,
        submitter_trusted_beyond_tables: false,
        budget: av2_landing::ProofBudget::Default,
        recorded_tb: None,
        now: 3_000_000,
    };
    let p = av2_landing::prepare(&g, PosId(0), &search, &task, &ctx).unwrap();
    let mut facts = Vec::new();
    rules.apply(&mut g, &[PipelineInput::Search(Box::new(p))], &mut facts).unwrap();
    let told = |f: &av2_facts::Fact| matches!(f, av2_facts::Fact::Meta(m) if matches!(av2_facts::meta::Meta::parse(m).unwrap().op, av2_facts::meta::MetaOp::AnalysisNews { .. }));
    assert!(!facts.iter().any(told), "the shown evals do not hold this frame yet");
    rules.after_commit(&g, 2);
    assert_eq!(bell.ready(), [], "not before they do");
    file.stamp(2, 0);
    assert_eq!(bell.ready(), [av2_server::bell::Finished { task: 7, pos: PosId(0), before: Some(130) }]);
}

/// "Request 128M, then verify its line" end to end: the request stamps the
/// task, the search that answers it lands, and the landing walks the line it
/// found for the requester (`ingest_queue._verify_after`); the same search
/// without the flag buys nothing more.
#[test]
fn a_request_with_then_verify_walks_the_line_after_its_search_lands() {
    for then_verify in [true, false] {
        let mut g = av2_store::mem::MemGraph::new();
        let mut rules = PipelineRules::with_defaults(PosId(0));
        let mut facts = Vec::new();
        let start = NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
        rules
            .apply(
                &mut g,
                &[PipelineInput::Door(Box::new(Door::Create { now: 1, new: start, campaign: None, moves: Vec::new() }))],
                &mut facts,
            )
            .unwrap();
        let root = PosId(0);
        let req = av2_queue::RequestReq {
            now: 2,
            account: "ana".into(),
            pos: root.0,
            ip: "127.0.0.1".into(),
            route: String::new(),
            budget_floor: None,
            only_if_missing: false,
            one_search: false,
            only_unexplored: false,
            background: false,
            then_verify,
            improve: false,
            with_place: false,
        };
        rules.apply(&mut g, &[PipelineInput::Queue(Box::new(av2_queue::Input::Request(req)))], &mut facts).unwrap();
        let tasks = rules.queue.live_tasks_of(root.0);
        assert_eq!(tasks.len(), 1, "the request queued one task");
        assert_eq!(tasks[0].then_verify, then_verify);
        let task = av2_landing::TaskContext {
            task: Some(tasks[0].id),
            source: Some("USER".into()),
            requested_by: "ana".into(),
            budget_nodes: Some(tasks[0].budget as i64),
            route: String::new(),
            then_verify: tasks[0].then_verify,
            improve: false,
            delivered_by: "worker".into(),
            engine_sha: String::new(),
        };
        let search = av2_landing::Search {
            lines: vec![serde_json::json!({"move": LINE[0], "eval_cp": 42, "mate": null, "pv": LINE})],
            nodes: 128_000_000,
            elapsed: 10.0,
            ..Default::default()
        };
        let ctx = av2_landing::PrepareCtx {
            tables: None,
            trusted: true,
            submitter_trusted_beyond_tables: false,
            budget: av2_landing::ProofBudget::Default,
            recorded_tb: None,
            now: 3_000_000,
        };
        let p = av2_landing::prepare(&g, root, &search, &task, &ctx).unwrap();
        facts.clear();
        let out = rules.apply(&mut g, &[PipelineInput::Search(Box::new(p))], &mut facts).unwrap();
        assert!(matches!(&out[0], PipelineOutput::Searched(_)), "{out:?}");
        // What the bell reads: the value before and after, for a search
        // somebody asked for.
        let news: Vec<_> = facts
            .iter()
            .filter_map(|f| match f {
                av2_facts::Fact::Meta(raw) => match av2_facts::meta::Meta::parse(raw).unwrap().op {
                    av2_facts::meta::MetaOp::AnalysisNews { task, before, after, status, .. } => Some((task, before, after, status)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(news, vec![(task.task.unwrap(), None, Some(42), "UNKNOWN".to_string())]);
        // The positions of the line after the root, each with its USER task
        // for the requester when the flag was set, none otherwise.
        let mut node = root;
        let mut bought = 0;
        for uci in LINE {
            let mut edges = Vec::new();
            g.children(node, &mut edges);
            let Some(e) = edges.iter().find(|e| e.mv.to_uci() == uci) else { break };
            node = e.child;
            let tasks = rules.queue.live_tasks_of(node.0);
            if let Some(t) = tasks.first() {
                assert_eq!((t.source, t.requested_by.as_str()), (av2_queue::Source::User, "ana"));
                bought += 1;
            }
        }
        let logged = facts.iter().any(|f| matches!(f, av2_facts::Fact::Opaque(o) if o.kind == "THEN_VERIFY"));
        if then_verify {
            assert!(bought > 0, "the walk bought the line's searches");
            assert!(logged);
        } else {
            assert_eq!(bought, 0);
            assert!(!logged);
        }
    }
}
