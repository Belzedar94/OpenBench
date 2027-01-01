//! The website's request doors, ported from v1's session views: the buttons
//! of the explorer (`request/`, `request-unexplored/`, `request-moves/`,
//! `pv-verify/`), following a move (`goto/`), the position box (`fen/`) and
//! the three jumps of the explorer (`backed-source/`, `proven-line-end/`,
//! `borrowed-source/`).  Same URLs, same CSRF and session rules, same
//! answers, redirects and sentences as `atomicdb/views.py`.
//!
//! What v1 checks before its transaction is checked here (method, CSRF, the
//! session, the key, the budget, the line); what it does inside is one writer
//! step (`site_door.rs`).  None of these views is `csrf_exempt`: an unsafe
//! method without Django's token gets Django's 403 before the view runs, and
//! the session cookie names the account (never a form field).

use super::ApiState;
use super::django::Account;
use super::http::{Req, Resp, obj};
use super::public::{by_key, may_choose};
use super::pyfmt::human;
use crate::door::{DoorInput, DoorOutput, PreparedMove};
use crate::maintenance::MaintInput;
use crate::maintenance::proof_positions::{Part, Rows, seen_row};
use crate::pipeline::{PipelineInput, PipelineOutput};
use crate::site_door::{JUMP_INCOMPLETE, JUMP_REPETITION, JumpOut, ReadOnly, SiteMoves, SiteProvenLine, SiteRequest, SiteSeed};
use crate::site_door::{SiteUnexplored, SiteVerify, walk_proven_line};
use av2_model::key::Key;
use av2_model::{BlobRef, GraphRead, PosId, Status};
use av2_queue::consts::{QUEUE_FULL_RETRY_AFTER_SECONDS, SUBTREE_REQUEST_NODES, SUBTREE_SEARCH_NODES};
use av2_queue::line_sweep::Goal;
use av2_queue::{QueueState, RequestReq};
use av2_view::json::Json;
use av2_view::lineage::{PLAY_ROUTE_MAX_CHARS, PLAY_ROUTE_MAX_PLIES};
use std::collections::HashMap;
use std::sync::Arc;

/// `views.MULTI_REQUEST_CAP`.
pub const MULTI_REQUEST_CAP: usize = 64;
/// `views.OPENING_QUERY_MAX_CHARS`, `OPENING_RESULTS_MAX`.
pub const OPENING_QUERY_MAX_CHARS: usize = 80;
pub const OPENING_RESULTS_MAX: usize = 40;
/// The most guesses at a misspelt name.
const OPENING_GUESSES_MAX: usize = 10;
/// The openings the top bar's search lists under the box.
const OPENING_SUGGESTIONS_MAX: usize = 8;
/// `views.PGN_MAX_CHARS`, `PGN_MAX_PLIES`.
pub const PGN_MAX_CHARS: usize = 20_000;
pub const PGN_MAX_PLIES: usize = 300;
/// `views.OPENING_ANCHOR_SALT`, `OPENING_ANCHOR_MAX_CHARS`, the board's prefix.
pub const OPENING_ANCHOR_SALT: &str = "atomicdb.explorer.opening-anchor.v1";
pub const OPENING_ANCHOR_MAX_CHARS: usize = 1024;
pub const OPENING_ANCHOR_PLAY_PREFIX: &str = "signed-opening.";
/// `views.PLAY_ROUTE_TOO_LONG`.
pub const PLAY_ROUTE_TOO_LONG: &str = "move path is too long: a link carries at most 150 plies. Open the position without ?play= instead";

/// The paths of the site doors (under `/atomicdb/`), for the listener that
/// routes them here.
pub const DOOR_PREFIXES: [&str; 11] = [
    "request",
    "request-unexplored",
    "request-moves",
    "pv-verify",
    "goto",
    "fen",
    "backed-source",
    "proven-line-end",
    "borrowed-source",
    "line-replies",
    "line-sweep",
];

/// Is this one of the site doors' paths?
pub fn is_site_door(path: &str) -> bool {
    let Some(p) = path.strip_prefix("/atomicdb/") else { return false };
    let door = p.split('/').next().unwrap_or("");
    DOOR_PREFIXES.contains(&door)
}

/// `<str:...>` segments of `rest` (each non-empty, no slash), ending in `/`.
fn segments(rest: &str, n: usize) -> Option<Vec<&str>> {
    let inner = rest.strip_suffix('/')?;
    let parts: Vec<&str> = inner.split('/').collect();
    (parts.len() == n && parts.iter().all(|s| !s.is_empty())).then_some(parts)
}

/// The site doors by path, `None` for any other path.
pub fn route(st: &ApiState, req: &Req) -> Option<Resp> {
    let p = req.path.strip_prefix("/atomicdb/")?;
    if p == "fen/" {
        if req.method == "GET"
            && let Some(q) = req.query_get("q")
        {
            return Some(opening_suggestions(st, q));
        }
        return Some(csrf_check(st, req).unwrap_or_else(|| fen_jump(st, req)));
    }
    let (door, rest) = p.split_once('/')?;
    let one = || segments(rest, 1).map(|s| s[0].to_string());
    let two = || segments(rest, 2).map(|s| (s[0].to_string(), s[1].to_string()));
    let answer = match door {
        "request" => {
            let key = one()?;
            csrf_check(st, req).unwrap_or_else(|| request(st, req, &key))
        }
        "request-unexplored" => {
            let key = one()?;
            csrf_check(st, req).unwrap_or_else(|| request_unexplored(st, req, &key))
        }
        "request-moves" => {
            let key = one()?;
            csrf_check(st, req).unwrap_or_else(|| request_moves(st, req, &key))
        }
        "pv-verify" => {
            let key = one()?;
            csrf_check(st, req).unwrap_or_else(|| pv_verify(st, req, &key))
        }
        "goto" => {
            let (key, uci) = two()?;
            csrf_check(st, req).unwrap_or_else(|| goto(st, req, &key, &uci))
        }
        "backed-source" => {
            let key = one()?;
            csrf_check(st, req).unwrap_or_else(|| backed_source(st, req, &key))
        }
        "proven-line-end" => {
            let key = one()?;
            csrf_check(st, req).unwrap_or_else(|| proven_line_end(st, req, &key))
        }
        "line-sweep" => {
            let key = one()?;
            csrf_check(st, req).unwrap_or_else(|| line_sweep(st, req, &key))
        }
        "worker-stop" => {
            if !rest.is_empty() {
                return None;
            }
            csrf_check(st, req).unwrap_or_else(|| worker_stop(st, req))
        }
        "line-replies" => {
            let key = one()?;
            csrf_check(st, req).unwrap_or_else(|| line_replies(st, req, &key))
        }
        "borrowed-source" => {
            let (key, uci) = two()?;
            csrf_check(st, req).unwrap_or_else(|| borrowed_source(st, req, &key, &uci))
        }
        _ => return None,
    };
    Some(answer)
}

// ------------------------------------------------------------ Django's gates

/// Django's `CsrfViewMiddleware` (4.2) for a view that is not exempt: a safe
/// method passes; an unsafe one needs the `csrftoken` cookie's secret in the
/// form's `csrfmiddlewaretoken` or the `X-CSRFToken` header (masked or not)
/// and, over HTTPS, a request from this site (`Origin`, else `Referer`).
pub(super) fn csrf_check(st: &ApiState, req: &Req) -> Option<Resp> {
    if matches!(req.method.as_str(), "GET" | "HEAD" | "OPTIONS" | "TRACE") {
        return None;
    }
    let form = req.form();
    let token = form.get("csrfmiddlewaretoken").map(str::to_string).or_else(|| req.header("x-csrftoken").map(str::to_string));
    let site = if st.origin.is_empty() {
        let scheme = req.header("x-forwarded-proto").unwrap_or("http");
        format!("{scheme}://{}", req.header("host").unwrap_or(""))
    } else {
        st.origin.clone()
    };
    if csrf_ok(req.cookie("csrftoken"), token.as_deref(), req.header("origin"), req.header("referer"), &site) {
        None
    } else {
        Some(Resp::csrf_failure())
    }
}

/// The token check itself (av2-web's `write::csrf_ok`, the same rules).
pub fn csrf_ok(cookie: Option<&str>, token: Option<&str>, origin: Option<&str>, referer: Option<&str>, site: &str) -> bool {
    let same_site = match (origin, referer) {
        (Some(o), _) => o.trim_end_matches('/') == site.trim_end_matches('/'),
        (None, Some(r)) => r == site || r.starts_with(&format!("{}/", site.trim_end_matches('/'))),
        (None, None) => !site.starts_with("https://"),
    };
    if !same_site {
        return false;
    }
    match (cookie.and_then(unmask), token.and_then(unmask)) {
        (Some(a), Some(b)) => a.len() == 32 && a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0,
        _ => false,
    }
}

const CSRF_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// Django `_unmask_cipher_token`.
fn unmask(t: &str) -> Option<String> {
    let pos = |c: u8| CSRF_CHARS.iter().position(|&x| x == c);
    match t.len() {
        32 if t.bytes().all(|c| pos(c).is_some()) => Some(t.to_string()),
        64 => {
            let (mask, cipher) = t.as_bytes().split_at(32);
            let mut out = String::with_capacity(32);
            for (m, c) in mask.iter().zip(cipher) {
                let (m, c) = (pos(*m)?, pos(*c)?);
                out.push(CSRF_CHARS[(c + 62 - m) % 62] as char);
            }
            Some(out)
        }
        _ => None,
    }
}

/// `request.user` from the session cookie.
pub(super) fn session_user(st: &ApiState, req: &Req) -> Option<Account> {
    req.cookie("sessionid").and_then(|s| st.sessions.user(s))
}

fn json(status: u16, pairs: Vec<(&str, Json)>) -> Resp {
    Resp::json(status, &obj(pairs))
}

fn status_only(status: u16, word: &str) -> Resp {
    json(status, vec![("status", Json::str(word))])
}

/// `_queue_full_response`: the refusal (the receipt was written by the writer).
fn queue_full() -> Resp {
    status_only(429, "queue-full-account").with_header("Retry-After", QUEUE_FULL_RETRY_AFTER_SECONDS.to_string())
}

/// The busy answer of v1's request doors (`OperationalError` on a locked
/// database): nothing was written, the browser may retry.
fn busy() -> Resp {
    status_only(503, "busy").with_header("Retry-After", "2")
}

/// Django's `redirect(url)`.
pub fn redirect(to: &str) -> Resp {
    Resp { status: 302, content_type: "text/html; charset=utf-8".into(), headers: vec![("Location".into(), to.into())], body: Vec::new() }
}

fn no_store(r: Resp) -> Resp {
    r.with_header("Cache-Control", "no-store")
}

/// One door input on the writer, waiting for its commit.
fn door(st: &ApiState, input: DoorInput) -> Result<DoorOutput, Resp> {
    let ack = st.write(PipelineInput::Api(Box::new(input))).map_err(|_| busy())?;
    match ack.output {
        PipelineOutput::Api(d) => Ok(*d),
        other => {
            eprintln!("av2-api: unexpected writer output {other:?}");
            Err(Resp::error(500, "unexpected writer output"))
        }
    }
}

/// The position of a key and its FEN and status.
fn position(st: &ApiState, key: &str) -> Option<(PosId, String, Status)> {
    st.reader.read(|g| {
        let id = by_key(g, key)?;
        Some((id, g.fen(id).unwrap_or_default(), g.core(id).status()))
    })
}

/// A user's request door stays open on an unmeasured win (owner, 1-Dec):
/// `already-solved` only for a closed position that has its distance.
fn solved_for_requests(st: &ApiState, pos: PosId, status: Status) -> bool {
    status != Status::Unknown && !st.reader.read(|g| g.core(pos).user_servable())
}

// ------------------------------------------------------------ routes (`?play=`)

/// Why `_validated_play_route` refused a route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayRouteError {
    /// `PlayRouteError` (400) or `PlayRouteConflict` (409), with the text.
    Refused(u16, String),
    /// `PlayRouteLoop`: the key before the crossing and the moves up to it.
    Loop { end_key: String, ucis: Vec<String> },
}

/// A validated route: its moves and the key of every prefix (start first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayRoute {
    pub ucis: Vec<String>,
    pub keys: Vec<String>,
}

