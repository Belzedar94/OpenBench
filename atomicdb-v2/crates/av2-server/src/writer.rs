//! The single writer: group commit over a channel of prepared inputs.
//!
//! One thread owns the `Store`.  It takes every input already waiting (up to
//! `max_batch`): those are the inputs that arrived while the previous commit
//! was in flight.  The rules run once over all of them in one overlay, the
//! store logs one frame (one fsync) and applies it between two epoch bumps
//! (that is what publishes the batch to the lock-free readers), and every
//! sender gets the batch's sequence number.
//!
//! True group commit: while batch n's fsync is in flight the writer gathers
//! the inputs that arrive; when the fsync completes it applies n, answers its
//! senders, computes batch n+1 from everything gathered and starts its fsync.
//! With a slow disk (16 ms per fsync on production) batches grow with the
//! load and latency stays near two fsyncs.  If the batch fills up before the
//! fsync completes, n+1 is computed on an overlay that reads through n
//! (`Store::commit_start`, `batch_after`, `commit_finish`); either way n is
//! applied before n+1 is logged and readers never see a batch before it is
//! durable.
//! If the rules reject a batch of several inputs, each is retried alone so
//! that one bad input cannot sink the others.  A batch whose frame would
//! exceed the log's largest frame is split in halves (until one input is
//! alone; an input that is too large by itself is rejected).
//!
//! A failed log write, fsync or apply stops the writer for good: the store
//! refuses further commits (`StoreError::Poisoned`), every waiting sender gets
//! the error, the thread exits and `Service::failure` says why.  Whoever runs
//! the service restarts it; recovery decides from what is on disk.
//!
//! Every stage is timed into the metrics (plan section 3.6).

use crate::metrics::{COUNT_BUCKETS, Counter, Gauge, Histogram, LATENCY_BUCKETS};
use av2_rules::Rules;
use av2_store::{Store, StoreError};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// What a sender gets back once its input's batch is durable and visible.
#[derive(Debug, Clone)]
pub struct Ack<O> {
    pub seq: u64,
    pub output: O,
    /// How many inputs shared the batch.
    pub batch_inputs: usize,
}

pub type Reply<O> = Result<Ack<O>, String>;

pub(crate) struct Submission<I, O> {
    pub input: I,
    pub enqueued: Instant,
    pub reply: SyncSender<Reply<O>>,
    /// Counted as a search submit by the perf sink (`perf.rs`).
    pub search: bool,
}

/// What the writer's channel carries: inputs, the sync thread's "your frame
/// is durable" (so the writer wakes the moment an fsync completes instead of
/// polling, which on Windows would cost a 15.6 ms timer tick), and stop.
pub(crate) enum Msg<I, O> {
    Input(Submission<I, O>),
    Durable,
    Stop,
}

/// The stages of a batch, as labelled in the metrics.
pub const STAGES: [&str; 7] = ["queue_wait", "compute", "finalize", "write", "fsync", "apply", "batch"];

pub struct WriterMetrics {
    /// Per stage (`STAGES`): seconds.
    pub stage: Vec<Histogram>,
    /// From `submit` to the acknowledgement (durable and visible to readers).
    pub submit_to_visible: Histogram,
    pub batch_inputs: Histogram,
    pub frame_kib: Histogram,
    pub inputs: Counter,
    pub batches: Counter,
    pub rejected: Counter,
    pub retried_alone: Counter,
    /// Batches split because their frame would have been too large.
    pub split: Counter,
    /// Why the writer stopped after a failed commit (`None` while it runs).
    pub failed: Mutex<Option<String>>,
    pub queue_depth: AtomicI64,
    pub last_seq: Gauge,
    /// How long the writer waited for an fsync after computing the next
    /// batch (the part of the fsync the pipeline did not hide).
    pub fsync_wait: Histogram,
    /// The rules' post-commit work per batch (`Rules::after_commit`: the
    /// proof numbers).
    pub post_commit: Histogram,
    /// The v1-compatible perf event sink, when the service has one.
    pub perf: std::sync::OnceLock<crate::perf::PerfSink>,
}

