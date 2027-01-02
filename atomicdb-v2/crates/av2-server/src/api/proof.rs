//! `POST /atomicdb/api/proof` (docs/specs/provari-certificates.md, "Doors",
//! phase 1): a signed-in account uploads a provari proof (multipart file
//! `proof`, a `.pvr`) of a position (`fen`, or the `key` of a position the
//! tree has).  The proof is checked by the pinned provari on this request's
//! own thread, a preparer: never the writer, never a land thread
//! (`av2_prepare::provari_check`).  The writer then logs a rejection or
//! applies the accepted proof (`DoorInput::Proof`).
//!
//! The answer is `{"status": "accepted", "bound": N, ...}` (`bound` is the
//! `M<=N` in attacker moves, `null` for a tablebase-assisted proof) or
//! `{"status": "rejected", "reason": ...}`.
//!
//! Who may upload: any signed-in account (credentials in the form, as the
//! other API doors, or the site's session with Django's CSRF token).
//! Untrusted accounts run one check at a time and 10 minutes of checks an
//! hour; trusted and staff accounts two and 40 minutes ([`Limits`]).  The
//! proofs of an account's workers have places of their own.  A rejected proof
//! costs its time like an accepted one.  The server also runs at most
//! [`ProvariDoor::max_running`] checks at once (each may take 120 s and
//! 10 GB).
//!
//! The door is closed unless `AV2_PROVARI=1` (off by default) and the pinned
//! binary checks out ([`ProvariDoor::from_env`]): closed, the path answers 404.

use super::ApiState;
use super::http::{Req, Resp, obj};
use crate::door::{DoorInput, DoorOutput, DoorProof};
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_model::GraphRead;
use av2_prepare::provari_check::{Checker, MAX_PROOF_BYTES, PROVARI_VERSION, Sandbox, Verdict, parse_header};
use av2_view::json::Json;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The account limits (spec "Doors").  They bound the time the checker
/// works for one account, not the number of files: seaside_cliff's first 100
/// proofs took a second each at most, and used up a limit of 100 an hour that
/// was there for proofs of 120 s (23-Dec-2026).
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Checks at a time.
    pub at_once: usize,
    /// Checking time an hour.
    pub hour_ms: u64,
}
pub const UNTRUSTED_LIMITS: Limits = Limits { at_once: 1, hour_ms: 10 * 60_000 };
pub const TRUSTED_LIMITS: Limits = Limits { at_once: 2, hour_ms: 40 * 60_000 };
/// The proofs that the machines of a trusted account find, after a search or
/// from the list of shown wins (`--provari-only`): as many as they find, with a
/// place left for the others.  Until 1-Jan-2027 those after a search had the
/// 40 minutes of the account's uploads: with provari 0.12 one account used them
/// up in half an hour, and every proof after that was refused.
const WORKER_LIMITS: Limits = Limits { at_once: 2, hour_ms: u64::MAX };
/// The operator's files ([`admin_files`]) come one after the other, at the
/// pace of whoever sends them.
const OPERATOR_LIMITS: Limits = Limits { at_once: 1, hour_ms: u64::MAX };
/// How long the check of one of them may take, and of a file that a trusted
/// account uploads: nginx does not wait for it.  MoKy1978's proof of 42
/// million positions takes 500 s (30-Dec-2026).
const LONG_WALL: Duration = Duration::from_secs(1_800);
/// When the answer comes at the latest: nginx waits 300 s.  A check that is
/// not over goes on without the request.
const ANSWER_WITHIN: Duration = Duration::from_secs(270);
/// The most men of a proof's tables when they are ours: the header counts the
/// men of the biggest table that a line ends in.
const OWN_TABLES_MEN: u32 = 16;
/// The limits of a proof: those of who sends it.
fn limits_of(trusted: bool, worker: bool) -> Limits {
    match (trusted, worker) {
        (true, true) => WORKER_LIMITS,
        (true, false) => TRUSTED_LIMITS,
        (false, _) => UNTRUSTED_LIMITS,
    }
}
/// What a check costs at least: the upload has a price beyond its check (the
/// writer's part, the stored file), and this caps the number of uploads.
const MIN_COST_MS: u64 = 1_000;
const HOUR_MS: i64 = 3_600_000;
/// Checks the server runs at once, whoever asks (`AV2_PROVARI_SLOTS`).
pub const MAX_RUNNING: usize = 1;

