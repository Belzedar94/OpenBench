//! The HTTP layer of v2 (`--api ADDR`): the worker protocol and the public
//! JSON API, byte-compatible with v1 (`docs/api-contract.md`), on axum.
//!
//! ```text
//!   axum (tokio)  ->  serve_request  ->  spawn_blocking(handle)
//!                                          |  auth (Django's tables, 5 min cache)
//!                                          |  form parsing (Django's QueryDict)
//!                                          v
//!                    writes: Service::submit(PipelineInput::{Queue, Door})  -> Ack (durable, visible)
//!                    reads:  av2-view over the store's lock-free Reader + the queue's read copy
//!                    submit: AcceptedSearch -> Landings (stage (a) plugs in, landing.rs)
//! ```
//!
//! Handlers are plain functions of `(&ApiState, &Req) -> Resp` (`worker.rs`,
//! `public.rs`), so tests drive them without a socket.  Every answer gets
//! Django's security headers; rate limits stay in nginx.

pub mod django;
pub mod fixture;
pub mod http;
pub mod landing;
pub mod line_sweep;
pub mod looks;
pub mod verify_steps;
pub mod map;
pub mod openings;
pub mod proof;
pub mod public;
pub mod pyfmt;
pub mod roots;
pub mod site;
pub mod time;
pub mod worker;
pub mod trails;
pub mod worker_stop;

use crate::metrics::{Family, Histogram};
use crate::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use crate::{Ack, Service};
use av2_queue::QueueState;
use av2_queue::gate::GateFiles;
use av2_store::Reader;
use http::{Req, Resp, SECURITY_HEADERS};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

pub type Svc = Service<PipelineInput, PipelineOutput>;

/// The queue as the readers see it: a copy published after commits.
#[derive(Clone)]
pub struct QueueCopy {
    pub state: QueueState,
    /// Sequence number of the commit it was taken after.
    pub generation: u64,
}

impl Default for QueueCopy {
    fn default() -> Self {
        QueueCopy { state: QueueState::new(av2_queue::QueueConfig::default()), generation: 0 }
    }
}

pub type SharedQueue = Arc<RwLock<QueueCopy>>;

/// How often the queue copy is refreshed at most: a clone of the queue per
/// commit would cost the writer.  A commit inside the window marks the copy
/// stale and the flusher (`start_flusher`) brings it up to date.
pub const PUBLISH_EVERY: Duration = Duration::from_secs(1);

/// The refresh window in use: `PUBLISH_EVERY`, or `AV2_QUEUE_PUBLISH_MS`
/// when set.  Each refresh clones the queue on the writer thread; on
/// 8-Dec-2026 the two copies (this one and the website's) cost the writer
/// about two thirds of its time with a 1 s window, so a busy server can
/// trade a few seconds of queue-page lag for writer throughput.  Since then
/// the large collections are copy-on-write shards (`av2_queue::cow`): a
/// clone costs milliseconds whatever the number of COMPLETED rows.
pub fn publish_every() -> Duration {
    static EVERY: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| publish_every_from(std::env::var("AV2_QUEUE_PUBLISH_MS").ok().as_deref()))
}

/// `publish_every` from the variable's value: whole milliseconds, at least
/// 100; anything else keeps `PUBLISH_EVERY`.
pub fn publish_every_from(v: Option<&str>) -> Duration {
    match v.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(ms) if ms >= 100 => Duration::from_millis(ms),
        _ => PUBLISH_EVERY,
    }
}

