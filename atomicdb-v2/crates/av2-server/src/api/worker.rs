//! The worker protocol (`docs/api-contract.md` section 2): lease, heartbeat,
//! submit, release and the three SOLVE doors, in the order v1 checks things
//! (`views.api_lease` ... `api_solve_submit`).
//!
//! Every door: credentials first (`_auth`, 403), the form rules of v1
//! (`av2_queue::protocol` parsers, Python `int()`/`float()` semantics), then
//! one writer input; the answer is built from the queue's output once the
//! batch is durable and visible.  A 5xx means "retry with the same nonce",
//! a 4xx is definitive (the worker's split, contract 2).

use super::http::{Form, Req, Resp, obj};
use super::landing::AcceptedSearch;
use super::pyfmt::{int_error, json_error, py_int_wide, round3};
use super::{ApiState, django::Account};
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_model::{GraphRead, PosId, Status};
use av2_queue::consts::LEASE_TOKEN_BUILD;
use av2_queue::protocol::{
    parse_build_capability, parse_elapsed, parse_hash, parse_max_budget, parse_nodes, parse_nps, parse_release, parse_tb_dtz, parse_tb_wdl,
    parse_threads, parse_worker_build, sha_field, trim_lines, validate_lines,
};
use av2_queue::{
    HeartbeatOut, HeartbeatReq, Input, LeaseGrant, LeaseOut, LeaseReq, Output, ReleaseReq, SolveAcquireReq, SolveHeartbeatReq,
    SolveSubmitOut, SolveSubmitReq, SolveVerdict, Source, SubmitOut, SubmitReq, Telemetry,
};
use av2_view::json::Json;
use base64::Engine;
use std::time::Instant;

/// `views.MAX_SOLVE_CERTIFICATE_BYTES` (`solve.MAX_COMPRESSED_BYTES`).
pub const MAX_SOLVE_CERTIFICATE_BYTES: usize = 4 * 1024 * 1024;

/// The worker doors by path, `None` for any other path.
pub fn route(st: &ApiState, req: &Req) -> Option<Resp> {
    Some(match req.path.as_str() {
        "/atomicdb/api/lease" => lease(st, req),
        "/atomicdb/api/heartbeat" => heartbeat(st, req),
        "/atomicdb/api/submit" => submit(st, req),
        "/atomicdb/api/release" => release(st, req),
        "/atomicdb/api/solve/acquire" => solve_acquire(st, req),
        "/atomicdb/api/solve/heartbeat" => solve_heartbeat(st, req),
        "/atomicdb/api/solve/submit" => solve_submit(st, req),
        _ => return None,
    })
}

/// `secrets.token_urlsafe(32)`: 32 random bytes, URL-safe base64 without
/// padding (43 characters).
pub fn new_token() -> String {
    let mut b = [0u8; 32];
    getrandom::getrandom(&mut b).expect("OS random source");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// Python `s[:n]`.
fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn bad_credentials() -> Resp {
    Resp::error(403, "bad credentials")
}

fn post_required() -> Resp {
    Resp::error(405, "POST required")
}

/// `_auth(request)`.
fn auth(st: &ApiState, f: &Form) -> Option<Account> {
    st.auth(f.str("username"), f.str("password"))
}

/// Who calls a worker's door: a worker signs in with every call; a browser
/// that searches the page it shows ("Search here") has the site's session, and
/// then the call must come from the site's own pages.
fn who(st: &ApiState, req: &Req, f: &Form) -> Result<Account, Resp> {
    let signs_in = !f.str("username").is_empty() || !f.str("password").is_empty();
    if signs_in || req.method != "POST" || req.cookie("sessionid").is_none() {
        return auth(st, f).ok_or_else(bad_credentials);
    }
    match super::site::csrf_check(st, req) {
        Some(refused) => Err(refused),
        None => super::site::session_user(st, req).ok_or_else(bad_credentials),
    }
}

/// `request.POST.get('machine', user.username)[:64]` (`_touch_worker`).
fn machine_of(f: &Form, user: &Account) -> String {
    cut(f.get("machine").unwrap_or(&user.username), 64)
}

/// The capacity a call reports (`_touch_worker`, Q-2.3).
fn telemetry(f: &Form) -> Telemetry {
    Telemetry {
        threads: parse_threads(f.get("threads")),
        hash_mb: parse_hash(f.get("hash")),
        os: cut(f.str("os"), 64),
        worker_build: parse_worker_build(f.get("worker_build")),
    }
}

/// Whether this worker's owner stopped it (`worker_stop.rs`).
fn told_to_stop(st: &ApiState, f: &Form, user: &Account) -> bool {
    let age = f.get("age").and_then(|a| a.parse::<u32>().ok()).map(|s| i64::from(s) * 1000);
    st.stops.told(&user.username, &machine_of(f, user), age, st.now())
}

fn queue_input(st: &ApiState, input: Input) -> Result<(Output, u64), Resp> {
    let ack = st.write(PipelineInput::Queue(Box::new(input)))?;
    match ack.output {
        PipelineOutput::Queue(o) => Ok((o, ack.seq)),
        other => {
            eprintln!("av2-api: unexpected writer output {other:?}");
            Err(Resp::error(500, "unexpected writer output"))
        }
    }
}

fn source_word(s: Source) -> &'static str {
    match s {
        Source::User => "USER",
        Source::Auto => "AUTO",
        Source::Fill => "FILL",
    }
}