#[derive(Default)]
struct Usage {
    running: usize,
    /// The checks of the last hour: when each was admitted, and its cost.
    recent: VecDeque<(i64, u64)>,
}

#[derive(Default)]
struct Book {
    running: usize,
    accounts: HashMap<String, Usage>,
}

impl Book {
    fn admit(&mut self, account: &str, limits: Limits, now: i64, max_running: usize) -> Result<(), Resp> {
        let Limits { at_once, hour_ms } = limits;
        let u = self.accounts.entry(account.to_string()).or_default();
        while u.recent.front().is_some_and(|(t, _)| *t <= now - HOUR_MS) {
            u.recent.pop_front();
        }
        if u.running >= at_once {
            let s = if at_once == 1 { "" } else { "s" };
            return Err(too_many(&format!("you already have {at_once} proof check{s} running; wait for it to finish")));
        }
        if u.recent.iter().map(|(_, cost)| cost).sum::<u64>() >= hour_ms {
            return Err(too_many(&format!("at most {} minutes of proof checks an hour; try again later", hour_ms / 60_000)));
        }
        if self.running >= max_running {
            return Err(
                Resp::json(503, &obj(vec![("error", Json::str("the proof checkers are busy, retry"))])).with_header("Retry-After", "30")
            );
        }
        self.running += 1;
        let u = self.accounts.get_mut(account).expect("entry made above");
        u.running += 1;
        Ok(())
    }

    /// Frees the place and charges the check to the hour it was admitted in.
    fn release(&mut self, account: &str, admitted: i64, took: Duration) {
        self.running = self.running.saturating_sub(1);
        if let Some(u) = self.accounts.get_mut(account) {
            u.running = u.running.saturating_sub(1);
            u.recent.push_back((admitted, (took.as_millis() as u64).max(MIN_COST_MS)));
        }
    }
}

/// The released provari of the deploy config (see [`ProvariDoor::from_env`]),
/// or why there is none.
pub fn released_checker(get: &dyn Fn(&str) -> Option<String>, tb_paths: Option<&str>, tb_max_men: u32) -> Result<Checker, String> {
    if get("AV2_PROVARI").as_deref().map(str::trim) != Some("1") {
        return Err("AV2_PROVARI is not 1".into());
    }
    let bin = get("AV2_PROVARI_BIN").filter(|s| !s.trim().is_empty()).ok_or("AV2_PROVARI_BIN is not set")?;
    let sha = get("AV2_PROVARI_SHA256").ok_or("AV2_PROVARI_SHA256 is not set")?;
    let default_sandbox = if cfg!(target_os = "linux") { "namespaces" } else { "none" };
    let word = get("AV2_PROVARI_SANDBOX").unwrap_or_else(|| default_sandbox.into());
    let sandbox = Sandbox::parse(&word).ok_or_else(|| format!("AV2_PROVARI_SANDBOX={word}: namespaces or none"))?;
    let mut checker = Checker::new(PathBuf::from(bin.trim()), &sha, sandbox)?;
    if let Some(dir) = get("AV2_PROVARI_WORK").filter(|s| !s.trim().is_empty()) {
        checker.work_dir = PathBuf::from(dir.trim());
    }
    if let Some(paths) = tb_paths {
        checker.tablebases = paths.split(';').map(str::trim).filter(|p| !p.is_empty()).map(PathBuf::from).collect();
        checker.tb_max_men = tb_max_men;
    }
    Ok(checker)
}

/// The open door: the checker and the admission book.
pub struct ProvariDoor {
    pub checker: Checker,
    /// The provari that also reads our own pawn tables, for the operator's
    /// proofs that end in them (jean_heibig, 31-Dec-2026).
    own: Option<Checker>,
    pub max_running: usize,
    book: Mutex<Book>,
}

/// A running check's place; freed when dropped.
pub struct Slot<'a> {
    door: &'a ProvariDoor,
    account: String,
    admitted: i64,
    started: Instant,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.door.book.lock().unwrap_or_else(|e| e.into_inner()).release(&self.account, self.admitted, self.started.elapsed());
    }
}

impl ProvariDoor {
    pub fn new(checker: Checker) -> ProvariDoor {
        ProvariDoor { checker, own: None, max_running: MAX_RUNNING, book: Mutex::new(Book::default()) }
    }