/// Install the queue publisher on the rules before the service starts.
/// Returns the shared copy and the flag the flusher watches.
pub fn install_publisher(rules: &mut PipelineRules) -> (SharedQueue, Arc<AtomicBool>) {
    let queue: SharedQueue = Arc::new(RwLock::new(QueueCopy { state: rules.queue.clone(), generation: 0 }));
    let stale = Arc::new(AtomicBool::new(false));
    let (copy, flag) = (queue.clone(), stale.clone());
    let mut last: Option<Instant> = None;
    // The website may have installed its own copy first: keep calling it.
    let mut before = rules.publish.take();
    rules.publish = Some(Box::new(move |q, seq| {
        if let Some(p) = before.as_mut() {
            p(q, seq);
        }
        if last.is_some_and(|t| t.elapsed() < publish_every()) {
            flag.store(true, Ordering::Relaxed);
            return;
        }
        last = Some(Instant::now());
        flag.store(false, Ordering::Relaxed);
        if let Ok(mut c) = copy.write() {
            c.state = q.clone();
            c.generation = seq;
        }
    }));
    (queue, stale)
}

/// The selector arms' view of the queue (`selector::QueueLook`): the copy.
pub fn queue_look(queue: &SharedQueue) -> crate::selector::QueueLook {
    let q = queue.clone();
    Arc::new(move |f: &mut dyn FnMut(&QueueState)| match q.read() {
        Ok(c) => {
            f(&c.state);
            true
        }
        Err(_) => false,
    })
}

/// When a commit fell inside the publishing window and nothing committed
/// since, submit a no-op input so that the copy catches up within about two
/// windows (pages and `my-queue` would otherwise show the old queue until the
/// next write, however long that takes).
pub fn start_flusher(svc: Arc<Svc>, stale: Arc<AtomicBool>) {
    let weak = Arc::downgrade(&svc);
    drop(svc);
    let _ = std::thread::Builder::new().name("av2-queue-copy".into()).spawn(move || {
        loop {
            std::thread::sleep(publish_every() + Duration::from_millis(100));
            let Some(svc) = weak.upgrade() else { return };
            if stale.load(Ordering::Relaxed) {
                // `Purchases` changes nothing and logs no fact.
                let _ = svc.submit_wait(PipelineInput::Queue(Box::new(av2_queue::Input::Purchases { now: time::now_ms() })));
            }
        }
    });
}

/// Optional sources the projection (plan D7) will provide.
pub trait Projection: Send + Sync {
    /// The `api/roots` body (cached by the projection), `None` while not built.
    fn roots(&self) -> Option<String> {
        None
    }
    /// `api/map/v1`: the canonical JSON of a published snapshot for this
    /// query, `None` while no snapshot is published.
    fn map(&self, _root: Option<&str>, _weight: &str, _limit: u32, _depth: u32) -> Option<MapAnswer> {
        None
    }
}

/// A rendered `api/map/v1` answer.
pub struct MapAnswer {
    /// 200, or 404 `root_not_found`.
    pub status: u16,
    pub body: String,
}

/// No projection yet.
pub struct NoProjection;
impl Projection for NoProjection {}

/// Request latency per endpoint family, end to end inside the server
/// (parsing, auth, the writer's group commit, the answer).
pub struct ApiMetrics {
    pub families: Vec<(&'static str, Histogram)>,
    pub writer_wait: Histogram,
    pub auth: Histogram,
}

const LATENCY_BOUNDS: &[f64] = &[0.0005, 0.001, 0.002, 0.004, 0.008, 0.016, 0.032, 0.064, 0.128, 0.256, 0.512, 1.0, 2.0, 4.0, 8.0];

const FAMILIES: &[&str] = &["lease", "heartbeat", "submit", "release", "solve", "request", "queue", "site", "read", "other"];

impl Default for ApiMetrics {
    fn default() -> Self {
        ApiMetrics {
            families: FAMILIES.iter().map(|f| (*f, Histogram::new(LATENCY_BOUNDS))).collect(),
            writer_wait: Histogram::new(LATENCY_BOUNDS),
            auth: Histogram::new(LATENCY_BOUNDS),
        }
    }
}

impl ApiMetrics {
    fn observe(&self, family: &str, seconds: f64) {
        let h = self.families.iter().find(|(f, _)| *f == family).or_else(|| self.families.last()).map(|(_, h)| h);
        if let Some(h) = h {
            h.observe(seconds);
        }
    }

