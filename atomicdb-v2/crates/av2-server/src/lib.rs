//! AtomicDB v2 service skeleton (plan section 3.1): the single writer with
//! group commit, fed by a channel of prepared inputs, calling the
//! `av2_rules::Rules` trait, publishing each batch to lock-free readers
//! through the store's epoch, and a Prometheus endpoint with the per-stage
//! timings of plan section 3.6.
//!
//! What is not here yet: the preparers (stage (a), `av2-chess`/`av2-proof`),
//! the queue and lease protocol (`av2-queue`), the HTTP API and pages
//! (`av2-web`).  They plug in as producers of inputs and as readers.  The
//! relational projection runs beside the writer (`projection.rs`).

pub mod alice;
#[cfg(feature = "api")]
pub mod api;
pub mod bell;
pub mod campaign_rotation;
pub mod connections;
pub mod descriptions;
pub mod door;
pub mod entropy_touch;
pub mod explain;
pub mod follow;
pub mod http;
pub mod ladder_backfill;
pub mod new_net;
pub mod landing;
pub mod line_trial;
pub mod maintenance;
pub mod measure;
pub mod metrics;
pub mod mirror;
pub mod moderation;
pub mod people;
pub mod perf;
pub mod pipeline;
pub mod projection;
pub mod proof_rebuild;
pub mod queue_clear;
pub mod reconcile;
pub mod recovery;
pub mod reland;
pub mod restart;
pub mod seeds;
pub mod selector;
pub mod site_door;
pub mod stub;
pub mod trust_admin;
#[cfg(feature = "web")]
pub mod web_people;
pub mod writer;

use av2_rules::Rules;
use av2_store::{Reader, Store};
use metrics::Family;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;
use writer::{Msg, Reply, StoreGauges, Submission, WriterMetrics};

pub use writer::Ack;

#[derive(Clone, Debug)]
pub struct ServiceConfig {
    /// Most inputs in one batch.
    pub max_batch: usize,
    /// Where to serve `/metrics` (e.g. `127.0.0.1:9187`), if anywhere.  The
    /// same listener answers `/status` and `/explain`, and `/admin/*` to
    /// loopback peers only (docs/ops.md).
    pub metrics_addr: Option<String>,
    /// Where `POST /admin/backup` writes its copies (none = backups refused).
    pub backup_root: Option<PathBuf>,
    /// v1-compatible perf events (`perf.rs`) go here, if the directory exists.
    pub perf_dir: Option<PathBuf>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig { max_batch: 256, metrics_addr: None, backup_root: None, perf_dir: None }
    }
}

pub struct Service<I, O> {
    tx: Option<Sender<Msg<I, O>>>,
    handle: Option<JoinHandle<Store>>,
    reader: Reader,
    metrics: Arc<WriterMetrics>,
    gauges: Arc<Mutex<StoreGauges>>,
    started: Instant,
    metrics_addr: Mutex<Option<SocketAddr>>,
    /// More Prometheus text appended to `/metrics` (the projector's).
    extra_metrics: Mutex<Vec<ExtraMetrics>>,
    /// Which inputs the perf sink counts as search submits.
    classify: fn(&I) -> bool,
    backup: av2_store::store::BackupHandle,
    backup_root: Option<PathBuf>,
    backup_lock: Mutex<()>,
    /// The held backup whose graph files are being read (`hold=1`).
    held: Mutex<Option<HeldBackup>>,
    store_dir: PathBuf,
    /// More `POST /admin/<path>` handlers (loopback only), by path.
    admin_hooks: Mutex<Vec<(&'static str, AdminHook)>>,
}

/// A backup between `POST /admin/backup?hold=1` and `/admin/backup/finish`.
struct HeldBackup {
    name: String,
    checkpoint_seq: u64,
    graph_bytes: u64,
    since: Instant,
}

/// How long a held backup may keep the log before it is given up.
const HOLD_MAX: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// A `POST /admin/...` handler: the query string to a JSON answer.
pub type AdminHook = Box<dyn Fn(&str) -> Result<serde_json::Value, (u16, String)> + Send + Sync>;

/// A producer of Prometheus text for `/metrics`.
pub type ExtraMetrics = Box<dyn Fn() -> String + Send + Sync>;

impl<I: Send + 'static, O: Send + Clone + 'static> Service<I, O> {
    /// Start the writer thread on `store` with `rules`.
    pub fn start<R>(store: Store, rules: R, cfg: ServiceConfig) -> std::io::Result<Arc<Service<I, O>>>
    where
        R: Rules<Input = I, Output = O> + Send + 'static,
    {
        Self::start_classified(store, rules, cfg, |_| true)
    }