/// `_live_moves(task)`: the moves of an expanded position whose child is
/// still open, only when some but not all are closed.
pub fn live_moves(g: &dyn GraphRead, pos: PosId) -> Vec<String> {
    if pos.0 >= g.len() || !g.core(pos).expanded() {
        return Vec::new();
    }
    let mut edges = Vec::new();
    g.children(pos, &mut edges);
    let live: Vec<String> = edges.iter().filter(|e| g.core(e.child).status() == Status::Unknown).map(|e| e.mv.to_uci()).collect();
    if !live.is_empty() && live.len() < edges.len() { live } else { Vec::new() }
}

// ------------------------------------------------------------ api/lease

/// `POST /atomicdb/api/lease` (contract 2.2).  No method check: a GET runs
/// the same code with an empty form and is answered 403.
pub fn lease(st: &ApiState, req: &Req) -> Resp {
    let f = req.form();
    let user = match who(st, req, &f) {
        Ok(u) => u,
        Err(r) => return r,
    };
    match next_tasks(st, &f, &user) {
        Ok(tasks) => {
            // Else a browser's worker would wait for a position that never
            // comes; the others hear it at their next heartbeat.
            let stop = tasks.is_empty() && told_to_stop(st, &f, &user);
            let mut out = vec![("tasks", Json::Arr(tasks))];
            if stop {
                out.push(("stop", Json::Bool(true)));
            }
            Resp::json(200, &obj(out))
        }
        Err(r) => r,
    }
}

/// The lease of `f`: its task, or none when there is no work for it.
fn next_tasks(st: &ApiState, f: &Form, user: &Account) -> Result<Vec<Json>, Resp> {
    let Ok(max_budget) = parse_max_budget(f.get("max_budget")) else {
        return Err(Resp::error(400, "max_budget must be a positive whole number of nodes"));
    };
    let build = parse_build_capability(f.get("worker_build"));
    if build < LEASE_TOKEN_BUILD {
        // D8: nothing leased, no WorkerPing written (contract section 10).
        return Err(Resp::error(400, "upgrade-required"));
    }
    if told_to_stop(st, f, user) {
        return Ok(Vec::new());
    }
    let only = match f.get("only") {
        None => None,
        Some(key) => match st.reader.read(|g| super::public::by_key(g, key)) {
            Some(id) => Some(id.0),
            None => return Err(Resp::error(404, "no position with that key")),
        },
    };
    let input = Input::Lease(LeaseReq {
        now: st.now(),
        account: user.username.clone(),
        machine: machine_of(f, user),
        telemetry: telemetry(f),
        build,
        session: cut(f.str("lease_session"), 64),
        token: new_token(),
        max_budget,
        tb: f.get("tb") == Some("1"),
        batch: f.str("batch").parse::<usize>().unwrap_or(1).min(st.lease_batch),
        only,
        old_net: old_net(&sha_field(f.str("engine_sha")), build),
    });
    match queue_input(st, input)?.0 {
        Output::Lease(LeaseOut::Task { grant }) => Ok(vec![task_of(st, f, grant, looks_for(f), user)]),
        Output::Lease(LeaseOut::Batch { grants }) => Ok(grants.into_iter().map(|g| task_of(st, f, g, false, user)).collect()),
        Output::Lease(LeaseOut::Busy { .. }) | Output::Lease(LeaseOut::Empty) => Ok(Vec::new()),
        Output::Lease(LeaseOut::UpgradeRequired) => Err(Resp::error(400, "upgrade-required")),
        other => Err(unexpected(other)),
    }
}