    pub fn family(&self, family: &str) -> Option<&Histogram> {
        self.families.iter().find(|(f, _)| *f == family).map(|(_, h)| h)
    }

    pub fn text(&self) -> String {
        crate::metrics::render(&[
            Family::Histogram {
                name: "av2_api_request_seconds",
                help: "HTTP request latency inside the server, per endpoint family.",
                samples: self.families.iter().map(|(f, h)| (format!("endpoint=\"{f}\""), h)).collect(),
            },
            Family::Histogram {
                name: "av2_api_writer_wait_seconds",
                help: "Time a request waited for the writer's acknowledgement (durable and visible).",
                samples: vec![(String::new(), &self.writer_wait)],
            },
            Family::Histogram {
                name: "av2_api_auth_seconds",
                help: "Credential checks (cache hit: one query; miss: PBKDF2).",
                samples: vec![(String::new(), &self.auth)],
            },
        ])
    }
}

/// Everything a handler needs.
pub struct ApiState {
    pub svc: Arc<Svc>,
    pub reader: Reader,
    pub accounts: Arc<dyn django::Accounts>,
    pub sessions: Arc<dyn django::Sessions>,
    pub gate: GateFiles,
    pub landings: Arc<dyn landing::Landings>,
    /// The shutdown drain: `api/submit` takes a pass, SIGTERM begins it.
    pub drain: Arc<landing::Drain>,
    pub queue: SharedQueue,
    pub projection: Arc<dyn Projection>,
    /// `api/map/v1`: the published move-tree snapshot (`--map-snapshot`).
    pub map: Option<Arc<map::MapService>>,
    /// `ATOMICDB_TB_TRUSTED`: accounts whose solver results are trusted besides staff (SOL-2.6).
    pub tb_trusted: std::collections::BTreeSet<String>,
    /// The relational projection (plan D7): roots, community names.
    pub meta: Option<Arc<av2_projection::MetaReader>>,
    /// Opening names (catalogue + community layer) for `query?opening=1`.
    pub openings: Option<Arc<openings::Openings>>,
    /// The catalogue's entries in order (the roots' openings table).
    pub catalogue: Vec<roots::Watched>,
    pub roots_cache: roots::RootsCache,
    pub metrics: ApiMetrics,
    /// The wall clock in milliseconds (tests pin it).
    pub clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// The site's origin for Django's CSRF check of the site doors (`--origin`);
    /// empty: the request's own scheme and `Host`.
    pub origin: String,
    /// Django's `SECRET_KEY` (`--secret-file`): the explorer's signed opening
    /// anchors (`site.rs`).  Empty: no anchor is signed or accepted.
    pub secret: String,
    /// The opening catalogue as the position box searches it (`--openings`).
    pub opening_index: Option<Arc<site::OpeningIndex>>,
    /// The site's shell for the doors' HTML pages (the website, same process).
    pub pages: Option<Arc<dyn site::SitePages>>,
    /// The proof tables, read only for the display-only entropy of
    /// `api/query` (`est_proof_mn`, `entropy_bits`); `None`: those are null.
    pub proofs: Option<av2_proof::SharedProofs>,
    /// The writer's people tables, read only for the trusted-account list
    /// behind `my-queue`'s `max_queue_tasks` (the same list the writer's
    /// `QueueEnv::request_queue_cap` reads).  `None`: every account gets
    /// `REQUEST_QUEUE_MAX`, as the writer without people tables would.
    pub people: Option<crate::people::SharedPeople>,
    /// `my-queue`'s places in the visitor queue (`av2_queue::eta`): one merge
    /// of the service order per 20 s at most, shared by every call.
    pub places: Arc<av2_queue::eta::PlacesCache>,
    /// Workers their owners stopped from the site (`worker_stop.rs`).
    pub stops: worker_stop::Stops,
    /// The trails of the searches (`trails.rs`): `None` keeps none.
    pub trails: Option<trails::Trails>,
    /// The line sweeps (`line_sweep.rs`): `None` keeps their door closed.
    pub sweeps: Option<Arc<line_sweep::Sweeper>>,
    /// "Verify PV" one move at a time (`verify_steps.rs`): `None` asks for
    /// the whole line, as before.
    pub steps: Option<Arc<verify_steps::Steps>>,
    /// `POST /atomicdb/api/proof` (`proof.rs`): `None` keeps the door closed
    /// (`AV2_PROVARI`, off by default).
    pub provari: Option<Arc<proof::ProvariDoor>>,
    /// The searches that list every legal move (`AV2_ALL_LINES`, off).
    pub all_lines: AllLines,
    /// Nodes of the quick look at every reply a search with Black to move
    /// did not list (`AV2_LOOK_NODES`; Max, 28-Dec-2026).  0 asks for none.
    pub look_nodes: u32,
    /// Quick looks at the replies nobody searched (`looks.rs`): `None` gives
    /// none (`AV2_LOOK_BLOCKS`, off).
    pub look_blocks: Option<Arc<looks::LookBlocks>>,
    /// The most small searches a worker that can hold them gets at once
    /// (`AV2_LEASE_BATCH`; Max, 29-Dec-2026).  1 gives one, as before.
    pub lease_batch: usize,
    /// Seconds of provari that a worker gives a search that ends with a win
    /// the site cannot check by itself (`AV2_WORKER_PROVARI`; Max,
    /// 30-Dec-2026).  0 asks for none.
    pub prove_seconds: u32,
}

/// Which open positions are searched with a line for every legal move, so
/// that each gets a number (proposed by Torom and jean_heibig, 23-Dec-2026;
/// it goes with `av2_rules::config::three_rules`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllLines {
    /// With Black to move, with White to move.
    pub black: bool,
    pub white: bool,
    /// Only half of those positions ([`AllLines::in_half`]): the trial, whose
    /// other half is searched on the same days as before.
    pub half: bool,
}