    /// `start`, with `classify` saying which inputs are search submits (the
    /// `job` events of the perf sink; leases and other queue inputs are not).
    pub fn start_classified<R>(store: Store, rules: R, cfg: ServiceConfig, classify: fn(&I) -> bool) -> std::io::Result<Arc<Service<I, O>>>
    where
        R: Rules<Input = I, Output = O> + Send + 'static,
    {
        let backup = store.backup_handle();
        let last_seq = store.last_seq();
        let store_dir = store.dir().to_path_buf();
        let reader = store.reader();
        let metrics = Arc::new(WriterMetrics::default());
        // `/status` and `av2_last_seq` say where the store is from the start,
        // not from the first batch of this process.
        metrics.last_seq.set(last_seq as f64);
        let gauges = Arc::new(Mutex::new(StoreGauges::default()));
        let (tx, rx) = mpsc::channel::<Msg<I, O>>();
        let (m2, g2) = (metrics.clone(), gauges.clone());
        let max_batch = cfg.max_batch;
        let wake = tx.clone();
        let handle =
            std::thread::Builder::new().name("av2-writer".into()).spawn(move || writer::run(store, rules, rx, wake, max_batch, m2, g2))?;
        let svc = Arc::new(Service {
            tx: Some(tx),
            handle: Some(handle),
            reader,
            metrics,
            gauges,
            started: Instant::now(),
            metrics_addr: Mutex::new(None),
            extra_metrics: Mutex::new(Vec::new()),
            classify,
            backup,
            backup_root: cfg.backup_root.clone(),
            backup_lock: Mutex::new(()),
            held: Mutex::new(None),
            store_dir,
            admin_hooks: Mutex::new(Vec::new()),
        });
        if let Some(sink) = cfg.perf_dir.as_deref().and_then(perf::PerfSink::open) {
            let _ = svc.metrics.perf.set(sink);
            let weak = Arc::downgrade(&svc);
            std::thread::Builder::new().name("av2-perf-sample".into()).spawn(move || perf_samples(weak))?;
        }
        if let Some(addr) = &cfg.metrics_addr {
            let weak = Arc::downgrade(&svc);
            let (local, _h) = http::serve(
                addr,
                Arc::new(move |req: &http::Request<'_>| match weak.upgrade() {
                    Some(s) => s.route(req),
                    None => (503, "text/plain", "stopping\n".into()),
                }),
            )?;
            *svc.metrics_addr.lock().unwrap() = Some(local);
        }
        Ok(svc)
    }

    /// Queue an input; the receiver yields once its batch is durable and visible.
    pub fn submit(&self, input: I) -> Receiver<Reply<O>> {
        let (reply, rx) = mpsc::sync_channel(1);
        let search = (self.classify)(&input);
        self.metrics.queue_depth.fetch_add(1, Ordering::Relaxed);
        match &self.tx {
            Some(tx) => {
                if let Err(mpsc::SendError(Msg::Input(s))) =
                    tx.send(Msg::Input(Submission { input, enqueued: Instant::now(), reply, search }))
                {
                    self.metrics.queue_depth.fetch_sub(1, Ordering::Relaxed);
                    let _ = s.reply.send(Err("writer stopped".into()));
                }
            }
            None => {
                let _ = reply.send(Err("writer stopped".into()));
            }
        }
        rx
    }

    pub fn submit_wait(&self, input: I) -> Reply<O> {
        self.submit(input).recv().unwrap_or_else(|_| Err("writer stopped".into()))
    }

    /// Append `f()` to every `/metrics` answer (e.g. `Projection::metrics_text`).
    pub fn add_metrics(&self, f: ExtraMetrics) {
        self.extra_metrics.lock().unwrap().push(f);
    }