/// `views._validated_play_route(raw, target_key)`: `Ok(None)` without a
/// route, the route when it replays from the start position under the
/// Atomic rules, every prefix in the tree, ending on `target`.
pub fn validated_play_route(g: &dyn GraphRead, raw: Option<&str>, target: &str) -> Result<Option<PlayRoute>, PlayRouteError> {
    let Some(raw) = raw else { return Ok(None) };
    let refused = |s: u16, t: &str| PlayRouteError::Refused(s, t.to_string());
    if raw.len() > PLAY_ROUTE_MAX_CHARS {
        return Err(refused(400, PLAY_ROUTE_TOO_LONG));
    }
    let ucis: Vec<String> = if raw.is_empty() { Vec::new() } else { raw.split(',').map(str::to_string).collect() };
    if ucis.len() > PLAY_ROUTE_MAX_PLIES {
        return Err(refused(400, PLAY_ROUTE_TOO_LONG));
    }
    for (i, uci) in ucis.iter().enumerate() {
        if !is_play_uci(uci) {
            return Err(refused(400, &format!("move path contains an invalid UCI token at ply {}", i + 1)));
        }
    }
    let mut fen = av2_chess::start_fen();
    let mut keys = vec![av2_chess::key_of(&fen).to_hex()];
    for (index, uci) in ucis.iter().enumerate() {
        if !av2_chess::legal_moves(&fen).map(|l| l.iter().any(|m| m == uci)).unwrap_or(false) {
            return Err(refused(400, "move path contains an illegal Atomic move"));
        }
        fen = av2_chess::apply_move(&fen, uci).map_err(|_| refused(400, "move path could not be replayed under Atomic rules"))?;
        let child = av2_chess::key_of(&fen).to_hex();
        if keys.contains(&child) {
            return Err(PlayRouteError::Loop { end_key: keys[index].clone(), ucis: ucis[..index].to_vec() });
        }
        keys.push(child);
    }
    if keys.last().map(String::as_str) != Some(target) {
        return Err(refused(409, "move path does not reach the requested position"));
    }
    let present = |k: &str| Key::from_hex(k).ok().and_then(|k| g.lookup(&k.fingerprint())).is_some();
    if !keys.iter().all(|k| present(k)) {
        return Err(refused(409, "move path is not fully materialized in AtomicDB"));
    }
    Ok(Some(PlayRoute { ucis, keys }))
}

/// `views.PLAY_UCI_RE`.
fn is_play_uci(u: &str) -> bool {
    let b = u.as_bytes();
    (b.len() == 4 || b.len() == 5)
        && (b'a'..=b'h').contains(&b[0])
        && (b'1'..=b'8').contains(&b[1])
        && (b'a'..=b'h').contains(&b[2])
        && (b'1'..=b'8').contains(&b[3])
        && (b.len() == 4 || b"qrbn".contains(&b[4]))
}

/// `_validated_route_for(raw, key)`: the route as sent when it validates,
/// else `""` (a broken route never fails a request).
fn validated_route_for(st: &ApiState, raw: Option<&str>, key: &str) -> String {
    let raw = raw.unwrap_or("").trim();
    if raw.is_empty() {
        return String::new();
    }
    match st.reader.read(|g| validated_play_route(g, Some(raw), key)) {
        Ok(Some(_)) => raw.to_string(),
        _ => String::new(),
    }
}

/// `_canonical_route(pos)`: the replayable route of the canonical line when
/// it reaches the start position (with its prefix keys), else `None`.
fn canonical_route(g: &dyn GraphRead, id: PosId) -> Option<PlayRoute> {
    let l = av2_view::lineage::best_line_to_root(g, id, av2_view::lineage::EXPLORER_LINE_PLIES)?;
    if !l.from_root() {
        return None;
    }
    Some(PlayRoute { ucis: l.ucis(), keys: l.line_keys().iter().map(|k| k.to_string()).collect() })
}

/// `quote(s, safe='')`.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `_explore_url(key, ucis, opening_anchor)`.
pub fn explore_url(key: &str, ucis: Option<&[String]>, anchor: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(u) = ucis.filter(|u| !u.is_empty()) {
        parts.push(format!("play={}", u.join(",")));
    }
    if let Some(a) = anchor.filter(|a| !a.is_empty()) {
        parts.push(format!("opening={}", quote(a)));
    }
    let query = if parts.is_empty() { String::new() } else { format!("?{}", parts.join("&")) };
    format!("/atomicdb/explore/{key}/{query}")
}

/// `_jump_landing_url(key, ucis, outcome)`.
pub fn jump_landing_url(key: &str, ucis: Option<&[String]>, outcome: &str) -> String {
    let mut url = explore_url(key, ucis, None);
    let param = match outcome {
        JUMP_REPETITION => Some("repetition"),
        JUMP_INCOMPLETE => Some("incomplete"),
        _ => None,
    };
    if let Some(p) = param {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(p);
        url.push_str("=1");
    }
    url
}

// ------------------------------------------------------------ request/<key>/

/// `_expected_budget(raw)`: a rung of the ladder, or `None`.
fn expected_budget(raw: Option<&str>) -> Option<u64> {
    let v = av2_queue::protocol::py_int(raw?.trim())?;
    let v = u64::try_from(v).ok()?;
    av2_queue::budget::request_sizes().contains(&v).then_some(v)
}

/// `depth.SUBTREE_SEARCH_LABEL` (`short_nodes(SUBTREE_SEARCH_NODES)`).
fn short_nodes(n: u64) -> String {
    for (size, suffix) in [(1_000_000_000u64, "B"), (1_000_000, "M")] {
        if n >= size && n.is_multiple_of(size) {
            return format!("{}{suffix}", n / size);
        }
    }
    human(n)
}

/// `_human_plies(n)`.
fn human_plies(n: u64) -> String {
    if n == 1 { "1 ply".into() } else { format!("{n} plies") }
}

/// `_subtree_message(detail)`.
pub fn subtree_message(detail: &serde_json::Map<String, serde_json::Value>) -> String {
    let size = short_nodes(SUBTREE_SEARCH_NODES);
    let n = |k: &str| detail.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
    let (queued, waiting) = (n("searches_queued"), n("searches_waiting"));
    let es = |c: u64| if c == 1 { "" } else { "es" };
    if queued > 0 {
        let mut said =
            format!("Queued {queued} search{} of {size} below this position ({} deep)", es(queued), human_plies(n("subtree_plies")));
        if waiting > 0 {
            said.push_str(&format!("; {waiting} more {} already queued", if waiting == 1 { "was" } else { "were" }));
        }
        return said + ".";
    }
    if waiting > 0 {
        return format!(
            "Nothing new to queue: {waiting} search{} of {size} below this position {} already queued.",
            es(waiting),
            if waiting == 1 { "is" } else { "are" }
        );
    }
    if matches!(detail.get("subtree_stop").and_then(|v| v.as_str()), Some("scan-limit" | "depth-guard")) {
        return "Nothing queued: everything one request can reach below this position is already searched, queued or solved.".into();
    }
    "Nothing left to queue below this position: everything within reach is already searched, queued or solved.".into()
}

fn value_json(v: &serde_json::Value) -> Json {
    match v {
        serde_json::Value::Null => Json::Null,
        serde_json::Value::Bool(b) => Json::Bool(*b),
        serde_json::Value::Number(n) => n.as_i64().map(Json::Int).unwrap_or_else(|| Json::Float(n.as_f64().unwrap_or(0.0))),
        serde_json::Value::String(s) => Json::str(s.clone()),
        serde_json::Value::Array(a) => Json::Arr(a.iter().map(value_json).collect()),
        serde_json::Value::Object(o) => Json::Obj(o.iter().map(|(k, v)| (k.clone(), value_json(v))).collect()),
    }
}

/// What the queue's answer carries for the API only (api-contract 4.1), or
/// what `views._queue_request` adds after the outcome's own detail.
const NOT_IN_THE_CLICK: [&str; 8] = ["task", "budget_nodes", "task_state", "priority", "backed", "retry_after", "reason", "then_verify"];

/// `POST /atomicdb/request/<key>/` (`views.api_request`, `_api_request_once`).
fn request(st: &ApiState, req: &Req, key: &str) -> Resp {
    if req.method != "POST" {
        return Resp::error(405, "POST only");
    }
    let ip = req.client_ip();
    let Some((pos, _, _)) = position(st, key) else { return status_only(404, "unknown-position") };
    let user = session_user(st, req);
    let f = req.form();
    let now = st.now();
    let (chosen, invalid) = QueueState::chosen_rung(f.get("budget").unwrap_or(""), may_choose(st, user.as_ref(), now));
    if invalid {
        return status_only(400, "bad-budget");
    }
    if chosen == Some(SUBTREE_REQUEST_NODES) && f.get("confirm") != Some("1") {
        return status_only(400, "confirm-10b");
    }
    let target = match chosen {
        Some(c) if c != SUBTREE_REQUEST_NODES => Some(c),
        _ => expected_budget(f.get("expect")),
    };
    let route = validated_route_for(st, f.get("route"), key);
    let site = SiteRequest {
        req: RequestReq {
            now,
            account: user.map(|u| u.username).unwrap_or_default(),
            pos: pos.0,
            ip,
            route,
            budget_floor: chosen,
            only_if_missing: false,
            one_search: false,
            only_unexplored: false,
            background: false,
            then_verify: f.get("then_verify") == Some("1"),
            improve: f.get("improve") == Some("1"),
            with_place: true,
        },
        target,
    };
    let out = match door(st, DoorInput::SiteRequest(Box::new(site))) {
        Ok(DoorOutput::SiteRequest(o)) => o,
        Ok(_) => return Resp::error(500, "unexpected writer output"),
        Err(r) => return r,
    };
    let status = out.out.status.clone();
    // A plain form (the explorer's "Improve mate distance") names the page
    // to come back to; only a page of the explorer is accepted.
    if let Some(back) = f.get("back").filter(|b| b.starts_with("/atomicdb/explore/") && !b.contains("//") && !b.contains('\\')) {
        return no_store(redirect(back));
    }
    if status == "queue-full-account" {
        return queue_full();
    }
    let mut pairs: Vec<(String, Json)> = vec![("status".into(), Json::str(status.clone()))];
    for (k, v) in &out.out.detail {
        if !NOT_IN_THE_CLICK.contains(&k.as_str()) {
            pairs.push((k.clone(), value_json(v)));
        }
    }
    if out.out.detail.get("subtree").is_some_and(|v| v.as_bool() != Some(false) && !v.is_null()) {
        pairs.push(("message".into(), Json::str(subtree_message(&out.out.detail))));
    }
    if let Some(a) = out.ahead {
        pairs.push(("ahead".into(), Json::Int(a as i64)));
    }
    if out.out.detail.get("then_verify").and_then(|v| v.as_bool()) == Some(true) {
        pairs.push(("then_verify".into(), Json::Bool(true)));
    }
    Resp::json(200, &Json::Obj(pairs))
}

// ------------------------------------------------------------ request-unexplored/<key>/

/// `POST /atomicdb/request-unexplored/<key>/` (`views.api_request_unexplored`).
/// `missing=1`, sent by the button, asks also for the legal moves that are
/// not in the tree yet; only a signed-in account's click adds them
/// (seaside_cliff, 26-Dec-2026).
fn request_unexplored(st: &ApiState, req: &Req, key: &str) -> Resp {
    if req.method != "POST" {
        return Resp::error(405, "POST only");
    }
    let Some((pos, fen, status)) = position(st, key) else { return status_only(404, "unknown-position") };
    // A proven loss for the side to move still lets its unsearched replies
    // be queued (seaside_cliff, 2-Dec-2026); the writer queues children only.
    if solved_for_requests(st, pos, status) && !st.reader.read(|g| g.core(pos).lost_to_move()) {
        return status_only(200, "already-solved");
    }
    let account = session_user(st, req).map(|u| u.username).unwrap_or_default();
    let f = req.form();
    let route = validated_route_for(st, f.get("route"), key);
    // seaside_cliff, 9-Dec-2026: the account's default, sent by the button;
    // blank or 0 is every reply.
    let limit = f.get("limit").and_then(|v| v.trim().parse::<usize>().ok()).filter(|&l| l > 0);
    let missing = if f.get("missing") == Some("1") && !account.is_empty() { missing_moves(st, pos, &fen) } else { None };
    let site = SiteUnexplored { now: st.now(), account, ip: req.client_ip(), pos, route, limit, missing };
    let out = match door(st, DoorInput::SiteUnexplored(Box::new(site))) {
        Ok(DoorOutput::SiteUnexplored(o)) => o,
        Ok(_) => return Resp::error(500, "unexpected writer output"),
        Err(r) => return r,
    };
    match out.status.as_str() {
        "queue-full-account" => queue_full(),
        "nothing-to-do" => json(200, vec![("status", Json::str("nothing-to-do")), ("queued", Json::Int(0))]),
        "queued" => json(
            200,
            vec![
                ("status", Json::str("queued")),
                ("queued", Json::Int(out.queued as i64)),
                ("candidates", Json::Int(out.candidates as i64)),
                ("moved_to_front", Json::Int(out.moved as i64)),
                ("waiting", Json::Int(out.waiting as i64)),
            ],
        ),
        other => status_only(200, other),
    }
}