impl AllLines {
    /// `AV2_ALL_LINES`: `black`, `both`, `black-half` or `both-half`;
    /// anything else is off.
    pub fn parse(raw: Option<&str>) -> AllLines {
        let raw = raw.unwrap_or_default().trim();
        let (side, half) = raw.strip_suffix("-half").map_or((raw, false), |side| (side, true));
        match side {
            "black" => AllLines { black: true, white: false, half },
            "both" => AllLines { black: true, white: true, half },
            _ => AllLines::default(),
        }
    }

    /// The half of the trial: the 23rd hex character of the key is even
    /// (`substr(key, 23, 1) IN ('0','2','4','6','8','a','c','e')` in SQL), so
    /// it does not follow the line trial's half (`line_trial::in_half`).
    pub fn in_half(key: &av2_model::Key) -> bool {
        key.fingerprint().0[11] & 0x10 == 0
    }

    /// The lines a task on the position `fen` asks for: `asked`, or every one
    /// (the engine stops at the legal moves).  A search for one line is after
    /// one move or a mate.
    pub fn lines(self, asked: u32, open: bool, black: bool, fen: &str) -> u32 {
        let side = if black { self.black } else { self.white };
        let every = side && open && asked > 1 && (!self.half || Self::in_half(&av2_model::Key::of_canonical_fen(fen)));
        if every { av2_queue::consts::MAX_SUBMIT_LINES as u32 } else { asked }
    }
}