impl Default for WriterMetrics {
    fn default() -> Self {
        WriterMetrics {
            stage: STAGES.iter().map(|_| Histogram::new(LATENCY_BUCKETS)).collect(),
            submit_to_visible: Histogram::new(LATENCY_BUCKETS),
            batch_inputs: Histogram::new(COUNT_BUCKETS),
            frame_kib: Histogram::new(COUNT_BUCKETS),
            inputs: Counter::new(),
            batches: Counter::new(),
            rejected: Counter::new(),
            retried_alone: Counter::new(),
            split: Counter::new(),
            failed: Mutex::new(None),
            queue_depth: AtomicI64::new(0),
            last_seq: Gauge::new(),
            fsync_wait: Histogram::new(LATENCY_BUCKETS),
            post_commit: Histogram::new(LATENCY_BUCKETS),
            perf: std::sync::OnceLock::new(),
        }
    }
}

/// Store numbers the writer refreshes for the metrics endpoint (the store
/// itself lives on the writer thread).
#[derive(Clone, Debug, Default)]
pub struct StoreGauges {
    pub stats: av2_store::Stats,
    pub live_bytes: Vec<(String, u64)>,
    pub log_bytes: u64,
    pub positions: u64,
}

pub(crate) fn refresh_gauges(store: &Store, g: &Mutex<StoreGauges>) {
    let (per_file, _) = store.live_bytes();
    let live_bytes = av2_store::layout::NAMES.iter().zip(per_file).map(|(n, b)| (n.to_string(), b)).collect();
    let positions = store.reader().read(|v| av2_model::GraphRead::len(v));
    *g.lock().unwrap() = StoreGauges { stats: store.stats(), live_bytes, log_bytes: store.log_bytes(), positions };
}