/// The legal moves of `pos` without an edge, prepared for the writer, with
/// the whole legal list; `None` when the tree has them all.
fn missing_moves(st: &ApiState, pos: PosId, fen: &str) -> Option<(Vec<PreparedMove>, av2_landing::link::Moves)> {
    let there: std::collections::HashSet<String> = st.reader.read(|g| {
        if g.core(pos).closure() == av2_model::Closure::Terminal {
            return None;
        }
        let mut es = Vec::new();
        g.children(pos, &mut es);
        Some(es.iter().map(|e| e.mv.to_uci()).collect())
    })?;
    let out: Vec<String> = av2_chess::legal_moves(fen).ok()?.into_iter().filter(|m| !there.contains(m)).collect();
    if out.is_empty() {
        return None;
    }
    Some((prepare_moves(fen, &out), av2_landing::link::prepare_moves(fen).ok()?))
}

// ------------------------------------------------------------ line-sweep/<key>/

/// The limit as the form sends it, in pawns from White's side (`5.5`);
/// `None`: the main line alone.  `Err`: not a number of the board's range.
fn sweep_limit(raw: Option<&str>) -> Result<Option<i32>, ()> {
    let raw = raw.unwrap_or("").trim().replace(',', ".");
    if raw.is_empty() {
        return Ok(None);
    }
    match raw.parse::<f64>() {
        Ok(v) if v.is_finite() && v.abs() <= 99.0 => Ok(Some((v * 100.0).round() as i32)),
        _ => Err(()),
    }
}

/// What the form asks for: the replies (`replies=0`: not them) on the lines
/// below `limit`, and the PV of the leaves below `weak`.
fn sweep_goal(limit: Option<&str>, replies: Option<&str>, weak: Option<&str>) -> Result<Goal, &'static str> {
    let replies = replies != Some("0");
    let limit = sweep_limit(limit).map_err(|()| "bad-limit")?;
    let goal = Goal { limit: limit.filter(|_| replies), replies, weak: sweep_limit(weak).map_err(|()| "bad-limit")? };
    if goal.replies || goal.weak.is_some() { Ok(goal) } else { Err("nothing-chosen") }
}

/// `worker-stop/`, the visitor's own workers (Max, 28-Dec-2026).  GET: the
/// ones told to stop; POST `machine` (one name a line) and `action=stop|go`.
fn worker_stop(st: &ApiState, req: &Req) -> Resp {
    let Some(user) = session_user(st, req) else { return status_only(403, "sign-in") };
    if req.method == "POST" {
        let f = req.form();
        let machines: Vec<&str> = f.str("machine").lines().filter(|m| !m.is_empty()).collect();
        if machines.is_empty() || machines.len() > 1_000 || machines.iter().any(|m| m.chars().count() > 64) {
            return status_only(400, "bad-machine");
        }
        match f.str("action") {
            "stop" => {
                if !machines.iter().all(|m| st.stops.ask(&user.username, m, st.now())) {
                    return status_only(409, "too-many");
                }
            }
            "go" => machines.iter().for_each(|m| st.stops.undo(&user.username, m)),
            _ => return status_only(400, "bad-action"),
        }
    }
    let list = st.stops.of(&user.username, st.now()).into_iter().map(Json::Str).collect();
    no_store(json(200, vec![("status", Json::str("ok")), ("account", Json::str(user.username)), ("stopping", Json::Arr(list))]))
}

/// `line-sweep/<key>/` (`line_sweep.rs`; seaside_cliff, 28-Dec-2026), for a
/// signed-in account:
/// - `GET line-sweep/mine/`: its sweeps, the newest first;
/// - `GET` with `limit`, `replies`, `weak` ([`sweep_goal`]): what a sweep
///   from here would ask for now;
/// - `GET` with `limits`: a few limits with what each would ask for;
///   `limits=leaves`: with the leaves below each;
/// - `POST action=start` with the same, `cap` and `route`;
/// - `POST action=stop` with `sweep`; `action=clear` also takes what it
///   left waiting out of the queue; `action=resume` goes on with a stopped
///   one.
fn line_sweep(st: &ApiState, req: &Req, key: &str) -> Resp {
    let Some(sweeps) = &st.sweeps else { return status_only(404, "off") };
    let Some(user) = session_user(st, req) else { return status_only(403, "login-required") };
    let account = user.username;
    if key == "mine" {
        return no_store(json(
            200,
            vec![
                ("max_cap", Json::Int(sweeps.queue_cap(&account) as i64)),
                ("sweeps", Json::Arr(sweeps.of(&account).iter().map(|s| sweep_json(s, sweep_line(st, s), sweeps.waiting_of(s))).collect())),
            ],
        ));
    }
    let f = req.form();
    let post = req.method == "POST";
    if post && f.get("action") == Some("stop") {
        let id = f.get("sweep").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        return if sweeps.stop(&account, id) { status_only(200, "stopped") } else { status_only(404, "not-running") };
    }
    if post && f.get("action") == Some("clear") {
        let id = f.get("sweep").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        return match sweeps.clear(&account, id) {
            Some(Ok(n)) => json(200, vec![("status", Json::str("cleared")), ("withdrawn", Json::Int(n as i64))]),
            Some(Err(e)) => {
                eprintln!("av2-server: line sweep {id}: {e}");
                status_only(503, "busy")
            }
            None => status_only(404, "unknown-sweep"),
        };
    }
    // Who asks and from where: a sweep's own requests carry no address.
    let known = || {
        let asker = DoorInput::Asker { account: account.clone(), ip: req.client_ip(), now: st.now() };
        st.write(PipelineInput::Api(Box::new(asker))).is_ok()
    };
    let refused = |word: &str| {
        let code = match word {
            "already-running" => 409,
            "not-stopped" => 404,
            _ => 503,
        };
        status_only(code, word)
    };
    if post && f.get("action") == Some("resume") {
        let id = f.get("sweep").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        if !known() {
            return status_only(503, "busy").with_header("Retry-After", "2");
        }
        return match sweeps.resume(&account, id) {
            Ok(_) => status_only(200, "resumed"),
            Err(word) => refused(word),
        };
    }
    let Some((pos, _, status)) = position(st, key) else { return status_only(404, "unknown-position") };
    if status != Status::Unknown {
        return status_only(200, "already-solved");
    }
    if !post && let Some(kind) = req.query_get("limits") {
        let leaves = kind == "leaves";
        let Some((l, all)) = sweeps.limits(pos.0, leaves) else { return status_only(503, "busy").with_header("Retry-After", "2") };
        let what = if leaves { "leaves" } else { "requests" };
        let one = |&(cp, n): &(i32, usize)| obj(vec![("limit_cp", Json::Int(cp.into())), (what, Json::Int(n as i64))]);
        let said = vec![("status", Json::str("ok")), ("limits", Json::Arr(l.iter().map(one).collect())), ("complete", Json::Bool(all))];
        return no_store(json(200, said));
    }
    let field = |name| if post { f.get(name) } else { req.query_get(name) };
    let goal = match sweep_goal(field("limit"), field("replies"), field("weak")) {
        Ok(goal) => goal,
        Err(word) => return status_only(400, word),
    };
    if !post {
        let Some(p) = sweeps.preview(pos.0, goal) else { return status_only(503, "busy").with_header("Retry-After", "2") };
        return no_store(json(
            200,
            vec![
                ("status", Json::str("ok")),
                ("requests", Json::Int(p.requests as i64)),
                ("waiting", Json::Int(p.waiting as i64)),
                ("under", Json::Int(p.under as i64)),
                ("ends", Json::Int(p.ends as i64)),
                ("checks", Json::Int(p.checks as i64)),
                ("positions", Json::Int(p.positions as i64)),
                ("complete", Json::Bool(p.complete)),
                ("max_cap", Json::Int(sweeps.queue_cap(&account) as i64)),
            ],
        ));
    }
    if f.get("action") != Some("start") {
        return status_only(400, "bad-action");
    }
    let Some(cap) = f.get("cap").and_then(|v| v.trim().parse::<usize>().ok()).filter(|&c| c > 0) else {
        return status_only(400, "bad-cap");
    };
    let route = validated_route_for(st, f.get("route"), key);
    if !known() {
        return status_only(503, "busy").with_header("Retry-After", "2");
    }
    match sweeps.start(&account, key, pos.0, &route, goal, cap) {
        Ok(s) => json(200, vec![("status", Json::str("started")), ("sweep", sweep_json(&s, sweep_line(st, &s), 0))]),
        Err(word) => refused(word),
    }
}

/// Where the sweep starts, in moves: the route the visitor came by, or the
/// tree's own line.  `''` for the start position.
fn sweep_line(st: &ApiState, s: &super::line_sweep::Sweep) -> String {
    if !s.route.is_empty() {
        return crate::moderation::san_text(&s.route.split(',').map(str::to_string).collect::<Vec<_>>());
    }
    let Some((id, ..)) = position(st, &s.key) else { return String::new() };
    st.svc.reader().read(|g| av2_view::lineage::line_labels(g, id, av2_view::lineage::EXPLORER_LINE_PLIES).0)
}

/// The new main line for people, from the first move that is another one, and
/// the address of the position at its end.  Move numbers need the whole route.
fn sweep_new_line(s: &super::line_sweep::Sweep) -> Option<(String, String)> {
    let (same, moves) = s.new_line()?;
    let after = s.after.as_ref()?;
    let known = !s.route.is_empty() || s.key == Key::of_canonical_fen(&av2_chess::start_fen()).to_hex();
    let page = format!("/atomicdb/explore/{}/", after.end);
    if !known {
        return Some((String::new(), page));
    }
    let route: Vec<String> = s.route.split(',').filter(|m| !m.is_empty()).map(str::to_string).collect();
    let from = route.len() + same;
    let all: Vec<String> = route.into_iter().chain(after.line.iter().cloned()).collect();
    let mut fen = av2_chess::start_fen();
    let mut text = Vec::new();
    for (i, m) in all.iter().enumerate().take(from + 4) {
        let (Ok(san), Ok(next)) = (av2_chess::san_plus(&fen, m), av2_chess::apply_move(&fen, m)) else { break };
        if i >= from {
            text.push(match (i % 2, i == from) {
                (0, _) => format!("{}. {san}", i / 2 + 1),
                (_, true) => format!("{}...{san}", i / 2 + 1),
                _ => san,
            });
        }
        fen = next;
    }
    let more = if moves.len() > 4 { " \u{2026}" } else { "" };
    let play = if all.len() <= av2_view::routes::MAX_PLIES { format!("?play={}", all.join(",")) } else { String::new() };
    Some((format!("{}{more}", text.join(" ")), format!("{page}{play}")))
}

fn sweep_json(s: &super::line_sweep::Sweep, line: String, waiting: usize) -> Json {
    let int = |n: usize| Json::Int(n as i64);
    let eval = |x: &Option<super::line_sweep::Stand>| x.as_ref().and_then(|x| x.eval).map_or(Json::Null, |v| Json::Int(v.into()));
    let new = sweep_new_line(s);
    let (missing, more) = s.left();
    obj(vec![
        ("id", Json::Int(s.id as i64)),
        ("key", Json::str(s.key.clone())),
        ("route", Json::str(s.route.clone())),
        ("line", Json::str(line)),
        ("limit_cp", s.limit.map_or(Json::Null, |l| Json::Int(l.into()))),
        ("replies", Json::Bool(!s.ends_only)),
        ("weak_cp", s.weak.map_or(Json::Null, |l| Json::Int(l.into()))),
        ("cap", int(s.cap)),
        ("state", Json::str(s.state.clone())),
        ("asked", int(s.asked())),
        ("done", int(s.done.len())),
        ("solved", int(s.solved)),
        ("open", int(s.open.len())),
        // Of `open`, in the account's queue and not started.
        ("waiting", int(waiting)),
        // Not asked for yet; `more`: at least that many.
        ("missing", int(missing)),
        ("more", Json::Bool(more)),
        // Asked for by somebody else, or by a sweep before this one.
        ("elsewhere", int(s.elsewhere)),
        ("under", int(s.under)),
        // Taken out of the queue again: the line did not need them any more.
        ("dropped", int(s.dropped)),
        ("queue_full", Json::Bool(s.full)),
        ("started", Json::Int(s.started)),
        ("ended", s.ended.map_or(Json::Null, Json::Int)),
        ("eval_before", eval(&s.before)),
        ("eval_after", eval(&s.after)),
        // `null`: not known, or the same line; else its moves and its page.
        ("new_line", new.map_or(Json::Null, |(text, url)| obj(vec![("text", Json::str(text)), ("url", Json::str(url))]))),
    ])
}

