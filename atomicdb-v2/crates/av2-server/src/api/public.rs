//! The public JSON API (`docs/api-contract.md` sections 3 and 4).
//!
//! Reads go through `av2-view` (the read-side rules) over the store's
//! lock-free reader plus the queue's read copy (searched budgets, task
//! rows, worker pings); writes are writer inputs (`PipelineInput::Door` for a
//! request, queue inputs for bump/cancel).  Views that are not CSRF-exempt
//! answer an unsafe method with Django's 403 page; the script doors never
//! read the session cookie.

use super::ApiState;
use super::django::Account;
use super::http::{Req, Resp, obj};
use super::pyfmt::human;
use crate::door::{DoorInput, DoorOutput, DoorRequest, LiveTask};
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_model::key::Key;
use av2_model::{GraphRead, PosId, Status};
use av2_queue::consts::{SUBTREE_REQUEST_NODES, SUBTREE_SEARCH_NODES, SUBTREE_TASK_CAP};
use av2_queue::{GraphEnv, Input, Output, QueueState, RequestReq, Source, TState};
use av2_view::json::Json;
use av2_view::source::ViewSource;

/// The public doors by path, `None` for any other path.
pub fn route(st: &ApiState, req: &Req) -> Option<Resp> {
    let path = req.path.as_str();
    let p = path.strip_prefix("/atomicdb/api/")?;
    Some(match p {
        "query" | "principal-variations" | "backed-source" => csrf(req).unwrap_or_else(|| read_view(st, req)),
        "roots" | "roots/" => csrf(req).unwrap_or_else(|| roots(st)),
        "map/v1" => csrf(req).unwrap_or_else(|| map(st, req)),
        "request" => request(st, req),
        "request-children" | "request-children/" => request_children(st, req),
        "my-queue" | "my-queue/" => my_queue(st, req),
        "my-workers" | "my-workers/" => my_workers(st, req),
        "my-results" | "my-results/" => my_results(st, req),
        "proof" | "proof/" if matches!(req.method.as_str(), "GET" | "HEAD") => super::proof::download(st, req),
        "proof" | "proof/" => super::proof::upload(st, req),
        "prove-next" => super::wins::next(st, req),
        "prove-list" => super::wins::list(st, req),
        _ => {
            if let Some(key) = p.strip_prefix("frontier/").and_then(|k| k.strip_suffix('/')).filter(|k| !k.is_empty() && !k.contains('/')) {
                return Some(csrf(req).unwrap_or_else(|| frontier(st, key)));
            }
            if let Some(key) =
                p.strip_prefix("live-request/").and_then(|k| k.strip_suffix('/')).filter(|k| !k.is_empty() && !k.contains('/'))
            {
                return Some(csrf(req).unwrap_or_else(|| live_request(st, req, key)));
            }
            if let Some(id) = int_path(p, "queue-bump/") {
                return Some(queue_bump(st, req, id));
            }
            if let Some(id) = int_path(p, "queue-cancel/") {
                return Some(queue_cancel(st, req, id));
            }
            return None;
        }
    })
}

/// `<int:task_id>` with or without the trailing slash.
fn int_path(p: &str, prefix: &str) -> Option<u64> {
    let rest = p.strip_prefix(prefix)?;
    let digits = rest.strip_suffix('/').unwrap_or(rest);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(digits.parse::<u64>().unwrap_or(u64::MAX))
}

/// Django's CSRF middleware: an unsafe method on a view that is not exempt
/// fails before the view runs (no token can be valid here: the API has no
/// page that hands one out).
fn csrf(req: &Req) -> Option<Resp> {
    match req.method.as_str() {
        "GET" | "HEAD" | "OPTIONS" | "TRACE" => None,
        _ => Some(Resp::csrf_failure()),
    }
}

fn refused(status: u16, reason: &str) -> Resp {
    Resp::json(status, &obj(vec![("status", Json::str("refused")), ("reason", Json::str(reason))]))
}

// ------------------------------------------------------------ reads

/// `av2-view`'s source over a store view and the queue's read copy.
struct StoreSource<'a> {
    g: &'a dyn GraphRead,
    q: &'a QueueState,
    /// Opening names in force (`query?opening=1`), when configured.
    names: Option<&'a av2_view::openings::Catalog>,
    /// Display-only proof entropy (`api/query`'s `est_proof_mn`,
    /// `entropy_bits`): nothing else reads it.
    proofs: Option<&'a av2_proof::SharedProofs>,
}

impl ViewSource for StoreSource<'_> {
    fn proof_entropy(&self, id: PosId) -> Option<f64> {
        av2_proof::look_up(self.proofs, |p| p.entropy_for(self.g, id))
    }
    fn move_entropy(&self, parent: PosId, mv: av2_model::Move, child: PosId) -> Option<f64> {
        av2_proof::look_up(self.proofs, |p| p.row_entropy(self.g, parent, &av2_model::Edge { child, mv }))
    }
    fn shown_move_entropy(&self, parent: PosId, mv: av2_model::Move, child: PosId) -> (Option<f64>, bool) {
        let s = av2_proof::look_up(self.proofs, |p| p.row_entropy_with_source(self.g, parent, &av2_model::Edge { child, mv }));
        (s.map(|x| x.0), s.is_some_and(|x| x.1))
    }
    fn shown_proof_entropy(&self, id: PosId) -> (Option<f64>, bool) {
        let s = av2_proof::look_up(self.proofs, |p| p.entropy_with_source(self.g, id));
        (s.map(|x| x.0), s.is_some_and(|x| x.1))
    }
    fn serves_entropy(&self) -> bool {
        self.proofs.is_some()
    }
    fn graph(&self) -> &dyn GraphRead {
        self.g
    }
    fn searched_budget(&self, id: PosId) -> Option<u64> {
        let env = GraphEnv::new(self.g);
        self.q.searched_budget(id.0, &env)
    }
    fn opening_names(&self) -> Option<&dyn av2_view::openings::OpeningNames> {
        self.names.map(|c| c as &dyn av2_view::openings::OpeningNames)
    }
}

/// `api/query`, `api/principal-variations`, `api/backed-source` (3.1-3.3).
fn read_view(st: &ApiState, req: &Req) -> Resp {
    let guard = st.queue.read().unwrap_or_else(|e| e.into_inner());
    let q = &*guard;
    let names = st.openings.as_ref().map(|o| o.current());
    let answer = st.reader.read(|v| {
        let src = StoreSource { g: v, q: &q.state, names: names.as_deref(), proofs: st.proofs.as_ref() };
        av2_view::api::get(&src, &req.path, &req.query)
    });
    match answer {
        Some(a) => Resp::json_text(a.status, a.body),
        None => Resp::not_found(),
    }
}

/// Look a stored key up (`Position.objects.filter(key=key)`).
pub(super) fn by_key(g: &dyn GraphRead, key: &str) -> Option<PosId> {
    let k = Key::from_hex(key).ok()?;
    if k.to_hex() != key {
        return None;
    }
    let id = g.lookup(&k.fingerprint())?;
    (g.fen(id).map(|f| Key::of_canonical_fen(&f) == k).unwrap_or(false)).then_some(id)
}

fn status_word(s: Status) -> &'static str {
    match s {
        Status::Unknown => "UNKNOWN",
        Status::WhiteWin => "WHITE_WIN",
        Status::BlackWin => "BLACK_WIN",
        Status::Draw => "DRAW",
    }
}