    /// Where `/metrics` is served, if it is.
    /// Serve POST <path> (a path under /admin/, loopback peers only) with hook.
    pub fn add_admin(&self, path: &'static str, hook: AdminHook) {
        self.admin_hooks.lock().unwrap().push((path, hook));
    }

    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        *self.metrics_addr.lock().unwrap()
    }

    /// A `POST /admin/backup` is copying the store right now (maintenance
    /// waits for it before writing).
    pub fn backup_running(&self) -> bool {
        self.backup_lock.try_lock().is_err()
    }

    /// A lock-free reader of the committed graph.
    pub fn reader(&self) -> Reader {
        self.reader.clone()
    }

    /// Why the writer stopped after a failed commit, if it did.  The service
    /// then answers every input with an error: restart it (recovery decides
    /// from the disk).
    pub fn failure(&self) -> Option<String> {
        self.metrics.failed.lock().unwrap().clone()
    }

    pub fn writer_metrics(&self) -> &WriterMetrics {
        &self.metrics
    }

    /// The Prometheus text of every metric.
    pub fn metrics_text(&self) -> String {
        let m = &self.metrics;
        let g = self.gauges.lock().unwrap().clone();
        let st = &g.stats;
        let stages: Vec<(String, &metrics::Histogram)> =
            writer::STAGES.iter().zip(&m.stage).map(|(s, h)| (format!("stage=\"{s}\""), h)).collect();
        let one = |v: f64| vec![(String::new(), v)];
        let mut text = metrics::render(&[
            Family::Histogram {
                name: "av2_writer_stage_seconds",
                help: "Time per batch stage (queue_wait is per input).",
                samples: stages,
            },
            Family::Histogram {
                name: "av2_submit_to_visible_seconds",
                help: "From submit to the acknowledgement: durable and visible to readers.",
                samples: vec![(String::new(), &m.submit_to_visible)],
            },
            Family::Histogram {
                name: "av2_post_commit_seconds",
                help: "Work on the writer thread after a batch was answered (queue copies, proof numbers): the next inputs wait for it.",
                samples: vec![(String::new(), &m.post_commit)],
            },
            Family::Histogram {
                name: "av2_batch_inputs",
                help: "Inputs per committed batch.",
                samples: vec![(String::new(), &m.batch_inputs)],
            },
            Family::Histogram { name: "av2_frame_kib", help: "Log frame size per batch.", samples: vec![(String::new(), &m.frame_kib)] },
            Family::Counter { name: "av2_inputs_total", help: "Inputs taken by the writer.", samples: one(m.inputs.get() as f64) },
            Family::Counter { name: "av2_batches_total", help: "Batches committed.", samples: one(m.batches.get() as f64) },
            Family::Counter { name: "av2_rejected_total", help: "Inputs the rules rejected.", samples: one(m.rejected.get() as f64) },
            Family::Counter {
                name: "av2_retried_alone_total",
                help: "Inputs retried in a batch of their own after a rejected batch.",
                samples: one(m.retried_alone.get() as f64),
            },
            Family::Counter {
                name: "av2_split_total",
                help: "Batches split in halves because their frame would have been too large.",
                samples: one(m.split.get() as f64),
            },
            Family::Gauge {
                name: "av2_writer_failed",
                help: "1 once the writer stopped after a failed log write, fsync or apply.",
                samples: one(if m.failed.lock().unwrap().is_some() { 1.0 } else { 0.0 }),
            },
            Family::Gauge {
                name: "av2_queue_depth",
                help: "Inputs submitted and not yet taken by the writer.",
                samples: one(m.queue_depth.load(Ordering::Relaxed) as f64),
            },
            Family::Gauge { name: "av2_last_seq", help: "Sequence number of the last committed batch.", samples: one(m.last_seq.get()) },
            Family::Gauge { name: "av2_positions", help: "Positions in the graph.", samples: one(g.positions as f64) },
            Family::Gauge {
                name: "av2_graph_live_bytes",
                help: "Bytes in use per graph file.",
                samples: g.live_bytes.iter().map(|(f, b)| (format!("file=\"{f}\""), *b as f64)).collect(),
            },
            Family::Gauge { name: "av2_log_bytes", help: "Bytes of the log segments kept.", samples: one(g.log_bytes as f64) },
            Family::Counter { name: "av2_checkpoints_total", help: "Checkpoints written.", samples: one(st.checkpoints as f64) },
            Family::Gauge {
                name: "av2_checkpoint_seconds_max",
                help: "Longest checkpoint since the store opened.",
                samples: one(st.checkpoint_micros_max as f64 / 1e6),
            },
            Family::Counter {
                name: "av2_checkpoint_seconds_total",
                help: "Time spent in checkpoints.",
                samples: one(st.checkpoint_micros_total as f64 / 1e6),
            },
            Family::Counter {
                name: "av2_segments_released_total",
                help: "Log segments released.",
                samples: one(st.segments_released as f64),
            },
            Family::Counter { name: "av2_keymap_compactions_total", help: "Key-map compactions.", samples: one(st.compactions as f64) },
            Family::Counter { name: "av2_file_grows_total", help: "Graph file growths.", samples: one(st.grows as f64) },
            Family::Counter {
                name: "av2_archive_bytes_total",
                help: "Facts archived, before (raw) and after (zstd) compression.",
                samples: vec![("form=\"raw\"".into(), st.archive_raw_bytes as f64), ("form=\"zstd\"".into(), st.archive_bytes as f64)],
            },
            Family::Gauge {
                name: "av2_uptime_seconds",
                help: "Seconds since the service started.",
                samples: one(self.started.elapsed().as_secs_f64()),
            },
        ]);
        for f in self.extra_metrics.lock().unwrap().iter() {
            text.push_str(&f());
        }
        text
    }

    /// Stop the writer and wait until it has ended, at most `most`: from then
    /// on nothing changes the store or the rules' state.  Every later input is
    /// answered "writer stopped".  For a process about to exit.
    pub fn stop_writer(&self, most: std::time::Duration) -> bool {
        let (Some(tx), Some(h)) = (&self.tx, &self.handle) else { return true };
        let _ = tx.send(Msg::Stop);
        let end = Instant::now() + most;
        while !h.is_finished() {
            if Instant::now() > end {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        true
    }

    /// Stop taking inputs, drain the queue, return the store.
    pub fn shutdown(self: Arc<Self>) -> Option<Store> {
        let mut s = Arc::try_unwrap(self).ok()?;
        if let Some(tx) = s.tx.take() {
            let _ = tx.send(Msg::Stop);
        }
        s.handle.take().and_then(|h| h.join().ok())
    }
}

impl<I, O> Drop for Service<I, O> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Msg::Stop);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl<I: Send + 'static, O: Send + Clone + 'static> Service<I, O> {
    /// The service listener's routes (docs/ops.md, "Endpoints").
    pub fn route(&self, req: &http::Request<'_>) -> (u16, &'static str, String) {
        const JSON: &str = "application/json";
        match (req.method, req.path) {
            ("GET", "/metrics") => (200, "text/plain; version=0.0.4", self.metrics_text()),
            ("GET", "/healthz") => (200, "text/plain", "ok\n".into()),
            ("GET", "/status") => (200, JSON, self.status_json()),
            ("GET", "/explain") => match explain::Request::from_query(req.query) {
                Ok(q) => match self.explain(&q) {
                    Ok(v) => (200, JSON, format!("{v}\n")),
                    Err((code, e)) => (code, JSON, format!("{}\n", serde_json::json!({ "error": e }))),
                },
                Err(e) => (400, JSON, format!("{}\n", serde_json::json!({ "error": e }))),
            },
            (_, p) if p.starts_with("/admin/") && !req.loopback => (403, "text/plain", "admin routes answer loopback peers only\n".into()),
            ("POST", "/admin/backup") => match self.admin_backup(req.query) {
                Ok(v) => (200, JSON, format!("{v}\n")),
                Err((code, e)) => (code, JSON, format!("{}\n", serde_json::json!({ "error": e }))),
            },
            ("POST", "/admin/backup/finish" | "/admin/backup/release") => {
                match self.admin_backup_end(req.query, req.path.ends_with("finish")) {
                    Ok(v) => (200, JSON, format!("{v}\n")),
                    Err((code, e)) => (code, JSON, format!("{}\n", serde_json::json!({ "error": e }))),
                }
            }
            (_, "/metrics" | "/healthz" | "/status" | "/explain" | "/admin/backup" | "/admin/backup/finish" | "/admin/backup/release") => {
                (405, "text/plain", "wrong method\n".into())
            }
            ("POST", p) if p.starts_with("/admin/") => {
                let hooks = self.admin_hooks.lock().unwrap();
                match hooks.iter().find(|(path, _)| *path == p) {
                    Some((_, h)) => match h(req.query) {
                        Ok(v) => (200, JSON, format!("{v}\n")),
                        Err((code, e)) => (code, JSON, format!("{}\n", serde_json::json!({ "error": e }))),
                    },
                    None => (404, "text/plain", "not found\n".into()),
                }
            }
            _ => (404, "text/plain", "not found\n".into()),
        }
    }

