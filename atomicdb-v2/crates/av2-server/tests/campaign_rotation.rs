//! The community campaign rotation (Q-11.3) through the real writer: the
//! input is a people-door input, its state changes are logged, the
//! activation's tags are committed with them, and the projection reflects
//! the result (`campaign.state`, `active`, `activated_at`).

use av2_facts::meta::MetaOp;
use av2_model::{GraphRead, PosId};
use av2_server::landing::Door;
use av2_server::people::{PeopleInput, PeopleOutput, PeopleState};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::projection::{Projection, ProjectionConfig};
use av2_server::{Service, ServiceConfig};
use std::sync::Arc;
use std::time::Duration;

const NOW: i64 = 1_800_000_000_000;

fn cfg() -> av2_store::Config {
    av2_store::Config {
        durable: false,
        seg_bytes: 64 << 10,
        prealloc: false,
        ckpt_bytes: 96 << 10,
        ckpt_interval: Duration::from_millis(50),
        shard_bits: 2,
        initial_positions: 1024,
        km_compact_min: 4096,
        ..av2_store::Config::default()
    }
}

#[test]
fn the_rotation_runs_in_the_writer_and_reaches_the_projection() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store");
    let meta = dir.path().join("meta.sqlite");
    let store = av2_store::Store::create(&db, cfg()).unwrap();
    let rules = PipelineRules::with_defaults(PosId(0));
    let people = rules.people.clone();
    let svc: Arc<Service<PipelineInput, PipelineOutput>> =
        Service::start(store, rules, ServiceConfig { max_batch: 64, metrics_addr: None, ..Default::default() }).unwrap();
    let mut pcfg = ProjectionConfig::new(meta.clone(), db.clone());
    pcfg.poll = Duration::from_millis(5);
    let projection = Projection::start(pcfg, svc.reader()).unwrap();

    // The start position: the root of both campaigns' lines here is the
    // start position (one open, one on a key the graph does not hold).
    let start = av2_chess::start_fen();
    let new = av2_expand::NewPosition::from_fen(&start).unwrap();
    svc.submit_wait(PipelineInput::Door(Box::new(Door::Create { now: NOW, new, campaign: None, moves: Vec::new() }))).unwrap();
    let root = svc.reader().read(|v| av2_projection::key_from_graph(v, 0)).unwrap();
    let send = |i: PeopleInput| match svc.submit_wait(PipelineInput::People(Box::new(i))).unwrap() {
        av2_server::Ack { output: PipelineOutput::People(o), seq, .. } => (o, seq),
        other => panic!("unexpected {:?}", other.output),
    };
    let propose = |id: u64, root: &str, name: &str| MetaOp::CampaignPropose {
        id,
        name: name.into(),
        root: root.into(),
        line_san: String::new(),
        state: "PROPOSED".into(),
        proposed_by: String::new(),
        proposed_token: format!("t{id}"),
        proposed_ip: String::new(),
    };
    assert!(send(PeopleInput::Meta { now: NOW + 1, op: propose(1, &root, "start line") }).0.logged());
    assert!(send(PeopleInput::Meta { now: NOW + 2, op: propose(2, &"e".repeat(64), "nowhere") }).0.logged());
    for (c, t) in [(1, "a"), (2, "b"), (2, "c")] {
        let op = MetaOp::CampaignVote { campaign: c, token: t.into(), name: String::new() };
        assert!(send(PeopleInput::Meta { now: NOW + 3, op }).0.logged());
    }

    // The most-voted campaign's root is not in the graph: it is not a
    // candidate, the start line wins and its subtree (the root) is tagged.
    let (out, _) = send(PeopleInput::RotateCampaigns { now: NOW + 10 });
    assert_eq!(out.status, "ok");
    let summary = out.data.clone().unwrap();
    assert_eq!(summary["active"], "start line");
    assert_eq!(summary["activated"], "start line");
    assert_eq!(summary["tagged"], 1);
    assert_eq!(svc.reader().read(|v| v.ext(PosId(0)).map(|e| e.campaign)), Some(1));
    // Nothing to do on the next pass: nothing logged.
    let (again, seq) = send(PeopleInput::RotateCampaigns { now: NOW + 20 });
    assert_eq!(again, PeopleOutput { status: "unchanged", campaign: None, data: again.data.clone() });

    assert!(projection.wait_for(seq, Duration::from_secs(10)), "{:?}", projection.status());
    let r = projection.reader();
    let active = r.campaigns("ACTIVE").unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!((active[0].id, active[0].name.as_str()), (1, "start line"));
    assert_eq!(r.campaigns("PROPOSED").unwrap()[0].id, 2);
    // The writer's state reloads from the projection as it is.
    let reloaded = PeopleState::load(&r).unwrap();
    assert_eq!(reloaded.campaigns, people.read().unwrap().campaigns);
    drop(projection);
    svc.shutdown();
}