/// `GET /atomicdb/api/frontier/<key>/` (3.4).
fn frontier(st: &ApiState, key: &str) -> Resp {
    let guard = st.queue.read().unwrap_or_else(|e| e.into_inner());
    let q = &*guard;
    st.reader.read(|g| {
        let Some(id) = by_key(g, key) else { return Resp::error(404, "unknown position") };
        let mut edges = Vec::new();
        g.children(id, &mut edges);
        let mut children: Vec<PosId> = edges.iter().map(|e| e.child).collect();
        children.sort_by_key(|c| c.0);
        children.dedup();
        let solved = children.iter().filter(|c| g.core(**c).status() != Status::Unknown).count();
        let (mut running, mut queued, mut done) = (0i64, 0i64, 0i64);
        // One join row per (edge, task): a child reached by two edges counts twice.
        for e in &edges {
            for t in q.state.tasks_of(e.child.0).filter(|t| t.source == Source::User) {
                match t.state {
                    TState::Leased => running += 1,
                    TState::Pending => queued += 1,
                    TState::Completed => done += 1,
                    TState::Cancelled => {}
                }
            }
        }
        Resp::json(
            200,
            &obj(vec![
                ("key", Json::str(key)),
                ("status", Json::str(status_word(g.core(id).status()))),
                ("children_total", Json::Int(children.len() as i64)),
                ("children_solved", Json::Int(solved as i64)),
                ("running", Json::Int(running)),
                ("queued", Json::Int(queued)),
                ("done", Json::Int(done)),
            ]),
        )
    })
}

/// `GET /atomicdb/api/live-request/<key>/` (3.5).  The sentence and the chip
/// are volatile (clock, session, machine speed); the shape is v1's.
fn live_request(st: &ApiState, req: &Req, key: &str) -> Resp {
    let user = req.cookie("sessionid").and_then(|s| st.sessions.user(s)).map(|u| u.username).unwrap_or_default();
    let guard = st.queue.read().unwrap_or_else(|e| e.into_inner());
    let q = &*guard;
    let now = st.now();
    let resp = st.reader.read(|g| {
        let Some(id) = by_key(g, key) else { return Resp::error(404, "unknown position") };
        if !g.core(id).user_servable() {
            return Resp::json(200, &obj(vec![("live", Json::Bool(false))]));
        }
        let Some(t) = q.state.live_tasks_of(id.0).into_iter().filter(|t| t.source == Source::User).min_by_key(|t| t.id).cloned() else {
            return Resp::json(200, &obj(vec![("live", Json::Bool(false))]));
        };
        let budget = format!("{} nodes", human(t.budget));
        let (text, chip) = if t.state == TState::Pending {
            let yours = if !user.is_empty() && (t.requested_by == user || t.also.contains(&user)) { " · yours" } else { "" };
            (format!("Waiting for a worker · {budget}{yours}"), "cold")
        } else {
            // The sentence names the account too when the machine name does
            // not carry it (math_god, 16-Dec-2026); `text` is display only.
            // A discreet account's request names no machine (jean_heibig,
            // 21-Dec-2026): the machine's name carries its owner's.
            let private = t.source == Source::User
                && !t.requested_by.is_empty()
                && st.meta.as_ref().is_some_and(|m| m.discreet(&t.requested_by).unwrap_or(false));
            let machine = if t.machine.is_empty() || private {
                "a worker".to_string()
            } else {
                av2_queue::machine_label(&t.machine, q.state.lease_account(&t))
            };
            let beat = t.heartbeat_at.or(t.leased_at);
            let silence = beat.map(|b| (now - b) as f64 / 1000.0);
            match silence {
                Some(s) if s <= 90.0 => (format!("Searching now on {machine} · {budget} · no time estimate yet"), "hot"),
                _ => (format!("Sent to {machine} · {budget} · quiet"), "cold"),
            }
        };
        Resp::json(200, &obj(vec![("live", Json::Bool(true)), ("text", Json::str(text)), ("chip", Json::str(chip))]))
    });
    resp.with_header("Vary", "Cookie")
}

/// `GET /atomicdb/api/roots` (3.6): served by the projection (plan D7).
fn roots(st: &ApiState) -> Resp {
    if let (Some(meta), Some(openings)) = (&st.meta, &st.openings) {
        return st.roots_cache.answer(|| {
            let names = openings.current();
            st.reader.read(|g| super::roots::build(g, meta, &st.catalogue, &names))
        });
    }
    match st.projection.roots() {
        Some(body) => Resp::json_text(200, body).with_header("Cache-Control", "max-age=30"),
        None => Resp::json(503, &obj(vec![("error", Json::str("the roots table is not available yet"))]))
            .with_header("Retry-After", "30")
            .with_header("Cache-Control", "no-store"),
    }
}

fn map_error(status: u16, code: &str, message: &str) -> Resp {
    // Canonical JSON: sort_keys, compact separators, UTF-8.
    let body = format!(
        "{{\"error\":{{\"code\":{},\"message\":{}}},\"schema\":\"atomicdb.map.error.v1\"}}",
        serde_json::to_string(code).unwrap_or_default(),
        serde_json::to_string(message).unwrap_or_default()
    );
    let mut r = Resp::json_text(status, body);
    if status == 503 {
        r = r.with_header("Cache-Control", "no-store");
    }
    r
}

/// `GET|HEAD /atomicdb/api/map/v1` (3.7): parameter checks exactly as v1;
/// the body comes from the published snapshot (projection), 503
/// `snapshot_unavailable` while there is none.
fn map(st: &ApiState, req: &Req) -> Resp {
    // The snapshot artifact (`--map-snapshot`), served by av2-map exactly as
    // v1's `map_api`: checks in v1's order, v1's error bodies, ETag, 304, gzip.
    if let Some(m) = &st.map {
        let names = st.openings.as_ref().map(|o| o.current());
        let empty = av2_view::openings::Catalog::default();
        return m.answer(req, names.as_deref().unwrap_or(&empty));
    }
    if req.method != "GET" && req.method != "HEAD" {
        return map_error(405, "method_not_allowed", "GET required").with_header("Allow", "GET, HEAD");
    }
    let allowed = ["depth", "limit", "root", "weight"];
    let mut names: Vec<&str> = req.query.iter().map(|(k, _)| k.as_str()).filter(|k| !allowed.contains(k)).collect();
    names.sort();
    if let Some(first) = names.first() {
        return map_error(400, "invalid_query", &format!("unknown query parameter: {first}"));
    }
    let int = |name: &str, lo: i64, hi: i64, default: i64| -> Result<i64, Resp> {
        match req.query_get(name) {
            None => Ok(default),
            Some(raw) => {
                let v = av2_queue::protocol::py_int(raw)
                    .ok_or_else(|| map_error(400, "invalid_query", &format!("{name} must be an integer")))?;
                if v < lo || v > hi {
                    return Err(map_error(400, "invalid_query", &format!("{name} must be between {lo} and {hi}")));
                }
                Ok(v)
            }
        }
    };
    let limit = match int("limit", 1, 600, 500) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let depth = match int("depth", 1, 32, 16) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let weight = req.query_get("weight").unwrap_or("frontier");
    if !matches!(weight, "frontier" | "explored" | "compute") {
        return map_error(400, "invalid_weight", "weight must be frontier, explored or compute");
    }
    let root = match req.query_get("root") {
        None => None,
        Some(r) => {
            let r = r.to_ascii_lowercase();
            if r.len() != 64 || !r.bytes().all(|b| b.is_ascii_hexdigit()) {
                return map_error(400, "invalid_root", "root must be a 64-hex key");
            }
            Some(r)
        }
    };
    match st.projection.map(root.as_deref(), weight, limit as u32, depth as u32) {
        None => map_error(503, "snapshot_unavailable", "Atomic move-tree snapshot is temporarily unavailable"),
        Some(a) if a.status == 404 => map_error(404, "root_not_found", "root is not startpos-reachable"),
        Some(a) => Resp::json_text(a.status, a.body).with_header("Cache-Control", "public, max-age=60, stale-while-revalidate=300"),
    }
}

// ------------------------------------------------------------ api/request

