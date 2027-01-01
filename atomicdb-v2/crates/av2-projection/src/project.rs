//! The projector: log facts -> `meta.sqlite`.
//!
//! - **Idempotent.**  Frames are applied in sequence-number order inside
//!   SQLite transactions that also write `applied_seq`; a frame at or below
//!   it is skipped.  A crash loses at most the open transaction, which is
//!   applied again from the log.
//! - **Deterministic.**  Every row is a function of (import, facts up to
//!   `applied_seq`): times come from the facts (the log clock, below), ids
//!   the projection assigns are `max + 1` in log order.
//! - **The log clock.**  A frame's time is its `Fact::Clock` if it has one,
//!   else the latest time any fact of the log carried so far (a queue
//!   input's `now`, a landing's receipt, a meta op's `at`).  Rows the
//!   projection stamps itself (`DBEvent.ts`, `RequestNotification.created`)
//!   use it.
//! - **Never decides for the writer.**  Everything the writer reads
//!   (campaign state, trust, watched keys, queue rows) is mirrored from the
//!   facts the writer logged, not computed here.  What only pages read
//!   (notifications, claim resolutions, the per-account totals) is derived.

use crate::closing::{self, By, Closing, NODE_CLOSED};
use crate::schema;
use av2_facts::meta::{Meta, MetaOp, Row};
use av2_facts::{Fact, RawJson};
use av2_queue::model::{Ping, SolveState, SolveTask, Task};
use av2_queue::{Delta, Event as QEvent, Source, TState};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use std::path::Path;

pub type Result<T> = std::result::Result<T, ProjError>;

#[derive(Debug)]
pub enum ProjError {
    Sql(rusqlite::Error),
    Tail(crate::tail::TailError),
    Fact(String),
    Io(std::io::Error),
}
impl std::fmt::Display for ProjError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProjError::Sql(e) => write!(f, "sqlite: {e}"),
            ProjError::Tail(e) => write!(f, "{e}"),
            ProjError::Fact(e) => write!(f, "fact: {e}"),
            ProjError::Io(e) => write!(f, "I/O: {e}"),
        }
    }
}
impl std::error::Error for ProjError {}
impl From<rusqlite::Error> for ProjError {
    fn from(e: rusqlite::Error) -> Self {
        ProjError::Sql(e)
    }
}
impl From<crate::tail::TailError> for ProjError {
    fn from(e: crate::tail::TailError) -> Self {
        ProjError::Tail(e)
    }
}
impl From<std::io::Error> for ProjError {
    fn from(e: std::io::Error) -> Self {
        ProjError::Io(e)
    }
}

/// v2 position id -> key, for the queue rows (which carry ids).  In the
/// service it is the graph (`sha256(fen(id))`).
pub trait Resolver: Send {
    fn key_of(&self, id: u64) -> Option<String>;

    /// True when it answers for every position of the frames being applied.
    /// The projector then keeps no copy of the keys.  Otherwise `pos_key`
    /// holds them, from `PositionCreated` facts and from the answers.
    fn answers_all(&self) -> bool {
        false
    }
}

/// Knows nothing: only `pos_key` (PositionCreated facts) resolves.
pub struct NoResolver;
impl Resolver for NoResolver {
    fn key_of(&self, _id: u64) -> Option<String> {
        None
    }
}

/// A closure that answers for every id (the service's graph, which holds every
/// position of the frames the projector is given).
pub struct FnResolver<F: Fn(u64) -> Option<String> + Send>(pub F);
impl<F: Fn(u64) -> Option<String> + Send> Resolver for FnResolver<F> {
    fn key_of(&self, id: u64) -> Option<String> {
        (self.0)(id)
    }
    fn answers_all(&self) -> bool {
        true
    }
}

/// Resolve through a graph: the key is `sha256` of the stored canonical FEN.
pub fn key_from_graph(g: &dyn av2_model::GraphRead, id: u64) -> Option<String> {
    if id >= g.len() {
        return None;
    }
    let fen = g.fen(av2_model::PosId(id))?;
    Some(av2_model::Key::of_canonical_fen(&fen).to_hex())
}

/// Counters of one projector (frames, facts by kind, rows written).
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub frames: u64,
    pub facts: u64,
    pub queue_records: u64,
    pub task_rows: u64,
    pub events: u64,
    pub closures: u64,
    pub meta_ops: u64,
    pub notifications: u64,
    pub skipped: std::cell::Cell<u64>,
}

pub struct Projector {
    conn: Connection,
    resolver: Box<dyn Resolver>,
    applied: u64,
    clock: i64,
    in_tx: bool,
    /// The minute of the log's clock [`Projector::stopped_workers`] ran last.
    minute: i64,
    /// id -> key answers already read or resolved (bounded: cleared when full).
    keys: std::collections::HashMap<u64, String>,
    pub stats: Stats,
}

/// Requests made within this time of the last one are one batch.
const BATCH_GAP: i64 = 10 * 60 * 1_000;
/// A worker that sent nothing for this long has stopped.
const STOPPED_AFTER: i64 = 30 * 60 * 1_000;
/// The log stood still for longer than this: the site was down, and the
/// silence of the workers says nothing.
const DOWN_AFTER: i64 = 5 * 60 * 1_000;
/// Unseen notices a visit to a position looks back through, newest first.
const SEEN_LOOK_BACK: i64 = 1_000;
/// Entries of the id -> key cache before it is cleared.
const KEY_CACHE: usize = 1 << 20;

/// The JSON of a queue fact (`av2-queue::fact::Record`, read side).
#[derive(Deserialize)]
struct QueueRecord {
    input: serde_json::Value,
    #[serde(default)]
    deltas: Vec<Delta>,
    #[serde(default)]
    events: Vec<QEvent>,
}