    /// The door from the deploy config, `None` (closed) unless
    /// `AV2_PROVARI=1`, the pinned binary matches `AV2_PROVARI_SHA256` and
    /// says the pinned version:
    ///
    /// - `AV2_PROVARI_BIN`: the binary;
    /// - `AV2_PROVARI_SHA256`: its pinned sha256;
    /// - `AV2_PROVARI_SANDBOX`: `namespaces` (the default on Linux) or `none`;
    /// - `AV2_PROVARI_SLOTS`: checks at once (default 1: the writer's memory is shared);
    /// - `AV2_PROVARI_WORK`: the scratch directory (default the temp dir);
    /// - `AV2_PROVARI_OWN_BIN`, `AV2_PROVARI_OWN_SHA256`, `AV2_PROVARI_OWN_TABLES`
    ///   (`;` between folders): the provari that reads our own pawn tables, and
    ///   the tables.  Unset or wrong: proofs that end in them are refused.
    ///
    /// `tb_paths` / `tb_max_men` are the server's own tables (`--tb-paths`,
    /// `--tb-server-max-men`), for proofs whose lines end in them.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>, tb_paths: Option<&str>, tb_max_men: u32) -> Option<Arc<ProvariDoor>> {
        if get("AV2_PROVARI").as_deref().map(str::trim) != Some("1") {
            eprintln!("av2-server: provari proof uploads closed (AV2_PROVARI is not 1)");
            return None;
        }
        let checker = match released_checker(get, tb_paths, tb_max_men) {
            Ok(c) => c,
            Err(why) => {
                eprintln!("error: provari proof uploads stay closed: {why}");
                return None;
            }
        };
        let sandbox = checker.sandbox;
        let mut door = ProvariDoor::new(checker);
        door.own = get("AV2_PROVARI_OWN_BIN").filter(|s| !s.trim().is_empty()).and_then(|bin| {
            let sha = get("AV2_PROVARI_OWN_SHA256").unwrap_or_default();
            let tables = get("AV2_PROVARI_OWN_TABLES").unwrap_or_default();
            let tables: Vec<PathBuf> = tables.split(';').map(str::trim).filter(|p| !p.is_empty()).map(PathBuf::from).collect();
            if tables.is_empty() {
                eprintln!("error: proofs that end in our own tables stay closed: AV2_PROVARI_OWN_TABLES is not set");
                return None;
            }
            match Checker::new(PathBuf::from(bin.trim()), &sha, sandbox) {
                Ok(c) => {
                    eprintln!("av2-server: proofs that end in our own tables: provari sha256 {}, {} folders", c.sha256, tables.len());
                    let like = &door.checker;
                    let (tablebases, work_dir) = (like.tablebases.clone(), like.work_dir.clone());
                    Some(Checker { own_tables: tables, tb_max_men: OWN_TABLES_MEN, tablebases, work_dir, ..c })
                }
                Err(e) => {
                    eprintln!("error: proofs that end in our own tables stay closed: {e}");
                    None
                }
            }
        });
        if let Some(n) = get("AV2_PROVARI_SLOTS").and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| *n > 0) {
            door.max_running = n;
        }
        eprintln!(
            "av2-server: provari proof uploads open: provari {PROVARI_VERSION} sha256 {} sandbox {sandbox:?}, {} checks at once",
            door.checker.sha256, door.max_running
        );
        Some(Arc::new(door))
    }

    /// Who checks this proof: the released provari, and the one with our own
    /// tables for a proof of the operator's that ends in bigger ones.
    fn checker_for(&self, account: &str, blob: &[u8]) -> &Checker {
        match &self.own {
            Some(own) if account == OPERATOR && parse_header(blob).is_ok_and(|h| h.tablebases > self.checker.tb_max_men) => own,
            _ => &self.checker,
        }
    }

    /// A place for one check by `account`, or the refusal.  The check's time
    /// is charged when the place is freed, whatever the verdict.
    pub fn admit(&self, account: &str, limits: Limits, now: i64) -> Result<Slot<'_>, Resp> {
        self.book.lock().unwrap_or_else(|e| e.into_inner()).admit(account, limits, now, self.max_running)?;
        Ok(Slot { door: self, account: account.to_string(), admitted: now, started: Instant::now() })
    }
}

fn too_many(reason: &str) -> Resp {
    Resp::json(429, &obj(vec![("status", Json::str("refused")), ("reason", Json::str(reason))])).with_header("Retry-After", "60")
}