/// `_api_request_identity`: `(account, bad credentials)`.
fn request_identity(st: &ApiState, f: &super::http::Form) -> (Option<Account>, bool) {
    if f.str("username").is_empty() && f.str("password").is_empty() {
        return (None, false);
    }
    match st.auth(f.str("username"), f.str("password")) {
        Some(u) => (Some(u), false),
        None => (None, true),
    }
}

/// `depth.may_choose(user)`: staff, or an enabled profile that delivered a
/// search in the last 7 days (`lanes.ran_a_worker`).
pub(super) fn may_choose(st: &ApiState, user: Option<&Account>, now: i64) -> bool {
    let Some(u) = user else { return false };
    if u.is_staff {
        return true;
    }
    if !st.accounts.enabled(&u.username) {
        return false;
    }
    st.queue.read().map(|q| q.state.ran_a_worker(&u.username, now)).unwrap_or(false)
}

fn ladder_reason(with_subtree: bool) -> String {
    let rungs = av2_queue::budget::request_sizes().iter().map(|r| r.to_string()).collect::<Vec<_>>().join(", ");
    if with_subtree {
        format!(
            "budget must be one of the ladder rungs ({rungs}) or {SUBTREE_REQUEST_NODES}, which queues up to {SUBTREE_TASK_CAP} searches of {SUBTREE_SEARCH_NODES} below the position"
        )
    } else {
        format!("budget must be one of the ladder rungs ({rungs})")
    }
}

/// `depth.asks_for_subtree(raw)`.
fn asks_for_subtree(raw: Option<&str>) -> bool {
    raw.and_then(|r| av2_queue::protocol::py_int(r.trim())).map(|v| v == SUBTREE_REQUEST_NODES as i64).unwrap_or(false)
}

/// `_request_priority`: `background` or the refusal.
fn request_priority(f: &super::http::Form) -> Result<bool, Resp> {
    let raw = f.get("priority").filter(|s| !s.is_empty()).unwrap_or("low");
    match raw.trim().to_lowercase().as_str() {
        "low" => Ok(true),
        "normal" => Ok(false),
        _ => Err(refused(400, "priority must be low (the default) or normal")),
    }
}

/// `views.API_MOVES_MAX_PLIES` (`PLAY_ROUTE_MAX_PLIES`).
pub const API_MOVES_MAX_PLIES: usize = av2_view::lineage::PLAY_ROUTE_MAX_PLIES;

/// `PLAY_UCI_RE`: a UCI move as the explorer's `?play=` takes it.
fn is_uci(s: &str) -> bool {
    let b = s.as_bytes();
    let sq = |f: u8, r: u8| (b'a'..=b'h').contains(&f) && (b'1'..=b'8').contains(&r);
    (b.len() == 4 || (b.len() == 5 && b"qrbnk".contains(&b[4]))) && sq(b[0], b[1]) && sq(b[2], b[3])
}

/// `_api_moves_route(raw, target_key)`: `(route, "")` or `("", reason)`.
/// `target_known`: the request's own position counts as present (it is
/// seeded by the same call before v1 reads the line).
pub fn api_moves_route(st: &ApiState, raw: &str, target: &Key) -> (String, String) {
    let (route, reason, _) = api_moves_route_keys(st, raw, target);
    (route, reason)
}

/// `api_moves_route` with the keys of the line (start position first): the
/// `_route_prefix_keys` of a usable line, empty otherwise.
pub fn api_moves_route_keys(st: &ApiState, raw: &str, target: &Key) -> (String, String, Vec<Key>) {
    let raw = raw.trim();
    if raw.chars().count() > API_MOVES_MAX_PLIES * 8 {
        return (String::new(), format!("the line is longer than {API_MOVES_MAX_PLIES} plies"), Vec::new());
    }
    let ucis: Vec<String> =
        raw.split(|c: char| c.is_whitespace() || c == ',').filter(|t| !t.is_empty()).map(|t| t.to_lowercase()).collect();
    if ucis.is_empty() {
        return (String::new(), String::new(), Vec::new());
    }
    if ucis.len() > API_MOVES_MAX_PLIES {
        return (String::new(), format!("the line is longer than {API_MOVES_MAX_PLIES} plies"), Vec::new());
    }
    let mut fen = av2_chess::start_fen();
    let mut keys = vec![Key::of_canonical_fen(&fen)];
    for (i, uci) in ucis.iter().enumerate() {
        let ply = i + 1;
        if !is_uci(uci) {
            return (String::new(), format!("ply {ply} ({uci}) is not a UCI move"), Vec::new());
        }
        match av2_chess::apply_move(&fen, uci) {
            Ok(next) => fen = next,
            Err(_) => return (String::new(), format!("ply {ply} ({uci}) is not a legal move in that position"), Vec::new()),
        }
        let key = Key::of_canonical_fen(&fen);
        if keys.contains(&key) {
            return (String::new(), format!("the line repeats a position at ply {ply}"), Vec::new());
        }
        keys.push(key);
    }
    if keys.last() != Some(target) {
        return (String::new(), "the line does not end at the requested position".into(), Vec::new());
    }
    let known = st.reader.read(|g| keys.iter().all(|k| k == target || g.lookup(&k.fingerprint()).is_some()));
    if !known {
        return (String::new(), "the line goes through positions AtomicDB does not have yet".into(), Vec::new());
    }
    (ucis.join(","), String::new(), keys)
}

/// `_REQUEST_REFUSALS`.
fn refusal_sentence(status: &str) -> Option<&'static str> {
    match status {
        "already-requested" => Some("this address already has a live request on this position; wait for it to land"),
        "queue-full-account" => Some("you already have the maximum number of requests waiting; let some land or clear your queue"),
        "saturated" => Some("nothing left to buy here or below it"),
        _ => None,
    }
}