/// The first worker that asks for the engines with the net of 27-Dec-2026.
const NEW_NET_BUILD: i64 = 2026122701;

/// Whether an engine has an older net: its print says so, and without one the
/// age of the worker, which would have fetched the newer engine.
fn old_net(engine_sha: &str, build: i64) -> bool {
    if engine_sha.is_empty() { build < NEW_NET_BUILD } else { !av2_model::nets::is_new(engine_sha) }
}

/// Whether this worker gets blocks of quick looks (`looks.rs`): it says so
/// with `look_blocks=1`, and only the evals of the newest net are of use.
fn looks_for(f: &Form) -> bool {
    f.get("look_blocks") == Some("1") && av2_model::nets::is_new(&sha_field(f.str("engine_sha")))
}

/// The memory of a worker's provari: enough for the seconds it gets.
const PROVE_MEMORY_MB: i64 = 150;

/// One granted task as the worker reads it; `looks`: with a block of quick
/// looks, when the search is a big one and there is a block.
fn task_of(st: &ApiState, f: &Form, grant: LeaseGrant, looks: bool, user: &Account) -> Json {
    let (fen, searchmoves, look) = st.reader.read(|v| {
        let (id, c) = (PosId(grant.pos), v.core(PosId(grant.pos)));
        let fen = v.fen(id).unwrap_or_default();
        let look = c.is_open() && c.black_to_move() && !grant.improve && grant.multipv > 1;
        (fen, live_moves(v, id), look)
    });
    let lease = (grant.token.clone(), grant.id, grant.replayed);
    let mut task = vec![
        ("id", Json::Int(grant.id as i64)),
        ("fen", Json::str(fen)),
        ("budget_nodes", Json::Int(grant.budget as i64)),
        ("multipv", Json::Int(grant.multipv as i64)),
        ("searchmoves", Json::Arr(searchmoves.into_iter().map(Json::Str).collect())),
        ("lease_token", Json::str(grant.token)),
        ("source", Json::str(source_word(grant.source))),
        ("requested_by", Json::str(grant.requested_by)),
        // `_lease_lines`: the SAN line from the label caches, never
        // waited for; "" when no label is cached (v2: no cache yet).
        ("line", Json::str("")),
    ];
    // v2 (5-Dec-2026): an "improve distance" search runs its whole
    // budget, without the first-mate stop, or it could never find a
    // shorter mate.  Only on such a task: every other lease keeps
    // v1's exact keys.
    if grant.improve {
        task.push(("improve", Json::Bool(true)));
    }
    // A quick look at the replies the search does not list; workers
    // before build 2026122802 ignore the word.
    if look && st.look_nodes > 0 {
        task.push(("look", Json::Int(i64::from(st.look_nodes))));
    }
    // If the search ends with a win that the site cannot check, the worker
    // looks for a proof and sends it to `api/proof`.
    if st.prove_seconds > 0 && !grant.improve && f.get("prover") == Some("1") {
        let asked = vec![("seconds", Json::Int(i64::from(st.prove_seconds))), ("memory_mb", Json::Int(PROVE_MEMORY_MB))];
        task.push(("prove", obj(asked)));
    }
    // A shown win for the same provari, when it has nothing to do.
    if f.get("wins") == Some("1")
        && let Some(win) = st.wins.as_ref().and_then(|w| w.take(&st.reader, &lease.0, lease.1, lease.2))
    {
        task.push(("win", win));
    }
    // Workers from build 2026123102 on answer it with the result.
    if looks
        && !grant.improve
        && grant.budget >= super::looks::LEAST_BUDGET
        && let Some(block) = st.look_blocks.as_ref().and_then(|b| b.take(&user.username, st.now()))
    {
        task.push(("looks", block));
    }
    obj(task)
}