fn rejected(key: &str, reason: &str) -> Resp {
    Resp::json(200, &obj(vec![("status", Json::str("rejected")), ("key", Json::str(key)), ("reason", Json::str(reason))]))
}

/// `GET /atomicdb/api/proof?key=` or `?fen=` (math_god, 25-Dec-2026): the
/// `.pvr` file of a position that an uploaded proof decides, byte for byte
/// as it was sent.  `upload=` names one of several (the page of proofs).
pub fn download(st: &ApiState, req: &Req) -> Resp {
    let key = match (req.query_get("key"), req.query_get("fen")) {
        (Some(k), _) if !k.trim().is_empty() => k.trim().to_string(),
        (_, Some(fen)) => match av2_chess::checked_fen(fen) {
            Ok(fen) => av2_model::Key::of_canonical_fen(&av2_chess::canonical_fen(&fen)).to_hex(),
            Err(e) => return Resp::error(400, &e.detail),
        },
        _ => return Resp::error(400, "send the position's key or fen"),
    };
    let Some(meta) = &st.meta else { return Resp::error(503, "the uploaded proofs are not available now") };
    let found = match req.query_get("upload") {
        Some(n) => n.parse().map_or(Ok(None), |n| meta.proof_upload(&key, n)),
        None => meta.accepted_proof(&key),
    };
    let event = match found {
        Ok(Some(e)) => e,
        Ok(None) => return Resp::error(404, "no uploaded proof for this position"),
        Err(e) => {
            eprintln!("av2-server: proof download: {e}");
            return Resp::error(503, "the uploaded proofs are not available now");
        }
    };
    let blob = event.payload.get("proof_blob").and_then(|b| b.as_u64()).map(av2_model::BlobRef);
    let Some(body) = blob.and_then(|b| st.reader.read(|g| g.blob(b))) else {
        return Resp::error(404, "the file of this proof is not stored");
    };
    Resp { status: 200, content_type: "application/octet-stream".into(), headers: Vec::new(), body }
        .with_header("Content-Disposition", format!("attachment; filename=\"atomicdb-{}.pvr\"", &key[..12]))
}

/// `POST /atomicdb/api/proof`.
pub fn upload(st: &ApiState, req: &Req) -> Resp {
    let Some(door) = st.provari.clone() else { return Resp::error(404, "proof uploads are not open") };
    if req.method != "POST" {
        return Resp::error(405, "POST only");
    }
    let f = req.form();
    let user = if !f.str("username").is_empty() || !f.str("password").is_empty() {
        match st.auth(f.str("username"), f.str("password")) {
            Some(u) => u,
            None => return Resp::error(403, "bad credentials"),
        }
    } else {
        if let Some(r) = super::site::csrf_check(st, req) {
            return r;
        }
        match super::site::session_user(st, req) {
            Some(u) => u,
            None => return Resp::error(403, "sign in to upload a proof"),
        }
    };
    let Some(blob) = f.file("proof").filter(|b| !b.is_empty()) else { return Resp::error(400, "no proof: send the .pvr file as proof") };
    if blob.len() > MAX_PROOF_BYTES {
        return Resp::error(413, &format!("the proof is larger than {MAX_PROOF_BYTES} bytes"));
    }
    let fen = if !f.str("key").is_empty() {
        let key = f.str("key").trim();
        match st.reader.read(|g| super::public::by_key(g, key).and_then(|id| g.fen(id))) {
            Some(fen) => fen,
            None => return Resp::error(404, "no position with that key: send its fen"),
        }
    } else {
        match av2_chess::checked_fen(f.str("fen")) {
            Ok(fen) => fen,
            Err(e) => return Resp::error(400, &e.detail),
        }
    };
    let trusted = st.trusts(&user);
    let worker = f.get("worker") == Some("1");
    let list = trusted && worker && f.get("list") == Some("1");
    let limits = limits_of(trusted, worker);
    let from = |account| Sender { account, worker, list, limits, ip: req.client_ip(), now: st.now(), wall: door.checker.limits.wall };
    if !trusted || worker {
        return check_and_apply(&door, &|i| st.write(i).map(|a| a.output), from(&user.username), &fen, blob);
    }
    // The proofs people work on for hours may take longer than a request
    // (MoKy1978's second one, 31-Dec-2026).
    let key = av2_model::Key::of_canonical_fen(&av2_chess::canonical_fen(&fen)).to_hex();
    let Sender { ip, now, .. } = from("");
    let (door, svc, blob, account) = (door.clone(), st.svc.clone(), blob.to_vec(), user.username.clone());
    answer_within(ANSWER_WITHIN, &key, move || {
        let from = Sender { account: &account, worker: false, list: false, limits, ip, now, wall: LONG_WALL };
        check_and_apply(&door, &|i| submit(&svc, i), from, &fen, &blob)
    })
}