    /// `explain` on the committed graph: the values are read in one
    /// consistent snapshot, the facts are read from the segments after it.
    pub fn explain(&self, q: &explain::Request) -> Result<serde_json::Value, (u16, String)> {
        let snap = self.reader.read(|v| explain::position_part(v, q))?;
        explain::facts_part(snap, &self.store_dir, q)
    }

    /// What `/status` answers: where the writer is, for scripts (cut-over,
    /// backup, restore drill).  `follow` is the v1 follower's position once
    /// it exists (plan 7.4); `null` until then.
    pub fn status_json(&self) -> String {
        let g = self.gauges.lock().unwrap().clone();
        serde_json::json!({
            "last_seq": self.metrics.last_seq.get() as u64,
            "applied_seq": self.reader.applied_seq(),
            "positions": g.positions,
            "queue_depth": self.metrics.queue_depth.load(Ordering::Relaxed),
            "inputs_total": self.metrics.inputs.get(),
            "batches_total": self.metrics.batches.get(),
            "rejected_total": self.metrics.rejected.get(),
            "uptime_seconds": self.started.elapsed().as_secs_f64(),
            "graph_bytes": g.live_bytes.iter().map(|(_, b)| *b).sum::<u64>(),
            "log_bytes": g.log_bytes,
            "archive_bytes": g.stats.archive_bytes,
            "checkpoints": g.stats.checkpoints,
            "store_dir": self.store_dir.display().to_string(),
            "backup_root": self.backup_root.as_ref().map(|p| p.display().to_string()),
            "perf_dir": self.metrics.perf.get().map(|p| p.dir().display().to_string()),
            "version": env!("CARGO_PKG_VERSION"),
            "follow": serde_json::Value::Null,
        })
        .to_string()
            + "\n"
    }

