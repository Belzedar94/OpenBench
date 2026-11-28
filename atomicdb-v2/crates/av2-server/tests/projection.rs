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