/// The writer's answer to a proof whose request may be gone.
fn submit(svc: &super::Svc, i: PipelineInput) -> Result<PipelineOutput, Resp> {
    svc.submit_wait(i).map(|a| a.output).map_err(|e| Resp::error(503, &format!("writer refused the proof: {e}")))
}

/// The answer of `check`, or after `limit` that it goes on.
fn answer_within(limit: Duration, key: &str, check: impl FnOnce() -> Resp + Send + 'static) -> Resp {
    use std::sync::mpsc::{RecvTimeoutError, channel};
    let (tx, rx) = channel();
    let started = std::thread::Builder::new().name("av2-proof".into()).spawn(move || {
        // Nobody listens any more after `limit`.
        let _ = tx.send(check());
    });
    match started.map(|_| rx.recv_timeout(limit)) {
        Ok(Ok(r)) => r,
        Ok(Err(RecvTimeoutError::Timeout)) => {
            let reason =
                "this proof takes longer to check: the check goes on, for 30 minutes at most, and the position closes when it is over";
            Resp::json(202, &obj(vec![("status", Json::str("checking")), ("key", Json::str(key)), ("reason", Json::str(reason))]))
        }
        Ok(Err(RecvTimeoutError::Disconnected)) | Err(_) => Resp::error(500, "the check of the proof ended without an answer"),
    }
}

/// Who sends a proof, and when.
struct Sender<'a> {
    account: &'a str,
    /// One of the account's workers, after a search (`AV2_WORKER_PROVARI`).
    worker: bool,
    /// A worker that runs provari and nothing else.
    list: bool,
    limits: Limits,
    ip: String,
    now: i64,
    /// How long the check may take.
    wall: Duration,
}

impl Sender<'_> {
    /// Whose places and hour the check takes: what an account's machines send
    /// leaves those of its own uploads alone.
    fn book(&self) -> String {
        match (self.worker, self.list) {
            (_, true) => format!("{} (list)", self.account),
            (true, _) => format!("{} (workers)", self.account),
            _ => self.account.to_string(),
        }
    }
}

