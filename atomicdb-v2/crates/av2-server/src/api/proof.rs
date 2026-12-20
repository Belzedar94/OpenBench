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
//! Untrusted accounts run one check at a time and at most 20 an hour;
//! trusted and staff accounts two and 100.  A rejected proof costs its slot
//! like an accepted one.  The server also runs at most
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
use av2_prepare::provari_check::{Checker, MAX_PROOF_BYTES, PROVARI_VERSION, Sandbox, Verdict};
use av2_view::json::Json;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The account limits (spec "Doors"): checks at a time, uploads an hour.
pub const UNTRUSTED_LIMITS: (usize, usize) = (1, 20);
pub const TRUSTED_LIMITS: (usize, usize) = (2, 100);
const HOUR_MS: i64 = 3_600_000;
/// Checks the server runs at once, whoever asks (`AV2_PROVARI_SLOTS`).
pub const MAX_RUNNING: usize = 1;

#[derive(Default)]
struct Usage {
    running: usize,
    /// The admission times of the last hour.
    recent: VecDeque<i64>,
}

#[derive(Default)]
struct Book {
    running: usize,
    accounts: HashMap<String, Usage>,
}

/// The open door: the checker and the admission book.
pub struct ProvariDoor {
    pub checker: Checker,
    pub max_running: usize,
    book: Mutex<Book>,
}

/// A running check's place; freed when dropped.
pub struct Slot<'a> {
    door: &'a ProvariDoor,
    account: String,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut b = self.door.book.lock().unwrap_or_else(|e| e.into_inner());
        b.running = b.running.saturating_sub(1);
        if let Some(u) = b.accounts.get_mut(&self.account) {
            u.running = u.running.saturating_sub(1);
        }
    }
}

impl ProvariDoor {
    pub fn new(checker: Checker) -> ProvariDoor {
        ProvariDoor { checker, max_running: MAX_RUNNING, book: Mutex::new(Book::default()) }
    }