/// `POST /atomicdb/api/request` (4.1).
fn request(st: &ApiState, req: &Req) -> Resp {
    if req.method != "POST" {
        return refused(405, "POST only");
    }
    let f = req.form();
    let (user, bad) = request_identity(st, &f);
    if bad {
        return refused(403, "bad credentials");
    }
    let username = user.as_ref().map(|u| u.username.clone()).unwrap_or_default();
    let ip = req.client_ip();
    let fen = match av2_chess::checked_fen(f.str("fen")) {
        Ok(fen) => fen,
        Err(e) => return refused(400, &e.detail),
    };
    let now = st.now();
    let raw_budget = f.get("budget");
    let (chosen, invalid) = QueueState::chosen_rung(raw_budget.unwrap_or(""), may_choose(st, user.as_ref(), now));
    if invalid {
        return refused(400, &ladder_reason(true));
    }
    let background = match request_priority(&f) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let only_if_missing = matches!(f.get("only_if_missing"), Some("1") | Some("true"));
    if only_if_missing && asks_for_subtree(raw_budget) {
        return refused(
            400,
            &format!(
                "budget {SUBTREE_REQUEST_NODES} queues searches below the position, and only_if_missing asks about the position itself: send one or the other"
            ),
        );
    }
    // The explorer's "Improve mate distance" (cz_eclipsia, 23-Dec-2026).
    let improve = matches!(f.get("improve"), Some("1") | Some("true"));
    if improve && user.is_none() {
        return refused(403, "improve=1 needs your username and password");
    }
    if improve && asks_for_subtree(raw_budget) {
        return refused(400, &format!("improve=1 buys one search of the position itself: send it without budget {SUBTREE_REQUEST_NODES}"));
    }
    let new = match av2_expand::NewPosition::from_fen(&fen) {
        Ok(n) => n,
        Err(_) => return refused(400, "that FEN could not be read"),
    };
    let Ok(legal) = av2_landing::link::prepare_moves(&new.fen) else { return refused(400, "that FEN could not be read") };
    let moves_sent = !f.str("moves").trim().is_empty();
    let (route, moves_reason) = if moves_sent { api_moves_route(st, f.str("moves"), &new.key) } else { (String::new(), String::new()) };
    let moves_sent = moves_sent && (!route.is_empty() || !moves_reason.is_empty());
    let door = DoorRequest {
        new: new.clone(),
        moves: legal,
        req: RequestReq {
            now,
            account: username.clone(),
            pos: 0,
            ip,
            route: route.clone(),
            budget_floor: chosen,
            only_if_missing,
            one_search: false,
            only_unexplored: false,
            background,
            then_verify: false,
            improve,
            with_place: true,
        },
        via: "api".into(),
        receipt: true,
        label: moves_sent && !route.is_empty(),
    };
    let ack = match st.write(PipelineInput::Api(Box::new(DoorInput::Request(Box::new(door))))) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let PipelineOutput::Api(d) = ack.output else { return Resp::error(500, "unexpected writer output") };
    let DoorOutput::Request(out) = *d else { return Resp::error(500, "unexpected writer output") };
    let status = out.out.status.clone();
    let mut pairs: Vec<(String, Json)> = vec![("status".into(), Json::str(status.clone()))];
    // The outcome's own detail, in v1's order: `adopted` / `completed_budget`.
    for k in ["adopted", "completed_budget"] {
        if let Some(v) = out.out.detail.get(k) {
            pairs.push((k.into(), serde_to_json(v)));
        }
    }
    if let Some(a) = out.ahead {
        pairs.push(("ahead".into(), Json::Int(a as i64)));
    }
    pairs.push(("key".into(), Json::str(new.key.to_hex())));
    pairs.push(("fen".into(), Json::str(new.fen.clone())));
    pairs.push(("seeded".into(), Json::Bool(out.seeded)));
    task_fields(&mut pairs, out.task.as_ref());
    if moves_sent {
        let subtree = out.out.detail.get("subtree").is_some_and(|v| !v.is_null() && v != &serde_json::Value::Bool(false));
        pairs.push(moves_outcome(subtree, out.task.as_ref(), &route, &moves_reason));
    }
    // Your own waiting request that does not move: the queue knows why.
    let own = out.out.detail.get("reason").and_then(|v| v.as_str()).filter(|_| status == "already-requested");
    if let Some(reason) = own.or(refusal_sentence(&status)) {
        pairs.push(("reason".into(), Json::str(reason)));
    }
    let code = if status == "queue-full-account" { 429 } else { 200 };
    let resp = Resp::json(code, &Json::Obj(pairs));
    if code == 429 { resp.with_header("Retry-After", av2_queue::consts::QUEUE_FULL_RETRY_AFTER_SECONDS.to_string()) } else { resp }
}

fn task_fields(pairs: &mut Vec<(String, Json)>, task: Option<&LiveTask>) {
    match task {
        Some(t) => {
            pairs.push(("task".into(), Json::Int(t.id as i64)));
            pairs.push(("budget_nodes".into(), Json::Int(t.budget as i64)));
            pairs.push(("task_state".into(), Json::str(if t.leased { "searching" } else { "waiting" })));
            pairs.push(("priority".into(), Json::str(if t.background { "low" } else { "normal" })));
            pairs.push(("backed".into(), Json::Bool(t.backed)));
        }
        None => {
            for k in ["task", "budget_nodes", "task_state", "priority"] {
                pairs.push((k.into(), Json::Null));
            }
            pairs.push(("backed".into(), Json::Bool(false)));
        }
    }
}

/// `_api_moves_outcome`: the label of a live request with no line yet was
/// written by the writer (`Input::LabelRoute`), and `task` shows it.
fn moves_outcome(subtree: bool, task: Option<&LiveTask>, route: &str, reason: &str) -> (String, Json) {
    if !reason.is_empty() {
        return ("moves_ignored".into(), Json::str(reason));
    }
    let Some(t) = task else {
        if subtree {
            // The searches below carry the line, one move longer each.
            return ("moves".into(), Json::str(route));
        }
        return ("moves_ignored".into(), Json::str("no request is waiting on this position, so there is nothing to label"));
    };
    if t.route == route {
        ("moves".into(), Json::str(route))
    } else {
        ("moves_ignored".into(), Json::str("this request already shows another line"))
    }
}

fn serde_to_json(v: &serde_json::Value) -> Json {
    match v {
        serde_json::Value::Null => Json::Null,
        serde_json::Value::Bool(b) => Json::Bool(*b),
        serde_json::Value::Number(n) => n.as_i64().map(Json::Int).unwrap_or_else(|| Json::Float(n.as_f64().unwrap_or(0.0))),
        serde_json::Value::String(s) => Json::str(s.clone()),
        serde_json::Value::Array(a) => Json::Arr(a.iter().map(serde_to_json).collect()),
        serde_json::Value::Object(o) => Json::Obj(o.iter().map(|(k, v)| (k.clone(), serde_to_json(v))).collect()),
    }
}