    /// `POST /admin/backup?name=NAME`: a consistent, recoverable copy of the
    /// store under `backup_root/NAME` while the writer runs (store.md 6).
    fn admin_backup(&self, query: &str) -> Result<serde_json::Value, (u16, String)> {
        let root = self.backup_root.as_ref().ok_or((403, "this service has no backup root (--backup-root)".to_string()))?;
        let name = query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == "name")
            .map(|(_, v)| v.to_string())
            .unwrap_or_else(|| format!("graph-{}", utc_stamp(std::time::SystemTime::now())));
        if name.is_empty()
            || name.len() > 64
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
            || name.starts_with('.')
        {
            return Err((400, format!("name {name:?}: letters, digits, '.', '_' and '-' only")));
        }
        let dest = root.join(&name);
        if dest.exists() {
            return Err((409, format!("{} exists", dest.display())));
        }
        let _guard = self.backup_lock.try_lock().map_err(|_| (409, "a backup is already running".to_string()))?;
        let mut held = self.held.lock().unwrap();
        if let Some(h) = held.as_ref() {
            if h.since.elapsed() < HOLD_MAX {
                return Err((409, format!("the backup {} is still being read (finish or release it)", h.name)));
            }
            self.backup.release_held();
            *held = None;
        }
        if query.split('&').any(|kv| kv == "hold=1") {
            let r = self.backup.begin_held(&dest).map_err(|e| (500, e.to_string()))?;
            *held = Some(HeldBackup { name, checkpoint_seq: r.checkpoint_seq, graph_bytes: r.graph_bytes, since: Instant::now() });
            return Ok(serde_json::json!({
                "dest": dest.display().to_string(),
                "checkpoint_seq": r.checkpoint_seq,
                "graph": self.store_dir.join("graph").display().to_string(),
                "except": av2_store::store::HELD_FILES,
                "graph_bytes": r.graph_bytes,
            }));
        }
        let r = self.backup.backup(&dest).map_err(|e| (500, e.to_string()))?;
        Ok(serde_json::json!({
            "dest": dest.display().to_string(),
            "checkpoint_seq": r.checkpoint_seq,
            "graph_bytes": r.graph_bytes,
            "log_bytes": r.log_bytes,
            "segments": r.segments,
            "seconds": r.micros as f64 / 1e6,
        }))
    }

    /// `POST /admin/backup/finish?name=NAME`: every graph file of the held
    /// backup is read; copy the log into its directory and let go of it.
    /// `/admin/backup/release` only lets go.
    fn admin_backup_end(&self, query: &str, finish: bool) -> Result<serde_json::Value, (u16, String)> {
        let name = query.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == "name").map_or("", |(_, v)| v);
        let _guard = self.backup_lock.try_lock().map_err(|_| (409, "a backup is already running".to_string()))?;
        let h = self.held.lock().unwrap().take_if(|h| h.name == name).ok_or((409, format!("no backup {name:?} is being read")))?;
        if !finish {
            self.backup.release_held();
            return Ok(serde_json::json!({ "released": h.name }));
        }
        let root = self.backup_root.as_ref().ok_or((403, "this service has no backup root (--backup-root)".to_string()))?;
        let dest = root.join(&h.name);
        let r = self.backup.finish_held(&dest, h.checkpoint_seq).map_err(|e| (500, e.to_string()))?;
        Ok(serde_json::json!({
            "dest": dest.display().to_string(),
            "checkpoint_seq": h.checkpoint_seq,
            "graph_bytes": h.graph_bytes,
            "log_bytes": r.log_bytes,
            "segments": r.segments,
            "seconds": h.since.elapsed().as_secs_f64(),
        }))
    }

    /// Give up a held backup that nobody ended (its script was killed).
    fn expire_held(&self) {
        let mut held = self.held.lock().unwrap();
        if held.as_ref().is_some_and(|h| h.since.elapsed() >= HOLD_MAX) {
            *held = None;
            self.backup.release_held();
        }
    }
}

