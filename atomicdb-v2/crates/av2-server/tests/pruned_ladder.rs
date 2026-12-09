//! A COMPLETED task the queue prunes (an hour after it completed, once the
//! position's visits passed its generation) leaves its budget in the
//! position's ext ladder: what the explorer's depth column, `only_if_missing`
//! and the next rung read once the row is gone.  The writer used to drop
//! `Applied::ladder`, so every pruned position read as never searched.

use av2_model::{GraphRead, PosId};
use av2_queue::{Input, LeaseOut, LeaseReq, Output, RequestReq, SubmitOut, SubmitReq};
use av2_server::landing::{Door, Lander};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::{Service, ServiceConfig};
use av2_store::{Config, Store};

type Svc = Service<PipelineInput, PipelineOutput>;

const FEN: &str = "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1";
const HOUR: i64 = 3_600_000;

fn cfg() -> Config {
    Config { prealloc: false, seg_bytes: 64 << 10, initial_positions: 1024, shard_bits: 2, ..Config::default() }
}

fn queue(svc: &Svc, input: Input) -> Output {
    match svc.submit_wait(PipelineInput::Queue(Box::new(input))).unwrap().output {
        PipelineOutput::Queue(o) => o,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_pruned_completed_task_leaves_its_budget_in_the_ext_ladder() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::create(d.path(), cfg()).unwrap();
    let svc = Service::start(store, PipelineRules::with_defaults(PosId(0)), ServiceConfig::default()).unwrap();
    let new = av2_expand::NewPosition::from_fen(FEN).unwrap();
    let fp = new.key.fingerprint();
    let out = svc.submit_wait(PipelineInput::Door(Box::new(Door::Create { now: 1_000, new, campaign: None, moves: Vec::new() }))).unwrap();
    assert!(matches!(out.output, PipelineOutput::Door(ref d) if d.created), "{:?}", out.output);
    let pos = svc.reader().read(|g| g.lookup(&fp)).expect("position");

    let r = queue(&svc, Input::Request(RequestReq { now: 2_000, account: "alice".into(), pos: pos.0, ..Default::default() }));
    assert!(matches!(r, Output::Request(_)), "{r:?}");
    let lease = LeaseReq {
        now: 2_001,
        account: "alice".into(),
        machine: "box".into(),
        build: av2_queue::consts::LEASE_TOKEN_BUILD,
        token: "tok".into(),
        ..Default::default()
    };
    let Output::Lease(LeaseOut::Task { grant }) = queue(&svc, Input::Lease(lease)) else { panic!("no lease") };
    let submit = SubmitReq {
        now: 3_000,
        account: "alice".into(),
        machine: "box".into(),
        task: grant.id,
        token: "tok".into(),
        nodes: grant.budget,
        elapsed: 7.5,
        lines: r#"[{"move":"e7e5","eval_cp":-30,"mate":null,"pv":["e7e5"]}]"#.into(),
        ..Default::default()
    };
    let Output::Submit(SubmitOut::Accepted { claim }) = queue(&svc, Input::Submit(submit)) else { panic!("refused") };
    Lander::new(svc.reader()).land_or_fail(&svc, &claim, 3_500).expect("lands");
    assert_eq!(svc.reader().read(|g| g.ext(pos)).unwrap_or_default().searched_nodes(), None, "not folded yet");

    // Two hours on, the tick prunes the row: its budget must be in the ext.
    queue(&svc, Input::Tick { now: 3_500 + 2 * HOUR });
    let ext = svc.reader().read(|g| g.ext(pos)).unwrap_or_default();
    assert_eq!(ext.searched_nodes(), Some(grant.budget), "{ext:?}");
    assert_eq!(av2_model::Ext::ladder_nodes(ext.ladder_bought), Some(grant.budget / 1_000 * 1_000));
}