/// v1 `DBEvent.kind` values are upper snake case; an `Opaque` fact with such
/// a kind is a `DBEvent` (that is how `av2-rules::effects` logs them).
pub fn is_event_kind(k: &str) -> bool {
    !k.is_empty() && k.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// `Opaque` kinds other crates log that the projector reads specially.
pub mod opaque {
    /// av2-server's landing record (`pipeline::search`): `{"task", ...}`.
    pub const SEARCH_LANDED: &str = "SEARCH_LANDED";
    /// av2-server's claim intents (`pipeline::search`).
    pub const PENDING_CLAIM: &str = "pending_claim.v1";
    pub const PENDING_CLAIM_REFUTED: &str = "pending_claim_refuted.v1";
    pub const DISPUTED_REANALYSIS: &str = "disputed_reanalysis.v1";
    /// The v1 follower (`av2_server::mirror`): one v1 `DBEvent`
    /// `{"id", "ts", "kind", "payload"}`, and its cursor.
    pub const V1_EVENT: &str = "v1.dbevent";
    pub const V1_CURSOR: &str = "v1.cursor";
}

const DAY_MS: i64 = 86_400_000;

fn day_of(ms: i64) -> i64 {
    ms.div_euclid(DAY_MS)
}

/// The minute [`Projector::stopped_workers`] ran last, as the file has it.
fn last_minute(c: &Connection) -> rusqlite::Result<i64> {
    Ok(schema::get_u64(c, "workers_ran")?.map_or(0, |ms| (ms as i64).div_euclid(60_000)))
}

fn b(x: bool) -> i64 {
    x as i64
}

impl Projector {
    /// Open (creating if needed) the projection at `path`.
    pub fn open(path: &Path, resolver: Box<dyn Resolver>) -> Result<Projector> {
        let conn = Connection::open(path)?;
        schema::prepare_writer(&conn)?;
        schema::migrate(&conn)?;
        let applied = schema::get_u64(&conn, "applied_seq")?.unwrap_or(0);
        let clock = schema::get_u64(&conn, "clock_ms")?.unwrap_or(0) as i64;
        let minute = last_minute(&conn)?;
        Ok(Projector { conn, resolver, applied, clock, in_tx: false, minute, keys: Default::default(), stats: Stats::default() })
    }

    /// An in-memory projection (tests).
    pub fn in_memory(resolver: Box<dyn Resolver>) -> Result<Projector> {
        let conn = Connection::open_in_memory()?;
        conn.set_prepared_statement_cache_capacity(256);
        schema::migrate(&conn)?;
        Ok(Projector { conn, resolver, applied: 0, clock: 0, in_tx: false, minute: 0, keys: Default::default(), stats: Stats::default() })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// The last frame applied (and committed, outside a transaction).
    pub fn applied_seq(&self) -> u64 {
        self.applied
    }

    pub fn clock_ms(&self) -> i64 {
        self.clock
    }

    pub fn begin(&mut self) -> Result<()> {
        if !self.in_tx {
            self.conn.execute_batch("BEGIN IMMEDIATE")?;
            self.in_tx = true;
        }
        Ok(())
    }

    pub fn commit(&mut self) -> Result<()> {
        if self.in_tx {
            schema::set(&self.conn, "applied_seq", &self.applied.to_string())?;
            schema::set(&self.conn, "clock_ms", &self.clock.to_string())?;
            self.conn.execute_batch("COMMIT")?;
            self.in_tx = false;
        }
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<()> {
        if self.in_tx {
            self.conn.execute_batch("ROLLBACK")?;
            self.in_tx = false;
            self.minute = last_minute(&self.conn)?;
            self.applied = schema::get_u64(&self.conn, "applied_seq")?.unwrap_or(0);
            self.clock = schema::get_u64(&self.conn, "clock_ms")?.unwrap_or(0) as i64;
        }
        Ok(())
    }

    /// Apply the facts section of frame `seq` (the bytes of the log).
    /// Returns false when the frame was already applied.
    pub fn apply_frame_bytes(&mut self, seq: u64, facts: &[u8]) -> Result<bool> {
        if seq <= self.applied {
            return Ok(false);
        }
        let facts = av2_facts::decode_all(facts).map_err(|e| ProjError::Fact(format!("frame {seq}: {e}")))?;
        self.apply_frame(seq, &facts)
    }

    /// Apply decoded facts of frame `seq`.  Must be called in sequence
    /// order; opens a transaction if none is open (call `commit` after).
    pub fn apply_frame(&mut self, seq: u64, facts: &[Fact]) -> Result<bool> {
        if seq <= self.applied {
            return Ok(false);
        }
        self.begin()?;
        self.clock = frame_clock(self.clock, facts);
        for f in facts {
            self.apply_fact(seq, f)?;
            self.stats.facts += 1;
        }
        self.stopped_workers()?;
        self.applied = seq;
        self.stats.frames += 1;
        Ok(true)
    }

    fn skip(&self, seq: u64, name: &str) -> Result<()> {
        self.stats.skipped.set(self.stats.skipped.get() + 1);
        self.conn
            .prepare_cached(
                "INSERT INTO skipped(name, count, last_seq) VALUES (?1, 1, ?2)
                 ON CONFLICT(name) DO UPDATE SET count = count + 1, last_seq = ?2",
            )?
            .execute(params![name, seq as i64])?;
        Ok(())
    }

    fn apply_fact(&mut self, seq: u64, f: &Fact) -> Result<()> {
        match f {
            Fact::Genesis(g) => {
                schema::set(&self.conn, "genesis_source", &g.source)?;
                schema::set(&self.conn, "genesis_seq", &seq.to_string())?;
            }
            Fact::PositionCreated(p) => {
                if !self.resolver.answers_all() {
                    self.store_key(p.id, &p.key)?;
                }
            }
            Fact::EdgesAdded(_) => {}
            // The bell reads `MetaOp::AnalysisNews`, logged with the landing.
            Fact::SearchLanded(_) => {}
            // Inputs whose effects arrive as other facts: the closure as a
            // `Closure`, the revocation as a `CLOSURE_REVOKED` event, the
            // queue changes as kind 11.
            Fact::ProofAccepted(_) | Fact::ProofRevoked(_) => {}
            Fact::RequestQueued(_) | Fact::RequestChanged(_) | Fact::LeaseEvent(_) => {}
            Fact::Clock(_) => {}
            Fact::Opaque(o) => {
                let json = || -> serde_json::Value {
                    serde_json::from_str(if o.data.0.is_empty() { "{}" } else { &o.data.0 }).unwrap_or(serde_json::Value::Null)
                };
                if o.kind == av2_queue::fact::LEGACY_KIND {
                    self.queue_record(seq, &o.data)?;
                } else if o.kind == opaque::SEARCH_LANDED {
                    // The pipeline's landing record (av2-server `search`): a
                    // landing, not a v1 event.
                } else if o.kind == opaque::PENDING_CLAIM || o.kind == opaque::PENDING_CLAIM_REFUTED {
                    // The landing's claim intents (CLM-4.1, CLM-4.3), as the
                    // pipeline logs them: the same rows as the meta ops.
                    let v = json();
                    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let op = if o.kind == opaque::PENDING_CLAIM {
                        MetaOp::ClaimStored {
                            id: None,
                            position_key: s("position_key"),
                            parent_key: s("parent_key"),
                            task: v.get("task").and_then(|x| x.as_u64()),
                            account: s("account"),
                            engine_sha: s("engine_sha"),
                            kind: s("kind"),
                            winner: s("winner"),
                            pv: s("pv"),
                        }
                    } else {
                        MetaOp::ClaimRefuted { position_key: s("position_key"), pv: s("pv"), parent_key: None }
                    };
                    self.meta(seq, Meta::new(0, op))?;
                } else if o.kind == opaque::V1_EVENT {
                    // The v1 follower (av2-server `mirror`) logs v1's events
                    // with their own id and time: the projection keeps both.
                    self.v1_event(seq, &json())?;
                } else if o.kind == opaque::V1_CURSOR || o.kind == opaque::DISPUTED_REANALYSIS {
                    // The follower's cursor; a re-analysis intent with no
                    // v1 row (REV-3.1).
                } else if is_event_kind(&o.kind) {
                    let payload: serde_json::Value = serde_json::from_str(if o.data.0.is_empty() { "{}" } else { &o.data.0 })
                        .unwrap_or_else(|_| serde_json::Value::String(o.data.0.clone()));
                    self.event(seq, &o.kind, payload)?;
                } else {
                    self.skip(seq, &format!("opaque:{}", o.kind))?;
                }
            }
            Fact::Queue(raw) => self.queue_record(seq, raw)?,
            Fact::Closure(c) => self.closure(seq, c)?,
            Fact::Meta(raw) => match Meta::parse(raw) {
                Ok(m) => self.meta(seq, m)?,
                Err(e) => self.skip(seq, &format!("meta-undecodable:{e}"))?,
            },
            Fact::Unknown { kind, .. } => self.skip(seq, &format!("kind:{kind}"))?,
        }
        Ok(())
    }

    // ---------------------------------------------------------------- keys

    fn store_key(&self, id: u64, key: &str) -> Result<()> {
        self.conn.prepare_cached("INSERT OR REPLACE INTO pos_key(id, key) VALUES (?1, ?2)")?.execute(params![id as i64, key])?;
        Ok(())
    }

    /// Key of v2 position `id`, from the resolver or `pos_key` (cached).
    pub fn key_of(&mut self, id: u64) -> Result<Option<String>> {
        if let Some(k) = self.keys.get(&id) {
            return Ok(Some(k.clone()));
        }
        let k = self.key_of_uncached(id)?;
        if let Some(k) = &k {
            if self.keys.len() >= KEY_CACHE {
                self.keys.clear();
            }
            self.keys.insert(id, k.clone());
        }
        Ok(k)
    }

    fn key_of_uncached(&mut self, id: u64) -> Result<Option<String>> {
        let all = self.resolver.answers_all();
        if all && let Some(k) = self.resolver.key_of(id) {
            return Ok(Some(k));
        }
        if let Some(k) = self
            .conn
            .prepare_cached("SELECT key FROM pos_key WHERE id = ?1")?
            .query_row([id as i64], |r| r.get::<_, String>(0))
            .optional()?
        {
            return Ok(Some(k));
        }
        if all {
            return Ok(None);
        }
        let k = self.resolver.key_of(id);
        if let Some(k) = &k {
            self.store_key(id, k)?;
        }
        Ok(k)
    }

    // --------------------------------------------------------------- queue

    fn queue_record(&mut self, seq: u64, raw: &RawJson) -> Result<()> {
        let rec: QueueRecord = match serde_json::from_str(&raw.0) {
            Ok(r) => r,
            Err(e) => return self.skip(seq, &format!("queue-undecodable:{e}")),
        };
        self.stats.queue_records += 1;
        for d in &rec.deltas {
            match d {
                Delta::Task { task } => self.upsert_task(seq, task)?,
                Delta::Solve { task } => self.upsert_solve(seq, task)?,
                Delta::Ping { machine, user, ping } => self.upsert_ping(machine, user, ping)?,
                Delta::Pref { account, pref } => {
                    let order = serde_json::to_value(pref.serve_order)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_else(|| "own".into());
                    self.conn
                        .prepare_cached(
                            "INSERT INTO contributor_pref(account, lifo_queue, serve_others_first, serve_order, serve_for, serve_campaign)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                             ON CONFLICT(account) DO UPDATE SET lifo_queue = ?2, serve_others_first = ?3, serve_order = ?4,
                                 serve_for = ?5, serve_campaign = ?6",
                        )?
                        .execute(params![
                            account,
                            b(pref.lifo_queue),
                            b(order == "others"),
                            order,
                            pref.serve_for.join(","),
                            pref.serve_campaign
                        ])?;
                }
                Delta::Serving { account, machine, serving } => {
                    let mode = match serde_json::to_value(serving.mode).ok().and_then(|v| v.as_str().map(str::to_string)).as_deref() {
                        Some("account") | None => String::new(),
                        Some(m) => m.to_string(),
                    };
                    self.conn
                        .prepare_cached(
                            "INSERT INTO worker_serving(account, machine, mode, campaign, updated) VALUES (?1, ?2, ?3, ?4, ?5)
                             ON CONFLICT(account, machine) DO UPDATE SET mode = ?3, campaign = ?4, updated = ?5",
                        )?
                        .execute(params![account, machine, mode, serving.campaign, self.input_now(&rec.input)])?;
                }
                // The community backlog is queue state (Q-6.42, Q-6.45): its
                // rows arrive whole.
                Delta::BacklogItem { item } => self.upsert_backlog_item(item)?,
                Delta::BacklogSub { sub } => {
                    self.conn
                        .prepare_cached(
                            "INSERT OR REPLACE INTO backlog_subscription(id, username, backlog, batch_size, active, created, checked_at,
                                 last_status, adopted_total)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        )?
                        .execute(params![
                            sub.id as i64,
                            sub.username,
                            sub.backlog,
                            sub.batch_size,
                            b(sub.active),
                            sub.created,
                            sub.checked_at,
                            sub.last_status,
                            sub.adopted_total as i64,
                        ])?;
                }
                // A task the queue drops while it is still PENDING is one v1
                // deletes (`sweep.withdraw_pending`): the history loses it
                // too, or every count of PENDING rows would keep it forever.
                // Any other dropped task is only forgotten by the queue (a
                // COMPLETED row out of its served window): its history stays.
                Delta::DropTask { id } => {
                    self.leave_batch(*id, false)?;
                    self.conn.prepare_cached("DELETE FROM task WHERE id = ?1 AND state = 'PENDING'")?.execute([*id as i64])?;
                }
                // The cut-over import (av2-queue-import): the queue starts
                // over from v1's rows, which follow in the same import.  The
                // live rows the queue had before (the follower's own) are
                // not v1's queue: they go; history (finished rows) stays.
                Delta::Reset => {
                    self.conn.prepare_cached("DELETE FROM task WHERE state IN ('PENDING', 'LEASED')")?.execute([])?;
                    self.conn.execute_batch("DELETE FROM batch; DELETE FROM batch_task")?;
                    self.conn.prepare_cached("DELETE FROM solve_task WHERE state IN ('PENDING', 'LEASED')")?.execute([])?;
                }
                // `RequestLog(ip, position)` (Q-6.25, receipt `req:<ip>:<pos>`):
                // the first request of each position, which is all
                // `metrics.human_close_latency` reads of that table.
                Delta::Receipt { key, at } if key.starts_with("req:") => {
                    let pos = key.rsplit(':').next().and_then(|p| p.parse::<u64>().ok());
                    if let Some(k) = match pos {
                        Some(id) => self.key_of(id)?,
                        None => None,
                    } {
                        self.conn
                            .prepare_cached(
                                "INSERT INTO request_first(key, first) VALUES (?1, ?2)
                                 ON CONFLICT(key) DO UPDATE SET first = MIN(first, excluded.first)",
                            )?
                            .execute(params![k, at])?;
                    }
                }
                // Queue-internal state: tombstones, rate logs, the other dedup
                // receipts, counters, configuration, arm cursors and memories.
                Delta::Dead { .. }
                | Delta::ArmLog { .. }
                | Delta::Receipt { .. }
                | Delta::Counters { .. }
                | Delta::SweepWaiting { .. }
                | Delta::Config { .. }
                | Delta::Arms { .. }
                | Delta::ArmSearched { .. } => {}
            }
        }
        for e in &rec.events {
            let mut payload = e.payload.clone();
            // v2 queue events name positions by id ("pos"); v1's payloads
            // carry the key ("key").
            if let Some(obj) = payload.as_object_mut()
                && !obj.contains_key("key")
                && let Some(id) = obj.get("pos").and_then(|v| v.as_u64())
                && let Some(k) = self.key_of(id)?
            {
                obj.remove("pos");
                obj.insert("key".into(), serde_json::Value::String(k));
            }
            self.event(seq, &e.kind, payload)?;
        }
        Ok(())
    }

    fn input_now(&self, input: &serde_json::Value) -> i64 {
        input.get("now").and_then(|v| v.as_i64()).unwrap_or(self.clock)
    }

    /// Upsert one task row and keep the per-account totals equal to the
    /// GROUP BY of the completed rows (old contribution out, new one in).
    pub(crate) fn upsert_task(&mut self, seq: u64, t: &Task) -> Result<()> {
        type Old = (String, String, String, i64, f64, Option<i64>, Option<String>, bool);
        let old: Option<Old> = self
            .conn
            .prepare_cached(
                "SELECT state, machine, delivered_by, nodes_searched, elapsed_seconds, completed, key,
                     state IN ('PENDING', 'LEASED') AND source = 'USER' AND requested_by != '' AND background = 0
                 FROM task WHERE id = ?1",
            )?
            .query_row([t.id as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get::<_, i64>(7)? != 0))
            })
            .optional()?;
        let key = match self.key_of(t.pos)? {
            Some(k) => Some(k),
            None => old.as_ref().and_then(|o| o.6.clone()),
        };
        if let Some((state, machine, delivered, nodes, secs, completed, ..)) = &old
            && state == "COMPLETED"
        {
            self.contribute(machine, delivered, -nodes, -1, -secs, *completed)?;
        }
        self.conn
            .prepare_cached(
                "INSERT INTO task(id, pos_id, key, generation, state, source, arm, budget_nodes, multipv, route, then_verify,
                     requested_by, also_requested_by, backers, lane_account, queue_seq, background, machine, leased_at,
                     lease_heartbeat_at, attempts, nodes_searched, elapsed_seconds, delivered_by, engine_sha, net_sha,
                     created, requested_at, completed, seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23,
                     ?24, ?25, ?26, ?27, ?28, ?29, ?30)
                 ON CONFLICT(id) DO UPDATE SET pos_id = ?2, key = ?3, generation = ?4, state = ?5, source = ?6, arm = ?7,
                     budget_nodes = ?8, multipv = ?9, route = ?10, then_verify = ?11, requested_by = ?12, also_requested_by = ?13,
                     backers = ?14, lane_account = ?15, queue_seq = ?16, background = ?17, machine = ?18, leased_at = ?19,
                     lease_heartbeat_at = ?20, attempts = ?21, nodes_searched = ?22, elapsed_seconds = ?23, delivered_by = ?24,
                     engine_sha = ?25, net_sha = ?26, created = ?27, requested_at = ?28, completed = ?29, seq = ?30",
            )?
            .execute(params![
                t.id as i64,
                t.pos as i64,
                key,
                t.generation,
                t.state.v1(),
                t.source.v1(),
                t.arm,
                t.budget as i64,
                t.multipv,
                t.route,
                b(t.then_verify),
                t.requested_by,
                serde_json::to_string(&t.also).unwrap_or_else(|_| "[]".into()),
                t.also.len() as i64,
                t.lane_account,
                t.queue_seq,
                b(t.background),
                t.machine,
                t.leased_at,
                t.heartbeat_at,
                t.attempts,
                t.nodes_searched as i64,
                t.elapsed,
                t.delivered_by,
                t.engine_sha,
                t.net_sha,
                t.created,
                t.requested_at,
                t.completed,
                seq as i64,
            ])?;
        if t.state == TState::Completed {
            self.contribute(&t.machine, &t.delivered_by, t.nodes_searched as i64, 1, t.elapsed, t.completed)?;
        }
        let was_open = old.is_some_and(|o| o.7);
        let is_open =
            matches!(t.state, TState::Pending | TState::Leased) && t.source == Source::User && !t.requested_by.is_empty() && !t.background;
        if is_open && !was_open {
            self.join_batch(t.id, &t.requested_by, t.requested_at.unwrap_or(t.created), key.as_deref().unwrap_or(""), &t.route)?;
        } else if was_open && !is_open {
            self.leave_batch(t.id, t.state == TState::Completed)?;
        }
        self.stats.task_rows += 1;
        Ok(())
    }

    pub(crate) fn contribute(
        &self,
        machine: &str,
        delivered_by: &str,
        nodes: i64,
        tasks: i64,
        secs: f64,
        completed: Option<i64>,
    ) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO contrib_total(machine, delivered_by, nodes, tasks, seconds) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(machine, delivered_by) DO UPDATE SET nodes = nodes + ?3, tasks = tasks + ?4, seconds = seconds + ?5",
            )?
            .execute(params![machine, delivered_by, nodes, tasks, secs])?;
        if let Some(c) = completed {
            self.conn
                .prepare_cached(
                    "INSERT INTO contrib_day(day, machine, delivered_by, nodes, tasks, seconds, first_completed)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, CASE WHEN ?5 > 0 THEN ?7 END)
                     ON CONFLICT(day, machine, delivered_by) DO UPDATE SET nodes = nodes + ?4, tasks = tasks + ?5, seconds = seconds + ?6,
                         first_completed = CASE WHEN ?5 > 0 THEN MIN(COALESCE(first_completed, ?7), ?7) ELSE first_completed END",
                )?
                .execute(params![day_of(c), machine, delivered_by, nodes, tasks, secs, c])?;
        }
        Ok(())
    }

    fn upsert_solve(&mut self, seq: u64, s: &SolveTask) -> Result<()> {
        let key = self.key_of(s.pos)?;
        let state = match s.state {
            SolveState::Pending => "PENDING",
            SolveState::Leased => "LEASED",
            SolveState::Completed => "COMPLETED",
            SolveState::Failed => "FAILED",
        };
        self.conn
            .prepare_cached(
                "INSERT INTO solve_task(id, pos_id, key, campaign_id, goal, budget_stage, budget_nodes, state, machine, leased_at,
                     lease_heartbeat_at, attempts, outcome, verified, reject_reason, searched_nodes, elapsed_seconds, solver_build,
                     arm, created, completed, seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)
                 ON CONFLICT(id) DO UPDATE SET pos_id = ?2, key = COALESCE(?3, key), campaign_id = ?4, goal = ?5,
                     budget_stage = ?6, budget_nodes = ?7, state = ?8, machine = ?9, leased_at = ?10, lease_heartbeat_at = ?11,
                     attempts = ?12, outcome = ?13, verified = ?14, reject_reason = ?15, searched_nodes = ?16,
                     elapsed_seconds = ?17, solver_build = ?18, arm = ?19, created = ?20, completed = ?21, seq = ?22",
            )?
            .execute(params![
                s.id as i64,
                s.pos as i64,
                key,
                s.campaign,
                s.goal,
                s.stage,
                s.budget as i64,
                state,
                s.machine,
                s.leased_at,
                s.heartbeat_at,
                s.attempts,
                s.outcome,
                b(s.verified),
                s.reject_reason,
                s.searched_nodes as i64,
                s.elapsed,
                s.solver_build,
                s.arm,
                s.created,
                s.completed,
                seq as i64,
            ])?;
        Ok(())
    }

    fn upsert_backlog_item(&mut self, item: &av2_queue::backlog::BacklogItem) -> Result<()> {
        // The queue names the position by id; v1 by key.  An unresolvable id
        // keeps the key the row already had (imported rows).
        let key = match self.key_of(item.pos)? {
            Some(k) => k,
            None => match self
                .conn
                .prepare_cached("SELECT key FROM backlog_item WHERE id = ?1")?
                .query_row([item.id as i64], |r| r.get::<_, String>(0))
                .optional()?
            {
                Some(k) => k,
                None => return self.skip(self.applied, "backlog-item-without-key"),
            },
        };
        let state = serde_json::to_value(item.state).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| "open".into());
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO backlog_item(id, backlog, key, state, reason, adopted_by, adopted_at, task_id, added)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(params![
                item.id as i64,
                item.backlog,
                key,
                state,
                item.reason,
                item.adopted_by,
                item.adopted_at,
                item.task.map(|t| t as i64),
                item.added,
            ])?;
        Ok(())
    }

    fn upsert_ping(&mut self, machine: &str, user: &str, p: &Ping) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO worker_ping(machine, user, threads, hash_mb, os, tasks_done, current_task_id, last_nps,
                     nps_updated, last_seen, last_result_at, worker_build)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?
            .execute(params![
                machine,
                user,
                p.threads,
                p.hash_mb as i64,
                p.os,
                p.tasks_done as i64,
                p.current_task.map(|x| x as i64),
                p.last_nps as i64,
                p.nps_updated,
                p.last_seen,
                p.last_result_at,
                p.worker_build,
            ])?;
        Ok(())
    }

    /// Once a minute of the log's clock: tells each account that computers of
    /// its own fell silent [`STOPPED_AFTER`] ago (Max, 28-Dec-2026).  It has
    /// one unread notice for all of them.  A computer is told once each time
    /// it stops: `workers_told` is the last heartbeat already looked at.  Its
    /// jobs are `name#0`, `name#1`...: while one of them runs, the others
    /// were taken away and not lost (celierra, 29-Dec-2026).  A page of the
    /// site that searched here (`browser-…`) is closed and not lost either.
    /// `count` is the computers that stopped since `before` (in minutes) and
    /// are still silent: one that stops three times is one (rhaxier,
    /// 1-Jan-2027).
    /// `after` = 1: all of them ran a worker with an old net, which gets no
    /// search (`AV2_NEW_NET_ONLY`; math_god, 31-Dec-2026); 2: and on a Mac,
    /// for which there is no newer engine (Max, 31-Dec-2026).
    fn stopped_workers(&mut self) -> Result<()> {
        let minute = self.clock.div_euclid(60_000);
        if minute == self.minute {
            return Ok(());
        }
        self.minute = minute;
        let c = &self.conn;
        let get = |name: &str| Ok::<_, ProjError>(schema::get_u64(c, name)?.map(|v| v as i64));
        let set = |name: &str, v: i64| schema::set(c, name, &v.max(0).to_string());
        let ran = get("workers_ran")?;
        set("workers_ran", self.clock)?;
        let upto = self.clock - STOPPED_AFTER;
        let Some(told) = get("workers_told")? else {
            set("workers_up", self.clock)?;
            return Ok(set("workers_told", upto)?);
        };
        if ran.is_none_or(|t| self.clock - t > DOWN_AFTER) {
            set("workers_up", self.clock)?;
        }
        if get("workers_up")?.is_some_and(|up| upto < up) || upto <= told {
            return Ok(());
        }
        set("workers_told", upto)?;
        let stopped: Vec<(String, i64, String, i64)> = c
            .prepare_cached(
                "WITH ping AS (SELECT user, last_seen, COALESCE(worker_build, 0) AS build, os,
                                      substr(machine, 1, instr(machine || '#', '#') - 1) AS computer
                               FROM worker_ping WHERE last_seen > ?1 AND user <> '' AND machine NOT LIKE 'browser-%')
                 SELECT user, COUNT(DISTINCT computer), MIN(computer),
                        MIN(CASE WHEN build >= ?3 THEN 0 WHEN os LIKE 'Darwin%' THEN 2 ELSE 1 END) FROM ping AS p WHERE last_seen <= ?2 AND NOT EXISTS
                     (SELECT 1 FROM ping AS o WHERE o.user = p.user AND o.computer = p.computer AND o.last_seen > ?2)
                 GROUP BY user ORDER BY user",
            )?
            .query_map([told, upto, av2_model::nets::NEW_NET_BUILD], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<std::result::Result<_, _>>()?;
        for (account, count, name, old) in stopped {
            if !crate::query::notice_prefs_of(c, &account)?.workers {
                continue;
            }
            let unread: Option<(i64, Option<i64>)> = c
                .prepare_cached(
                    "SELECT id, before FROM news WHERE username = ?1 AND kind = 'workers' AND seen = 0 ORDER BY id DESC LIMIT 1",
                )?
                .query_row([&account], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let status = |count: i64, name: String| if count == 1 { name } else { String::new() };
            if let Some((id, since)) = unread {
                let (count, name): (i64, String) = c
                    .prepare_cached(
                        "SELECT COUNT(*), COALESCE(MIN(computer), '') FROM
                             (SELECT substr(machine, 1, instr(machine || '#', '#') - 1) AS computer FROM worker_ping
                              WHERE user = ?1 AND machine NOT LIKE 'browser-%'
                              GROUP BY computer HAVING MAX(last_seen) > ?2 AND MAX(last_seen) <= ?3)",
                    )?
                    .query_row(params![account, since.map_or(told, |m| m * 60_000), upto], |r| Ok((r.get(0)?, r.get(1)?)))?;
                c.prepare_cached(
                    "UPDATE news SET count = ?2, status = ?3, created = ?4, after = MIN(COALESCE(after, 0), ?5) WHERE id = ?1",
                )?
                .execute(params![id, count, status(count, name), self.clock, old])?;
            } else {
                c.prepare_cached(
                    "INSERT INTO news(username, kind, status, count, created, after, before) VALUES (?1, 'workers', ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![account, status(count, name), count, self.clock, old, told.div_euclid(60_000)])?;
            }
            self.stats.notifications += 1;
        }
        Ok(())
    }

    /// A request made on the site joins the account's batch: the requests
    /// made at most [`BATCH_GAP`] after one another.
    fn join_batch(&mut self, task: u64, account: &str, at: i64, key: &str, route: &str) -> Result<()> {
        let c = &self.conn;
        let batch: Option<(i64, String)> = c
            .prepare_cached("SELECT id, route FROM batch WHERE account = ?1 AND last >= ?2 ORDER BY last DESC LIMIT 1")?
            .query_row(params![account, at - BATCH_GAP], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let batch =
            match batch {
                Some((b, shared)) => {
                    c.prepare_cached("UPDATE batch SET open = open + 1, last = MAX(last, ?2), route = ?3 WHERE id = ?1")?
                        .execute(params![b, at, shared_moves(&shared, route)])?;
                    b
                }
                None => {
                    c.prepare_cached("INSERT INTO batch(account, last, open, first, route) VALUES (?1, ?2, 1, ?3, ?4)")?
                        .execute(params![account, at, key, route])?;
                    c.last_insert_rowid()
                }
            };
        c.prepare_cached("INSERT OR REPLACE INTO batch_task(task, batch) VALUES (?1, ?2)")?.execute(params![task as i64, batch])?;
        Ok(())
    }

    /// The request stopped waiting and running (`done`: with a result).  The
    /// last one out ends the batch.  A finished batch adds to the account's
    /// unread batch notice, if it has one: the bell never holds two.
    fn leave_batch(&mut self, task: u64, done: bool) -> Result<()> {
        let c = &self.conn;
        let batch: Option<i64> = c
            .prepare_cached("DELETE FROM batch_task WHERE task = ?1 RETURNING batch")?
            .query_row([task as i64], |r| r.get(0))
            .optional()?;
        let Some(batch) = batch else { return Ok(()) };
        type Left = (String, i64, i64, String, String);
        let left: Option<Left> = c
            .prepare_cached("UPDATE batch SET open = open - 1, done = done + ?2 WHERE id = ?1 RETURNING account, open, done, first, route")?
            .query_row(params![batch, b(done)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .optional()?;
        let Some((account, open, count, first, route)) = left else { return Ok(()) };
        if open > 0 {
            return Ok(());
        }
        c.prepare_cached("DELETE FROM batch WHERE id = ?1")?.execute([batch])?;
        if count < 2 || !crate::query::notice_prefs_of(c, &account)?.batch {
            return Ok(());
        }
        let unread: Option<(i64, String)> = c
            .prepare_cached("SELECT id, route FROM news WHERE username = ?1 AND kind = 'batch' AND seen = 0")?
            .query_row([&account], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        match unread {
            Some((id, shared)) => c
                .prepare_cached("UPDATE news SET count = count + ?2, created = ?3, route = ?4 WHERE id = ?1")?
                .execute(params![id, count, self.clock, shared_moves(&shared, &route)])?,
            None => c
                .prepare_cached("INSERT INTO news(username, kind, count, created, first, route) VALUES (?1, 'batch', ?2, ?3, ?4, ?5)")?
                .execute(params![account, count, self.clock, first, route])?,
        };
        self.stats.notifications += 1;
        Ok(())
    }

    /// `MetaOp::AnalysisNews`: tells each account that asked for the
    /// search (author and backers), of the first kind it wants: solved, the
    /// eval moved, or the plain "ready" one.  A low-priority request of the
    /// API tells its author nothing: a program can make thousands.
    fn analysis_news(&mut self, task: u64, before: Option<i32>, after: Option<i32>, status: &str, mate: Option<u16>) -> Result<()> {
        type Row = (String, String, String, Option<String>, bool);
        let c = &self.conn;
        let row: Option<Row> = c
            .prepare_cached("SELECT requested_by, also_requested_by, route, key, background FROM task WHERE id = ?1")?
            .query_row([task as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, i64>(4)? != 0)))
            .optional()?;
        let Some((author, also, route, Some(key), background)) = row else { return Ok(()) };
        let mut wanted: Vec<String> = Vec::new();
        let backers: Vec<String> = serde_json::from_str(&also).unwrap_or_default();
        for name in Some(author).filter(|_| !background).into_iter().chain(backers) {
            if !name.is_empty() && !wanted.contains(&name) {
                wanted.push(name);
            }
        }
        let moved = before.zip(after).map(|(x, y)| x.abs_diff(y));
        for name in wanted {
            let p = crate::query::notice_prefs_of(c, &name)?;
            let kind = if status != "UNKNOWN" && p.wants_mate(mate) {
                "mate"
            } else if p.eval && status == "UNKNOWN" && moved.is_some_and(|m| m >= p.eval_cp) {
                "eval"
            } else if p.single {
                "single"
            } else {
                continue;
            };
            // One unread notice per kind: a list of positions that are all
            // mates would fill the bell.  The second one makes it a count.
            // The notice of a followed line stays its own.
            let mut unread: Vec<(i64, String, String, i64, String)> = c
                .prepare_cached(
                    "SELECT id, key, route, count, first FROM news WHERE username = ?1 AND kind = ?2 AND seen = 0
                         AND id NOT IN (SELECT notice FROM follow WHERE account = ?1 AND notice IS NOT NULL) ORDER BY id",
                )?
                .query_map(params![name, kind], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                .collect::<std::result::Result<_, _>>()?;
            let again = matches!(unread.as_slice(), [(_, k, ..)] if *k == key);
            if again {
                // The same position once more: only its latest news.
                c.prepare_cached("UPDATE news SET status = ?2, after = ?3, created = ?4 WHERE id = ?1")?.execute(params![
                    unread[0].0,
                    status,
                    after,
                    self.clock
                ])?;
            } else if let Some((id, k, shared, count, first)) = unread.pop() {
                let (mut shared, mut count, mut first) = (shared, count + 1, if first.is_empty() { k } else { first });
                shared = shared_moves(&shared, &route);
                for (old, k, r, n, f) in unread.into_iter().rev() {
                    (shared, count) = (shared_moves(&shared, &r), count + n);
                    first = if f.is_empty() { k } else { f };
                    c.prepare_cached("DELETE FROM news WHERE id = ?1")?.execute([old])?;
                }
                c.prepare_cached(
                    "UPDATE news SET key = '', first = ?2, route = ?3, count = ?4, status = '', before = NULL, after = NULL, created = ?5
                     WHERE id = ?1",
                )?
                .execute(params![id, first, shared, count, self.clock])?;
            } else {
                c.prepare_cached(
                    "INSERT INTO news(username, kind, key, route, status, before, after, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?
                .execute(params![name, kind, key, route, status, before, after, self.clock])?;
            }
            self.stats.notifications += 1;
        }
        Ok(())
    }

    /// `MetaOp::SweepEnded`: a sweep is a batch of requests, so it follows
    /// that setting.  A sweep that goes on and ends again keeps one unread
    /// notice.  `count` holds the searches and `after` the solved ones.
    fn sweep_ended(&mut self, account: &str, (key, route, state): (&str, &str, &str), searches: u32, solved: u32) -> Result<()> {
        let c = &self.conn;
        if !crate::query::notice_prefs_of(c, account)?.batch {
            return Ok(());
        }
        let row = params![account, key, route, state, searches, solved, self.clock];
        let again = c
            .prepare_cached(
                "UPDATE news SET route = ?3, status = ?4, count = ?5, after = ?6, created = ?7
                 WHERE username = ?1 AND kind = 'sweep' AND key = ?2 AND seen = 0",
            )?
            .execute(row)?;
        if again == 0 {
            c.prepare_cached(
                "INSERT INTO news(username, kind, key, route, status, count, after, created) VALUES (?1, 'sweep', ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute(row)?;
            self.stats.notifications += 1;
        }
        Ok(())
    }

    /// `MetaOp::FollowNews`: tells each account that follows the position, if
    /// it changed enough for it.  A line has one unread notice, which follows
    /// the value (and goes away if the value comes back); an account whose
    /// own request already told it the same gets nothing more.
    fn follow_news(&mut self, key: &str, value: Option<i32>, status: &str) -> Result<()> {
        type Row = (String, String, Option<i32>, String, Option<i64>);
        let c = &self.conn;
        let rows: Vec<Row> = c
            .prepare_cached("SELECT account, route, told_value, told_status, notice FROM follow WHERE key = ?1 ORDER BY account")?
            .query_map([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<std::result::Result<_, _>>()?;
        for (account, route, told, told_status, notice) in rows {
            let least = crate::query::notice_prefs_of(c, &account)?.eval_cp;
            if !crate::query::worth_telling((told, &told_status), (value, status), least) {
                continue;
            }
            let solved = status != "UNKNOWN";
            let kind = if solved { "mate" } else { "eval" };
            // Reopened, or a first value: noted, not told.
            let tell = solved || (told_status == "UNKNOWN" && told.is_some());
            let unread: Option<(i64, Option<i32>)> = c
                .prepare_cached("SELECT id, before FROM news WHERE id = ?1 AND seen = 0")?
                .query_row([notice], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let known: bool = c
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM news WHERE username = ?1 AND key = ?2 AND kind = ?3 AND status = ?4
                         AND after IS ?5 AND id IS NOT ?6)",
                )?
                .query_row(params![account, key, kind, status, value, notice], |r| r.get(0))?;
            let back = unread.and_then(|(_, before)| before).zip(value).is_some_and(|(x, y)| x.abs_diff(y) < least);
            let notice = match unread {
                Some((id, _)) if known || !tell || (back && !solved) => {
                    c.prepare_cached("DELETE FROM news WHERE id = ?1")?.execute([id])?;
                    None
                }
                Some((id, _)) => {
                    c.prepare_cached("UPDATE news SET kind = ?2, status = ?3, after = ?4, created = ?5 WHERE id = ?1")?
                        .execute(params![id, kind, status, value, self.clock])?;
                    Some(id)
                }
                None if known || !tell => None,
                None => {
                    c.prepare_cached(
                        "INSERT INTO news(username, kind, key, route, status, before, after, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    )?
                    .execute(params![account, kind, key, route, status, told, value, self.clock])?;
                    self.stats.notifications += 1;
                    Some(c.last_insert_rowid())
                }
            };
            c.prepare_cached("UPDATE follow SET told_value = ?3, told_status = ?4, notice = ?5 WHERE account = ?1 AND key = ?2")?
                .execute(params![account, key, value, status, notice])?;
        }
        Ok(())
    }

    // -------------------------------------------------------------- events

    pub(crate) fn event(&mut self, seq: u64, kind: &str, payload: serde_json::Value) -> Result<()> {
        let key = payload.get("key").and_then(|v| v.as_str()).map(str::to_string);
        let source = payload.get("source").and_then(|v| v.as_str()).map(str::to_string);
        self.conn
            .prepare_cached("INSERT INTO db_event(id, ts, kind, key, source, payload, seq) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?
            .execute(params![closing::next_event(&self.conn)?, self.clock, kind, key, source, payload.to_string(), seq as i64])?;
        self.stats.events += 1;
        Ok(())
    }

    /// A v1 `DBEvent` the follower logged: kept with its v1 id (so an event
    /// both imported and followed is one row) and its v1 time.
    fn v1_event(&mut self, seq: u64, v: &serde_json::Value) -> Result<()> {
        let (Some(id), Some(kind)) = (v.get("id").and_then(|x| x.as_i64()), v.get("kind").and_then(|x| x.as_str())) else {
            return self.skip(seq, "v1-event-malformed");
        };
        let ts = match v.get("ts") {
            Some(serde_json::Value::Number(n)) => n.as_i64(),
            Some(serde_json::Value::String(s)) => crate::ts::parse_ts(s),
            _ => None,
        }
        .unwrap_or(self.clock);
        let payload = match v.get("payload") {
            // COPY text carries the payload as a JSON string.
            Some(serde_json::Value::String(s)) => serde_json::from_str(s).unwrap_or(serde_json::Value::String(s.clone())),
            Some(p) => p.clone(),
            None => serde_json::json!({}),
        };
        let key = payload.get("key").and_then(|x| x.as_str()).map(str::to_string);
        let source = payload.get("source").and_then(|x| x.as_str()).map(str::to_string);
        let n = self
            .conn
            .prepare_cached("INSERT OR IGNORE INTO db_event(id, ts, kind, key, source, payload, seq) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?
            .execute(params![id, ts, kind, key, source, payload.to_string(), seq as i64])?;
        self.stats.events += n as u64;
        Ok(())
    }

    /// CAS-7.1 on the projection side: the `NODE_CLOSED` event with its
    /// provenance, in one row, and the resolution of the open claims on the
    /// position (`CONFIRMED` for the claimed winner, `CONTRADICTED`
    /// otherwise).
    fn closure(&mut self, seq: u64, c: &av2_facts::Closure) -> Result<()> {
        let mut payload = serde_json::json!({"key": c.key, "status": c.status, "closure": c.closure, "source": c.source});
        for (k, v) in &c.extra {
            payload[k.as_str()] = v.clone();
        }
        let Some(row) = Closing::of(payload) else { return self.skip(seq, NODE_CLOSED) };
        let by = By { proof: &c.proof, account: &c.account, engine_sha: &c.engine_sha };
        let kind = closing::kind_of(&self.conn, &row, &by)?;
        row.insert(&self.conn, closing::next_event(&self.conn)?, self.clock, kind, c.task.map(|t| t as i64))?;
        if !c.account.is_empty() {
            let mut one = closing::Solved::default();
            one.add(row.key, row.mate_in);
            one.save(&self.conn, &c.account, self.clock.div_euclid(crate::query::HOUR_MS))?;
        }
        self.stats.events += 1;
        let winner = match c.status.as_str() {
            "WHITE_WIN" => "WHITE",
            "BLACK_WIN" => "BLACK",
            _ => "",
        };
        self.conn
            .prepare_cached(
                "UPDATE pending_claim SET resolved = ?2,
                     resolution = CASE WHEN winner = ?3 THEN 'CONFIRMED' ELSE 'CONTRADICTED' END
                 WHERE position_key = ?1 AND resolved IS NULL",
            )?
            .execute(params![c.key, self.clock, winner])?;
        self.stats.closures += 1;
        Ok(())
    }

    // ---------------------------------------------------------------- meta

    fn next_id(&self, table: &str) -> Result<i64> {
        Ok(self.conn.query_row(&format!("SELECT COALESCE(MAX(id), 0) + 1 FROM {table}"), [], |r| r.get(0))?)
    }

    fn meta(&mut self, seq: u64, m: Meta) -> Result<()> {
        let at = if m.at != 0 { m.at } else { self.clock };
        self.stats.meta_ops += 1;
        let c = &self.conn;
        match m.op {
            MetaOp::CampaignPropose { id, name, root, line_san, state, proposed_by, proposed_token, proposed_ip } => {
                let activated = (state == "ACTIVE").then_some(at);
                c.prepare_cached(
                    "INSERT INTO campaign(id, name, root_key, line_san, active, state, votes, proposed_by, proposed_token, proposed_ip,
                         activated_at, created)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(id) DO UPDATE SET name = ?2, root_key = ?3, line_san = ?4, active = ?5, state = ?6,
                         proposed_by = ?7, proposed_token = ?8, proposed_ip = ?9",
                )?
                .execute(params![
                    id as i64,
                    name,
                    root,
                    line_san,
                    b(state == "ACTIVE"),
                    state,
                    proposed_by,
                    proposed_token,
                    proposed_ip,
                    activated,
                    at
                ])?;
            }
            MetaOp::CampaignState { id, state } => {
                c.prepare_cached(
                    "UPDATE campaign SET state = ?2, active = ?3, activated_at = CASE WHEN ?3 = 1 THEN ?4 ELSE activated_at END WHERE id = ?1",
                )?
                .execute(params![id as i64, state, b(state == "ACTIVE"), at])?;
            }
            MetaOp::CampaignVote { campaign, token, name } => {
                c.prepare_cached("INSERT OR IGNORE INTO campaign_vote(campaign_id, token, name, created) VALUES (?1, ?2, ?3, ?4)")?
                    .execute(params![campaign as i64, token, name, at])?;
                recount_votes(c, campaign)?;
            }
            MetaOp::CampaignUnvote { campaign, token } => {
                c.prepare_cached("DELETE FROM campaign_vote WHERE campaign_id = ?1 AND token = ?2")?
                    .execute(params![campaign as i64, token])?;
                recount_votes(c, campaign)?;
            }
            MetaOp::NameSuggest { id, key, proposed_name, kind, previous_name, comment, suggested_by, ip, line } => {
                let id = match id {
                    Some(i) => i as i64,
                    None => self.next_id("name_suggestion")?,
                };
                self.conn
                    .prepare_cached(
                        "INSERT OR REPLACE INTO name_suggestion(id, key, proposed_name, kind, previous_name, comment, suggested_by, ip,
                             created, status, resolved_by, resolved_at, line)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'PENDING', '', NULL, ?10)",
                    )?
                    .execute(params![id, key, proposed_name, kind, previous_name, comment, suggested_by, ip, at, line])?;
            }
            MetaOp::NameSuggestEdit { id, proposed_name, kind, previous_name, comment, line } => {
                c.prepare_cached(
                    "UPDATE name_suggestion SET proposed_name = ?2, kind = ?3, previous_name = ?4, comment = ?5, line = ?6 WHERE id = ?1",
                )?
                .execute(params![id as i64, proposed_name, kind, previous_name, comment, line])?;
            }
            MetaOp::NameResolve { id, status, resolved_by, kind } => {
                c.prepare_cached(
                    "UPDATE name_suggestion SET status = ?2, resolved_by = ?3, resolved_at = ?4, kind = COALESCE(?5, kind) WHERE id = ?1",
                )?
                .execute(params![id as i64, status, resolved_by, at, kind])?;
            }
            MetaOp::DescriptionSuggest { id, key, text, link, suggested_by, ip } => {
                c.prepare_cached(
                    "INSERT OR REPLACE INTO opening_description(id, key, text, link, suggested_by, ip, created, status, resolved_by, resolved_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'PENDING', '', NULL)",
                )?
                .execute(params![id as i64, key, text, link, suggested_by, ip, at])?;
            }
            MetaOp::DescriptionResolve { id, status, resolved_by } => {
                if status == "APPROVED" {
                    c.prepare_cached(
                        "UPDATE opening_description SET status = 'REPLACED'
                         WHERE key = (SELECT key FROM opening_description WHERE id = ?1) AND status = 'APPROVED' AND id <> ?1",
                    )?
                    .execute([id as i64])?;
                }
                c.prepare_cached("UPDATE opening_description SET status = ?2, resolved_by = ?3, resolved_at = ?4 WHERE id = ?1")?
                    .execute(params![id as i64, status, resolved_by, at])?;
            }
            MetaOp::RouteSet { key, line, line_san, set_by } => {
                c.prepare_cached("INSERT OR REPLACE INTO opening_route(key, line, line_san, set_by, set_at) VALUES (?1, ?2, ?3, ?4, ?5)")?
                    .execute(params![key, line, line_san, set_by, at])?;
            }
            MetaOp::RouteClear { key } => {
                c.prepare_cached("DELETE FROM opening_route WHERE key = ?1")?.execute([key])?;
            }
            MetaOp::NameVote { key, voter, name, value, ip, minted } => {
                c.prepare_cached(
                    "INSERT INTO name_vote(key, voter, name, value, ip, minted, created, updated) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
                     ON CONFLICT(key, voter) DO UPDATE SET name = ?3, value = ?4, ip = ?5, minted = ?6, updated = ?7",
                )?
                .execute(params![key, voter, name, value, ip, b(minted), at])?;
            }
            MetaOp::NameUnvote { key, voter } => {
                c.prepare_cached("DELETE FROM name_vote WHERE key = ?1 AND voter = ?2")?.execute(params![key, voter])?;
            }
            MetaOp::NameFlag { id, key, name, catalogue_name, named_by, community, up, down } => {
                let id = match id {
                    Some(i) => i as i64,
                    None => self.next_id("name_flag")?,
                };
                self.conn
                    .prepare_cached(
                        "INSERT OR IGNORE INTO name_flag(id, key, name, catalogue_name, named_by, community, up, down, flagged_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    )?
                    .execute(params![id, key, name, catalogue_name, named_by, b(community), up, down, at])?;
            }
            MetaOp::NameFlagUpdate {
                id,
                discord_message_id,
                discord_thread_id,
                posted,
                post_attempts,
                post_error,
                up,
                down,
                resolution,
                resolved_by,
            } => {
                c.prepare_cached(
                    "UPDATE name_flag SET
                         discord_message_id = COALESCE(?2, discord_message_id),
                         discord_thread_id = COALESCE(?3, discord_thread_id),
                         posted_at = CASE WHEN ?4 = 1 THEN ?11 ELSE posted_at END,
                         post_attempts = COALESCE(?5, post_attempts),
                         post_error = COALESCE(?6, post_error),
                         up = COALESCE(?7, up), down = COALESCE(?8, down),
                         resolution = COALESCE(?9, resolution),
                         resolved_by = COALESCE(?10, resolved_by),
                         resolved_at = CASE WHEN ?9 IS NOT NULL THEN ?11 ELSE resolved_at END
                     WHERE id = ?1",
                )?
                .execute(params![
                    id as i64,
                    discord_message_id,
                    discord_thread_id,
                    b(posted),
                    post_attempts,
                    post_error,
                    up,
                    down,
                    resolution,
                    resolved_by,
                    at
                ])?;
            }
            // A visit to one position.  No index has the key, so only the
            // newest unseen notices are looked at: the site sends this input
            // for one of the newest 50, and reading all of an account's
            // unseen notices held the projection back (millions of rows).
            MetaOp::NoticesSeen { username, key: Some(key), up_to } => {
                c.prepare_cached(
                    "UPDATE news SET seen = 1 WHERE id IN (
                         SELECT id FROM (SELECT id, key FROM news WHERE username = ?1 AND seen = 0
                             AND (?3 IS NULL OR id <= ?3) ORDER BY created DESC, id DESC LIMIT ?4)
                         WHERE key = ?2)",
                )?
                .execute(params![username, key, up_to.map(|x| x as i64), SEEN_LOOK_BACK])?;
            }
            MetaOp::NoticesSeen { username, key: None, up_to } => {
                c.prepare_cached("UPDATE news SET seen = 1 WHERE username = ?1 AND seen = 0 AND (?2 IS NULL OR id <= ?2)")?
                    .execute(params![username, up_to.map(|x| x as i64)])?;
            }
            MetaOp::NotifyPref { account, notify_ready } => {
                c.prepare_cached(
                    "INSERT INTO contributor_pref(account, notify_ready) VALUES (?1, ?2)
                     ON CONFLICT(account) DO UPDATE SET notify_ready = ?2",
                )?
                .execute(params![account, b(notify_ready)])?;
            }
            MetaOp::NoticePref { account, mate, eval, eval_cp, batch, single, workers, mate_min } => {
                c.prepare_cached(
                    "INSERT OR REPLACE INTO notice_pref(account, mate, eval, eval_cp, batch, single, workers, mate_min) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?
                .execute(params![account, b(mate), b(eval), eval_cp, b(batch), b(single), b(workers), mate_min])?;
            }
            MetaOp::AnalysisNews { task, before, after, status, mate } => self.analysis_news(task, before, after, &status, mate)?,
            MetaOp::RequestDefault { account, unanalysed } => {
                c.prepare_cached(
                    "INSERT INTO request_pref(account, unanalysed) VALUES (?1, ?2)
                     ON CONFLICT(account) DO UPDATE SET unanalysed = ?2",
                )?
                .execute(params![account, unanalysed])?;
            }
            MetaOp::Discreet { account, discreet } => {
                if discreet {
                    c.prepare_cached("INSERT OR IGNORE INTO discreet_account(account, since) VALUES (?1, ?2)")?
                        .execute(params![account, at])?;
                } else {
                    c.prepare_cached("DELETE FROM discreet_account WHERE account = ?1")?.execute([account])?;
                }
            }
            MetaOp::Follow { account, key, route, value, status, on: true } => {
                let status = if status.is_empty() { "UNKNOWN".to_string() } else { status };
                c.prepare_cached(
                    "INSERT OR IGNORE INTO follow(account, key, route, since, value, status, told_value, told_status)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5, ?6)",
                )?
                .execute(params![account, key, route, at, value, status])?;
            }
            MetaOp::Follow { account, key, on: false, .. } => {
                c.prepare_cached("DELETE FROM follow WHERE account = ?1 AND key = ?2")?.execute([account, key])?;
            }
            MetaOp::Note { account, key, result, sure, tags, why } => {
                c.prepare_cached(
                    "INSERT INTO note(key, account, result, sure, tags, why, created, updated) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
                     ON CONFLICT(key, account) DO UPDATE SET result = ?3, sure = ?4, tags = ?5, why = ?6, updated = ?7",
                )?
                .execute(params![key, account, result, sure, tags.join(","), why, at])?;
            }
            MetaOp::NoteGone { account, key } => {
                c.prepare_cached("DELETE FROM note WHERE key = ?1 AND account = ?2")?.execute([key, account])?;
            }
            MetaOp::FollowNews { key, value, status } => self.follow_news(&key, value, &status)?,
            MetaOp::SweepEnded { account, key, route, state, searches, solved } => {
                self.sweep_ended(&account, (&key, &route, &state), searches, solved)?
            }
            MetaOp::TrustAdd { username, note } => {
                c.prepare_cached(
                    "INSERT INTO trusted_account(username, note, added) VALUES (?1, ?2, ?3) ON CONFLICT(username) DO UPDATE SET note = ?2",
                )?
                .execute(params![username, note, at])?;
            }
            MetaOp::TrustRemove { username } => {
                c.prepare_cached("DELETE FROM trusted_account WHERE username = ?1")?.execute([username])?;
            }
            MetaOp::TrustGate { enabled } => {
                c.prepare_cached("INSERT OR REPLACE INTO trust_setting(name, value) VALUES ('gate', ?1)")?.execute([if enabled {
                    "1"
                } else {
                    "0"
                }])?;
            }
            MetaOp::TbTrusted { usernames } => {
                let v = serde_json::to_string(&usernames).unwrap_or_else(|_| "[]".into());
                c.prepare_cached("INSERT OR REPLACE INTO trust_setting(name, value) VALUES ('tb_trusted', ?1)")?.execute([v])?;
            }
            MetaOp::StaffFlag { username, staff } => {
                let name = format!("staff:{username}");
                if staff {
                    c.prepare_cached("INSERT OR REPLACE INTO trust_setting(name, value) VALUES (?1, '1')")?.execute([name])?;
                } else {
                    c.prepare_cached("DELETE FROM trust_setting WHERE name = ?1")?.execute([name])?;
                }
            }
            MetaOp::ClaimStored { id, position_key, parent_key, task, account, engine_sha, kind, winner, pv } => {
                let id = match id {
                    Some(i) => i as i64,
                    None => self.next_id("pending_claim")?,
                };
                self.conn
                    .prepare_cached(
                        "INSERT OR REPLACE INTO pending_claim(id, position_key, parent_key, task_id, account, engine_sha, kind, winner, pv,
                             created, resolved, resolution)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, '')",
                    )?
                    .execute(params![id, position_key, parent_key, task.map(|t| t as i64), account, engine_sha, kind, winner, pv, at])?;
            }
            MetaOp::ClaimRefuted { position_key, pv, parent_key } => {
                c.prepare_cached(
                    "UPDATE pending_claim SET resolved = ?3, resolution = 'REFUTED'
                     WHERE position_key = ?1 AND pv = ?2 AND resolved IS NULL AND (?4 IS NULL OR parent_key = ?4)",
                )?
                .execute(params![position_key, pv, at, parent_key])?;
            }
            MetaOp::Progress { row } => {
                let Some(bucket) = row_i64(&row, "bucket_start") else { return self.skip(seq, "progress-without-bucket") };
                let mut row = row;
                row.entry("captured_at").or_insert(serde_json::Value::from(at));
                c.prepare_cached("INSERT OR IGNORE INTO progress_snapshot(bucket_start, row) VALUES (?1, ?2)")?
                    .execute(params![bucket, serde_json::Value::Object(row).to_string()])?;
            }
            MetaOp::MainLine { row } => {
                let Some(bucket) = row_i64(&row, "bucket_start") else { return self.skip(seq, "main-line-without-bucket") };
                c.prepare_cached(
                    "INSERT OR IGNORE INTO main_line_snapshot(bucket_start, captured_at, value, status, plies, moves, san, end_key,
                         end_value, end_status, end_reason)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                )?
                .execute(params![
                    bucket,
                    row_i64(&row, "captured_at").unwrap_or(at),
                    row_i64(&row, "value"),
                    row_str(&row, "status").unwrap_or("UNKNOWN"),
                    row_i64(&row, "plies").unwrap_or(0),
                    row_str(&row, "moves").unwrap_or(""),
                    row_str(&row, "san").unwrap_or(""),
                    row_str(&row, "end_key").unwrap_or(""),
                    row_i64(&row, "end_value"),
                    row_str(&row, "end_status").unwrap_or("UNKNOWN"),
                    row_str(&row, "end_reason").unwrap_or("NO_MOVE"),
                ])?;
            }
            MetaOp::RootExtreme { row } => {
                let Some(key) = row_str(&row, "key") else { return self.skip(seq, "root-extreme-without-key") };
                // The value until now, when no day of this key is kept yet.
                c.prepare_cached(
                    "INSERT INTO root_day(key, day, value, status)
                     SELECT key, changed_at / 86400000, last_value, last_status FROM root_extreme
                     WHERE key = ?1 AND NOT EXISTS (SELECT 1 FROM root_day WHERE key = ?1)",
                )?
                .execute([key])?;
                c.prepare_cached("INSERT OR REPLACE INTO root_day(key, day, value, status) VALUES (?1, ?2, ?3, ?4)")?.execute(params![
                    key,
                    at / 86_400_000,
                    row_i64(&row, "last_value").unwrap_or(0),
                    row_str(&row, "last_status").unwrap_or("UNKNOWN"),
                ])?;
                c.prepare_cached(
                    "INSERT OR REPLACE INTO root_extreme(key, best_value, best_status, best_at, worst_value, worst_status, worst_at,
                         last_value, last_status, changed_at, changes, since)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )?
                .execute(params![
                    key,
                    row_i64(&row, "best_value").unwrap_or(0),
                    row_str(&row, "best_status").unwrap_or("UNKNOWN"),
                    row_i64(&row, "best_at").unwrap_or(at),
                    row_i64(&row, "worst_value").unwrap_or(0),
                    row_str(&row, "worst_status").unwrap_or("UNKNOWN"),
                    row_i64(&row, "worst_at").unwrap_or(at),
                    row_i64(&row, "last_value").unwrap_or(0),
                    row_str(&row, "last_status").unwrap_or("UNKNOWN"),
                    row_i64(&row, "changed_at").unwrap_or(at),
                    row_i64(&row, "changes").unwrap_or(0),
                    row_i64(&row, "since").unwrap_or(at),
                ])?;
                c.prepare_cached(
                    "INSERT OR REPLACE INTO root_mate(key, short_mate, short_at, long_mate, long_at, last_mate)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    key,
                    row_i64(&row, "short_mate"),
                    row_i64(&row, "short_at").unwrap_or(0),
                    row_i64(&row, "long_mate"),
                    row_i64(&row, "long_at").unwrap_or(0),
                    row_i64(&row, "last_mate"),
                ])?;
            }
            MetaOp::RootRecord { key, value, status, at_ms } => {
                let status = if status.is_empty() { "UNKNOWN".to_string() } else { status };
                c.prepare_cached("INSERT INTO root_record(key, value, status, at, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)")?
                    .execute(params![key, value, status, at_ms, at])?;
            }
            MetaOp::WatchKey { key, source, added } => {
                c.prepare_cached("INSERT OR IGNORE INTO watched_key(key, source, added) VALUES (?1, ?2, ?3)")?.execute(params![
                    key,
                    source,
                    added.unwrap_or(at)
                ])?;
            }
            MetaOp::ProofCampaign { row } => {
                let Some(id) = row_i64(&row, "id") else { return self.skip(seq, "proof-campaign-without-id") };
                c.prepare_cached(
                    "INSERT OR REPLACE INTO proof_campaign(id, name, root_key, goal, active, algorithm_version, repertoire_policy,
                         created, updated)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, COALESCE((SELECT created FROM proof_campaign WHERE id = ?1), ?8), ?8)",
                )?
                .execute(params![
                    id,
                    row_str(&row, "name").unwrap_or(""),
                    row_str(&row, "root_key").or_else(|| row_str(&row, "root")).unwrap_or(""),
                    row_str(&row, "goal").unwrap_or("WHITE_WIN"),
                    row.get("active").and_then(|v| v.as_bool()).map(b).unwrap_or(1),
                    row_i64(&row, "algorithm_version").unwrap_or(1),
                    row.get("repertoire_policy").map(|v| v.to_string()).unwrap_or_else(|| "{}".into()),
                    at,
                ])?;
            }
            MetaOp::AliceGame { row } => {
                let Some(id) = row_i64(&row, "id") else { return self.skip(seq, "alice-game-without-id") };
                c.prepare_cached(
                    "INSERT OR REPLACE INTO alice_game(id, white_token, black_token, white_name, black_name, white_joined, black_joined,
                         state, afen, moves, ply, seen, result, reason, draw_offer, version, creator_ip, created, updated)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
                )?
                .execute(params![
                    id,
                    row_str(&row, "white_token").unwrap_or(""),
                    row_str(&row, "black_token").unwrap_or(""),
                    row_str(&row, "white_name").unwrap_or(""),
                    row_str(&row, "black_name").unwrap_or(""),
                    row.get("white_joined").and_then(|v| v.as_bool()).map(b).unwrap_or(0),
                    row.get("black_joined").and_then(|v| v.as_bool()).map(b).unwrap_or(0),
                    row_str(&row, "state").unwrap_or("waiting"),
                    row_str(&row, "afen").unwrap_or(""),
                    row_str(&row, "moves").unwrap_or(""),
                    row_i64(&row, "ply").unwrap_or(0),
                    row_str(&row, "seen").unwrap_or(""),
                    row_str(&row, "result").unwrap_or(""),
                    row_str(&row, "reason").unwrap_or(""),
                    row_str(&row, "draw_offer").unwrap_or(""),
                    row_i64(&row, "version").unwrap_or(0),
                    row_str(&row, "creator_ip"),
                    row_i64(&row, "created").unwrap_or(at),
                    row_i64(&row, "updated").unwrap_or(at),
                ])?;
            }
            MetaOp::Unknown => {
                let name = "meta:unknown-op".to_string();
                self.stats.meta_ops -= 1;
                return self.skip(seq, &name);
            }
        }
        Ok(())
    }
}

fn recount_votes(c: &Connection, campaign: u64) -> rusqlite::Result<()> {
    // `Campaign.votes` is a cache of the COUNT, recomputed whole, never
    // incremented (v1 model docstring).
    c.prepare_cached("UPDATE campaign SET votes = (SELECT COUNT(*) FROM campaign_vote WHERE campaign_id = ?1) WHERE id = ?1")?
        .execute([campaign as i64])?;
    Ok(())
}

fn row_i64(r: &Row, k: &str) -> Option<i64> {
    r.get(k).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
}
fn row_str<'a>(r: &'a Row, k: &str) -> Option<&'a str> {
    r.get(k).and_then(|v| v.as_str())
}