pub(crate) fn run<R: Rules>(
    mut store: Store,
    mut rules: R,
    rx: Receiver<Msg<R::Input, R::Output>>,
    wake: Sender<Msg<R::Input, R::Output>>,
    max_batch: usize,
    m: Arc<WriterMetrics>,
    gauges: Arc<Mutex<StoreGauges>>,
) -> Store
where
    R::Input: Send + 'static,
    R::Output: Clone + Send + 'static,
{
    refresh_gauges(&store, &gauges);
    let mut last_refresh = Instant::now();
    // The batch whose fsync is in flight, with its senders.  The next batch
    // is computed meanwhile, on an overlay that reads through it.
    let mut flight: Option<Flight<R::Output>> = None;
    let mut closed = false;
    loop {
        // True group commit: the next batch is whatever arrives while the
        // previous fsync is in flight.  With nothing in flight, wait for one
        // input; with a commit in flight, gather inputs until its fsync
        // completes (or the batch is full).
        let mut subs = Vec::new();
        let take = |msg: Msg<R::Input, R::Output>, subs: &mut Vec<Submission<R::Input, R::Output>>, closed: &mut bool| match msg {
            Msg::Input(s) => subs.push(s),
            Msg::Durable => {}
            Msg::Stop => *closed = true,
        };
        match flight.as_mut() {
            None => {
                if closed {
                    break;
                }
                match rx.recv() {
                    Ok(msg) => take(msg, &mut subs, &mut closed),
                    Err(_) => closed = true,
                }
            }
            Some(f) => {
                while !closed && subs.len() < max_batch.max(1) && !f.inflight.is_durable() {
                    match rx.recv() {
                        Ok(msg) => take(msg, &mut subs, &mut closed),
                        Err(_) => closed = true,
                    }
                }
            }
        }
        while subs.len() < max_batch.max(1) {
            match rx.try_recv() {
                Ok(msg) => take(msg, &mut subs, &mut closed),
                Err(_) => break,
            }
        }
        // The batch in flight is durable (or nothing arrived): apply it and
        // answer its senders before computing the next one.
        if let Some(f) = flight.as_mut()
            && (subs.is_empty() || f.inflight.is_durable())
            && finish(&mut store, flight.take().unwrap(), &m, &mut rules).is_err()
        {
            fail_all(subs, &m);
            break;
        }
        if subs.is_empty() {
            continue;
        }
        let t0 = Instant::now();
        m.queue_depth.fetch_sub(subs.len() as i64, Ordering::Relaxed);
        let mut inputs = Vec::with_capacity(subs.len());
        let mut meta = Vec::with_capacity(subs.len());
        for s in subs {
            m.stage[0].observe((t0 - s.enqueued).as_secs_f64());
            inputs.push(s.input);
            meta.push((s.enqueued, s.reply, s.search));
        }
        m.inputs.inc(inputs.len() as u64);
        // Compute on top of the batch in flight, if any.
        let mut b = match &flight {
            Some(f) => store.batch_after(&f.inflight),
            None => store.batch(),
        };
        let mut facts = Vec::new();
        let computed = rules.apply(&mut b, &inputs, &mut facts).map_err(|e| e.to_string()).and_then(|outs| {
            if outs.len() == inputs.len() {
                Ok(outs)
            } else {
                Err(format!("rules returned {} outputs for {} inputs", outs.len(), inputs.len()))
            }
        });
        m.stage[1].observe(t0.elapsed().as_secs_f64());
        if let Some(f) = flight.take()
            && finish(&mut store, f, &m, &mut rules).is_err()
        {
            // The batch just computed was built on the failed frame.
            drop(b);
            fail_meta(meta, &m);
            break;
        }
        match computed {
            Ok(outs) => match store.commit_start_notify(b, &av2_facts::encode_all(&facts), Some(notify(&wake))) {
                Ok(inflight) => flight = Some(Flight { inflight, meta, outs, started: t0, compute: t0.elapsed() }),
                Err(StoreError::FrameTooLarge(_)) if inputs.len() > 1 => {
                    rules.abandoned();
                    m.split.inc(1);
                    if commit_split(&mut store, &mut rules, &inputs, meta, &m).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    rules.abandoned();
                    let stop = store.poisoned().is_some();
                    if stop {
                        *m.failed.lock().unwrap() = Some(e.to_string());
                    }
                    for (_, reply, _) in meta {
                        m.rejected.inc(1);
                        let _ = reply.send(Err(e.to_string()));
                    }
                    if stop {
                        break;
                    }
                }
            },
            Err(e) if inputs.len() == 1 => {
                m.rejected.inc(1);
                let _ = meta[0].1.send(Err(e));
            }
            Err(_) => {
                // One bad input must not sink the others: each alone, one commit at a time.
                drop(b);
                let mut stop = false;
                for (i, (enq, reply, search)) in meta.into_iter().enumerate() {
                    if stop {
                        m.rejected.inc(1);
                        let _ = reply.send(Err("writer stopped after a failed commit".into()));
                        continue;
                    }
                    m.retried_alone.inc(1);
                    let started = Instant::now();
                    let r = batch(&mut store, &mut rules, &inputs[i..i + 1], &m)
                        .map(|(seq, mut o)| Ack { seq, output: o.pop().unwrap(), batch_inputs: 1 })
                        .map_err(|e| e.text());
                    if r.is_err() {
                        m.rejected.inc(1);
                    } else {
                        m.submit_to_visible.observe(enq.elapsed().as_secs_f64());
                        if let (Some(p), Ok(a)) = (m.perf.get(), &r) {
                            let ct = store.last_commit();
                            p.batch(&crate::perf::BatchTimes {
                                seq: a.seq,
                                inputs: &[(wall(enq), search)],
                                started: wall(started),
                                acked: SystemTime::now(),
                                compute: Duration::ZERO,
                                fsync: ct.fsync,
                                apply: ct.apply,
                            });
                        }
                    }
                    if let Some(p) = store.poisoned() {
                        *m.failed.lock().unwrap() = Some(p.to_string());
                        stop = true;
                    }
                    let _ = reply.send(r);
                }
                if stop {
                    break;
                }
            }
        }
        if last_refresh.elapsed() > Duration::from_millis(500) {
            refresh_gauges(&store, &gauges);
            last_refresh = Instant::now();
        }
    }
    if let Some(f) = flight.take() {
        let _ = finish(&mut store, f, &m, &mut rules);
    }
    if let Some(p) = store.poisoned() {
        m.failed.lock().unwrap().get_or_insert_with(|| p.to_string());
    }
    refresh_gauges(&store, &gauges);
    store
}