impl ApiState {
    pub fn new(svc: Arc<Svc>, queue: SharedQueue) -> ApiState {
        ApiState {
            reader: svc.reader(),
            svc,
            accounts: Arc::new(django::Nobody),
            sessions: Arc::new(django::Nobody),
            gate: GateFiles::new(av2_queue::gate::DEFAULT_POLICY_FILE, av2_queue::gate::DEFAULT_ENGINES_DIR),
            landings: Arc::new(landing::RecordOnly::new(1024)),
            drain: Default::default(),
            sweeps: None,
            steps: None,
            trails: None,
            stops: Default::default(),
            queue,
            projection: Arc::new(NoProjection),
            map: None,
            tb_trusted: Default::default(),
            meta: None,
            openings: None,
            catalogue: Vec::new(),
            roots_cache: Default::default(),
            metrics: ApiMetrics::default(),
            clock: Arc::new(time::now_ms),
            origin: String::new(),
            secret: String::new(),
            opening_index: None,
            pages: None,
            proofs: None,
            people: None,
            places: Default::default(),
            provari: None,
            all_lines: AllLines::default(),
            look_nodes: 0,
            look_blocks: None,
            lease_batch: 1,
            prove_seconds: 0,
        }
    }

    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    /// Credentials of a form (`_auth`).
    pub fn auth(&self, username: &str, password: &str) -> Option<django::Account> {
        let t = Instant::now();
        let a = self.accounts.authenticate(username, password);
        self.metrics.auth.observe(t.elapsed().as_secs_f64());
        a
    }

    /// One writer input, waiting for its batch to be durable and visible.
    /// `Err` is the 503 answer (the worker retries a 5xx with the same nonce).
    pub fn write(&self, input: PipelineInput) -> Result<Ack<PipelineOutput>, Resp> {
        let t = Instant::now();
        let r = self.svc.submit_wait(input);
        self.metrics.writer_wait.observe(t.elapsed().as_secs_f64());
        r.map_err(|e| {
            eprintln!("av2-api: writer refused an input: {e}");
            Resp::json(503, &http::obj(vec![("error", av2_view::json::Json::str("server busy, retry"))])).with_header("Retry-After", "2")
        })
    }
}

/// Which family a path's latency is counted under.
fn family_of(path: &str) -> &'static str {
    let p = path.strip_prefix("/atomicdb/api/").unwrap_or(path);
    match p {
        "lease" => "lease",
        "heartbeat" => "heartbeat",
        "submit" => "submit",
        "release" => "release",
        _ if p.starts_with("solve/") => "solve",
        _ if p.starts_with("request") => "request",
        _ if p.starts_with("queue-") || p.starts_with("my-") => "queue",
        _ if site::is_site_door(path) => "site",
        _ => "read",
    }
}

/// Is this a path of the API (`/atomicdb/api/...`) or one of the site's
/// request doors (`site.rs`), which the same handler answers?
pub fn is_api_path(path: &str) -> bool {
    path.starts_with("/atomicdb/api/") || site::is_site_door(path)
}

/// Answer one request (blocking: auth, the writer).  `None` when no API URL
/// matches (the caller answers 404 or hands it to the website).
pub fn handle(st: &ApiState, req: &Req) -> Option<Resp> {
    let t = Instant::now();
    let resp = worker::route(st, req).or_else(|| public::route(st, req)).or_else(|| site::route(st, req))?;
    st.metrics.observe(family_of(&req.path), t.elapsed().as_secs_f64());
    Some(resp)
}

/// Turn a handler's answer into an HTTP response with the security headers.
fn into_response(resp: Resp) -> axum::response::Response {
    use axum::http::{HeaderName, HeaderValue, StatusCode};
    let mut r = axum::response::Response::new(axum::body::Body::from(resp.body));
    *r.status_mut() = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let h = r.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&resp.content_type) {
        h.insert(axum::http::header::CONTENT_TYPE, v);
    }
    for (k, v) in resp.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).chain(SECURITY_HEADERS) {
        if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            h.append(k, v);
        }
    }
    r
}