/// The frame's time: its `Clock` fact, else the latest time of the log.
pub fn frame_clock(prev: i64, facts: &[Fact]) -> i64 {
    let mut latest = prev;
    for f in facts {
        let t = match f {
            Fact::Clock(c) => return c.ms,
            Fact::SearchLanded(s) => s.received_unix_ms,
            Fact::LeaseEvent(l) => l.at_unix_ms,
            Fact::Queue(raw) => queue_now(&raw.0),
            Fact::Opaque(o) if o.kind == av2_queue::fact::LEGACY_KIND => queue_now(&o.data.0),
            Fact::Meta(raw) => meta_at(&raw.0),
            _ => 0,
        };
        latest = latest.max(t);
    }
    latest
}

fn queue_now(s: &str) -> i64 {
    #[derive(Deserialize)]
    struct Now {
        #[serde(default)]
        now: i64,
    }
    #[derive(Deserialize)]
    struct Rec {
        input: Now,
    }
    serde_json::from_str::<Rec>(s).map(|r| r.input.now).unwrap_or(0)
}

fn meta_at(s: &str) -> i64 {
    #[derive(Deserialize)]
    struct At {
        #[serde(default)]
        at: i64,
    }
    serde_json::from_str::<At>(s).map(|r| r.at).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_kinds() {
        assert!(is_event_kind("NODE_CLOSED"));
        assert!(is_event_kind("SOLVE_LEASE_RECYCLED"));
        assert!(!is_event_kind("queue.v1"));
        assert!(!is_event_kind(""));
        assert!(!is_event_kind("dbevent"));
    }

    #[test]
    fn days() {
        assert_eq!(day_of(0), 0);
        assert_eq!(day_of(DAY_MS - 1), 0);
        assert_eq!(day_of(DAY_MS), 1);
        assert_eq!(day_of(-1), -1);
    }
}

/// The moves two routes (comma-separated UCI) both start with; empty when
/// one of them has none.
fn shared_moves(a: &str, b: &str) -> String {
    a.split(',').zip(b.split(',')).take_while(|(x, y)| x == y).map(|(x, _)| x).collect::<Vec<_>>().join(",")
}