/// Answer inputs that will not be committed because the writer stops.
fn fail_all<I, O>(subs: Vec<Submission<I, O>>, m: &WriterMetrics) {
    for s in subs {
        m.queue_depth.fetch_sub(1, Ordering::Relaxed);
        m.rejected.inc(1);
        let _ = s.reply.send(Err("writer stopped after a failed commit".into()));
    }
}

/// Each input's arrival time, reply channel and whether it is a search submit.
type Meta<O> = Vec<(Instant, SyncSender<Reply<O>>, bool)>;

fn fail_meta<O>(meta: Meta<O>, m: &WriterMetrics) {
    for (_, reply, _) in meta {
        m.rejected.inc(1);
        let _ = reply.send(Err("writer stopped after a failed commit".into()));
    }
}

/// Commit `inputs` (whose single frame would be too large) in halves, one
/// commit at a time, splitting again as needed.  `Err` when the store stopped.
fn commit_split<R: Rules>(
    store: &mut Store,
    rules: &mut R,
    inputs: &[R::Input],
    mut meta: Meta<R::Output>,
    m: &WriterMetrics,
) -> Result<(), ()> {
    match batch(store, rules, inputs, m) {
        Ok((seq, outs)) => {
            let n = inputs.len();
            for ((enq, reply, _), output) in meta.into_iter().zip(outs) {
                m.submit_to_visible.observe(enq.elapsed().as_secs_f64());
                let _ = reply.send(Ok(Ack { seq, output, batch_inputs: n }));
            }
            Ok(())
        }
        Err(BatchError::TooLarge(_)) if inputs.len() > 1 => {
            m.split.inc(1);
            let h = inputs.len() / 2;
            let rest = meta.split_off(h);
            commit_split(store, rules, &inputs[..h], meta, m)?;
            commit_split(store, rules, &inputs[h..], rest, m)
        }
        Err(e) => {
            let text = e.text();
            let poisoned = store.poisoned().map(str::to_string);
            if let Some(p) = &poisoned {
                *m.failed.lock().unwrap() = Some(p.clone());
            }
            for (_, reply, _) in meta {
                m.rejected.inc(1);
                let _ = reply.send(Err(text.clone()));
            }
            match poisoned {
                Some(_) => Err(()),
                None => Ok(()),
            }
        }
    }
}

enum BatchError {
    TooLarge(String),
    Failed(String),
}

impl BatchError {
    fn text(self) -> String {
        match self {
            BatchError::TooLarge(s) | BatchError::Failed(s) => s,
        }
    }
}

fn notify<I: Send + 'static, O: Send + 'static>(wake: &Sender<Msg<I, O>>) -> av2_store::Notify {
    let w = wake.clone();
    Box::new(move || {
        let _ = w.send(Msg::Durable);
    })
}

struct Flight<O> {
    inflight: av2_store::InFlight,
    meta: Vec<(Instant, SyncSender<Reply<O>>, bool)>,
    outs: Vec<O>,
    started: Instant,
    compute: Duration,
}

/// The wall-clock time of an `Instant` in the past (for the perf sink).
fn wall(t: Instant) -> SystemTime {
    SystemTime::now() - t.elapsed()
}