/// The answer to a submit the server took.  A worker that says `next=1` gets
/// its next lease with it, one trip instead of two (celierra, 29-Dec-2026);
/// when that lease fails the answer has no `tasks`, and the worker asks for
/// it itself with the same nonce.
fn taken(st: &ApiState, f: &Form, user: &Account, mut answer: Vec<(&'static str, Json)>) -> Resp {
    if f.get("next") == Some("1")
        && let Ok(tasks) = next_tasks(st, f, user)
    {
        answer.push(("tasks", Json::Arr(tasks)));
    }
    Resp::json(200, &obj(answer))
}

fn unexpected(o: Output) -> Resp {
    eprintln!("av2-api: unexpected queue output {o:?}");
    Resp::error(500, "unexpected queue output")
}

// ------------------------------------------------------------ api/heartbeat

/// A task id as v1 reads it with `int()`: `Ok(None)` absent, `Ok(Some(id))`
/// (an id that cannot exist, `u64::MAX`, for a negative or huge integer:
/// Python filters on it and finds nothing), `Err` when `int()` raises.
fn task_id_field(raw: &str) -> Result<u64, ()> {
    match py_int_wide(raw)? {
        Some(v) if v > 0 => Ok(v as u64),
        _ => Ok(u64::MAX),
    }
}

/// `POST /atomicdb/api/heartbeat` (contract 2.3).
pub fn heartbeat(st: &ApiState, req: &Req) -> Resp {
    if req.method != "POST" {
        return post_required();
    }
    let f = req.form();
    let user = match who(st, req, &f) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let Ok(nps) = parse_nps(f.get("nps")) else { return Resp::error(400, "invalid nps") };
    let raw_task = f.str("task_id");
    let task = if raw_task.is_empty() {
        None
    } else {
        match task_id_field(raw_task) {
            Ok(id) => Some(id),
            Err(()) => return Resp::error(400, "invalid task_id"),
        }
    };
    let input = Input::Heartbeat(HeartbeatReq {
        now: st.now(),
        account: user.username.clone(),
        machine: machine_of(&f, &user),
        telemetry: telemetry(&f),
        task,
        token: f.str("lease_token").to_string(),
        nps,
    });
    match queue_input(st, input) {
        Ok((Output::Heartbeat(HeartbeatOut::Ok { machine, current }), _)) => {
            let mut out = vec![
                ("ok", Json::Bool(true)),
                ("machine", Json::str(machine)),
                ("current_task_id", current.map(|c| Json::Int(c as i64)).unwrap_or(Json::Null)),
            ];
            // Only when it is so: every other answer keeps v1's exact keys.
            if told_to_stop(st, &f, &user) {
                out.push(("stop", Json::Bool(true)));
            }
            Resp::json(200, &obj(out))
        }
        Ok((Output::Heartbeat(HeartbeatOut::StaleLease), _)) => Resp::error(409, "stale-lease"),
        Ok((other, _)) => unexpected(other),
        Err(r) => r,
    }
}

// ------------------------------------------------------------ api/submit

fn malformed(reason: &str) -> Resp {
    Resp::error(400, &format!("malformed: {reason}"))
}

/// The `lines` rules (Q-2.35) with v1's texts: the queue's validator gives
/// v1's sentences; a JSON error is turned into Python's wording.
fn check_lines(raw: &str) -> Result<(), String> {
    match validate_lines(raw) {
        Ok(_) => Ok(()),
        Err(m) => {
            let known = [
                "lines payload is too large",
                "lines must be a list with at most 256 entries",
                "each line must be an object",
                "invalid root move",
                "invalid eval_cp",
                "invalid mate",
                "invalid or excessively long PV",
                "raw line is too large",
            ];
            if known.contains(&m.as_str()) { Err(m) } else { Err(json_error(raw, &m)) }
        }
    }
}

/// `POST /atomicdb/api/submit` (contract 2.4).
pub fn submit(st: &ApiState, req: &Req) -> Resp {
    let started = Instant::now();
    let f = req.form();
    let user = match who(st, req, &f) {
        Ok(u) => u,
        Err(r) => return r,
    };
    // `int(request.POST['task_id'])`, `request.POST['lines']`, then the rules.
    let Some(raw_task) = f.get("task_id") else { return malformed("'task_id'") };
    let task = match py_int_wide(raw_task) {
        Ok(Some(v)) if v > 0 => v as u64,
        Ok(_) => u64::MAX,
        Err(()) => return malformed(&int_error(raw_task)),
    };
    let Some(lines) = f.get("lines") else { return malformed("'lines'") };
    if let Err(reason) = check_lines(lines) {
        return malformed(&reason);
    }
    let lines = trim_lines(lines, av2_landing::showcase::SHOWCASE_LINES).unwrap_or_else(|| lines.to_string());
    let elapsed = parse_elapsed(f.get("elapsed"));
    let nodes = parse_nodes(f.get("nodes"));
    let Ok(tb_wdl) = parse_tb_wdl(f.get("tb_wdl")) else { return malformed("invalid tb_wdl") };
    let tb_dtz = parse_tb_dtz(f.get("tb_dtz"));
    let engine_sha = sha_field(f.str("engine_sha"));
    let kept_sha = engine_sha.clone();
    let input = SubmitReq {
        now: st.now(),
        account: user.username.clone(),
        machine: f.str("machine").to_string(),
        task,
        token: f.str("lease_token").to_string(),
        nodes,
        elapsed,
        gate_rejects: st.gate.rejects(&engine_sha, tb_wdl.is_some()),
        engine_sha,
        net_sha: sha_field(f.str("net_sha")),
        tb_wdl,
        tb_dtz,
        restricted: f.str("searchmoves").split_whitespace().next().is_some(),
        lines: lines.clone(),
    };
    let transaction = Instant::now();
    // The rollback's copy of the form (docs/ops.md section 10): the replayed
    // fields only, never the password or the lease token.
    let form = crate::door::submit_form_json(&|k| if k == "lines" { Some(lines.clone()) } else { f.get(k).map(str::to_string) });
    let door = crate::door::DoorSubmit { req: input, form };
    // Held until the accepted search is handed to the landers: the shutdown
    // drain waits for it.  Once the drain began the result is refused with
    // a 503 (nothing is written; the worker retries it after the restart).
    let Some(_pass) = st.drain.enter(st.reader.applied_seq() + 1, st.now()) else {
        return Resp::json(503, &obj(vec![("error", Json::str("server restarting, retry"))])).with_header("Retry-After", "5");
    };
    let (out, seq) = match st.write(PipelineInput::Api(Box::new(crate::door::DoorInput::Submit(Box::new(door))))) {
        Ok(ack) => match ack.output {
            PipelineOutput::Api(d) => match *d {
                crate::door::DoorOutput::Submit(o) => (Output::Submit(o), ack.seq),
                _ => return Resp::error(500, "unexpected writer output"),
            },
            _ => return Resp::error(500, "unexpected writer output"),
        },
        Err(r) => return r,
    };
    let transaction = transaction.elapsed().as_secs_f64();
    match out {
        Output::Submit(SubmitOut::Accepted { claim }) => {
            let (job, pos) = (claim.task, claim.pos);
            let fen = st.reader.read(|v| v.fen(PosId(claim.pos)).unwrap_or_default());
            if let Some(t) = &st.trails {
                t.keep(&super::time::iso_ms(st.now()), job, &fen, nodes, &kept_sha, f.str("trail"), f.str("looked"), f.str("look_evals"));
            }
            if let Some(b) = st.look_blocks.as_ref().filter(|_| av2_model::nets::is_new(&kept_sha)) {
                b.answer(&user.username, f.str("looks"));
                if let Some(evals) = super::trails::clean_evals(f.str("look_evals")) {
                    b.after_search(pos, &evals, st.now());
                }
            }
            st.landings.accepted(AcceptedSearch { job, seq, received: st.now(), fen, claim: *claim });
            let total = started.elapsed().as_secs_f64();
            taken(
                st,
                &f,
                &user,
                vec![
                    ("ok", Json::Bool(true)),
                    (
                        "summary",
                        obj(vec![
                            ("queued", Json::Bool(true)),
                            ("ingest_job", Json::Int(job as i64)),
                            (
                                "submit_timing_seconds",
                                obj(vec![
                                    ("transaction", Json::Float(round3(transaction))),
                                    ("apply", Json::Float(0.0)),
                                    ("total", Json::Float(round3(total))),
                                ]),
                            ),
                        ]),
                    ),
                ],
            )
        }
        Output::Submit(SubmitOut::Dup) => taken(st, &f, &user, vec![("ok", Json::Bool(true)), ("dup", Json::Bool(true))]),
        Output::Submit(SubmitOut::UnknownTask) => malformed("unknown task"),
        Output::Submit(SubmitOut::NotLeased) => Resp::error(400, "not-leased"),
        Output::Submit(SubmitOut::NotYourLease) => Resp::error(409, "not-your-lease"),
        Output::Submit(SubmitOut::StaleLease) => Resp::error(409, "stale-lease"),
        Output::Submit(SubmitOut::EngineRefused) => Resp::json(
            403,
            &obj(vec![("error", Json::str("engine-not-accepted")), ("detail", Json::str(av2_queue::gate::REJECTION_DETAIL))]),
        ),
        other => unexpected(other),
    }
}

// ------------------------------------------------------------ api/release

/// `POST /atomicdb/api/release` (contract 2.5).
pub fn release(st: &ApiState, req: &Req) -> Resp {
    if req.method != "POST" {
        return post_required();
    }
    let f = req.form();
    let user = match who(st, req, &f) {
        Ok(u) => u,
        Err(r) => return r,
    };
    let machine = machine_of(&f, &user);
    // `json.loads(raw or '[]')`.
    let raw = f.get("leases").filter(|s| !s.is_empty());
    let entries = match parse_release(raw, &machine) {
        Ok(e) => e,
        Err(reason) => {
            // v1 has one sentence for both string checks.
            let reason = if reason.starts_with("lease_token") || reason.starts_with("machine") {
                "lease_token and machine must be strings".to_string()
            } else {
                reason
            };
            return malformed(&reason);
        }
    };
    let input = Input::Release(ReleaseReq { now: st.now(), account: user.username.clone(), machine, entries });
    match queue_input(st, input) {
        Ok((Output::Release { released }, _)) => {
            Resp::json(200, &obj(vec![("ok", Json::Bool(true)), ("released", Json::Int(released as i64))]))
        }
        Ok((other, _)) => unexpected(other),
        Err(r) => r,
    }
}

// ------------------------------------------------------------ SOLVE

/// `POST /atomicdb/api/solve/acquire` (contract 2.6).
pub fn solve_acquire(st: &ApiState, req: &Req) -> Resp {
    let f = req.form();
    let Some(user) = auth(st, &f) else { return bad_credentials() };
    let Ok(max_budget) = parse_max_budget(f.get("max_budget")) else {
        return Resp::error(400, "max_budget must be a positive whole number of nodes");
    };
    let input = Input::SolveAcquire(SolveAcquireReq {
        now: st.now(),
        account: user.username.clone(),
        machine: machine_of(&f, &user),
        telemetry: telemetry(&f),
        session: cut(f.str("lease_session"), 64),
        token: new_token(),
        max_budget,
    });
    match queue_input(st, input) {
        Ok((Output::SolveAcquire { task }, _)) => {
            let tasks = match task {
                None => Vec::new(),
                Some(g) => {
                    let fen = st.reader.read(|v| v.fen(PosId(g.pos)).unwrap_or_default());
                    let stage = g.stage.parse::<i64>().map(Json::Int).unwrap_or_else(|_| Json::str(g.stage.clone()));
                    vec![obj(vec![
                        ("id", Json::Int(g.id as i64)),
                        ("fen", Json::str(fen)),
                        ("goal", Json::str(g.goal)),
                        ("stage", stage),
                        ("budget_nodes", Json::Int(g.budget as i64)),
                        ("ruleset", Json::str(av2_chess::RULESET_ID)),
                        ("lease_token", Json::str(g.token)),
                    ])]
                }
            };
            Resp::json(200, &obj(vec![("tasks", Json::Arr(tasks))]))
        }
        Ok((other, _)) => unexpected(other),
        Err(r) => r,
    }
}

/// `POST /atomicdb/api/solve/heartbeat` (contract 2.6).
pub fn solve_heartbeat(st: &ApiState, req: &Req) -> Resp {
    if req.method != "POST" {
        return post_required();
    }
    let f = req.form();
    let Some(user) = auth(st, &f) else { return bad_credentials() };
    let Ok(task) = task_id_field(f.str("task_id")) else { return Resp::error(400, "invalid task_id") };
    let input = Input::SolveHeartbeat(SolveHeartbeatReq {
        now: st.now(),
        account: user.username.clone(),
        machine: machine_of(&f, &user),
        telemetry: telemetry(&f),
        task,
        token: f.str("lease_token").to_string(),
    });
    match queue_input(st, input) {
        Ok((Output::SolveHeartbeat { ok: true }, _)) => {
            Resp::json(200, &obj(vec![("ok", Json::Bool(true)), ("current_task_id", Json::Int(task as i64))]))
        }
        Ok((Output::SolveHeartbeat { ok: false }, _)) => Resp::error(409, "stale-lease"),
        Ok((other, _)) => unexpected(other),
        Err(r) => r,
    }
}

/// The ownership checks of a SOLVE submit on the queue's read copy, in v1's
/// order (`dup` first, OQ-20): what to answer before the certificate is
/// even looked at.  `None` when the lease is the caller's.
fn solve_precheck(st: &ApiState, task: u64, machine: &str, token: &str) -> Option<Resp> {
    let q = st.queue.read().ok()?;
    let Some(s) = q.state.solve(task) else { return Some(malformed("unknown task")) };
    use av2_queue::SolveState;
    match s.state {
        SolveState::Completed => Some(Resp::json(200, &obj(vec![("ok", Json::Bool(true)), ("dup", Json::Bool(true))]))),
        SolveState::Leased => {
            if machine.is_empty() || machine != s.machine {
                Some(Resp::error(409, "not-your-lease"))
            } else if !s.token.is_empty() && s.token != token {
                Some(Resp::error(409, "stale-lease"))
            } else {
                None
            }
        }
        _ => Some(Resp::error(400, "not-leased")),
    }
}

/// `POST /atomicdb/api/solve/submit` (contract 2.6, SOL-2.1, SOL-2.6;
/// multipart with the `certificate` file, at most 4 MiB).  The ownership
/// checks come first, in v1's order (on the queue's read copy, then again in
/// the writer); the certificate is verified off the writer
/// (`av2_prepare::verdict::prepare_solve`); the writer applies the queue's
/// transition and, for a COMPLETED submission, the tree half
/// (`DoorInput::Solve`).
pub fn solve_submit(st: &ApiState, req: &Req) -> Resp {
    let f = req.form();
    let Some(user) = auth(st, &f) else { return bad_credentials() };
    let task = match f.get("task_id").map(py_int_wide) {
        Some(Ok(Some(v))) if v > 0 => v as u64,
        Some(Ok(_)) => u64::MAX,
        _ => return malformed("task_id"),
    };
    let outcome = f.str("outcome");
    if !matches!(outcome, "PROVED" | "DISPROVED" | "UNKNOWN") {
        return malformed("outcome");
    }
    let machine = f.str("machine").to_string();
    let token = f.str("lease_token").to_string();
    let blob = f.file("certificate").unwrap_or(&[]);
    if let Some(r) = solve_precheck(st, task, &machine, &token) {
        return r;
    }
    if blob.len() > MAX_SOLVE_CERTIFICATE_BYTES {
        return Resp::json(413, &obj(vec![("error", Json::str("certificate too large"))]));
    }
    let (pos, goal) = st.queue.read().ok().and_then(|q| q.state.solve(task).map(|s| (s.pos, s.goal.clone()))).unwrap_or_default();
    let fen = st.reader.read(|g| g.fen(PosId(pos)).unwrap_or_default());
    let prepared = av2_prepare::verdict::prepare_solve(outcome, Some(blob), &fen, &goal, false);
    let tf = prepared.task_fields();
    // The writer stores the certificate's bytes in the blob arena (`DoorSolve::certificate`).
    let verdict = SolveVerdict {
        verified: tf.verified,
        reason: tf.reject_reason.clone(),
        certificate_bytes: tf.certificate_bytes,
        certificate_nodes: tf.certificate_nodes,
        certificate_format: tf.certificate_format.clone(),
        survival_tau: tf.survival_tau,
        survival_states: tf.survival_states,
        certificate: av2_model::BlobRef::NONE,
    };
    let as_int = |name: &str| av2_queue::protocol::py_int(f.str(name));
    // Fortress telemetry: advisory, clamped to [0, 1e9], unparsable skipped.
    let mut telemetry = std::collections::BTreeMap::new();
    for name in ["tt_hit", "quiet_scc", "reset_rate", "stagnation", "score"] {
        if let Some(raw) = f.get(&format!("fortress_{name}")).filter(|s| !s.is_empty())
            && let Ok(v) = raw.trim().parse::<f64>()
            && !v.is_nan()
        {
            telemetry.insert(name.to_string(), v.clamp(0.0, 1e9));
        }
    }
    let solve = crate::door::DoorSolve {
        req: SolveSubmitReq {
            now: st.now(),
            account: user.username.clone(),
            machine,
            task,
            token,
            outcome: outcome.to_string(),
            verdict,
            nodes: as_int("nodes").unwrap_or(0).max(0) as u64,
            elapsed: parse_elapsed(f.get("elapsed")),
            solver_build: {
                let s = sha_field(f.str("solver_build"));
                if s.is_empty() { cut(f.str("solver_build"), 64) } else { s }
            },
            advisory_pn: as_int("pn"),
            advisory_dn: as_int("dn"),
            telemetry: (!telemetry.is_empty()).then_some(telemetry),
        },
        certificate: if tf.verified { blob.to_vec() } else { Vec::new() },
        verification: prepared.verification.clone(),
        certificate_bytes: prepared.certificate_bytes,
        verify_seconds: prepared.verify_seconds,
        trusted_submitter: user.is_staff || st.tb_trusted.contains(&user.username),
    };
    let ack = match st.write(PipelineInput::Api(Box::new(crate::door::DoorInput::Solve(Box::new(solve))))) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let PipelineOutput::Api(d) = ack.output else { return Resp::error(500, "unexpected writer output") };
    let crate::door::DoorOutput::Solve(o, summary) = *d else { return Resp::error(500, "unexpected writer output") };
    let ok = |summary: Json| Resp::json(200, &obj(vec![("ok", Json::Bool(true)), ("summary", summary)]));
    match o {
        SolveSubmitOut::Dup => Resp::json(200, &obj(vec![("ok", Json::Bool(true)), ("dup", Json::Bool(true))])),
        SolveSubmitOut::UnknownTask => malformed("unknown task"),
        SolveSubmitOut::NotLeased => Resp::error(400, "not-leased"),
        SolveSubmitOut::NotYourLease => Resp::error(409, "not-your-lease"),
        SolveSubmitOut::StaleLease => Resp::error(409, "stale-lease"),
        // `apply_solve_result`'s answers: `{'rejected': True, 'reason': reason[:200]}`
        // and `{'verified', 'closed', 'upgraded', 'disputed', 'certificate_nodes'}`.
        SolveSubmitOut::Rejected { reason, .. } => {
            ok(obj(vec![("rejected", Json::Bool(true)), ("reason", Json::str(reason.chars().take(200).collect::<String>()))]))
        }
        SolveSubmitOut::Completed { .. } => {
            let s = summary.unwrap_or_default();
            ok(obj(vec![
                ("verified", Json::Bool(s.verified)),
                ("closed", Json::Bool(s.closed)),
                ("upgraded", Json::Bool(s.upgraded)),
                ("disputed", Json::Bool(s.disputed)),
                ("certificate_nodes", Json::Int(s.certificate_nodes as i64)),
            ]))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_workers_have_an_old_net() {
        let (old, new) = ("e273e31ff99d", "c59c0bebe8a2");
        assert!(old_net(old, 2026112501) && old_net(old, 2027010201) && old_net("", 2026112501));
        assert!(!old_net(new, 2026112501) && !old_net(new, 2027010201) && !old_net("", NEW_NET_BUILD));
        assert!(!old_net("0123456789ab", 2026112501), "an engine that nobody knows is a later one");
    }
}