// ------------------------------------------------------------ request-moves/<key>/

/// The legal moves of `fen` prepared for the writer (child, its moves).
pub(super) fn prepare_moves(fen: &str, ucis: &[String]) -> Vec<PreparedMove> {
    let mut out = Vec::with_capacity(ucis.len());
    for uci in ucis {
        let (Ok(mv), Ok(child_fen)) = (av2_model::Move::parse(uci), av2_chess::apply_move(fen, uci)) else { continue };
        let Ok(child) = av2_expand::NewPosition::from_fen(&child_fen) else { continue };
        let child_moves = av2_landing::link::prepare_moves(&child.fen).unwrap_or_default();
        out.push(PreparedMove { uci: uci.clone(), mv, child, child_moves });
    }
    out
}

/// `POST /atomicdb/request-moves/<key>/` (`views.api_request_moves`, `_request_moves`).
/// With `search=0` the moves only enter the tree and nothing is queued; an
/// empty `moves` then means every legal move.  `solved=1` (the page of a
/// solved position, seaside_cliff, 23-Dec-2026) asks for its moves all the
/// same; a move that is solved itself still answers `already-solved`.
/// `new`: the moves of `moves` that the page showed without a search.
/// `then_verify=1`, as in `request/`: each move's line is walked after its
/// search.
fn request_moves(st: &ApiState, req: &Req, key: &str) -> Resp {
    if req.method != "POST" {
        return Resp::error(405, "POST only");
    }
    let Some(user) = session_user(st, req) else { return status_only(403, "login-required") };
    let Some((pos, fen, status)) = position(st, key) else { return status_only(404, "unknown-position") };
    let f = req.form();
    let ended = || st.reader.read(|g| g.core(pos).closure() == av2_model::Closure::Terminal);
    if solved_for_requests(st, pos, status) && (f.get("solved") != Some("1") || ended()) {
        return status_only(200, "already-solved");
    }
    let now = st.now();
    let (chosen, invalid) = QueueState::chosen_rung(f.get("budget").unwrap_or(""), may_choose(st, Some(&user), now));
    if invalid {
        return status_only(400, "bad-budget");
    }
    if chosen == Some(SUBTREE_REQUEST_NODES) {
        return status_only(400, "top-rung-single");
    }
    let mut tokens: Vec<String> = Vec::new();
    for t in f.str("moves").split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if !tokens.iter().any(|x| x == t) {
            tokens.push(t.to_string());
        }
    }
    let legal = av2_chess::legal_moves(&fen).unwrap_or_default();
    let search = f.get("search") != Some("0");
    let every_move = !search && tokens.is_empty();
    let wanted: Vec<String> = if every_move { legal.clone() } else { tokens.iter().filter(|t| legal.contains(t)).cloned().collect() };
    let dropped: Vec<&String> = tokens.iter().filter(|t| !legal.contains(t)).collect();
    let ignored: Vec<Json> = dropped.iter().take(MULTI_REQUEST_CAP).map(|t| Json::str(t.chars().take(8).collect::<String>())).collect();
    if wanted.is_empty() {
        return json(400, vec![("status", Json::str("no-moves")), ("ignored", Json::Arr(ignored))]);
    }
    if wanted.len() > MULTI_REQUEST_CAP && !every_move {
        return json(400, vec![("status", Json::str("too-many")), ("cap", Json::Int(MULTI_REQUEST_CAP as i64))]);
    }
    let raw_route = f.str("route").trim().to_string();
    let explicit =
        if raw_route.is_empty() { None } else { st.reader.read(|g| validated_play_route(g, Some(&raw_route), key)).ok().flatten() };
    let route = if explicit.is_some() { raw_route } else { String::new() };
    let line = explicit.or_else(|| st.reader.read(|g| canonical_route(g, pos)));
    let on_line: Vec<Key> = line.map(|l| l.keys.iter().filter_map(|k| Key::from_hex(k).ok()).collect()).unwrap_or_default();
    let Ok(moves) = av2_landing::link::prepare_moves(&fen) else { return Resp::error(500, "movegen") };
    let site = SiteMoves {
        now,
        account: user.username.clone(),
        ip: req.client_ip(),
        pos,
        moves,
        wanted: prepare_moves(&fen, &wanted),
        on_line,
        route,
        chosen,
        unsearched: f.str("new").split(',').map(|t| t.trim().to_string()).filter(|t| wanted.contains(t)).collect(),
        then_verify: f.get("then_verify") == Some("1"),
        search,
    };
    let out = match door(st, DoorInput::SiteMoves(Box::new(site))) {
        Ok(DoorOutput::SiteMoves(o)) => o,
        Ok(_) => return Resp::error(500, "unexpected writer output"),
        Err(r) => return r,
    };
    if out.status == "queue-full-account" {
        return queue_full();
    }
    let mut counts: Vec<(String, i64)> = Vec::new();
    for (_, s) in &out.outcomes {
        match counts.iter_mut().find(|(k, _)| k == s) {
            Some(c) => c.1 += 1,
            None => counts.push((s.clone(), 1)),
        }
    }
    if !dropped.is_empty() {
        match counts.iter_mut().find(|(k, _)| k == "illegal") {
            Some(c) => c.1 = dropped.len() as i64,
            None => counts.push(("illegal".into(), dropped.len() as i64)),
        }
    }
    let left_out = counts.iter().find(|(k, _)| k == "queue-full").map(|c| c.1).unwrap_or(0);
    let moves: Vec<Json> =
        out.outcomes.iter().map(|(u, s)| obj(vec![("uci", Json::str(u.clone())), ("status", Json::str(s.clone()))])).collect();
    json(
        200,
        vec![
            ("status", Json::str(if left_out > 0 { "partial" } else { "done" })),
            ("counts", Json::Obj(counts.into_iter().map(|(k, n)| (k, Json::Int(n))).collect())),
            ("moves", Json::Arr(moves)),
            ("ignored", Json::Arr(ignored)),
            ("left_out", Json::Int(left_out)),
        ],
    )
}

// ------------------------------------------------------------ line-replies/<key>/

/// The most replies one answer of `line-replies/` lists.
pub const LINE_REPLIES_MAX: usize = 512;

/// `GET /atomicdb/line-replies/<key>/?moves=e2e4,d2d4&play=...` (seaside_cliff,
/// 24-Dec-2026): from each of those moves down its backed line, the Black
/// replies that no engine has searched and that nobody has asked for yet.
/// Reads only.  The page asks for them through `request-moves/`, one call
/// per entry of `positions`.
fn line_replies(st: &ApiState, req: &Req, key: &str) -> Resp {
    if session_user(st, req).is_none() {
        return status_only(403, "login-required");
    }
    let Some((pos, _, _)) = position(st, key) else { return status_only(404, "unknown-position") };
    let picked: Vec<&str> =
        req.query_get("moves").unwrap_or("").split(',').map(str::trim).filter(|m| !m.is_empty()).take(MULTI_REQUEST_CAP).collect();
    if picked.is_empty() {
        return status_only(400, "no-moves");
    }
    // (key, FEN, moves from the page's position, replies in the tree).
    type Stop = (String, String, Vec<String>, Vec<(String, PosId, bool)>);
    let stops: Vec<Stop> = st.reader.read(|g| {
        let mut edges = Vec::new();
        g.children(pos, &mut edges);
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for uci in &picked {
            let Some(e) = edges.iter().find(|e| e.mv.to_uci() == *uci) else { continue };
            for s in av2_view::query::black_stops(g, e.child) {
                if !seen.insert(s.id) {
                    continue;
                }
                let fen = g.fen(s.id).unwrap_or_default();
                let mut path = vec![uci.to_string()];
                path.extend(s.path);
                out.push((Key::of_canonical_fen(&fen).to_hex(), fen, path, s.replies));
            }
        }
        out
    });
    let mut total = 0usize;
    let mut waiting = 0i64;
    let mut more = false;
    let mut positions = Vec::new();
    for (stop_key, fen, path, replies) in stops {
        let mut wanted = Vec::new();
        for uci in av2_chess::legal_moves(&fen).unwrap_or_default() {
            match replies.iter().find(|(m, _, _)| *m == uci) {
                Some((_, _, false)) => {}
                Some((_, child, true)) if !st.queue.read().unwrap().state.live_tasks_of(child.0).is_empty() => waiting += 1,
                _ => wanted.push(uci),
            }
        }
        if wanted.len() > LINE_REPLIES_MAX - total {
            wanted.truncate(LINE_REPLIES_MAX - total);
            more = true;
        }
        total += wanted.len();
        let route = jump_route(st, req, key, &path).map(|r| r.join(",")).unwrap_or_default();
        for part in wanted.chunks(MULTI_REQUEST_CAP) {
            positions.push(obj(vec![
                ("key", Json::str(stop_key.clone())),
                ("route", Json::str(route.clone())),
                ("moves", Json::Arr(part.iter().map(|m| Json::str(m.clone())).collect())),
            ]));
        }
        if more {
            break;
        }
    }
    no_store(json(
        200,
        vec![
            ("status", Json::str("ok")),
            ("replies", Json::Int(total as i64)),
            ("waiting", Json::Int(waiting)),
            ("more", Json::Bool(more)),
            ("positions", Json::Arr(positions)),
        ],
    ))
}

// ------------------------------------------------------------ pv-verify/<key>/

/// `_move_san(fen, move)`: the move in SAN (with `...` for Black), its UCI
/// when the movegen will not name it.
fn move_san(fen: &str, mv: &str) -> String {
    if mv.is_empty() || fen.is_empty() {
        return mv.to_string();
    }
    let black = fen.split_whitespace().nth(1) == Some("b");
    let san = av2_chess::san_plus(fen, mv).unwrap_or_else(|_| mv.to_string());
    if black { format!("...{san}") } else { san }
}

/// `_pv_verify_line(detail)`.
fn verify_line_name(o: &av2_landing::verify::VerifyOutcome) -> String {
    if o.from_tree { format!("line {} (from the tree)", o.line) } else { format!("line {}", o.line) }
}

/// Python's `str.capitalize()`.
fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
        None => String::new(),
    }
}

/// `_pv_verify_message(queued, detail)`.
pub fn pv_verify_message(o: &av2_landing::verify::VerifyOutcome) -> String {
    if o.unknown_line {
        let named = if o.line != 0 { verify_line_name(o) } else { "that line".into() };
        return format!(
            "{} is not one of the lines stored here right now, so nothing was queued. Reload the page to see the current list.",
            capitalize(&named)
        );
    }
    let place = verify_line_name(o);
    let covered = o.covered_plies as u64;
    if o.queued > 0 {
        let nodes = human(o.budget.unwrap_or(0));
        let san = move_san(&o.move_fen, &o.mv);
        let mut said = if covered > 0 {
            let after = if san.is_empty() { String::new() } else { format!(", after {san}") };
            format!("{} was already verified {} down; queued {nodes} nodes below that{after}", capitalize(&place), human_plies(covered))
        } else {
            let after = if san.is_empty() { String::new() } else { format!(", starting after {san}") };
            format!("Queued {nodes} nodes down {place}{after}")
        };
        if o.queued > 1 {
            said.push_str(&format!(" ({} positions in all)", o.queued));
        }
        return said + ".";
    }
    if o.in_flight > 0 {
        let what = if o.in_flight == 1 { "1 position on it is".to_string() } else { format!("{} positions on it are", o.in_flight) };
        return format!("{} is already queued; {what} still in flight.", capitalize(&place));
    }
    if o.lines_tried == 0 {
        return "No engine line is stored here yet, so there is nothing to verify.".into();
    }
    if covered > 0 {
        let scope = if o.line != 0 {
            place
        } else if o.lines_tried == 1 {
            "line 1".into()
        } else {
            format!("the top {} lines", o.lines_tried)
        };
        return format!("Everything this button can verify is already analysed: {scope} covered {} down.", human_plies(covered));
    }
    "The stored line no longer applies here, so there was nothing to verify.".into()
}

/// `_pv_verify_payload(outcome)` and its status code.
pub fn pv_verify_payload(o: &av2_landing::verify::VerifyOutcome) -> Resp {
    pv_verify_answer(o, pv_verify_message(o))
}

