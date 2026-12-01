//! The restart's replay of the log while a checkpoint moves segments (1-Dec:
//! at a writer restart 145 COMPLETED tasks went back to LEASED/PENDING).
//!
//! The snapshot thread replays the frames written since its last snapshot
//! while the writer runs; a checkpoint may move a segment from `log/` to
//! `archive/` at any moment.  Reading `archive/` then `log/` missed a
//! segment moved in between, silently; the snapshot written from that state
//! lacked those frames' queue changes, and a restart ("kill -9", nothing but
//! the snapshot and the log) brought the tasks back.

use av2_queue::{Input, MemEnv, NoRefill, QueueConfig, QueueState, Source, TState, Task};
use av2_server::recovery::for_each_fact_frame_hooked;
use av2_server::restart::RestartState;
use av2_store::{Config, Store};
use std::path::Path;

const T0: i64 = 1_800_000_000_000;
const N: u64 = 400;

fn cfg() -> Config {
    Config {
        durable: false,
        background_checkpoint: false,
        prealloc: false,
        shard_bits: 2,
        initial_positions: 1024,
        seg_bytes: 16 << 10,
        ..Config::default()
    }
}

/// A store whose log holds: the import of `N` PENDING USER tasks, then one
/// frame per task taking it out of the queue (the author withdraws it), the
/// frames spread over many small segments, the older ones archived.
/// Returns the live queue at the end.
fn store_with_history(dir: &Path) -> QueueState {
    let mut store = Store::create(dir, cfg()).unwrap();
    let mut q = QueueState::new(QueueConfig::default());
    for id in 1..=N {
        let mut t = Task::new(id, id, 0, 128_000_000, T0);
        t.source = Source::User;
        t.requested_by = "soothdest".into();
        t.queue_seq = id as i64;
        q.import_task(t);
    }
    for f in av2_queue::fact::import_facts(&q, T0, "test", 1 << 20).unwrap() {
        let b = store.batch();
        store.commit(b, &av2_facts::encode_all(&[f])).unwrap();
    }
    let env = MemEnv::new();
    for id in 1..=N {
        let input = Input::Withdraw { now: T0 + id as i64, account: "soothdest".into(), task: id };
        let applied = q.apply(&input, &env, &mut NoRefill);
        assert!(!applied.deltas.is_empty(), "task {id}: {:?}", applied.output);
        let b = store.batch();
        store.commit(b, &av2_facts::encode_all(&[av2_queue::fact::record(&input, &applied)])).unwrap();
        if id == N / 2 {
            store.checkpoint().unwrap();
        }
    }
    drop(store);
    q
}

fn live_segments(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = av2_store::log::scan(&dir.join("log")).unwrap().into_iter().map(|s| s.path).collect();
    v.sort();
    v
}

#[test]
fn a_segment_moved_to_the_archive_during_the_replay_is_still_replayed() {
    let d = tempfile::tempdir().unwrap();
    let live = store_with_history(d.path());
    assert!(live.tasks().all(|t| t.state != TState::Pending), "every task left the queue");
    let segs = live_segments(d.path());
    assert!(segs.len() >= 2, "the test needs segments in log/: {segs:?}");
    let moved = segs[0].clone();
    // Replay from empty while a "checkpoint" moves the oldest live segment
    // into the archive just before it is read.
    let mut q = QueueState::new(QueueConfig::default());
    let mut seqs = Vec::new();
    let mut done = false;
    for_each_fact_frame_hooked(
        d.path(),
        0,
        |p| {
            if !done && p == moved.as_path() {
                std::fs::rename(&moved, d.path().join("archive").join(moved.file_name().unwrap())).unwrap();
                done = true;
            }
        },
        |seq, facts| {
            seqs.push(seq);
            av2_queue::fact::replay(&mut q, facts).unwrap();
        },
    )
    .unwrap();
    assert!(done, "the hook moved the segment");
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "no frame missed or read twice");
    assert_eq!(q.digest(), live.digest(), "the replay rebuilds the live queue");
    assert_eq!(q.pending_count(), 0);
}

/// "kill -9": the snapshot at the middle of the history, then the restart
/// load (snapshot + every frame after it): the tasks withdrawn after the
/// snapshot stay out of the queue, none is served again.
#[test]
fn tasks_finished_after_the_last_snapshot_stay_finished_after_a_restart() {
    let d = tempfile::tempdir().unwrap();
    let live = store_with_history(d.path());
    let lookup = |_: &str| None;
    // A snapshot of the state at about half the history.
    let mut st = RestartState::empty(QueueState::new(QueueConfig::default()));
    let mut taken = false;
    let half = {
        let mut n = 0u64;
        av2_server::recovery::for_each_fact_frame(d.path(), 0, |seq, _| {
            n = n.max(seq);
        })
        .unwrap();
        n / 2
    };
    let mut q = QueueState::new(QueueConfig::default());
    av2_server::recovery::for_each_fact_frame(d.path(), 0, |seq, facts| {
        if seq <= half {
            av2_queue::fact::replay(&mut q, facts).unwrap();
        }
    })
    .unwrap();
    st.queue = Some(q);
    st.seq = half;
    st.write(d.path()).unwrap();
    taken |= d.path().join("snapshots").join(format!("queue-{half}.bin")).exists();
    assert!(taken);
    // Restart.
    let restored = RestartState::load(d.path(), || QueueState::new(QueueConfig::default()), &lookup).unwrap();
    let q = restored.queue.unwrap();
    assert_eq!(q.digest(), live.digest());
    assert!(q.tasks().all(|t| t.state != TState::Pending && t.state != TState::Leased), "nothing comes back into the queue");
}

/// The old read order (all of `archive/`, then all of `log/`, frames kept
/// only when `seq > last`), with a segment moved between the two reads,
/// loses that segment's frames: the bug the fix closes.
#[test]
fn the_old_read_order_lost_a_segment_moved_between_its_two_passes() {
    let d = tempfile::tempdir().unwrap();
    let live = store_with_history(d.path());
    let moved = live_segments(d.path())[0].clone();
    let mut q = QueueState::new(QueueConfig::default());
    let mut last = 0u64;
    let mut read = |dir: &Path, q: &mut QueueState, last: &mut u64| {
        av2_store::log::for_each_frame(dir, |_, fr| {
            if fr.seq > *last {
                *last = fr.seq;
                av2_queue::fact::replay(q, &av2_facts::decode_all(fr.facts).unwrap()).unwrap();
            }
            Ok(())
        })
        .unwrap();
    };
    read(&d.path().join("archive"), &mut q, &mut last);
    // The checkpoint moves the oldest live segment now.
    std::fs::rename(&moved, d.path().join("archive").join(moved.file_name().unwrap())).unwrap();
    read(&d.path().join("log"), &mut q, &mut last);
    assert_ne!(q.digest(), live.digest(), "the old order missed the moved segment");
    assert!(q.pending_count() > 0, "tasks taken out of the queue came back");
}
