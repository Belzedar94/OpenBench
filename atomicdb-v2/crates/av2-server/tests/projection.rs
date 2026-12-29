//! The projection beside the writer: inputs through the service, the log,
//! the projector thread, `MetaReader`; a restart continues from the file.

use av2_model::PosId;
use av2_server::landing::Door;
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
fn the_projection_follows_the_writer_and_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store");
    let meta = dir.path().join("meta.sqlite");
    let store = av2_store::Store::create(&db, cfg()).unwrap();
    let svc: Arc<Service<PipelineInput, PipelineOutput>> = Service::start(
        store,
        PipelineRules::with_defaults(PosId(0)),
        ServiceConfig { max_batch: 64, metrics_addr: None, ..ServiceConfig::default() },
    )
    .unwrap();
    let mut pcfg = ProjectionConfig::new(meta.clone(), db.clone());
    pcfg.poll = Duration::from_millis(5);
    let projection = Projection::start(pcfg.clone(), svc.reader()).unwrap();

    // The start position, then a person's request on it.
    let start = av2_chess::start_fen();
    let new = av2_expand::NewPosition::from_fen(&start).unwrap();
    svc.submit_wait(PipelineInput::Door(Box::new(Door::Create { now: NOW, new, campaign: None, moves: Vec::new() }))).unwrap();
    let req = av2_queue::Input::Request(av2_queue::RequestReq { now: NOW + 1000, account: "alice".into(), pos: 0, ..Default::default() });
    let ack = svc.submit_wait(PipelineInput::Queue(Box::new(req))).unwrap();
    assert!(matches!(&ack.output, PipelineOutput::Queue(av2_queue::Output::Request(r)) if r.status == "queued"), "{:?}", ack.output);

    assert!(projection.wait_for(ack.seq, Duration::from_secs(10)), "{:?}", projection.status());
    let r = projection.reader();
    let q = r.account_queue("alice", NOW + 2000).unwrap();
    assert_eq!(q.queue.pending.len(), 1);
    // The key comes from the graph (sha256 of the canonical FEN).
    let key = svc.reader().read(|v| av2_projection::key_from_graph(v, 0)).unwrap();
    let got = q.queue.pending[0].key.clone().unwrap();
    assert_eq!(got.len(), 64);
    assert_eq!(got, key);
    // The frame's clock reached the projection.
    assert_eq!(r.clock_ms().unwrap(), NOW + 1000);
    let st = projection.status();
    assert_eq!((st.lag(), st.failed, st.errors), (0, false, 0));
    assert!(projection.metrics_text().contains("av2_projection_lag_frames 0"));

    // Restart: the projection continues from its file, nothing twice.
    drop(projection);
    let applied = ack.seq;
    let req2 = av2_queue::Input::Request(av2_queue::RequestReq { now: NOW + 3000, account: "bob".into(), pos: 0, ..Default::default() });
    let ack2 = svc.submit_wait(PipelineInput::Queue(Box::new(req2))).unwrap();
    let projection = Projection::start(pcfg, svc.reader()).unwrap();
    assert!(projection.status().applied_seq >= applied);
    assert!(projection.wait_for(ack2.seq, Duration::from_secs(10)), "{:?}", projection.status());
    let r = projection.reader();
    assert_eq!(r.account_queue("alice", NOW + 4000).unwrap().queue.pending.len(), 1);
    let n: usize = r.task_history(&got, 10).unwrap().len();
    assert!(n >= 1);
    drop(projection);
    svc.shutdown();
}