    /// The door from the deploy config, `None` (closed) unless
    /// `AV2_PROVARI=1`, the pinned binary matches `AV2_PROVARI_SHA256` and
    /// says the pinned version:
    ///
    /// - `AV2_PROVARI_BIN`: the binary;
    /// - `AV2_PROVARI_SHA256`: its pinned sha256;
    /// - `AV2_PROVARI_SANDBOX`: `namespaces` (the default on Linux) or `none`;
    /// - `AV2_PROVARI_SLOTS`: checks at once (default 1: the writer's memory is shared);
    /// - `AV2_PROVARI_WORK`: the scratch directory (default the temp dir).
    ///
    /// `tb_paths` / `tb_max_men` are the server's own tables (`--tb-paths`,
    /// `--tb-server-max-men`), for proofs whose lines end in them.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>, tb_paths: Option<&str>, tb_max_men: u32) -> Option<Arc<ProvariDoor>> {
        if get("AV2_PROVARI").as_deref().map(str::trim) != Some("1") {
            eprintln!("av2-server: provari proof uploads closed (AV2_PROVARI is not 1)");
            return None;
        }
        let closed = |why: String| {
            eprintln!("error: provari proof uploads stay closed: {why}");
            None
        };
        let Some(bin) = get("AV2_PROVARI_BIN").filter(|s| !s.trim().is_empty()) else { return closed("AV2_PROVARI_BIN is not set".into()) };
        let Some(sha) = get("AV2_PROVARI_SHA256") else { return closed("AV2_PROVARI_SHA256 is not set".into()) };
        let default_sandbox = if cfg!(target_os = "linux") { "namespaces" } else { "none" };
        let word = get("AV2_PROVARI_SANDBOX").unwrap_or_else(|| default_sandbox.into());
        let Some(sandbox) = Sandbox::parse(&word) else { return closed(format!("AV2_PROVARI_SANDBOX={word}: namespaces or none")) };
        let mut checker = match Checker::new(PathBuf::from(bin.trim()), &sha, sandbox) {
            Ok(c) => c,
            Err(e) => return closed(e),
        };
        if let Some(dir) = get("AV2_PROVARI_WORK").filter(|s| !s.trim().is_empty()) {
            checker.work_dir = PathBuf::from(dir.trim());
        }
        if let Some(paths) = tb_paths {
            checker.tablebases = paths.split(';').map(str::trim).filter(|p| !p.is_empty()).map(PathBuf::from).collect();
            checker.tb_max_men = tb_max_men;
        }
        let mut door = ProvariDoor::new(checker);
        if let Some(n) = get("AV2_PROVARI_SLOTS").and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| *n > 0) {
            door.max_running = n;
        }
        eprintln!(
            "av2-server: provari proof uploads open: provari {PROVARI_VERSION} sha256 {} sandbox {word}, {} checks at once",
            door.checker.sha256, door.max_running
        );
        Some(Arc::new(door))
    }

    /// A place for one check by `account`, or the refusal.  Admission is
    /// what an upload costs: the hour counts it whatever the verdict.
    pub fn admit(&self, account: &str, trusted: bool, now: i64) -> Result<Slot<'_>, Resp> {
        let (at_once, per_hour) = if trusted { TRUSTED_LIMITS } else { UNTRUSTED_LIMITS };
        let mut b = self.book.lock().unwrap_or_else(|e| e.into_inner());
        let u = b.accounts.entry(account.to_string()).or_default();
        while u.recent.front().is_some_and(|t| *t <= now - HOUR_MS) {
            u.recent.pop_front();
        }
        if u.running >= at_once {
            let s = if at_once == 1 { "" } else { "s" };
            return Err(too_many(&format!("you already have {at_once} proof check{s} running; wait for it to finish")));
        }
        if u.recent.len() >= per_hour {
            return Err(too_many(&format!("at most {per_hour} proof uploads an hour")));
        }
        if b.running >= self.max_running {
            return Err(
                Resp::json(503, &obj(vec![("error", Json::str("the proof checkers are busy, retry"))])).with_header("Retry-After", "30")
            );
        }
        b.running += 1;
        let u = b.accounts.get_mut(account).expect("entry made above");
        u.running += 1;
        u.recent.push_back(now);
        Ok(Slot { door: self, account: account.to_string() })
    }
}

fn too_many(reason: &str) -> Resp {
    Resp::json(429, &obj(vec![("status", Json::str("refused")), ("reason", Json::str(reason))])).with_header("Retry-After", "60")
}

fn rejected(key: &str, reason: &str) -> Resp {
    Resp::json(200, &obj(vec![("status", Json::str("rejected")), ("key", Json::str(key)), ("reason", Json::str(reason))]))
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
    let (Ok(new), Ok(moves)) = (av2_expand::NewPosition::from_fen(&fen), av2_landing::link::prepare_moves(&fen)) else {
        return Resp::error(400, "that FEN could not be read");
    };
    let trusted =
        user.is_staff || st.people.as_ref().is_some_and(|p| p.read().unwrap_or_else(|e| e.into_inner()).trusted.contains(&user.username));
    let now = st.now();
    let slot = match door.admit(&user.username, trusted, now) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let verdict = door.checker.check(blob, &new.fen);
    drop(slot);
    let key = new.key.to_hex();
    let accepted = matches!(verdict, Verdict::Accepted(_));
    let input = DoorProof {
        now,
        account: user.username.clone(),
        ip: req.client_ip(),
        new: new.clone(),
        moves,
        verdict: verdict.clone(),
        sha256: door.checker.sha256.clone(),
        blob: if accepted { blob.to_vec() } else { Vec::new() },
    };
    let ack = match st.write(PipelineInput::Api(Box::new(DoorInput::Proof(Box::new(input))))) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let PipelineOutput::Api(d) = ack.output else { return Resp::error(500, "unexpected writer output") };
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