/// `POST /atomicdb/api/request-children` (4.2, `views.api_public_request_children`
/// and `_request_children`): the refusals here, then one writer step
/// (`DoorInput::Children`): seed, the button's or the caller's moves, the
/// off-tree ones made by `Door::Click` without completing the parent, one
/// `Door::Complete` (EXP-1.2), and a `one_search` request per candidate.
/// With `search=0` (v2 only) the moves only enter the tree. That needs an
/// account: nothing is queued, so the queue cap does not bound the call.
fn request_children(st: &ApiState, req: &Req) -> Resp {
    if req.method != "POST" {
        return refused(405, "POST only");
    }
    let f = req.form();
    let (user, bad) = request_identity(st, &f);
    if bad {
        return refused(403, "bad credentials");
    }
    let search = match f.get("search").map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("1") => true,
        Some("0") => false,
        Some(_) => return refused(400, "search must be 1 (the default) or 0"),
    };
    if !search && user.is_none() {
        return refused(403, "search=0 needs your username and password");
    }
    let fen = match av2_chess::checked_fen(f.str("fen")) {
        Ok(fen) => fen,
        Err(e) => return refused(400, &e.detail),
    };
    let raw_budget = f.get("budget");
    if asks_for_subtree(raw_budget) {
        return refused(
            400,
            &format!(
                "budget {SUBTREE_REQUEST_NODES} queues searches below one position; this endpoint queues one search per move, at a rung of the ladder"
            ),
        );
    }
    let now = st.now();
    let (chosen, invalid) = QueueState::chosen_rung(raw_budget.unwrap_or(""), may_choose(st, user.as_ref(), now));
    if invalid {
        return refused(400, &ladder_reason(false));
    }
    let background = match request_priority(&f) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let cap = av2_queue::consts::UNEXPLORED_CLICK_CAP;
    let legal = av2_chess::legal_moves(&fen).unwrap_or_default();
    let (mut selected, mut illegal, mut given) = (None, Vec::new(), Vec::new());
    if f.has("select") {
        let mut tokens: Vec<String> = Vec::new();
        for v in f.all("select") {
            for t in v.split(|c: char| c.is_whitespace() || c == ',').filter(|t| !t.is_empty()) {
                let t = t.to_lowercase();
                if !tokens.contains(&t) {
                    tokens.push(t);
                }
            }
        }
        if tokens.is_empty() {
            return refused(400, "select names no move");
        }
        let cut8 = |t: &String| t.chars().take(8).collect::<String>();
        let picked: Vec<String> = tokens.iter().filter(|t| legal.contains(t)).cloned().collect();
        given = tokens.iter().map(|t| if legal.contains(t) { t.clone() } else { cut8(t) }).collect();
        illegal = tokens.iter().filter(|t| !legal.contains(t)).map(cut8).collect();
        if picked.is_empty() {
            let skipped: Vec<Json> = illegal
                .iter()
                .take(cap)
                .map(|t| obj(vec![("move", Json::str(t.clone())), ("key", Json::Null), ("reason", Json::str("illegal"))]))
                .collect();
            return Resp::json(
                400,
                &obj(vec![
                    ("status", Json::str("refused")),
                    ("reason", Json::str("none of the moves in select is legal in this position")),
                    ("skipped", Json::Arr(skipped)),
                ]),
            );
        }
        if picked.len() > cap {
            return refused(400, &format!("select names more than {cap} legal moves; send them in several calls"));
        }
        selected = Some(picked);
    }
    let only_if_missing = matches!(f.get("only_if_missing"), Some("1") | Some("true"));
    // Prepared off the writer: the position, its moves, every child.
    let Ok(new) = av2_expand::NewPosition::from_fen(&fen) else { return refused(400, "that FEN could not be read") };
    let Ok(moves) = av2_landing::link::prepare_moves(&new.fen) else { return refused(400, "that FEN could not be read") };
    let mut prepared = Vec::with_capacity(legal.len());
    for uci in &legal {
        let (Ok(mv), Ok(child_fen)) = (av2_model::Move::parse(uci), av2_chess::apply_move(&new.fen, uci)) else { continue };
        let Ok(child) = av2_expand::NewPosition::from_fen(&child_fen) else { continue };
        let child_moves = av2_landing::link::prepare_moves(&child.fen).unwrap_or_default();
        prepared.push(crate::door::PreparedMove { uci: uci.clone(), mv, child, child_moves });
    }
    // `moves` (alias `route`): the label, one ply short of the explorer's cap.
    let raw_moves = f.get("moves").or_else(|| f.get("route")).unwrap_or("");
    let (mut route, mut moves_reason, mut route_keys) = (String::new(), String::new(), Vec::new());
    if !raw_moves.trim().is_empty() {
        (route, moves_reason, route_keys) = api_moves_route_keys(st, raw_moves, &new.key);
        if !route.is_empty() && route.split(',').count() >= API_MOVES_MAX_PLIES {
            (route, route_keys) = (String::new(), Vec::new());
            moves_reason =
                format!("the line is longer than {} plies, which leaves no room for the move of each request", API_MOVES_MAX_PLIES - 1);
        }
    }
    // The line the request is on (`_route_prefix_keys`): the caller's usable
    // line, else the tree's canonical one when it reaches the start position.
    let mut on_line = route_keys;
    if on_line.is_empty() {
        on_line = st.reader.read(|g| {
            let Some(id) = g.lookup(&new.key.fingerprint()) else { return Vec::new() };
            match av2_view::lineage::best_line_to_root(g, id, av2_view::lineage::EXPLORER_LINE_PLIES) {
                Some(l) if l.from_root() => l.line_keys().iter().filter_map(|k| Key::from_hex(k).ok()).collect(),
                _ => Vec::new(),
            }
        });
    }
    on_line.push(new.key);
    let door = crate::door::DoorChildren {
        now,
        account: user.as_ref().map(|u| u.username.clone()).unwrap_or_default(),
        ip: req.client_ip(),
        new,
        moves,
        legal: prepared,
        selected,
        illegal,
        given,
        route: route.clone(),
        on_line,
        chosen,
        only_if_missing,
        background,
        search,
    };
    let ack = match st.write(PipelineInput::Api(Box::new(DoorInput::Children(Box::new(door))))) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let PipelineOutput::Api(d) = ack.output else { return Resp::error(500, "unexpected writer output") };
    let DoorOutput::Children(out) = *d else { return Resp::error(500, "unexpected writer output") };
    let mut pairs: Vec<(String, Json)> =
        vec![("key".into(), Json::str(out.key)), ("fen".into(), Json::str(out.fen)), ("seeded".into(), Json::Bool(out.seeded))];
    if !route.is_empty() {
        pairs.push(("moves".into(), Json::str(route)));
    } else if !moves_reason.is_empty() {
        pairs.push(("moves_ignored".into(), Json::str(moves_reason)));
    }
    if out.status == "queue-full-account" {
        pairs.push(("status".into(), Json::str(out.status.clone())));
        pairs.push(("reason".into(), Json::str(refusal_sentence("queue-full-account").unwrap_or_default())));
        return Resp::json(429, &Json::Obj(pairs))
            .with_header("Retry-After", av2_queue::consts::QUEUE_FULL_RETRY_AFTER_SECONDS.to_string());
    }
    pairs.push(("status".into(), Json::str(out.status)));
    pairs.push(("queued".into(), Json::Arr(out.queued.iter().map(child_entry).collect())));
    if !search {
        let row = |(uci, key): &(String, String)| obj(vec![("move", Json::str(uci.clone())), ("key", Json::str(key.clone()))]);
        pairs.push(("added".into(), Json::Arr(out.added.iter().map(row).collect())));
    }
    pairs.push(("skipped".into(), Json::Arr(out.skipped.iter().map(child_entry).collect())));
    pairs.push(("counts".into(), Json::Obj(out.counts.into_iter().map(|(k, n)| (k, Json::Int(n as i64))).collect())));
    Resp::json(200, &Json::Obj(pairs))
}

/// One row of `queued` / `skipped`, keys in v1's order.
fn child_entry(e: &crate::door::ChildEntry) -> Json {
    let mut pairs: Vec<(String, Json)> =
        vec![("move".into(), Json::str(e.uci.clone())), ("key".into(), e.key.clone().map(Json::str).unwrap_or(Json::Null))];
    if let Some(r) = &e.reason {
        pairs.push(("reason".into(), Json::str(r.clone())));
    }
    if let Some(b) = e.completed_budget {
        pairs.push(("completed_budget".into(), Json::Int(b as i64)));
    }
    if let Some(task) = &e.task {
        match task {
            Some(t) => {
                pairs.push(("task".into(), Json::Int(t.id as i64)));
                pairs.push(("budget_nodes".into(), Json::Int(t.budget as i64)));
                pairs.push(("task_state".into(), Json::str(if t.leased { "searching" } else { "waiting" })));
                pairs.push(("priority".into(), Json::str(if t.background { "low" } else { "normal" })));
            }
            None => {
                for k in ["task", "budget_nodes", "task_state", "priority"] {
                    pairs.push((k.into(), Json::Null));
                }
            }
        }
    }
    if let Some(b) = e.backed {
        pairs.push(("backed".into(), Json::Bool(b)));
    }
    // `_api_moves_outcome(payload, task, child_route, '')`.
    if let Some((route, shown)) = &e.route {
        if *shown {
            pairs.push(("moves".into(), Json::str(route.clone())));
        } else {
            pairs.push(("moves_ignored".into(), Json::str("this request already shows another line")));
        }
    }
    Json::Obj(pairs)
}

// ------------------------------------------------------------ queue controls

/// `_resolve_script_account`: credentials from the form, or from a JSON
/// body when the form has no `username`.
fn script_account(st: &ApiState, req: &Req) -> Result<String, Resp> {
    let f = req.form();
    let mut username = f.str("username").to_string();
    let mut password = f.str("password").to_string();
    if username.is_empty()
        && req.content_type() == "application/json"
        && let Ok(serde_json::Value::Object(o)) = serde_json::from_slice::<serde_json::Value>(&req.body)
    {
        username = o.get("username").and_then(|v| v.as_str()).unwrap_or("").to_string();
        password = o.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
    }
    st.auth(&username, &password).map(|u| u.username).ok_or_else(|| Resp::error(403, "bad credentials"))
}