fn pv_verify_answer(o: &av2_landing::verify::VerifyOutcome, message: String) -> Resp {
    let status = if o.unknown_line {
        "unknown-line"
    } else if o.queued > 0 {
        "queued"
    } else {
        "nothing-to-do"
    };
    json(
        if status == "unknown-line" { 400 } else { 200 },
        vec![
            ("status", Json::str(status)),
            ("queued", Json::Int(o.queued as i64)),
            ("line", Json::Int(o.line as i64)),
            ("from_tree", Json::Bool(o.from_tree)),
            ("plies", Json::Int(o.plies as i64)),
            ("covered_plies", Json::Int(o.covered_plies as i64)),
            ("message", Json::str(message)),
        ],
    )
}

/// `POST /atomicdb/pv-verify/<key>/` (`views.api_pv_verify`).
fn pv_verify(st: &ApiState, req: &Req, key: &str) -> Resp {
    if req.method != "POST" {
        return Resp::error(405, "POST only");
    }
    let Some((pos, _, status)) = position(st, key) else { return status_only(404, "unknown-position") };
    if solved_for_requests(st, pos, status) {
        return status_only(200, "already-solved");
    }
    let account = session_user(st, req).map(|u| u.username).unwrap_or_default();
    let f = req.form();
    let route = validated_route_for(st, f.get("route"), key);
    let raw_line = f.str("line").trim();
    // `int(raw_line)`: unreadable is refused (-1), not rounded to the fall-through.
    let line: i64 = if raw_line.is_empty() {
        0
    } else {
        match super::pyfmt::py_int_wide(raw_line) {
            Ok(Some(v)) => v,
            Ok(None) => i64::MAX,
            Err(()) => -1,
        }
    };
    let now = st.now();
    if line < 0 {
        // The account's cap answers first, as in v1 (with its receipt).
        let ack = match st.write(PipelineInput::Queue(Box::new(av2_queue::Input::AccountCap { now, account }))) {
            Ok(a) => a,
            Err(_) => return busy(),
        };
        if matches!(ack.output, PipelineOutput::Queue(av2_queue::Output::Status { ref status }) if status == "queue-full-account") {
            return queue_full();
        }
        let o = av2_landing::verify::VerifyOutcome { unknown_line: true, ..Default::default() };
        return pv_verify_payload(&o);
    }
    let line = usize::try_from(line).unwrap_or(usize::MAX);
    let ask = |line: usize, one: bool| {
        let prepared = match st.reader.read(|g| av2_landing::verify::prepare_walk(g, pos, line)) {
            Ok(p) => Box::new(p),
            Err(e) => {
                eprintln!("av2-api: pv-verify prepare: {e}");
                return Err(busy());
            }
        };
        let site = SiteVerify { now, account: account.clone(), pos, route: route.clone(), line, one, prepared };
        match door(st, DoorInput::SiteVerify(Box::new(site.clone())))? {
            DoorOutput::SiteVerify(None) => Err(queue_full()),
            DoorOutput::SiteVerify(Some(o)) => Ok((site, o)),
            _ => Err(Resp::error(500, "unexpected writer output")),
        }
    };
    if let Some(steps) = &st.steps
        && let Some(best) = steps.takes(&account, pos, line)
    {
        match ask(best, true) {
            // A click without a line goes on to the next one when this one
            // has nothing left to ask for.
            Ok((_, o)) if line == 0 && o.next.is_none() => {}
            Ok((site, o)) => {
                steps.follow(&site, &o);
                let mut message = pv_verify_message(&o);
                if o.next.is_some() {
                    message.push_str(" The next one follows with its result, while this stays Black's best reply.");
                }
                return pv_verify_answer(&o, message);
            }
            Err(r) => return r,
        }
    }
    match ask(line, false) {
        Ok((_, o)) => pv_verify_payload(&o),
        Err(r) => r,
    }
}

// ------------------------------------------------------------ opening anchors

/// Django `signing` (4.2): `dumps(obj, salt, compress=True)` with a
/// `TimestampSigner`, and `loads(token, salt)` without a maximum age.
pub mod signing {
    use base64::Engine;
    use std::io::{Read, Write};

    const B62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

    fn b62_encode(mut n: u64) -> String {
        if n == 0 {
            return "0".into();
        }
        let mut out = Vec::new();
        while n > 0 {
            out.push(B62[(n % 62) as usize]);
            n /= 62;
        }
        out.reverse();
        String::from_utf8(out).unwrap_or_default()
    }

    fn b64(data: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
    }

    fn signature(value: &str, salt: &str, secret: &str) -> String {
        b64(&crate::api::django::salted_hmac(&format!("{salt}signer"), value.as_bytes(), secret))
    }

    /// `signing.dumps(json, salt=salt, compress=True)` of an already
    /// serialised JSON text (`separators=(',', ':')`).
    pub fn dumps(json: &str, salt: &str, secret: &str, now_secs: u64) -> String {
        let data = json.as_bytes();
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
        let compressed = enc.write_all(data).and_then(|_| enc.finish()).unwrap_or_default();
        let base = if !compressed.is_empty() && compressed.len() + 1 < data.len() { format!(".{}", b64(&compressed)) } else { b64(data) };
        let value = format!("{base}:{}", b62_encode(now_secs));
        let sig = signature(&value, salt, secret);
        format!("{value}:{sig}")
    }

    /// `signing.loads(token, salt=salt)`: the JSON text, `None` on a bad
    /// signature or payload.
    pub fn loads(token: &str, salt: &str, secret: &str) -> Option<String> {
        if secret.is_empty() {
            return None;
        }
        let (value, sig) = token.rsplit_once(':')?;
        let want = signature(value, salt, secret);
        if want.len() != sig.len() || want.bytes().zip(sig.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) != 0 {
            return None;
        }
        let (payload, _timestamp) = value.rsplit_once(':')?;
        let (compressed, b) = match payload.strip_prefix('.') {
            Some(rest) => (true, rest),
            None => (false, payload),
        };
        let mut data = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b.trim_end_matches('=')).ok()?;
        if compressed {
            let mut out = Vec::new();
            flate2::read::ZlibDecoder::new(&data[..]).read_to_end(&mut out).ok()?;
            data = out;
        }
        // `data.decode('latin-1')`.
        Some(data.iter().map(|&b| b as char).collect())
    }
}

/// A catalogued opening as navigation carries it (`position_key`,
/// `matched_ply`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct OpeningAt {
    key: String,
    matched_ply: i64,
}

/// `openings.lookup_key(key, hidden)`.
fn lookup_key(st: &ApiState, key: &str) -> Option<OpeningAt> {
    let names = st.openings.as_ref()?.current();
    if names.hidden.contains(key) || !names.names.contains_key(key) {
        return None;
    }
    let ply =
        st.opening_index.as_ref().and_then(|i| i.ply(key)).unwrap_or_else(|| names.lines.get(key).map(|l| l.len() as i64).unwrap_or(0));
    Some(OpeningAt { key: key.to_string(), matched_ply: ply })
}

/// `openings.match_line_keys(keys, hidden)`: the deepest named position on
/// the line (plies from 1).
fn match_line_keys(st: &ApiState, keys: &[String]) -> Option<OpeningAt> {
    let names = st.openings.as_ref()?.current();
    let mut found = None;
    for (ply, k) in keys.iter().enumerate().skip(1) {
        if !names.hidden.contains(k) && names.names.contains_key(k) {
            found = Some(OpeningAt { key: k.clone(), matched_ply: ply as i64 });
        }
    }
    found
}

/// `_signed_opening_anchor(target_key, match, route_ply)`.
fn signed_anchor(st: &ApiState, target: &str, m: Option<&OpeningAt>, route_ply: Option<i64>) -> Option<String> {
    let m = m?;
    let route_ply = route_ply?;
    if m.matched_ply < 0 || route_ply < m.matched_ply || st.secret.is_empty() {
        return None;
    }
    lookup_key(st, &m.key)?;
    let json = format!(
        "{{\"v\":1,\"target\":{},\"opening\":{},\"matched_ply\":{},\"route_ply\":{}}}",
        serde_json::Value::from(target),
        serde_json::Value::from(m.key.as_str()),
        m.matched_ply,
        route_ply
    );
    Some(signing::dumps(&json, OPENING_ANCHOR_SALT, &st.secret, (st.now() / 1000).max(0) as u64))
}

/// `_validated_opening_anchor(raw, target_key)`.
fn validated_anchor(st: &ApiState, raw: Option<&str>, target: &str) -> Option<(OpeningAt, i64)> {
    let raw = raw.filter(|r| !r.is_empty() && r.len() <= OPENING_ANCHOR_MAX_CHARS)?;
    let text = signing::loads(raw, OPENING_ANCHOR_SALT, &st.secret)?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let o = v.as_object()?;
    let mut keys: Vec<&str> = o.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != ["matched_ply", "opening", "route_ply", "target", "v"] || o["v"].as_i64() != Some(1) || o["target"].as_str() != Some(target)
    {
        return None;
    }
    let opening = o["opening"].as_str()?;
    let matched = o["matched_ply"].as_i64().filter(|_| o["matched_ply"].is_i64() || o["matched_ply"].is_u64())?;
    let route_ply = o["route_ply"].as_i64().filter(|_| o["route_ply"].is_i64() || o["route_ply"].is_u64())?;
    if matched < 0 || route_ply < matched {
        return None;
    }
    lookup_key(st, opening)?;
    Some((OpeningAt { key: opening.to_string(), matched_ply: matched }, route_ply))
}

/// `_navigation_opening(...)`: `(opening, route_ply, active route)`.
fn navigation_opening(
    st: &ApiState,
    active: Option<&PlayRoute>,
    raw_anchor: Option<&str>,
    target: &str,
    explicit: bool,
) -> (Option<OpeningAt>, Option<i64>, Option<Vec<String>>) {
    if explicit && let Some(r) = active {
        return (match_line_keys(st, &r.keys), Some(r.ucis.len() as i64), Some(r.ucis.clone()));
    }
    if let Some((m, ply)) = validated_anchor(st, raw_anchor, target) {
        return (Some(m), Some(ply), None);
    }
    if let Some(r) = active {
        return (match_line_keys(st, &r.keys), Some(r.ucis.len() as i64), Some(r.ucis.clone()));
    }
    match lookup_key(st, target) {
        Some(exact) => {
            let ply = exact.matched_ply;
            (Some(exact), Some(ply), None)
        }
        None => (None, None, None),
    }
}

/// `_child_navigation_state(...)`: `(child route, child anchor)`.
fn child_navigation_state(
    st: &ApiState,
    active: Option<&[String]>,
    current: Option<&OpeningAt>,
    route_ply: Option<i64>,
    child_key: &str,
    uci: &str,
) -> (Option<Vec<String>>, Option<String>) {
    let child_ply = route_ply.map(|p| p + 1);
    // `_opening_after_move`.
    let child_opening = match lookup_key(st, child_key) {
        Some(mut exact) => {
            if let Some(p) = child_ply {
                exact.matched_ply = p;
            }
            Some(exact)
        }
        None => current.cloned(),
    };
    let child_route = active.map(|a| {
        let mut r = a.to_vec();
        r.push(uci.to_string());
        r
    });
    if let Some(r) = &child_route
        && r.len() <= PLAY_ROUTE_MAX_PLIES
    {
        return (child_route, None);
    }
    let anchor_ply = child_ply.or_else(|| child_opening.as_ref().map(|o| o.matched_ply));
    (None, signed_anchor(st, child_key, child_opening.as_ref(), anchor_ply))
}

// ------------------------------------------------------------ goto/<key>/<uci>/

/// What an open proof says of a position that the tree does not have, or has
/// open: the row that closes it (math_god, 31-Dec-2026).
fn proof_row(st: &ApiState, fen: &str) -> Option<Part> {
    let packs = st.packs.as_ref()?;
    let key = Key::of_canonical_fen(fen).fingerprint();
    if st.reader.read(|g| g.lookup(&key).is_some_and(|p| !g.core(p).is_open())) {
        return None;
    }
    let (pack, seen) = packs.see(fen)?;
    let row = seen_row(fen, &seen, pack.tablebases > 0)?;
    let win = if pack.white_wins() { Status::WhiteWin } else { Status::BlackWin };
    let rows = Arc::new(Rows(vec![row]));
    Some(Part { win, rows, from: 0, to: 1, known: Vec::new(), proof: BlobRef(pack.proof), climbs: 1, root_margin: false })
}

