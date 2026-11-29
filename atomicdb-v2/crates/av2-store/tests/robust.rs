//! Failure handling: a failed log write or fsync stops the store, recovery
//! makes the log durable before replaying it, readers sleep instead of
//! spinning through a long apply, and an oversized frame is refused whole
//! without stopping anything.

use av2_model::{Core, Fingerprint, GraphRead, GraphWrite};
use av2_store::log::Faults;
use av2_store::{Config, Store, StoreError};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

fn cfg(faults: Option<Arc<Faults>>) -> Config {
    Config { background_checkpoint: false, prealloc: false, shard_bits: 2, initial_positions: 1024, faults, ..Config::default() }
}

fn fp(i: u32) -> Fingerprint {
    let mut b = [0u8; 12];
    b[..4].copy_from_slice(&i.to_le_bytes());
    b[4] = 0xA5;
    Fingerprint(b)
}

/// One batch creating position `i`.
fn commit_one(s: &mut Store, i: u32) -> Result<u64, StoreError> {
    let mut b = s.batch();
    b.create(fp(i), None, Core { eval_cp: i as i16, ..Core::default() }).unwrap();
    s.commit(b, &[])
}

fn has(s: &Store, i: u32) -> bool {
    s.reader().read(|v| v.lookup(&fp(i)).is_some())
}

#[test]
fn a_failed_write_stops_the_store_and_recovery_drops_the_torn_frame() {
    let d = tempfile::tempdir().unwrap();
    let f = Arc::new(Faults::default());
    let mut s = Store::create(d.path(), cfg(Some(f.clone()))).unwrap();
    for i in 1..=3 {
        assert_eq!(commit_one(&mut s, i).unwrap(), i as u64);
    }
    f.fail_write_at.store(f.writes.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
    assert!(matches!(commit_one(&mut s, 4), Err(StoreError::Poisoned(_))));
    assert!(s.poisoned().is_some());
    // No reuse of sequence number 4, nothing on top of the failed frame.
    assert!(matches!(commit_one(&mut s, 5), Err(StoreError::Poisoned(_))));
    assert!(!has(&s, 4));
    drop(s);
    let mut s = Store::open(d.path(), cfg(None)).unwrap();
    assert!(s.recovery.torn_tail_bytes > 0, "the half frame is found and zeroed");
    assert!(s.recovery.segments_synced >= 1, "the log is fsynced before replay");
    assert_eq!(s.recovery.last_seq, 3);
    assert!((1..=3).all(|i| has(&s, i)) && !has(&s, 4));
    assert_eq!(commit_one(&mut s, 4).unwrap(), 4);
    drop(s);
    let s = Store::open(d.path(), cfg(None)).unwrap();
    assert!((1..=4).all(|i| has(&s, i)));
}

#[test]
fn a_failed_fsync_stops_the_store_and_recovery_decides_from_the_disk() {
    let d = tempfile::tempdir().unwrap();
    let f = Arc::new(Faults::default());
    let mut s = Store::create(d.path(), cfg(Some(f.clone()))).unwrap();
    commit_one(&mut s, 1).unwrap();
    f.fail_sync_at.store(f.syncs.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
    assert!(matches!(commit_one(&mut s, 2), Err(StoreError::Poisoned(_))));
    assert!(!has(&s, 2), "a frame whose fsync failed is not applied");
    assert!(matches!(commit_one(&mut s, 3), Err(StoreError::Poisoned(_))));
    drop(s);
    // The bytes did reach the file here, so recovery replays the frame: what
    // is on disk after a restart is the truth, whatever the writer was told.
    let s = Store::open(d.path(), cfg(None)).unwrap();
    assert_eq!(s.recovery.last_seq, 2);
    assert!(has(&s, 1) && has(&s, 2) && !has(&s, 3));
}

#[test]
fn nothing_builds_on_a_frame_whose_fsync_failed() {
    let d = tempfile::tempdir().unwrap();
    let f = Arc::new(Faults::default());
    let mut s = Store::create(d.path(), cfg(Some(f.clone()))).unwrap();
    commit_one(&mut s, 1).unwrap();
    f.fail_sync_at.store(f.syncs.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
    let mut a = s.batch();
    a.create(fp(2), None, Core::default()).unwrap();
    let fl = s.commit_start(a, &[]).unwrap();
    // The next batch is computed through the one in flight...
    let mut b = s.batch_after(&fl);
    b.create(fp(3), None, Core::default()).unwrap();
    // ...whose fsync then fails: the next batch is refused.
    assert!(matches!(s.commit_finish(fl), Err(StoreError::Poisoned(_))));
    assert!(matches!(s.commit_start(b, &[]), Err(StoreError::Poisoned(_))));
}

#[test]
fn readers_sleep_through_a_long_apply() {
    let d = tempfile::tempdir().unwrap();
    let f = Arc::new(Faults::default());
    let mut s = Store::create(d.path(), Config { durable: false, ..cfg(Some(f.clone())) }).unwrap();
    commit_one(&mut s, 1).unwrap();
    f.apply_pause_ms.store(300, Ordering::SeqCst);
    let r = s.reader();
    let writer = std::thread::spawn(move || {
        commit_one(&mut s, 2).unwrap();
        s
    });
    // Let the writer enter its apply, then read.
    std::thread::sleep(Duration::from_millis(100));
    let t0 = Instant::now();
    let seen = r.read(|v| v.lookup(&fp(2)).is_some());
    let waited = t0.elapsed();
    let s = writer.join().unwrap();
    assert!(seen, "the read sees the batch it waited for");
    assert!(waited >= Duration::from_millis(100), "the reader waited for the apply ({waited:?})");
    assert!(s.stats().reader_parks > 0, "and slept rather than spun");
}

#[test]
fn an_oversized_frame_is_refused_without_stopping_the_store() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), Config { durable: false, ..cfg(None) }).unwrap();
    commit_one(&mut s, 1).unwrap();
    let mut b = s.batch();
    b.put_blob(&vec![7u8; 17 << 20]).unwrap();
    match s.commit(b, &[]) {
        Err(StoreError::FrameTooLarge(n)) => assert!(n > 16 << 20),
        other => panic!("expected FrameTooLarge, got {:?}", other.map_err(|e| e.to_string())),
    }
    assert!(s.poisoned().is_none());
    assert_eq!(commit_one(&mut s, 2).unwrap(), 2, "sequence 2 was never used");
}