/// The people door: page and tool writes through the writer, reflected by
/// the projection; the writer's state reloads from the projection.
#[test]
fn people_writes_reach_the_projection() {
    use av2_facts::meta::MetaOp;
    use av2_server::people::{PeopleInput, PeopleState};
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
    let k = |c: char| c.to_string().repeat(64);
    let send = |i: PeopleInput| match svc.submit_wait(PipelineInput::People(Box::new(i))).unwrap() {
        av2_server::Ack { output: PipelineOutput::People(o), seq, .. } => (o, seq),
        a => panic!("{:?}", a.output),
    };
    let m = |op: MetaOp| PeopleInput::Meta { now: NOW, op };
    // A campaign needs its root in the tree (v1's `unknown-position`).
    let start = av2_chess::start_fen();
    let new = av2_expand::NewPosition::from_fen(&start).unwrap();
    svc.submit_wait(PipelineInput::Door(Box::new(Door::Create { now: NOW, new, campaign: None, moves: Vec::new() }))).unwrap();
    let root = svc.reader().read(|v| av2_projection::key_from_graph(v, 0)).unwrap();
    let (o, _) = send(PeopleInput::ProposeCampaign {
        now: NOW,
        key: root.clone(),
        title: "Nf3 line".into(),
        line_san: "start position".into(),
        proposed_by: "eve".into(),
        token: "tok".into(),
        minted: false,
        ip: String::new(),
    });
    let id = o.campaign.unwrap();
    for t in ["v1", "v2", "v1"] {
        send(m(MetaOp::CampaignVote { campaign: id, token: t.into(), name: String::new() }));
    }
    send(m(MetaOp::CampaignState { id, state: "ACTIVE".into() }));
    send(m(MetaOp::TrustAdd { username: "math_god".into(), note: String::new() }));
    // The rest of the trust state (one source with the accounts).
    send(m(MetaOp::TrustGate { enabled: false }));
    send(m(MetaOp::TbTrusted { usernames: vec!["carol".into(), "dave".into()] }));
    send(m(MetaOp::StaffFlag { username: "staffer".into(), staff: true }));
    send(m(MetaOp::WatchKey { key: k('a'), source: "community".into(), added: None }));
    send(m(MetaOp::NotifyPref { account: "alice".into(), notify_ready: false }));
    // jean_heibig, 21-Dec-2026.
    send(m(MetaOp::Discreet { account: "jean".into(), discreet: true }));
    send(m(MetaOp::Discreet { account: "bob".into(), discreet: true }));
    send(m(MetaOp::Discreet { account: "bob".into(), discreet: false }));
    send(m(MetaOp::NameSuggest {
        id: Some(1),
        key: k('b'),
        proposed_name: "The Wolf".into(),
        kind: "NEW".into(),
        previous_name: String::new(),
        comment: String::new(),
        suggested_by: "alice".into(),
        ip: "1.2.3.4".into(),
        line: String::new(),
    }));
    send(m(MetaOp::NameResolve { id: 1, status: "APPROVED".into(), resolved_by: "mod".into(), kind: None }));
    for (id, text) in [(1, "The first words about it."), (2, "Better words about it."), (3, "Words that wait.")] {
        send(m(MetaOp::DescriptionSuggest {
            id,
            key: k('b'),
            text: text.into(),
            link: "https://lichess.org/abcd1234".into(),
            suggested_by: "alice".into(),
            ip: "1.2.3.4".into(),
        }));
    }
    for id in [1, 2] {
        send(m(MetaOp::DescriptionResolve { id, status: "APPROVED".into(), resolved_by: "mod".into() }));
    }
    // An Alice Atomic game (alice.rs): created, joined, one move; a refused
    // move logs nothing.
    use av2_alice::Request as Alice;
    let alice = |r: Alice| send(PeopleInput::Alice(Box::new(r)));
    let (w, b) = ("w".repeat(24), "b".repeat(24));
    let ip = Some("10.0.0.1".to_string());
    assert!(
        alice(Alice::Create { now: NOW, color: "white".into(), white_token: w.clone(), black_token: b.clone(), name: "ann".into(), ip })
            .0
            .logged()
    );
    assert!(alice(Alice::Join { now: NOW, token: b.clone(), name: String::new() }).0.logged());
    assert!(!alice(Alice::Move { now: NOW, token: b.clone(), text: "Ae7e5".into(), ply: None }).0.logged());
    assert!(alice(Alice::Move { now: NOW, token: w.clone(), text: "Ae2e4".into(), ply: Some("0".into()) }).0.logged());
    let (o, seq) = send(PeopleInput::notices_seen(NOW, "alice", Some(&k('b'))));
    assert!(o.logged());

    assert!(projection.wait_for(seq, Duration::from_secs(10)), "{:?}", projection.status());
    let r = projection.reader();
    let c = r.campaign(id).unwrap().unwrap();
    assert_eq!((c.state.as_str(), c.votes), ("ACTIVE", 2));
    assert_eq!(r.trusted().unwrap(), vec!["math_god".to_string()]);
    assert_eq!(r.watched_keys().unwrap()[0].0, k('a'));
    assert!(!r.notify_ready("alice").unwrap());
    assert!(r.discreet("jean").unwrap() && !r.discreet("bob").unwrap());
    assert_eq!(r.community_names().unwrap().names[&k('b')].name, "The Wolf");
    assert_eq!(r.description(&k('b')).unwrap().unwrap().text, "Better words about it.");
    let games = r.alice_games().unwrap();
    assert_eq!((games.len(), games[0]["moves"].as_str(), games[0]["white_name"].as_str()), (1, Some("Ae2e4"), Some("ann")));
    assert!(r.skipped().unwrap().is_empty());
    // A restarted writer would load the same state from the projection.
    assert_eq!(PeopleState::load(&r).unwrap(), *people.read().unwrap());
    drop(projection);
    svc.shutdown();
}