/// `YYYYMMDDTHHMMSSZ`.
pub fn utc_stamp(t: std::time::SystemTime) -> String {
    let s = perf::epoch(t) as i64;
    let (y, m, d) = perf::ymd(s.div_euclid(86_400));
    let r = s.rem_euclid(86_400);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", r / 3600, r / 60 % 60, r % 60)
}

/// One `av2_sample` perf line a minute while the service lives.
fn perf_samples<I: Send + 'static, O: Send + Clone + 'static>(weak: std::sync::Weak<Service<I, O>>) {
    loop {
        for _ in 0..60 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if weak.strong_count() == 0 {
                return;
            }
        }
        let Some(s) = weak.upgrade() else { return };
        s.expire_held();
        let Some(p) = s.metrics.perf.get() else { return };
        let g = s.gauges.lock().unwrap().clone();
        let graph: u64 = g.live_bytes.iter().map(|(_, b)| *b).sum();
        let body = format!(
            "\"positions\":{},\"graph_bytes\":{graph},\"log_bytes\":{},\"archive_bytes\":{},\"bytes_per_position\":{:.1},\"queue_depth\":{},\"last_seq\":{},\"inputs_total\":{},\"batches_total\":{}",
            g.positions,
            g.log_bytes,
            g.stats.archive_bytes,
            graph as f64 / g.positions.max(1) as f64,
            s.metrics.queue_depth.load(Ordering::Relaxed),
            s.metrics.last_seq.get() as u64,
            s.metrics.inputs.get(),
            s.metrics.batches.get()
        );
        p.event(perf::epoch(std::time::SystemTime::now()), "av2_sample", &body);
    }
}