/// `GET /atomicdb/goto/<key>/<uci>/` (`views.goto`): follow a move, making
/// its node and edge when missing, and land on it with the route.
fn goto(st: &ApiState, req: &Req, key: &str, uci: &str) -> Resp {
    let Some((pos, fen, _)) = position(st, key) else { return redirect("/atomicdb/") };
    let mut raw_play = req.query_get("play");
    let mut board_anchor = None;
    if let Some(p) = raw_play
        && let Some(a) = p.strip_prefix(OPENING_ANCHOR_PLAY_PREFIX)
    {
        board_anchor = Some(a);
        raw_play = None;
    }
    let route = match st.reader.read(|g| validated_play_route(g, raw_play, key)) {
        Ok(r) => r,
        Err(PlayRouteError::Loop { end_key, ucis }) => return no_store(redirect(&explore_url(&end_key, Some(&ucis), None))),
        Err(PlayRouteError::Refused(status, text)) => {
            return no_store(Resp { status, content_type: "text/plain".into(), headers: Vec::new(), body: text.into_bytes() });
        }
    };
    let explicit = route.is_some();
    let line = route.or_else(|| st.reader.read(|g| canonical_route(g, pos)));
    let anchor_raw = req.query_get("opening").filter(|a| !a.is_empty()).or(board_anchor);
    let (current, route_ply, active) = navigation_opening(st, line.as_ref(), anchor_raw, key, explicit);
    let current_anchor = if active.is_none() { signed_anchor(st, key, current.as_ref(), route_ply) } else { None };
    let legal = av2_chess::legal_moves(&fen).unwrap_or_default();
    if !legal.iter().any(|m| m == uci) {
        return redirect(&explore_url(key, active.as_deref(), current_anchor.as_deref()));
    }
    let Ok(child_fen) = av2_chess::apply_move(&fen, uci) else {
        return redirect(&explore_url(key, active.as_deref(), current_anchor.as_deref()));
    };
    // `_route_prefix_keys`: only when the active route is the line's own.
    let route_keys = match (&active, &line) {
        (Some(a), Some(l)) if a.len() + 1 == l.keys.len() => Some(l.keys.clone()),
        _ => None,
    };
    let child_key = av2_chess::key_of(&child_fen).to_hex();
    if let (Some(keys), Some(a)) = (&route_keys, &active)
        && let Some(at) = keys.iter().position(|k| *k == child_key)
    {
        // A repetition: rewind to that position with its history; no write.
        return no_store(redirect(&explore_url(&child_key, Some(&a[..at]), None)));
    }
    let (Ok(mv), Ok(child), Ok(parent_moves)) =
        (av2_model::Move::parse(uci), av2_expand::NewPosition::from_fen(&child_fen), av2_landing::link::prepare_moves(&fen))
    else {
        return Resp::error(500, "movegen");
    };
    let child_moves = av2_landing::link::prepare_moves(&child.fen).unwrap_or_default();
    let solved = proof_row(st, &child.fen);
    let click = crate::landing::Door::Click { now: st.now(), parent: pos, mv, child, child_moves, parent_moves: Some(parent_moves) };
    if st.write(PipelineInput::Door(Box::new(click))).is_err() {
        return busy();
    }
    if let Some(part) = solved {
        // A refusal leaves the position open: the next visit asks again.
        let _ = st.write(PipelineInput::Maint(Box::new(MaintInput::ProofRows { now: st.now(), part })));
    }
    let (child_route, child_anchor) = child_navigation_state(st, active.as_deref(), current.as_ref(), route_ply, &child_key, uci);
    redirect(&explore_url(&child_key, child_route.as_deref(), child_anchor.as_deref()))
}

// ------------------------------------------------------------ the jumps

/// The route of a jump's `?play=` (any refusal is no route) extended by the
/// walked moves; dropped when it no longer fits a link.
fn jump_route(st: &ApiState, req: &Req, from_key: &str, walked: &[String]) -> Option<Vec<String>> {
    let r = st.reader.read(|g| validated_play_route(g, req.query_get("play"), from_key)).ok().flatten()?;
    let mut ucis = r.ucis;
    ucis.extend(walked.iter().cloned());
    (ucis.len() <= PLAY_ROUTE_MAX_PLIES).then_some(ucis)
}

/// v1's `missing.html` (404).
fn missing(st: &ApiState, req: &Req) -> Resp {
    page(st, req, &SitePage::Missing { fen_error: None, note: None }, 404)
}

/// `GET /atomicdb/backed-source/<key>/` (`views.backed_source`): down the
/// backing spine to where the value is born.  Reads only.
fn backed_source(st: &ApiState, req: &Req, key: &str) -> Resp {
    let Some((pos, _, _)) = position(st, key) else { return missing(st, req) };
    let (origin, walked) = st.reader.read(|g| {
        let (o, w, outcome) = av2_view::query::walk_backed_spine(g, pos);
        let k = g.fen(o).map(|f| Key::of_canonical_fen(&f).to_hex()).unwrap_or_default();
        ((k, outcome), w)
    });
    let ucis = jump_route(st, req, key, &walked);
    no_store(redirect(&jump_landing_url(&origin.0, ucis.as_deref(), origin.1)))
}

/// `GET /atomicdb/proven-line-end/<key>/` (`views.proven_line_end`): to the
/// end of the proven line, building the plies of a stored line the tree
/// lacks (the only write of this GET, on the writer).
fn proven_line_end(st: &ApiState, req: &Req, key: &str) -> Resp {
    let Some((pos, _, _)) = position(st, key) else { return missing(st, req) };
    let (mut jump, needs_build) = st.reader.read(|g| walk_proven_line(&mut ReadOnly(g), pos));
    if needs_build {
        match door(st, DoorInput::SiteProvenLine(Box::new(SiteProvenLine { now: st.now(), pos }))) {
            Ok(DoorOutput::SiteProvenLine(j)) => jump = j,
            Ok(_) => return Resp::error(500, "unexpected writer output"),
            Err(r) => return r,
        }
    }
    let JumpOut { end, walked, outcome } = jump;
    let end_key = st.reader.read(|g| g.fen(end).map(|f| Key::of_canonical_fen(&f).to_hex()).unwrap_or_default());
    let ucis = jump_route(st, req, key, &walked);
    no_store(redirect(&jump_landing_url(&end_key, ucis.as_deref(), outcome)))
}

/// `_borrowed_number_writer(edge)`: the other parent whose own lines give
/// its move into the child exactly the child's number (most nodes, then
/// key), the child itself when it borrowed nothing.
fn borrowed_writer(g: &dyn GraphRead, parent: PosId, e: &av2_model::Edge) -> (PosId, &'static str) {
    let child = av2_view::source::Pos::load_edge(g, parent, e);
    if child.core.status() != Status::Unknown || !av2_view::moves::walked_value(&child) {
        return (e.child, "");
    }
    let Some(value) = child.best_known_eval() else { return (e.child, JUMP_INCOMPLETE) };
    let mut parents = Vec::new();
    g.parents(e.child, &mut parents);
    parents.sort();
    parents.dedup();
    let mut writers: Vec<(i64, String, PosId)> = Vec::new();
    for p in parents.into_iter().filter(|&p| p != parent) {
        let mut edges = Vec::new();
        g.children(p, &mut edges);
        let pp = av2_view::source::Pos::load(g, p);
        let values = av2_view::moves::own_line_values(g, av2_view::moves::last_analysis(g, &pp).as_ref());
        let hit =
            edges.iter().filter(|x| x.child == e.child).any(|x| values.get(&x.mv.to_uci()).is_some_and(|vs| vs.contains(&(value as f64))));
        if hit {
            writers.push((-(pp.ext.nodes_invested as i64), pp.key.clone(), p));
        }
    }
    match writers.into_iter().min() {
        Some((_, _, w)) => (w, ""),
        None => (e.child, JUMP_INCOMPLETE),
    }
}

/// `GET|HEAD /atomicdb/borrowed-source/<key>/<uci>/` (`views.borrowed_source`).
fn borrowed_source(st: &ApiState, req: &Req, key: &str, uci: &str) -> Resp {
    if req.method != "GET" && req.method != "HEAD" {
        return Resp {
            status: 405,
            content_type: "text/html; charset=utf-8".into(),
            headers: vec![("Allow".into(), "GET, HEAD".into())],
            body: Vec::new(),
        };
    }
    let found = st.reader.read(|g| {
        let id = by_key(g, key)?;
        let mut edges = Vec::new();
        g.children(id, &mut edges);
        let e = edges.into_iter().find(|e| e.mv.to_uci() == uci)?;
        let (w, outcome) = borrowed_writer(g, id, &e);
        let wk = g.fen(w).map(|f| Key::of_canonical_fen(&f).to_hex()).unwrap_or_default();
        Some((wk, w == e.child, outcome))
    });
    let Some((writer, on_child, outcome)) = found else { return missing(st, req) };
    let ucis = if on_child { jump_route(st, req, key, &[uci.to_string()]) } else { None };
    no_store(redirect(&jump_landing_url(&writer, ucis.as_deref(), outcome)))
}

// ------------------------------------------------------------ fen/ (the position box)

/// `views.PublicFenError`: the reason and the sentence (`str(error)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositionError {
    pub reason: String,
    pub detail: String,
}

fn movetext_re() -> &'static regex::Regex {
    static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| regex::Regex::new(r"^\[|(^|\s)\d+\.|(^|\s)[O0]-[O0]|^[KQRBN]?[a-h]?[1-8]?x?[a-h][1-8](=[QRBN])?[+#]?(\s|$)").unwrap())
}

/// `_looks_like_movetext(raw)`.
pub fn looks_like_movetext(raw: &str) -> bool {
    movetext_re().is_match(raw.trim())
}

fn fen_header_re() -> &'static regex::Regex {
    static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| regex::Regex::new(r#"(?i)\[\s*FEN\s+"([^"]*)"\s*\]"#).unwrap())
}

fn public_fen(raw: &str) -> Result<String, PositionError> {
    av2_chess::checked_fen(raw).map_err(|e| PositionError { reason: e.reason.to_string(), detail: e.detail.to_string() })
}

/// `_parse_public_pgn(raw)`: the position the line ends on and, when the line
/// starts at the start position (no FEN header), its moves in UCI.
fn public_pgn(raw: &str) -> Result<(String, Option<Vec<String>>), PositionError> {
    let err = |r: &str, d: String| PositionError { reason: r.into(), detail: d };
    if raw.chars().count() > PGN_MAX_CHARS {
        return Err(err("malformed", "PGN is too long".into()));
    }
    // `_pgn_start`.
    let header = fen_header_re().captures(raw).map(|c| c.get(1).map(|m| m.as_str().to_string()).unwrap_or_default());
    let (mut fen, mut number) = match &header {
        None => (av2_chess::start_fen(), 1u64),
        Some(h) => {
            let fen = public_fen(h).map_err(|e| err(&e.reason, format!("FEN header: {}", e.detail)))?;
            let fields: Vec<&str> = h.split_whitespace().collect();
            let n =
                fields.get(5).filter(|f| f.bytes().all(|b| b.is_ascii_digit()) && !f.is_empty()).and_then(|f| f.parse().ok()).unwrap_or(1);
            (fen, n.max(1))
        }
    };
    let tokens = av2_view::routes::pgn_tokens(raw);
    if tokens.is_empty() {
        if header.is_some() {
            return Ok((fen, None));
        }
        return Err(err("empty", "no moves found in the PGN".into()));
    }
    if tokens.len() > PGN_MAX_PLIES {
        return Err(err("malformed", format!("PGN longer than {PGN_MAX_PLIES} plies")));
    }
    let mut ucis = Vec::with_capacity(tokens.len());
    for token in &tokens {
        let black = fen.split_whitespace().nth(1) == Some("b");
        let Some(uci) = av2_view::routes::uci_for_san(&fen, token) else {
            let side = if black { "Black" } else { "White" };
            return Err(err(
                "pgn-move",
                format!("move {number} for {side} (\"{token}\") is not a legal atomic move at that point of the line"),
            ));
        };
        if black {
            number += 1;
        }
        fen = av2_chess::apply_move(&fen, &uci).map_err(|_| err("illegal", "the atomic rules reject this position".into()))?;
        ucis.push(uci);
    }
    Ok((av2_chess::canonical_fen(&fen), header.is_none().then_some(ucis)))
}

/// `_parse_public_position(raw)`: a FEN, else (movetext) a PGN.
pub fn public_position(raw: &str) -> Result<String, PositionError> {
    public_position_line(raw).map(|(fen, _)| fen)
}

/// [`public_position`] with the moves of a PGN that starts at the start
/// position.
pub fn public_position_line(raw: &str) -> Result<(String, Option<Vec<String>>), PositionError> {
    match public_fen(raw) {
        Ok(f) => Ok((f, None)),
        Err(e) if !looks_like_movetext(raw) => Err(e),
        Err(_) => public_pgn(raw),
    }
}