fn queue_status(st: &ApiState, input: Input) -> Result<String, Resp> {
    let ack = st.write(PipelineInput::Queue(Box::new(input)))?;
    match ack.output {
        PipelineOutput::Queue(Output::Status { status }) => Ok(status),
        other => {
            eprintln!("av2-api: unexpected writer output {other:?}");
            Err(Resp::error(500, "unexpected writer output"))
        }
    }
}

/// `POST /atomicdb/api/queue-bump/<id>` (4.3).
fn queue_bump(st: &ApiState, req: &Req, id: u64) -> Resp {
    if req.method != "POST" {
        return Resp::error(405, "POST only");
    }
    let account = match script_account(st, req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    match queue_status(st, Input::Bump { now: st.now(), account, task: id, lift: false }) {
        Ok(s) => {
            let moved = s == "moved";
            let s = if matches!(s.as_str(), "moved" | "already-first") { s } else { "not-yours".into() };
            Resp::json(200, &obj(vec![("status", Json::str(s)), ("moved", Json::Bool(moved))]))
        }
        Err(r) => r,
    }
}

/// `POST /atomicdb/api/queue-cancel/<id>` (4.3), `undo=1` restores.
fn queue_cancel(st: &ApiState, req: &Req, id: u64) -> Resp {
    if req.method != "POST" {
        return Resp::error(405, "POST only");
    }
    let account = match script_account(st, req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let f = req.form();
    let mut undo = f.get("undo") == Some("1");
    if !undo
        && req.content_type() == "application/json"
        && let Ok(serde_json::Value::Object(o)) = serde_json::from_slice::<serde_json::Value>(&req.body)
    {
        undo = match o.get("undo") {
            Some(serde_json::Value::String(s)) => s == "1",
            Some(serde_json::Value::Number(n)) => n.as_i64() == Some(1) || n.as_f64() == Some(1.0),
            Some(serde_json::Value::Bool(b)) => *b,
            _ => false,
        };
    }
    let now = st.now();
    let input = if undo { Input::Undo { now, account, task: id } } else { Input::Withdraw { now, account, task: id } };
    match queue_status(st, input) {
        Ok(s) => {
            let s = match (undo, s.as_str()) {
                (true, "restored") => "restored",
                (true, _) => "nothing-to-undo",
                (false, "cancelled") | (false, "handed-over") => s.as_str(),
                (false, _) => "not-yours",
            }
            .to_string();
            Resp::json(200, &obj(vec![("status", Json::str(s))]))
        }
        Err(r) => r,
    }
}

/// The account of a my-queue / my-workers call: POST credentials, or the
/// session of a GET.
fn account_of(st: &ApiState, req: &Req) -> Result<String, Resp> {
    match req.method.as_str() {
        "POST" => script_account(st, req),
        "GET" => {
            req.cookie("sessionid").and_then(|s| st.sessions.user(s)).map(|u| u.username).ok_or_else(|| Resp::error(401, "login required"))
        }
        _ => Err(Resp::error(405, "GET or POST only")),
    }
}

/// The estimate of one my-queue row (`av2_queue::eta`): a waiting row's
/// place and the wait before a worker takes it, a running row's time left.
#[derive(Clone, Copy, Default)]
struct RowEta {
    ahead: Option<usize>,
    secs: Option<u64>,
}

/// `places`: the cached merge (`None` while the first one is computed
/// elsewhere) and the requests served since it; `starts`: the pace, both
/// read once per call.
fn row_eta(q: &QueueState, t: &av2_queue::Task, places: Option<(&av2_queue::eta::Places, usize)>, starts: usize, now: i64) -> RowEta {
    match t.state {
        TState::Pending => {
            let ahead = places.and_then(|(p, since)| p.ahead(t.id, since));
            RowEta { ahead, secs: ahead.and_then(|a| av2_queue::eta::wait_secs(a, starts, av2_queue::eta::WAIT_RATE_WINDOW)) }
        }
        TState::Leased => RowEta { ahead: None, secs: q.run_estimate(t, now) },
        _ => RowEta::default(),
    }
}

fn task_row(t: &av2_queue::Task, g: &dyn GraphRead, backed: bool, eta: RowEta) -> Json {
    let fen = g.fen(PosId(t.pos)).unwrap_or_default();
    let key = Key::of_canonical_fen(&fen).to_hex();
    let int = |v: Option<u64>| v.map(|n| Json::Int(i64::try_from(n).unwrap_or(i64::MAX))).unwrap_or(Json::Null);
    obj(vec![
        ("task_id", Json::Int(t.id as i64)),
        ("position", Json::str(key)),
        ("fen", Json::str(fen)),
        ("budget_nodes", Json::Int(t.budget as i64)),
        ("state", Json::str(t.state.v1())),
        ("queue_seq", Json::Int(t.queue_seq)),
        ("priority", Json::str(if t.background { "low" } else { "normal" })),
        ("backed", Json::Bool(backed)),
        ("moves", Json::str(t.route.clone())),
        ("bump", if backed { Json::Null } else { Json::str(format!("/atomicdb/api/queue-bump/{}/", t.id)) }),
        ("cancel", if backed { Json::Null } else { Json::str(format!("/atomicdb/api/queue-cancel/{}/", t.id)) }),
        ("ahead", int(eta.ahead.map(|a| a as u64))),
        ("eta_seconds", int(eta.secs)),
        ("eta", Json::str(av2_queue::eta::eta_text(eta.secs))),
    ])
}

/// `GET|POST /atomicdb/api/my-queue` (4.4).
fn my_queue(st: &ApiState, req: &Req) -> Resp {
    let account = match account_of(st, req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let (offset, limit) = my_queue_page(req);
    let guard = st.queue.read().unwrap_or_else(|e| e.into_inner());
    let q = &*guard;
    let mut own: Vec<&av2_queue::Task> = q.state.live_tasks().filter(|t| t.requested_by == account).collect();
    let total_own = own.len();
    own.sort_by_key(|t| (t.state != TState::Leased, t.background, t.queue_seq, t.id));
    let own: Vec<&av2_queue::Task> = own.into_iter().skip(offset).take(limit).collect();
    let mut backed: Vec<&av2_queue::Task> =
        q.state.live_tasks().filter(|t| t.requested_by != account && t.also.iter().any(|a| a == &account)).collect();
    let total_backed = backed.len();
    // Backed rows fill the first page only, after the own rows (offset 0 and
    // the default limit: v1's 200 rows, byte for byte).
    backed.sort_by_key(|t| t.id);
    backed.truncate(if offset == 0 { limit.saturating_sub(own.len()) } else { 0 });
    let now = st.now();
    let starts = q.state.user_starts_since(now, av2_queue::eta::WAIT_RATE_WINDOW);
    let rows = st.reader.read(|g| {
        // The places come from the shared cache: one merge of the service
        // order per `PLACES_TTL` at most, under this read guard of the copy;
        // a page without waiting rows never asks for it.
        let any_waiting = own.iter().chain(backed.iter()).any(|t| t.state == TState::Pending);
        // The order of service, by the evals the queue itself reads.
        let order = || st.svc.reader().read(|g| q.state.queue_places(now, &GraphEnv::new(g)));
        let places = any_waiting.then(|| st.places.get(now, order)).flatten();
        let since = places.as_ref().map(|p| p.served_since(&q.state, now)).unwrap_or(0);
        let places = places.as_deref().map(|p| (p, since));
        let row = |t: &av2_queue::Task, backed: bool| task_row(t, g, backed, row_eta(&q.state, t, places, starts, now));
        own.iter().map(|t| row(t, false)).chain(backed.iter().map(|t| row(t, true))).collect::<Vec<_>>()
    });
    let cap = account_queue_cap(st, &account);
    let (page, total_pages) = my_queue_pages(offset, limit, total_own);
    Resp::json(
        200,
        &obj(vec![
            ("account", Json::str(account)),
            ("tasks", Json::Arr(rows)),
            ("total_own", Json::Int(total_own as i64)),
            ("total_backed", Json::Int(total_backed as i64)),
            ("page", Json::Int(i64::try_from(page).unwrap_or(i64::MAX))),
            ("total_pages", Json::Int(total_pages as i64)),
            ("max_queue_tasks", Json::Int(cap as i64)),
            ("starts_last_10_min", Json::Int(starts as i64)),
        ]),
    )
}

/// my-queue's page size when `limit` is absent (v1's 200 rows).
const MY_QUEUE_DEFAULT_LIMIT: usize = 200;
/// The largest `limit` my-queue honours (each row reads the graph).
const MY_QUEUE_MAX_LIMIT: usize = 5000;

/// my-queue's `(offset, limit)`: defaults 0 and 200, `limit` clamped to
/// 5000; a 1-based `page` (0 reads as absent) wins over `offset` and starts
/// at `(page - 1) * limit`.
fn my_queue_page(req: &Req) -> (usize, usize) {
    let limit = page_param(req, "limit").unwrap_or(MY_QUEUE_DEFAULT_LIMIT).min(MY_QUEUE_MAX_LIMIT);
    let offset = match page_param(req, "page").filter(|&p| p >= 1) {
        Some(page) => (page - 1).saturating_mul(limit),
        None => page_param(req, "offset").unwrap_or(0),
    };
    (offset, limit)
}

/// `(page, total_pages)` of the own list: the 1-based page holding row
/// `offset` and `ceil(total / limit)` (0 for an empty queue).  `limit` 0
/// pages nothing: `(1, 0)`.
fn my_queue_pages(offset: usize, limit: usize, total: usize) -> (usize, usize) {
    match offset.checked_div(limit) {
        Some(before) => (before.saturating_add(1), total.div_ceil(limit)),
        None => (1, 0),
    }
}

/// A my-queue paging parameter: the query string, else (POST) the form.
/// Anything but a non-negative integer reads as absent (the default).
fn page_param(req: &Req, name: &str) -> Option<usize> {
    form_or_query(req, name)?.trim().parse::<usize>().ok()
}

fn form_or_query(req: &Req, name: &str) -> Option<String> {
    match req.query_get(name) {
        Some(v) => Some(v.to_string()),
        None if req.method == "POST" => req.form().get(name).map(str::to_string),
        None => None,
    }
}

/// The cap of PENDING requests `account` may hold right now (Q-5.10), as the
/// writer decides it (`QueueEnv::request_queue_cap` over the people tables'
/// trusted accounts): `TRUSTED_REQUEST_QUEUE_MAX` for a trusted account,
/// `REQUEST_QUEUE_MAX` otherwise.  Never unlimited.
fn account_queue_cap(st: &ApiState, account: &str) -> usize {
    match &st.people {
        Some(p) => av2_queue::env::queue_cap_for(&p.read().unwrap_or_else(|e| e.into_inner()).trusted, account),
        None => av2_queue::consts::REQUEST_QUEUE_MAX,
    }
}

/// my-results: rows of an answer by default and at most (each row reads the
/// graph).
const RESULTS_DEFAULT_LIMIT: usize = 200;
const RESULTS_MAX_LIMIT: usize = 1_000;
/// How far back the first call of a script reaches, by default and at most.
const RESULTS_FIRST: i64 = 3_600_000;
const RESULTS_FURTHEST: i64 = 6 * 3_600_000;
/// A request can reach the log this long after the time it ended with: a
/// landing ends the ones it covers with the time its search came in.
const RESULTS_LATE: i64 = 30 * 60_000;

/// `GET|POST /atomicdb/api/my-results` (4.5; math_god, 29-Dec-2026): the
/// account's requests that finished after `since`, in the order of the log,
/// each with what `api/query` says of its position now.
///
/// The answer's `until` is the next call's `since`: `<Unix ms>-<frame>`.  The
/// frame decides, so nothing is missed or told twice, and it stays before the
/// first search that still waits to be written into the tree; the time only
/// says how far back to look, and never passes the frame's.
fn my_results(st: &ApiState, req: &Req) -> Resp {
    let account = match account_of(st, req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let now = st.now();
    let since = form_or_query(req, "since").map(|s| match s.trim().split_once('-') {
        Some((ms, frame)) => Some((ms.parse::<i64>().ok()?.saturating_sub(RESULTS_LATE), frame.parse::<u64>().ok()?)),
        None => Some((s.trim().parse::<i64>().ok()?.saturating_add(1), 0)),
    });
    let (from, after) = match since {
        None => (now - RESULTS_FIRST, 0),
        Some(Some((from, after))) if (now - RESULTS_FURTHEST - RESULTS_LATE..=now + RESULTS_LATE).contains(&from) => (from, after),
        Some(_) => {
            return Resp::error(400, "since must be the until of the last answer, or a Unix time in milliseconds of the last 6 hours");
        }
    };
    let limit = page_param(req, "limit").unwrap_or(RESULTS_DEFAULT_LIMIT).clamp(1, RESULTS_MAX_LIMIT);
    let none = || Resp::error(503, "the finished requests are not available now");
    let Some(meta) = &st.meta else { return none() };
    // In this order: what the projection has, the submits in flight, the
    // searches that wait to land.  One never leaves a list before it is in
    // the next.
    let (Ok(clock), Ok(applied)) = (meta.clock_ms(), meta.applied_seq()) else { return none() };
    let coming = st.drain.oldest();
    let (upto, at) = match coming.into_iter().chain(st.landings.oldest()).min() {
        Some((first, received)) if first <= applied => (first.saturating_sub(1), clock.min(received)),
        _ => (applied, clock),
    };
    let upto = upto.max(after);
    let (tasks, end) = match meta.finished_of(&account, from, after, upto, limit) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("av2-api: my-results: {e}");
            return none();
        }
    };
    let guard = st.queue.read().unwrap_or_else(|e| e.into_inner());
    let rows: Vec<Json> = st.reader.read(|g| {
        let src = StoreSource { g, q: &guard.state, names: None, proofs: None };
        let mut budget = av2_view::lines::LineBudget::default();
        let row = |t: &av2_projection::query::TaskRow| {
            let id = by_key(g, t.key.as_deref()?)?;
            let mut row: Vec<(String, Json)> = vec![
                ("task_id".into(), Json::Int(t.id as i64)),
                ("completed".into(), Json::Int(t.completed?)),
                ("budget_nodes".into(), Json::Int(t.budget_nodes as i64)),
                ("nodes_searched".into(), Json::Int(t.nodes_searched as i64)),
                ("backed".into(), Json::Bool(t.requested_by != account)),
                ("moves".into(), Json::str(t.route.clone())),
            ];
            row.extend(av2_view::query::result_block(&src, id, &mut budget));
            Some(Json::Obj(row))
        };
        tasks.iter().filter_map(row).collect()
    });
    drop(guard);
    // While there is more, or nothing new was covered, the rest can be as old
    // as what was asked for.
    let more = end < upto;
    let until = if more || end == after { from + RESULTS_LATE } else { at.max(from) };
    Resp::json(
        200,
        &obj(vec![
            ("account", Json::str(account)),
            ("results", Json::Arr(rows)),
            ("until", Json::str(format!("{until}-{end}"))),
            ("more", Json::Bool(more)),
        ]),
    )
}

/// `contributors.ONLINE_SECONDS`.
const ONLINE_SECONDS: i64 = 180;
/// `contributors.SPEED_MINUTES`.
const SPEED_MINUTES: i64 = 60;

/// `contributors._ago`: "just now", "5 minutes ago", ...
fn ago(then: i64, now: i64) -> String {
    let s = ((now - then) / 1000).max(0);
    let unit = |n: i64, word: &str| format!("{n} {word}{} ago", if n == 1 { "" } else { "s" });
    if s < 60 {
        "just now".into()
    } else if s < 3600 {
        unit(s / 60, "minute")
    } else if s < 86_400 {
        unit(s / 3600, "hour")
    } else {
        unit(s / 86_400, "day")
    }
}

/// `GET|POST /atomicdb/api/my-workers` (4.4), from the queue's pings and
/// the COMPLETED rows the queue still holds (v1 reads every COMPLETED row of
/// the account's machines: totals past the queue's retention need the
/// projection).
fn my_workers(st: &ApiState, req: &Req) -> Resp {
    let account = match account_of(st, req) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let guard = st.queue.read().unwrap_or_else(|e| e.into_inner());
    let q = &*guard;
    let now = st.now();
    let mut rows: Vec<(bool, i64, String, Json)> = Vec::new();
    // One walk over the queue for all the machines, not one for each.
    let mut finished: std::collections::HashMap<&str, Vec<&av2_queue::Task>> =
        q.state.pings().filter(|((_, u), _)| u == &account).map(|((m, _), _)| (m.as_str(), Vec::new())).collect();
    for t in q.state.tasks().filter(|t| t.state == TState::Completed) {
        if let Some(v) = finished.get_mut(t.machine.as_str()) {
            v.push(t);
        }
    }
    for ((machine, user), p) in q.state.pings().filter(|((_, u), _)| u == &account) {
        let _ = user;
        let done: Vec<&av2_queue::Task> = finished.remove(machine.as_str()).unwrap_or_default();
        let day: Vec<&&av2_queue::Task> = done.iter().filter(|t| t.completed.is_some_and(|c| c >= now - 86_400_000)).collect();
        let hour: Vec<&&av2_queue::Task> = done
            .iter()
            .filter(|t| t.delivered_by == account && t.nodes_searched > 0 && t.elapsed > 0.0)
            .filter(|t| t.completed.is_some_and(|c| c >= now - SPEED_MINUTES * 60_000))
            .collect();
        let (nodes, secs) = hour.iter().fold((0u64, 0f64), |(n, s), t| (n + t.nodes_searched, s + t.elapsed));
        let nps = if secs > 0.0 { (nodes as f64 / secs).min(av2_queue::consts::MAX_REPORTED_NPS as f64) } else { 0.0 };
        let nodes_all: u64 = done.iter().map(|t| t.nodes_searched).sum();
        let online = p.last_seen >= now - ONLINE_SECONDS * 1000;
        let searching = p
            .current_task
            .and_then(|id| q.state.task(id))
            .filter(|t| t.state == TState::Leased && &t.machine == machine)
            .map(|t| {
                let key = st.reader.read(|g| g.fen(PosId(t.pos)).map(|f| Key::of_canonical_fen(&f).to_hex()).unwrap_or_default());
                obj(vec![
                    ("task_id", Json::Int(t.id as i64)),
                    ("position", Json::str(key)),
                    ("line", Json::str("the start position")),
                    ("moves", Json::str(t.route.clone())),
                    ("budget_nodes", Json::Int(t.budget as i64)),
                ])
            })
            .unwrap_or(Json::Null);
        let row = obj(vec![
            ("machine", Json::str(machine.clone())),
            ("build", p.worker_build.map(Json::Int).unwrap_or(Json::Null)),
            ("threads", Json::Int(p.threads as i64)),
            ("hash_mb", Json::Int(p.hash_mb as i64)),
            ("os", Json::str(p.os.clone())),
            ("online", Json::Bool(online)),
            ("last_seen", Json::str(super::time::iso_ms(p.last_seen))),
            ("seen", Json::str(ago(p.last_seen, now))),
            ("nodes_24h", Json::Int(day.iter().map(|t| t.nodes_searched).sum::<u64>() as i64)),
            ("tasks_24h", Json::Int(day.len() as i64)),
            ("nodes_all", Json::Int(nodes_all as i64)),
            ("tasks_all", Json::Int(done.len() as i64)),
            ("nps", Json::Int(av2_queue::protocol::py_round(nps) as i64)),
            ("searches_last_hour", Json::Int(hour.len() as i64)),
            ("searching", searching),
        ]);
        rows.push((online, nodes_all as i64, machine.clone(), row));
    }
    rows.sort_by(|a, b| (!a.0, -a.1, &a.2).cmp(&(!b.0, -b.1, &b.2)));
    let online = rows.iter().filter(|r| r.0).count();
    Resp::json(
        200,
        &obj(vec![
            ("account", Json::str(account)),
            ("online", Json::Int(online as i64)),
            ("workers", Json::Arr(rows.into_iter().map(|r| r.3).collect())),
        ]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(query: &[(&str, &str)]) -> Req {
        Req { method: "GET".into(), query: query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), ..Req::default() }
    }

    /// my-queue paging: defaults, the 5000 clamp, garbage reads as absent,
    /// and a POST form's fields when the query string has none.
    #[test]
    fn my_queue_page_defaults_and_clamps() {
        assert_eq!(my_queue_page(&get(&[])), (0, 200));
        assert_eq!(my_queue_page(&get(&[("offset", "400"), ("limit", "50")])), (400, 50));
        assert_eq!(my_queue_page(&get(&[("limit", "99999")])), (0, 5000));
        assert_eq!(my_queue_page(&get(&[("limit", "5000")])), (0, 5000));
        assert_eq!(my_queue_page(&get(&[("limit", "0")])), (0, 0));
        assert_eq!(my_queue_page(&get(&[("offset", "-3"), ("limit", "x")])), (0, 200));
        let post = Req {
            method: "POST".into(),
            headers: vec![("content-type".into(), "application/x-www-form-urlencoded".into())],
            body: b"username=u&password=p&offset=10&limit=7000".to_vec(),
            ..Req::default()
        };
        assert_eq!(my_queue_page(&post), (10, 5000));
        let both = Req { query: vec![("limit".into(), "3".into())], ..post };
        assert_eq!(my_queue_page(&both), (10, 3), "the query string wins over the form");
    }

    /// `page` (1-based) wins over `offset`; 0 or garbage reads as absent;
    /// `page`/`total_pages` of the answer, including the edges.
    #[test]
    fn my_queue_page_numbers() {
        assert_eq!(my_queue_page(&get(&[("page", "1")])), (0, 200));
        assert_eq!(my_queue_page(&get(&[("page", "3")])), (400, 200));
        assert_eq!(my_queue_page(&get(&[("page", "3"), ("limit", "50")])), (100, 50));
        assert_eq!(my_queue_page(&get(&[("page", "2"), ("offset", "7")])), (200, 200), "page wins");
        assert_eq!(my_queue_page(&get(&[("page", "0"), ("offset", "7")])), (7, 200));
        assert_eq!(my_queue_page(&get(&[("page", "x"), ("offset", "7")])), (7, 200));
        assert_eq!(my_queue_page(&get(&[("page", &usize::MAX.to_string())])).0, usize::MAX, "saturates");
        // (offset, limit, total) -> (page, total_pages)
        assert_eq!(my_queue_pages(0, 200, 0), (1, 0), "empty queue: page 1 of 0");
        assert_eq!(my_queue_pages(0, 200, 200), (1, 1));
        assert_eq!(my_queue_pages(0, 200, 201), (1, 2));
        assert_eq!(my_queue_pages(200, 200, 201), (2, 2), "last partial page");
        assert_eq!(my_queue_pages(1000, 200, 201), (6, 2), "beyond the end");
        assert_eq!(my_queue_pages(250, 200, 1000), (2, 5), "an offset inside page 2");
        assert_eq!(my_queue_pages(5, 0, 10), (1, 0), "limit 0 pages nothing");
        assert_eq!(my_queue_pages(usize::MAX, 1, 3), (usize::MAX, 3));
    }
}