/// Checks a proof of `fen` and hands the verdict to the writer: the same for
/// an upload and for the operator's files ([`admin_files`]).
fn check_and_apply(
    door: &ProvariDoor,
    write: &dyn Fn(PipelineInput) -> Result<PipelineOutput, Resp>,
    from: Sender,
    fen: &str,
    blob: &[u8],
) -> Resp {
    let (Ok(new), Ok(moves)) = (av2_expand::NewPosition::from_fen(fen), av2_landing::link::prepare_moves(fen)) else {
        return Resp::error(400, "that FEN could not be read");
    };
    let now = from.now;
    // The operator's proofs and the workers' may come by the ten thousand, a
    // fraction of a second each, and are sent again: an upload waits for its
    // turn between them.  So does a machine that only makes proofs, whose
    // places are its own: its other searches keep theirs.
    let mut waits = if from.worker && !from.list || from.account == OPERATOR { 0 } else { 50 };
    let book = from.book();
    let slot = loop {
        match door.admit(&book, from.limits, now) {
            Ok(s) => break s,
            Err(r) if (r.status == 503 || from.list) && waits > 0 => waits -= 1,
            Err(r) => return r,
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let checker = door.checker_for(from.account, blob);
    let verdict = checker.check_within(blob, &new.fen, from.wall);
    drop(slot);
    let key = new.key.to_hex();
    let accepted = matches!(verdict, Verdict::Accepted(_));
    let input = DoorProof {
        now,
        account: from.account.to_string(),
        worker: from.worker,
        ip: from.ip,
        new: new.clone(),
        moves,
        verdict: verdict.clone(),
        sha256: checker.sha256.clone(),
        blob: if accepted { blob.to_vec() } else { Vec::new() },
    };
    let output = match write(PipelineInput::Api(Box::new(DoorInput::Proof(Box::new(input))))) {
        Ok(o) => o,
        Err(r) => return r,
    };
    let PipelineOutput::Api(d) = output else { return Resp::error(500, "unexpected writer output") };
    let DoorOutput::Proof(out) = *d else { return Resp::error(500, "unexpected writer output") };
    let report = match (&verdict, &out.summary.rejected) {
        (_, Some(reason)) => return rejected(&key, reason),
        (Verdict::Rejected(reason), None) => return rejected(&key, reason),
        (Verdict::Accepted(r), None) => r,
    };
    let s = &out.summary;
    let outcome = if s.closed {
        "closed"
    } else if s.improved {
        "improved"
    } else {
        "unchanged"
    };
    let opt = |v: Option<i64>| v.map(Json::Int).unwrap_or(Json::Null);
    Resp::json(
        200,
        &obj(vec![
            ("status", Json::str("accepted")),
            ("key", Json::str(key)),
            ("fen", Json::str(new.fen)),
            ("seeded", Json::Bool(out.seeded)),
            ("outcome", Json::str(outcome)),
            ("attacker", Json::str(if report.attacker_white { "white" } else { "black" })),
            ("bound", opt(report.bound().map(i64::from))),
            ("tablebases", Json::Int(report.tablebases as i64)),
            ("mate_in", opt(s.mate_in.map(i64::from))),
            ("provari", Json::str(format!("{} {}", report.version, report.commit))),
        ]),
    )
}

/// The name on the proofs page for the operator's files.
pub use av2_closure::provari::OPERATOR;

/// `POST /admin/proof-file?file=NAME` (belzedar_, 26-Dec-2026; loopback peers
/// only): the operator's proof files, for wins the tree holds with a bad
/// reason.  Reads `NAME.pvr` and its position `NAME.fen` in `dir`; from there
/// it is an upload like any other: the same check, the same rules.
pub fn admin_files(
    door: &ProvariDoor,
    svc: &super::Svc,
    dir: &std::path::Path,
    query: &str,
    now: i64,
) -> Result<serde_json::Value, (u16, String)> {
    let name = query.strip_prefix("file=").unwrap_or("");
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err((400, "file=NAME, in letters, digits, - and _".into()));
    }
    let read = |ext: &str| {
        let path = dir.join(format!("{name}.{ext}"));
        std::fs::read(&path).map_err(|e| (404, format!("{}: {e}", path.display())))
    };
    let (blob, fen) = (read("pvr")?, read("fen")?);
    if blob.is_empty() || blob.len() > MAX_PROOF_BYTES {
        return Err((400, format!("the proof is empty or larger than {MAX_PROOF_BYTES} bytes")));
    }
    let fen = av2_chess::checked_fen(String::from_utf8_lossy(&fen).trim()).map_err(|e| (400, e.detail.to_string()))?;
    let from = Sender { account: OPERATOR, worker: false, list: false, limits: OPERATOR_LIMITS, ip: String::new(), now, wall: LONG_WALL };
    let r = check_and_apply(door, &|i| submit(svc, i), from, &fen, &blob);
    let body = serde_json::from_slice(&r.body).unwrap_or_else(|_| String::from_utf8_lossy(&r.body).into());
    if r.status == 200 { Ok(body) } else { Err((r.status, body.to_string())) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many checks of `took` each, one after the other, an account gets
    /// before the first refusal.
    fn room(limits: Limits, took: Duration) -> usize {
        let mut b = Book::default();
        (0..10_000).take_while(|i| b.admit("eve", limits, *i, 1).map(|()| b.release("eve", *i, took)).is_ok()).count()
    }

    /// seaside_cliff, 23-Dec-2026: small proofs are cheap, long ones are not.
    #[test]
    fn the_hour_counts_checking_time() {
        assert_eq!(room(UNTRUSTED_LIMITS, Duration::from_millis(50)), 600, "a small proof costs a second");
        assert_eq!(room(TRUSTED_LIMITS, Duration::from_millis(50)), 2_400);
        assert_eq!(room(UNTRUSTED_LIMITS, Duration::from_secs(120)), 5);
        assert_eq!(room(TRUSTED_LIMITS, Duration::from_secs(120)), 20);
        assert_eq!(room(OPERATOR_LIMITS, Duration::from_secs(120)), 10_000, "its own pace");
    }

    /// 1-Jan-2027: one account's workers found 40 minutes of proofs in half an
    /// hour, and the door refused the rest, and its uploads with them.
    #[test]
    fn the_workers_of_a_trusted_account_send_as_many_as_they_find() {
        let second = Duration::from_secs(1);
        assert_eq!(room(limits_of(true, true), second), 10_000);
        assert_eq!(room(limits_of(true, false), second), 2_400, "the files of a person");
        assert_eq!(room(limits_of(false, true), second), 600, "anyone can say that they are a worker");
        let from = |worker, list| Sender { account: "eve", worker, list, limits: WORKER_LIMITS, ip: String::new(), now: 0, wall: second };
        let books = [from(false, false), from(true, false), from(true, true)].map(|s| s.book());
        assert_eq!(books, ["eve", "eve (workers)", "eve (list)"]);
        let mut b = Book::default();
        for _ in 0..2 {
            b.admit(&books[1], WORKER_LIMITS, 0, 3).unwrap();
        }
        assert_eq!(b.admit(&books[1], WORKER_LIMITS, 0, 3).unwrap_err().status, 429, "two at a time");
        b.admit(&books[0], TRUSTED_LIMITS, 0, 3).unwrap();
    }

    /// MoKy1978, 31-Dec-2026: a check may take longer than nginx waits.
    #[test]
    fn a_long_check_goes_on_without_the_request() {
        let ms = Duration::from_millis;
        let quick = answer_within(ms(60_000), "k", || Resp::error(400, "read"));
        assert_eq!(quick.status, 400);
        let (tx, rx) = std::sync::mpsc::channel();
        let slow = answer_within(ms(20), "k", move || {
            std::thread::sleep(ms(200));
            tx.send("over").unwrap();
            Resp::error(400, "nobody reads this")
        });
        assert_eq!(slow.status, 202);
        let said: serde_json::Value = serde_json::from_slice(&slow.body).unwrap();
        assert_eq!((said["status"].as_str(), said["key"].as_str()), (Some("checking"), Some("k")));
        assert_eq!(rx.recv_timeout(ms(60_000)), Ok("over"));
        assert_eq!(answer_within(ms(60_000), "k", || panic!("a check that breaks")).status, 500);
    }

    /// jean_heibig, 31-Dec-2026: the operator's proofs may end in our tables.
    #[test]
    fn only_the_operator_s_bigger_tables_go_to_the_other_checker() {
        let checker = |sha: &str, tb_max_men| Checker {
            bin: PathBuf::new(),
            sha256: sha.into(),
            sandbox: Sandbox::None,
            limits: Default::default(),
            tablebases: Vec::new(),
            tb_max_men,
            own_tables: Vec::new(),
            work_dir: PathBuf::new(),
        };
        let mut door = ProvariDoor::new(checker("released", 6));
        let proof = |men: u32| {
            format!(r#"{{"provari":3,"variant":"atomic","root":"x","attacker":"white","tablebases":{men},"moves":5,"positions":9}}"#) + "\n"
        };
        let who = |door: &ProvariDoor, account: &str, men| door.checker_for(account, proof(men).as_bytes()).sha256.clone();
        assert_eq!(who(&door, OPERATOR, 8), "released", "no such provari in the config");
        door.own = Some(checker("ours", OWN_TABLES_MEN));
        assert_eq!([6, 7, 8].map(|men| who(&door, OPERATOR, men)), ["released", "ours", "ours"]);
        assert_eq!(who(&door, "bob", 8), "released");
        assert_eq!(door.checker_for(OPERATOR, b"no header").sha256, "released");
    }

    #[test]
    fn a_used_up_hour_comes_back_and_is_one_account_s() {
        let mut b = Book::default();
        for _ in 0..5 {
            b.admit("eve", UNTRUSTED_LIMITS, 0, 1).unwrap();
            b.release("eve", 0, Duration::from_secs(120));
        }
        assert_eq!(b.admit("eve", UNTRUSTED_LIMITS, 1, 1).unwrap_err().status, 429);
        b.admit("bob", UNTRUSTED_LIMITS, 1, 1).unwrap();
        assert_eq!(b.admit("bob", UNTRUSTED_LIMITS, 1, 1).unwrap_err().status, 429, "one at a time");
        assert_eq!(b.admit("amy", UNTRUSTED_LIMITS, 1, 1).unwrap_err().status, 503, "the server's own places");
        b.release("bob", 1, Duration::ZERO);
        b.admit("eve", UNTRUSTED_LIMITS, HOUR_MS, 1).unwrap();
    }
}