/// The most positions one PGN in the box may add to the tree (v1's link
/// length, 64).
pub const PGN_LINK_MAX_NEW: usize = 64;

/// A PGN from the start position, linked into the tree (math_god,
/// 21-Dec-2026): each of its moves the tree lacks is made as a click on
/// `goto/` makes it, so the position it ends on has the line as its history.
/// v1 seeded only that last position, with no parent, and the explorer could
/// only say "move order unknown" over it.  `Ok(false)`, nothing written, when
/// the line repeats a position, when it would add more than
/// [`PGN_LINK_MAX_NEW`] positions or when the start position is missing; the
/// box then seeds the position alone as before.
fn link_pgn_line(st: &ApiState, ucis: &[String]) -> Result<bool, Resp> {
    let mut fens = vec![av2_chess::start_fen()];
    for uci in ucis {
        let Ok(next) = av2_chess::apply_move(fens.last().unwrap(), uci) else { return Ok(false) };
        fens.push(next);
    }
    let keys: Vec<String> = fens.iter().map(|f| av2_chess::key_of(f).to_hex()).collect();
    if keys.iter().collect::<std::collections::HashSet<_>>().len() != keys.len() {
        return Ok(false);
    }
    // Is ply `i` in the tree: its position, and the edge to the next one?
    let linked = |g: &dyn GraphRead, i: usize| -> (Option<PosId>, bool) {
        let Some(parent) = by_key(g, &keys[i]) else { return (None, false) };
        let mut es = Vec::new();
        g.children(parent, &mut es);
        let edge =
            es.iter().any(|e| e.mv.to_uci() == ucis[i] && g.fen(e.child).is_some_and(|f| av2_chess::key_of(&f).to_hex() == keys[i + 1]));
        (Some(parent), edge)
    };
    let missing = st.reader.read(|g| (0..ucis.len()).filter(|&i| !linked(g, i).1).count());
    if missing > PGN_LINK_MAX_NEW {
        return Ok(false);
    }
    for i in 0..ucis.len() {
        let (parent, edge) = st.reader.read(|g| linked(g, i));
        if edge {
            continue;
        }
        let Some(parent) = parent else { return Ok(false) };
        let (Ok(mv), Ok(child), Ok(parent_moves)) =
            (av2_model::Move::parse(&ucis[i]), av2_expand::NewPosition::from_fen(&fens[i + 1]), av2_landing::link::prepare_moves(&fens[i]))
        else {
            return Err(Resp::error(500, "movegen"));
        };
        let child_moves = av2_landing::link::prepare_moves(&child.fen).unwrap_or_default();
        let click = crate::landing::Door::Click { now: st.now(), parent, mv, child, child_moves, parent_moves: Some(parent_moves) };
        if st.write(PipelineInput::Door(Box::new(click))).is_err() {
            return Err(busy());
        }
    }
    Ok(true)
}

/// One named position of the catalogue as the position box reads it.
#[derive(Clone, Debug, Default)]
pub struct OpeningEntry {
    pub key: String,
    pub fen: String,
    pub name: String,
    /// The name, its other names and aliases (`[name, *names, *aliases]`).
    pub all: Vec<String>,
    pub line_san: String,
    pub line_uci: Vec<String>,
    pub ply: i64,
}

/// The catalogue (`atomic_openings_v1.json`) as `_opening_matches` and
/// `openings.lookup_key` read it.
#[derive(Clone, Debug, Default)]
pub struct OpeningIndex {
    pub entries: Vec<OpeningEntry>,
    by_key: HashMap<String, usize>,
}

impl OpeningIndex {
    pub fn parse(text: &str) -> Result<OpeningIndex, String> {
        let doc = av2_view::json::parse(text).map_err(|e| format!("catalogue: {e:?}"))?;
        let entries = doc.get("entries").and_then(Json::as_array).ok_or("catalogue: no entries")?;
        let strs = |e: &Json, k: &str| -> Vec<String> {
            e.get(k).and_then(Json::as_array).map(|a| a.iter().filter_map(Json::as_str).map(str::to_string).collect()).unwrap_or_default()
        };
        let mut idx = OpeningIndex::default();
        for e in entries {
            let s = |k: &str| e.get(k).and_then(Json::as_str).unwrap_or("").to_string();
            let name = s("name");
            let mut all = vec![name.clone()];
            all.extend(strs(e, "names"));
            all.extend(strs(e, "aliases"));
            let line_uci = strs(e, "reference_line_uci");
            let ply = match e.get("ply") {
                Some(Json::Int(i)) => *i,
                _ => line_uci.len() as i64,
            };
            let entry = OpeningEntry { key: s("position_key"), fen: s("fen"), name, all, line_san: s("reference_line_san"), line_uci, ply };
            idx.by_key.insert(entry.key.clone(), idx.entries.len());
            idx.entries.push(entry);
        }
        Ok(idx)
    }

    pub fn get(&self, key: &str) -> Option<&OpeningEntry> {
        self.by_key.get(key).map(|&i| &self.entries[i])
    }

    fn ply(&self, key: &str) -> Option<i64> {
        self.get(key).map(|e| e.ply)
    }
}

/// One row of the opening search (`(key, fen, name, also, line, url)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpeningHit {
    pub key: String,
    pub fen: String,
    pub name: String,
    pub also: String,
    pub line: String,
    pub url: String,
}

fn folded(s: &str) -> String {
    s.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A named position as the search reads it.
struct NamedRow {
    key: String,
    fen: String,
    name: String,
    /// Every name, the shown one first.
    all: Vec<String>,
    line: String,
}

impl NamedRow {
    /// The row as a hit; `by` is the name that matched.
    fn hit(&self, by: &str) -> OpeningHit {
        let also = if by == self.name { String::new() } else { by.to_string() };
        OpeningHit {
            key: self.key.clone(),
            fen: self.fen.clone(),
            name: self.name.clone(),
            also,
            line: self.line.clone(),
            url: String::new(),
        }
    }

    /// The row when one of its names has the typed words ([`same_words`]).
    fn with_words(&self, typed: &[String]) -> Option<OpeningHit> {
        self.all.iter().find(|n| same_words(typed, &name_words(n))).map(|n| self.hit(n))
    }
}

/// The catalogue with the community's names over it, hidden ones left out.
fn named_rows(st: &ApiState) -> Vec<NamedRow> {
    let names = st.openings.as_ref().map(|o| o.current());
    let hidden = |k: &str| names.as_ref().is_some_and(|n| n.hidden.contains(k));
    // key -> (fen, shown name, names, line), in catalogue order then the community's.
    let mut order: Vec<String> = Vec::new();
    let mut entries: HashMap<String, (String, String, Vec<String>, String)> = HashMap::new();
    if let Some(idx) = &st.opening_index {
        for e in &idx.entries {
            if hidden(&e.key) {
                continue;
            }
            if !entries.contains_key(&e.key) {
                order.push(e.key.clone());
            }
            entries.insert(e.key.clone(), (e.fen.clone(), e.name.clone(), e.all.clone(), e.line_san.clone()));
        }
    }
    if let Some(n) = &names {
        let mut community: Vec<(&String, &av2_view::openings::CommunityName)> = n.community.iter().collect();
        community.sort_by(|a, b| a.0.cmp(b.0));
        for (key, row) in community {
            let (fen, _, prev, line) = entries.remove(key).unwrap_or_else(|| {
                order.push(key.clone());
                (String::new(), String::new(), Vec::new(), String::new())
            });
            let mut all = vec![row.name.clone()];
            all.extend(prev);
            entries.insert(key.clone(), (fen, row.name.clone(), all, line));
        }
    }
    order.into_iter().filter_map(|key| entries.remove(&key).map(|(fen, name, all, line)| NamedRow { key, fen, name, all, line })).collect()
}

/// `_opening_matches(query)`: exact names first (by name), else the names
/// that contain it, with the ones that say it with other punctuation, order
/// or spelling of "defence", shortest first.
fn opening_matches(st: &ApiState, query: &str) -> Vec<OpeningHit> {
    let (exact, partial) = named_matches(st, query);
    if exact.is_empty() { partial } else { exact }
}

/// The names that are the text, and the ones that contain it or its words.
fn named_matches(st: &ApiState, query: &str) -> (Vec<OpeningHit>, Vec<OpeningHit>) {
    let wanted = folded(query);
    if wanted.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let (mut exact, mut partial): (Vec<OpeningHit>, Vec<OpeningHit>) = (Vec::new(), Vec::new());
    let rows = named_rows(st);
    let mut others: Vec<&NamedRow> = Vec::new();
    for r in &rows {
        let hits: Vec<&String> = r.all.iter().filter(|n| !n.is_empty() && folded(n).contains(&wanted)).collect();
        if hits.is_empty() {
            others.push(r);
            continue;
        }
        let row = r.hit(if folded(&r.name).contains(&wanted) { &r.name } else { hits[0] });
        if hits.iter().any(|n| folded(n) == wanted) {
            exact.push(row);
        } else {
            partial.push(row);
        }
    }
    exact.sort_by_key(|r| r.name.to_lowercase());
    if !partial.is_empty() {
        let typed = name_words(query);
        partial.extend(others.iter().filter_map(|r| r.with_words(&typed)));
    }
    partial.sort_by_key(|r| (r.name.chars().count(), r.name.to_lowercase()));
    (exact, partial)
}

/// `GET /atomicdb/fen/?q=<text>` (Max, 28-Dec-2026): the openings of the
/// tree the top bar lists while a name is typed, each with its eval from
/// White's side.  Reads only; Enter posts the form as before.
fn opening_suggestions(st: &ApiState, query: &str) -> Resp {
    let query = query.trim();
    let mut found = Vec::new();
    if !query.contains('/') && query.chars().count() <= OPENING_QUERY_MAX_CHARS {
        let (exact, partial) = named_matches(st, query);
        found.extend(exact);
        found.extend(partial);
        if found.is_empty() {
            found = opening_guesses(st, query).0;
        }
    }
    let rows: Vec<(OpeningHit, String)> = st.reader.read(|g| {
        let valued = found.iter().filter_map(|h| {
            let c = g.core(by_key(g, &h.key)?);
            let value = av2_view::roots::value_of(c.status(), c.backed().map(i32::from), c.eval().map(i32::from));
            Some((h.clone(), av2_view::roots::value_text(value, c.status())))
        });
        valued.take(OPENING_SUGGESTIONS_MAX).collect()
    });
    let declared = declared_routes(st);
    let keys: Vec<String> = rows.iter().map(|(h, _)| h.key.clone()).collect();
    let urls = opening_result_urls(st, &keys, &declared);
    let list = rows.into_iter().map(|(h, value)| {
        let line = if h.line.is_empty() { declared.get(&h.key).map(|(_, san)| san.clone()).unwrap_or_default() } else { h.line };
        obj(vec![
            ("name", Json::str(h.name)),
            ("also", Json::str(h.also)),
            ("line", Json::str(line)),
            ("value", Json::str(value)),
            ("url", Json::str(urls[&h.key].clone())),
        ])
    });
    json(200, vec![("openings", Json::Arr(list.collect()))]).with_header("Cache-Control", "public, max-age=60")
}

/// The words of a name as people type them: lower case, no punctuation, no
/// final "s" ("King's", "Kings" and "King" are one), one spelling of
/// "defence".
fn name_words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .replace(['\'', '\u{2019}', '`'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| match w {
            "defence" | "defences" => "defense",
            w if w.len() > 3 => w.strip_suffix('s').unwrap_or(w),
            w => w,
        })
        .map(str::to_string)
        .collect()
}

/// The fewest edits (insert, delete, replace, swap two neighbours) that turn
/// `a` into `b`, or into some part of `b` when `inside`.
fn edits(a: &[char], b: &[char], inside: bool) -> usize {
    let mut before: Vec<usize> = Vec::new();
    let mut last: Vec<usize> = (0..=b.len()).map(|j| if inside { 0 } else { j }).collect();
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let mut d = (last[j] + 1).min(row[j - 1] + 1).min(last[j - 1] + usize::from(a[i - 1] != b[j - 1]));
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(before[j - 2] + 1);
            }
            row.push(d);
        }
        before = std::mem::replace(&mut last, row);
    }
    if inside { last.into_iter().min().unwrap_or(a.len()) } else { last[b.len()] }
}