/// Wait for the commit in flight to be durable, apply it, acknowledge, and
/// hand the committed graph to the rules' post-commit work.  `Err` when the
/// store stopped (the writer must stop too).
fn finish<R: Rules>(store: &mut Store, f: Flight<R::Output>, m: &WriterMetrics, rules: &mut R) -> Result<(), ()> {
    let n = f.meta.len();
    match store.commit_finish(f.inflight) {
        Ok(seq) => {
            let ct = store.last_commit();
            m.stage[2].observe(ct.finalize.as_secs_f64());
            m.stage[3].observe((ct.write + ct.grow).as_secs_f64());
            m.stage[4].observe(ct.fsync.as_secs_f64());
            m.stage[5].observe(ct.apply.as_secs_f64());
            m.stage[6].observe(f.started.elapsed().as_secs_f64());
            m.fsync_wait.observe(ct.fsync_wait.as_secs_f64());
            m.frame_kib.observe(ct.frame_bytes as f64 / 1024.0);
            m.batch_inputs.observe(n as f64);
            m.batches.inc(1);
            m.last_seq.set(seq as f64);
            let perf_inputs: Option<Vec<(SystemTime, bool)>> =
                m.perf.get().map(|_| f.meta.iter().map(|(enq, _, s)| (wall(*enq), *s)).collect());
            for ((enq, reply, _), output) in f.meta.into_iter().zip(f.outs) {
                m.submit_to_visible.observe(enq.elapsed().as_secs_f64());
                let _ = reply.send(Ok(Ack { seq, output, batch_inputs: n }));
            }
            if let (Some(p), Some(inputs)) = (m.perf.get(), perf_inputs) {
                p.batch(&crate::perf::BatchTimes {
                    seq,
                    inputs: &inputs,
                    started: wall(f.started),
                    acked: SystemTime::now(),
                    compute: f.compute,
                    fsync: ct.fsync,
                    apply: ct.apply,
                });
            }
            let t = Instant::now();
            store.reader().read(|v| rules.after_commit(v, seq));
            m.post_commit.observe(t.elapsed().as_secs_f64());
            Ok(())
        }
        Err(e) => {
            rules.abandoned();
            let poisoned = store.poisoned().map(str::to_string);
            if let Some(p) = &poisoned {
                *m.failed.lock().unwrap() = Some(p.clone());
            }
            for (_, reply, _) in f.meta {
                m.rejected.inc(1);
                let _ = reply.send(Err(e.to_string()));
            }
            match poisoned {
                Some(_) => Err(()),
                None => Ok(()),
            }
        }
    }
}