/// The largest request body read (nginx allows 2 GB; a SOLVE certificate is
/// at most 4 MiB, a submit's `lines` 512 KiB before form encoding).
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Read an axum request into a [`Req`].
pub async fn read_request(request: axum::extract::Request) -> Result<Req, Resp> {
    let remote =
        request.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|c| c.0.ip().to_string()).unwrap_or_default();
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES).await.map_err(|_| Resp {
        status: 413,
        content_type: "text/plain".into(),
        headers: Vec::new(),
        body: b"request body too large\n".to_vec(),
    })?;
    let query = parts
        .uri
        .query()
        .map(|q| form_urlencoded::parse(q.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
        .unwrap_or_default();
    let headers =
        parts.headers.iter().map(|(k, v)| (k.as_str().to_ascii_lowercase(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect();
    Ok(Req { method: parts.method.as_str().to_string(), path: parts.uri.path().to_string(), query, headers, body: bytes.to_vec(), remote })
}

/// Serve one request (the axum handler; also what the website's router
/// calls for `/atomicdb/api/...` when both run in one process).
pub async fn serve_request(state: Arc<ApiState>, request: axum::extract::Request) -> axum::response::Response {
    let req = match read_request(request).await {
        Ok(r) => r,
        Err(resp) => return into_response(resp),
    };
    let answer = tokio::task::spawn_blocking(move || handle(&state, &req).unwrap_or_else(Resp::not_found)).await;
    match answer {
        Ok(resp) => into_response(resp),
        Err(e) => {
            eprintln!("av2-api: handler panicked: {e}");
            into_response(Resp {
                status: 500,
                content_type: "text/html; charset=utf-8".into(),
                headers: Vec::new(),
                body: b"<h1>Server Error (500)</h1>".to_vec(),
            })
        }
    }
}

/// The API as an axum router (every path; unknown ones answer 404).
pub fn router(state: Arc<ApiState>) -> axum::Router {
    axum::Router::new().fallback(move |request: axum::extract::Request| {
        let state = state.clone();
        async move { serve_request(state, request).await }
    })
}

fn register_metrics(state: &Arc<ApiState>) {
    // Weak: the service keeps the closure, and the state keeps the service;
    // a strong reference made a cycle that never dropped the store.
    let m = Arc::downgrade(state);
    state.svc.add_metrics(Box::new(move || m.upgrade().map(|s| s.metrics.text()).unwrap_or_default()));
}

/// The API's router for another listener (the website's, same process):
/// mount it on `/atomicdb/api/{*rest}` without stripping the prefix.
pub fn shared_router(state: Arc<ApiState>) -> axum::Router {
    register_metrics(&state);
    router(state)
}

/// Serve the API on `addr` from a tokio runtime on its own thread, for the
/// life of the process.  Returns the bound address.
pub fn start(state: Arc<ApiState>, addr: &str, workers: usize) -> std::io::Result<std::net::SocketAddr> {
    let running = start_stoppable(state, addr, workers)?;
    let local = running.addr;
    // Never stopped: dropping the handle would stop the server.
    std::mem::forget(running);
    Ok(local)
}

/// A running API server; dropping it stops the server and joins its thread,
/// so the state (and the service and store it holds) is released.  Tests
/// use it to delete their store directory afterwards.
pub struct Running {
    pub addr: std::net::SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// [`start`] with a handle that stops the server when dropped.
pub fn start_stoppable(state: Arc<ApiState>, addr: &str, workers: usize) -> std::io::Result<Running> {
    let std_listener = std::net::TcpListener::bind(addr)?;
    std_listener.set_nonblocking(true)?;
    let local = std_listener.local_addr()?;
    register_metrics(&state);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::Builder::new().name("av2-api".into()).spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers.max(1))
            .max_blocking_threads(256)
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(std_listener).expect("listener");
            let app = router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
            let server = tokio::spawn(async move {
                if let Err(e) = axum::serve(listener, app).await {
                    eprintln!("av2-api: server stopped: {e}");
                }
            });
            let _ = stopped.await;
            server.abort();
        });
        // Drops the connections' tasks (and the state they hold).
        rt.shutdown_timeout(Duration::from_secs(5));
    })?;
    Ok(Running { addr: local, stop: Some(stop), thread: Some(thread) })
}