/// Whether a name has the typed words, in any order: each starts a word of
/// it, or is four letters or more inside one, or the name holds them all once
/// the spaces are gone ("wild killer", "trojan knight", "opengame").
fn same_words(typed: &[String], name: &[String]) -> bool {
    let holds = |w: &String| name.iter().any(|n| n.starts_with(w.as_str()) || (w.len() > 3 && n.contains(w.as_str())));
    let glued = typed.concat();
    !typed.is_empty() && (typed.iter().all(holds) || (glued.len() > 3 && name.concat().contains(&glued)))
}

/// The letters to correct between the typed words and a name, at most one in
/// every four of a word; `None` when that is not enough.
fn name_distance(typed: &[String], name: &[String]) -> Option<usize> {
    let chars = |s: &str| s.chars().collect::<Vec<char>>();
    let word = |w: &String| {
        if same_words(std::slice::from_ref(w), name) {
            return Some(0);
        }
        let w = chars(w);
        name.iter().map(|n| edits(&w, &chars(n), false)).min().filter(|&d| d <= w.len() / 4)
    };
    let by_word = typed.iter().map(word).sum::<Option<usize>>();
    // Words split in the wrong place. A short text is close to a part of
    // almost any name, so it does not count.
    let glued = chars(&typed.concat());
    let whole = (glued.len() >= 8).then(|| edits(&glued, &chars(&name.concat()), true)).filter(|&d| d <= glued.len() / 4);
    by_word.into_iter().chain(whole).min()
}

/// What to offer when no name contains the text (rhaxier and cz_eclipsia,
/// 22-Dec-2026): the names with the same words, whatever the punctuation and
/// the order (`false`), else the closest spellings, best first (`true`).
fn opening_guesses(st: &ApiState, query: &str) -> (Vec<OpeningHit>, bool) {
    let typed = name_words(query);
    if typed.is_empty() || query.chars().count() > OPENING_QUERY_MAX_CHARS {
        return (Vec::new(), false);
    }
    let rows = named_rows(st);
    let same = rows.iter().filter_map(|r| r.with_words(&typed));
    let mut found: Vec<(usize, OpeningHit)> = same.map(|h| (0, h)).collect();
    let close = found.is_empty();
    if close {
        found.extend(rows.iter().filter_map(|r| {
            let near = r.all.iter().filter_map(|n| name_distance(&typed, &name_words(n)).map(|d| (d, n)));
            near.min_by_key(|(d, _)| *d).map(|(d, n)| (d, r.hit(n)))
        }));
    }
    // The shown names before the ones that match by another name.
    found.sort_by_key(|(d, r)| (*d, !r.also.is_empty(), r.name.chars().count(), r.name.to_lowercase()));
    if close {
        found.truncate(OPENING_GUESSES_MAX);
    }
    (found.into_iter().map(|(_, r)| r).collect(), close)
}

/// The declared lines of named positions (`opening_routes.routes()`):
/// `{key: (moves, SAN text)}`.
fn declared_routes(st: &ApiState) -> HashMap<String, (Vec<String>, String)> {
    let Some(meta) = &st.meta else { return HashMap::new() };
    meta.routes()
        .map(|rows| {
            rows.into_iter()
                .map(|r| {
                    let moves =
                        r.line.split(|c: char| c == ',' || c.is_whitespace()).filter(|t| !t.is_empty()).map(str::to_string).collect();
                    (r.key, (moves, r.line_san))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `_opening_result_urls(keys)`: each through its declared or catalogue
/// line where the explorer can open it as it is, else the bare position.
fn opening_result_urls(st: &ApiState, keys: &[String], declared: &HashMap<String, (Vec<String>, String)>) -> HashMap<String, String> {
    let decl: av2_view::routes::Declared = declared.iter().map(|(k, (m, _))| (k.clone(), m.clone())).collect();
    let pairs: Vec<(String, Vec<String>)> = keys
        .iter()
        .filter_map(|k| {
            let catalogue = st.opening_index.as_ref().and_then(|i| i.get(k)).map(|e| e.line_uci.clone()).unwrap_or_default();
            av2_view::routes::route_for(k, &catalogue, &decl).map(|l| (k.clone(), l))
        })
        .collect();
    let openable = st.reader.read(|g| av2_view::routes::openable(g, &pairs));
    keys.iter().map(|k| (k.clone(), av2_view::routes::explore_url(k, openable.get(k).map(Vec::as_slice)))).collect()
}

/// `_opening_jump(request, raw)`: the answer to an opening name, `None` when
/// it is not one.
fn opening_jump(st: &ApiState, req: &Req, raw: &str) -> Option<Resp> {
    let raw = raw.trim();
    if raw.contains('/') || raw.chars().count() > OPENING_QUERY_MAX_CHARS {
        return None;
    }
    opening_answer(st, req, raw, opening_matches(st, raw), false)
}

/// One match opens its position, several are listed. `close`: they are
/// guesses at a misspelt name, so even one is only offered.
fn opening_answer(st: &ApiState, req: &Req, raw: &str, found: Vec<OpeningHit>, close: bool) -> Option<Resp> {
    if found.is_empty() {
        return None;
    }
    let declared = declared_routes(st);
    if found.len() == 1 && !close {
        let hit = &found[0];
        let known = st.reader.read(|g| by_key(g, &hit.key).is_some());
        if !hit.fen.is_empty() && !known {
            let seeded = av2_expand::NewPosition::from_fen(&hit.fen)
                .ok()
                .and_then(|new| av2_landing::link::prepare_moves(&new.fen).ok().map(|m| (new, m)));
            if let Some((new, moves)) = seeded
                && let Err(r) = door(st, DoorInput::SiteSeed(Box::new(SiteSeed { now: st.now(), new, moves, ip: None })))
            {
                return Some(r);
            }
        }
        let urls = opening_result_urls(st, std::slice::from_ref(&hit.key), &declared);
        return Some(redirect(&urls[&hit.key]));
    }
    let shown: Vec<OpeningHit> = found.iter().take(OPENING_RESULTS_MAX).cloned().collect();
    let keys: Vec<String> = shown.iter().map(|h| h.key.clone()).collect();
    let urls = opening_result_urls(st, &keys, &declared);
    let results: Vec<OpeningHit> = shown
        .into_iter()
        .map(|mut h| {
            if h.line.is_empty()
                && let Some((_, san)) = declared.get(&h.key)
            {
                h.line = san.clone();
            }
            h.url = urls[&h.key].clone();
            h
        })
        .collect();
    let more = found.len().saturating_sub(OPENING_RESULTS_MAX);
    Some(page(st, req, &SitePage::OpeningSearch { query: raw, results: &results, more, close }, 200))
}

/// `POST /atomicdb/fen/` (`views.fen_jump`): a FEN, a PGN or an opening name;
/// a PGN from the start position is linked into the tree ([`link_pgn_line`]),
/// any other position the tree does not have is seeded.
fn fen_jump(st: &ApiState, req: &Req) -> Resp {
    if req.method != "POST" {
        return redirect("/atomicdb/");
    }
    let f = req.form();
    let raw = f.str("fen");
    if raw.trim().is_empty() {
        let root = av2_chess::key_of(&av2_chess::start_fen()).to_hex();
        return redirect(&format!("/atomicdb/explore/{root}/"));
    }
    if let Some(r) = opening_jump(st, req, raw) {
        return r;
    }
    let (fen, line) = match public_position_line(raw) {
        Ok(f) => f,
        Err(e) => {
            let stripped = raw.trim();
            if e.reason == "malformed" && !stripped.contains('/') && !looks_like_movetext(stripped) {
                let (guesses, close) = opening_guesses(st, stripped);
                if let Some(r) = opening_answer(st, req, stripped, guesses, close) {
                    return r;
                }
                let note = format!("No opening is called \"{stripped}\" yet, and it is not a FEN or a PGN either.");
                return page(st, req, &SitePage::Missing { fen_error: None, note: Some(&note) }, 400);
            }
            return page(st, req, &SitePage::Missing { fen_error: Some(&e.detail), note: None }, 400);
        }
    };
    let key = av2_chess::key_of(&fen).to_hex();
    if let Some(ucis) = line.filter(|u| !u.is_empty()) {
        match link_pgn_line(st, &ucis) {
            Err(r) => return r,
            Ok(true) if ucis.len() <= PLAY_ROUTE_MAX_PLIES => return redirect(&explore_url(&key, Some(&ucis), None)),
            Ok(true) => return redirect(&explore_url(&key, None, None)),
            Ok(false) => {}
        }
    }
    if !st.reader.read(|g| by_key(g, &key).is_some()) {
        let (Ok(new), Ok(moves)) = (av2_expand::NewPosition::from_fen(&fen), av2_landing::link::prepare_moves(&fen)) else {
            return page(st, req, &SitePage::Missing { fen_error: Some("that FEN could not be read"), note: None }, 400);
        };
        if let Err(r) = door(st, DoorInput::SiteSeed(Box::new(SiteSeed { now: st.now(), new, moves, ip: Some(req.client_ip()) }))) {
            return r;
        }
    }
    redirect(&format!("/atomicdb/explore/{key}/"))
}

// ------------------------------------------------------------ the HTML answers

/// The two HTML pages these doors answer with (v1 `missing.html` and
/// `opening_search.html`).
pub enum SitePage<'a> {
    Missing { fen_error: Option<&'a str>, note: Option<&'a str> },
    OpeningSearch { query: &'a str, results: &'a [OpeningHit], more: usize, close: bool },
}

/// Renders them in the site's shell (the website, when it shares the
/// process); without one, [`plain_page`].
pub trait SitePages: Send + Sync {
    fn render(&self, req: &Req, page: &SitePage, status: u16) -> Resp;
}

fn page(st: &ApiState, req: &Req, p: &SitePage, status: u16) -> Resp {
    match &st.pages {
        Some(pages) => pages.render(req, p, status),
        None => plain_page(p, status),
    }
}

/// Django's autoescape.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

/// The content block of each page, as v1's templates write it.
pub fn page_content(p: &SitePage) -> (String, String) {
    match p {
        SitePage::Missing { fen_error, note } => {
            let inner = match (fen_error, note) {
                (Some(e), _) => format!("That FEN was not accepted:\n<strong>{}</strong>", escape(e)),
                (None, Some(n)) => escape(n),
                (None, None) => "Position not in the tree (yet).".into(),
            };
            ("AtomicDB".into(), format!("<p class=\"dim\">{inner}\n<a href=\"/atomicdb/\">Back to the home page</a></p>"))
        }
        SitePage::OpeningSearch { query, results, more, close } => {
            let q = escape(query);
            let heading = if *close {
                format!("No opening is called &ldquo;{q}&rdquo;. Did you mean:")
            } else {
                format!("Openings matching &ldquo;{q}&rdquo;")
            };
            let mut body = format!(
                "<h1 style=\"font-size:1.15rem\">{heading}</h1>\n<ul class=\"opening-results\" style=\"line-height:1.8;padding-left:1.2rem\">\n"
            );
            for h in results.iter() {
                body.push_str(&format!("<li><a href=\"{}\">{}</a>", escape(&h.url), escape(&h.name)));
                if !h.also.is_empty() {
                    body.push_str(&format!(" <span class=\"dim\">(also &ldquo;{}&rdquo;)</span>", escape(&h.also)));
                }
                if !h.line.is_empty() {
                    body.push_str(&format!(" <span class=\"dim\" style=\"font-size:.82rem\">&middot; {}</span>", escape(&h.line)));
                }
                body.push_str("</li>\n");
            }
            body.push_str("</ul>\n");
            if *more > 0 {
                body.push_str(&format!("<p class=\"dim\">and {more} more: type more of the name to narrow it down.</p>\n"));
            }
            body.push_str(&format!(
                "<form class=\"fenbox\" method=\"post\" action=\"/atomicdb/fen/\"><input type=\"hidden\" name=\"csrfmiddlewaretoken\" value=\"\">\n  <input name=\"fen\" value=\"{q}\" spellcheck=\"false\" autocomplete=\"off\"\n    aria-label=\"An opening name, a FEN or a PGN\">\n  <button class=\"reqbtn\">Go</button>\n</form>\n"
            ));
            (format!("Openings matching \"{}\"", query), body)
        }
    }
}

/// A page without the site's shell.
pub fn plain_page(p: &SitePage, status: u16) -> Resp {
    let (title, body) = page_content(p);
    let html = format!(
        "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>{}</title><link rel=\"stylesheet\" href=\"/static/atomicdb/atomicdb.css\"></head>\n<body><main>{body}</main></body></html>\n",
        escape(&title)
    );
    Resp { status, content_type: "text/html; charset=utf-8".into(), headers: Vec::new(), body: html.into_bytes() }
}