fn batch<R: Rules>(store: &mut Store, rules: &mut R, inputs: &[R::Input], m: &WriterMetrics) -> Result<(u64, Vec<R::Output>), BatchError> {
    let t0 = Instant::now();
    let mut b = store.batch();
    let mut facts = Vec::new();
    let outs = rules.apply(&mut b, inputs, &mut facts).map_err(|e| BatchError::Failed(e.to_string()))?;
    if outs.len() != inputs.len() {
        return Err(BatchError::Failed(format!("rules returned {} outputs for {} inputs", outs.len(), inputs.len())));
    }
    let bytes = av2_facts::encode_all(&facts);
    m.stage[1].observe(t0.elapsed().as_secs_f64());
    let seq = match store.commit(b, &bytes) {
        Ok(seq) => seq,
        Err(e) => {
            rules.abandoned();
            return Err(match e {
                StoreError::FrameTooLarge(_) => BatchError::TooLarge(e.to_string()),
                _ => BatchError::Failed(e.to_string()),
            });
        }
    };
    store.reader().read(|v| rules.after_commit(v, seq));
    let ct = store.last_commit();
    m.stage[2].observe(ct.finalize.as_secs_f64());
    m.stage[3].observe((ct.write + ct.grow).as_secs_f64());
    m.stage[4].observe(ct.fsync.as_secs_f64());
    m.stage[5].observe(ct.apply.as_secs_f64());
    m.frame_kib.observe(ct.frame_bytes as f64 / 1024.0);
    m.batch_inputs.observe(inputs.len() as f64);
    m.batches.inc(1);
    m.last_seq.set(seq as f64);
    Ok((seq, outs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_facts::Fact;
    use av2_model::{Core, Fingerprint, GraphWrite};
    use av2_rules::RulesError;
    use av2_store::Config;

    /// Input `n`: create position `n` and store a blob of `n` MiB with it.
    struct BlobRules;

    impl Rules for BlobRules {
        type Input = u32;
        type Output = u32;
        fn apply(&mut self, g: &mut dyn GraphWrite, inputs: &[u32], _facts: &mut Vec<Fact>) -> Result<Vec<u32>, RulesError> {
            for &n in inputs {
                let mut fp = [0u8; 12];
                fp[..4].copy_from_slice(&n.to_le_bytes());
                fp[11] = 1;
                g.create(Fingerprint(fp), None, Core::default())?;
                if n > 0 {
                    g.put_blob(&vec![n as u8; (n as usize) << 20])?;
                }
            }
            Ok(inputs.to_vec())
        }
    }

    fn cfg() -> Config {
        Config {
            durable: false,
            background_checkpoint: false,
            prealloc: false,
            shard_bits: 2,
            initial_positions: 1024,
            ..Config::default()
        }
    }

    #[test]
    fn a_group_too_large_for_one_frame_is_split() {
        let d = tempfile::tempdir().unwrap();
        let mut store = Store::create(d.path(), cfg()).unwrap();
        let m = WriterMetrics::default();
        let inputs = vec![5u32, 6, 7, 3];
        let mut rx = Vec::new();
        let mut meta = Vec::new();
        for _ in &inputs {
            let (tx, r) = std::sync::mpsc::sync_channel(1);
            meta.push((Instant::now(), tx, false));
            rx.push(r);
        }
        assert!(commit_split(&mut store, &mut BlobRules, &inputs, meta, &m).is_ok());
        let acks: Vec<Ack<u32>> = rx.iter().map(|r| r.recv().unwrap().unwrap()).collect();
        assert_eq!(acks.iter().map(|a| a.output).collect::<Vec<_>>(), inputs);
        assert!(m.split.get() >= 1, "21 MiB of blobs cannot share one 16 MiB frame");
        assert!(acks.iter().all(|a| a.batch_inputs < 4));
        // One input too large by itself is rejected, and the store goes on.
        let (tx, r) = std::sync::mpsc::sync_channel(1);
        assert!(commit_split(&mut store, &mut BlobRules, &[17], vec![(Instant::now(), tx, false)], &m).is_ok());
        assert!(r.recv().unwrap().unwrap_err().contains("too large"));
        assert!(store.poisoned().is_none());
    }

    #[test]
    fn the_writer_stops_after_a_failed_log_write() {
        let d = tempfile::tempdir().unwrap();
        let faults = std::sync::Arc::new(av2_store::log::Faults::default());
        let store = Store::create(d.path(), Config { faults: Some(faults.clone()), ..cfg() }).unwrap();
        let svc: Arc<crate::Service<u32, u32>> = crate::Service::start(store, BlobRules, crate::ServiceConfig::default()).unwrap();
        assert!(svc.submit_wait(0).is_ok());
        faults.fail_write_at.store(faults.writes.load(Ordering::SeqCst) + 1, Ordering::SeqCst);
        assert!(svc.submit_wait(1).is_err());
        assert!(svc.failure().is_some_and(|f| f.contains("simulated write failure")), "{:?}", svc.failure());
        // Nothing more is committed; the caller restarts the service.
        assert!(svc.submit_wait(2).is_err());
        let store = svc.shutdown().unwrap();
        assert!(store.poisoned().is_some());
        drop(store);
        let s = Store::open(d.path(), cfg()).unwrap();
        assert_eq!(s.recovery.last_seq, 1);
    }
}
