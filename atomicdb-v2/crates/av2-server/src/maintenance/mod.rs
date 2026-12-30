//! v1's scheduled maintenance jobs, as writer inputs on a schedule
//! (docs/ops.md section 15).
//!
//! | v1 job | v1 schedule | here |
//! |---|---|---|
//! | `sweep_stale_backed` (BKD-12.2) | every 15 min (`atomicdb-backed-sweep.timer`) | [`sweep`], on by default |
//! | `recertify_mates` (CMD-2) | root's crontab, 03:10 UTC, `flock` | [`recertify`], on by default |
//! | `backfill_reachable` (POS-5.1) | 03:30 UTC (`atomicdb-backfill-reachable.timer`), **stopped since 5-Oct-2026** | [`reachable`], off by default |
//! | `recascade_backed --chunk 2000` (BKD-12.3) | 04:30 UTC (`atomicdb-recascade.timer`), **stopped since 5-Oct-2026** | [`recascade`], off by default |
//! | `atomicdb_backlog tier-clear-wins`, `load-clear-wins`, `scan-shallow`, `load-deep-wins` (Q-10) | by hand | [`backlog`], hourly with `--maint-backlog`, off by default |
//! | (v2 only) the positions of the accepted provari proofs (jean, 23-Dec-2026) | every minute | [`proof_positions`], off with `AV2_PROOF_POSITIONS=0` |
//! | (v2 only) the losing side's own mate on the searches stored before the rule (jean, 20-Dec-2026) | once, by hand | [`own_mate`], `POST /admin/own-mate-pass` |
//! | (v2 only) the mate lengths of the positions the tables closed before the length tables (jean, 27-Dec-2026) | once, by hand | [`table_lengths`], `POST /admin/table-lengths` |
//! | (v2 only) the mates that the quick looks saw (jean, 29-Dec-2026) | always, `AV2_LOOK_MATES` a second | [`look_mates`] |
//! | (v2 only) the open positions of our own tables of endings (Max, 29-Dec-2026) | by hand | [`own_tables`], `POST /admin/own-tables` |
//! | (v2 only) the mate lengths of the positions provari proofs closed, where a shorter mate is known (seaside_cliff, 29-Dec-2026) | once, by hand | [`proof_lengths`], `POST /admin/proof-lengths` |
//!
//! Each job runs on its own thread, as each v1 job was its own process: the
//! expensive reading (checks, candidate scans, the mate prover) happens on
//! the store's lock-free reader, and only the writes go to the writer, as
//! [`MaintInput`]s of bounded size (`PipelineInput::Maint`).  Between two
//! inputs a job sleeps at least as long as the last one took, so maintenance
//! never holds the writer more than half the time, and no job starts an
//! input while a backup (`POST /admin/backup`, 03:30 UTC) is copying the
//! store.  A run never overlaps itself (v1's advisory lock and `flock`): the
//! next one is scheduled when it ends.
//!
//! What v2 does not port, because v2's single writer makes it provably
//! redundant (tests in `tests.rs`): the sweep's merge points of overlapping
//! ingests (feed 2), its closure check of those merge points, and its hold-off
//! of positions with an ingest in flight.  All three exist for READ COMMITTED
//! races between v1's five ingest writers (lost updates, write skew, a repair
//! racing an ingest); in v2 every input is applied after the previous one, on
//! what it committed.

pub mod backlog;
pub mod look_mates;
pub mod own_mate;
pub mod own_tables;
pub mod proof_lengths;
pub mod proof_positions;
pub mod reachable;
pub mod recascade;
pub mod recertify;
pub mod sweep;
pub mod table_lengths;
pub mod table_lines;
#[cfg(test)]
mod tests;

use crate::metrics::Counter;
use crate::pipeline::{Ms, PipelineRules};
use av2_facts::Fact;
use av2_model::{GraphRead, GraphWrite, Key, PosId};
use av2_rules::RulesError;
use av2_rules::ascent::{AscentEnv, AscentOpts, AscentPause, Climb, climb};
use av2_rules::effects::{Attribution, GuardReason, Recorder};
use av2_rules::proofs::ProofCalls;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ------------------------------------------------------------ writer inputs

/// What a maintenance job asks the writer to do.  Each input is bounded by
/// the job that builds it (a chunk of keys, a batch of ids, one position).
#[derive(Clone, Debug)]
pub enum MaintInput {
    /// One backed ascent (BKD-7.1 `backup_backed_evals(seeds, open_only,
    /// generation)`): a sweep repair, a sweep continuation of a cut ascent,
    /// a recascade chunk.
    Ascent { now: Ms, seeds: Vec<PosId>, open_only: bool, generation: u32 },
    /// An ascent from where it paused (or not begun yet), for about `slice`
    /// rows ([`Ctx::ascent`]).
    AscentSlice { now: Ms, at: Box<AscentPause>, open_only: bool, generation: u32, slice: u64 },
    /// `backfill_reachable`'s clearing: the ids among these whose mark is set
    /// lose it.
    ClearReachable { now: Ms, ids: Vec<PosId> },
    /// `backfill_reachable`'s marking: the ids among these not yet marked are
    /// marked; the output lists them (the mark is the visited set).
    MarkReachable { now: Ms, ids: Vec<PosId> },
    /// One `recertify_mates` verdict (CMD-2, `av2_closure::regrade`).
    Regrade { now: Ms, regrade: Box<av2_closure::regrade::MateRegrade> },
    /// `recertify_mates --revoke-unwitnessed`: `revoke_closure(key,
    /// reason='mate-witness-unrecoverable')` if the row is still as read.
    RevokeUnwitnessed { now: Ms, pos: PosId, snapshot: av2_closure::regrade::Snapshot },
    /// `recertify_mates._fleet_owned`: the positions with a debt solve task
    /// PENDING or LEASED.  Reads the queue; writes nothing.
    FleetOwned { now: Ms },
    /// A `DBEvent` of the job itself (the sweep's `BACKED_SWEEP` receipt).
    Record { now: Ms, kind: String, payload: Value },
    /// The one-off own-mate pass ([`own_mate`]): close `pos` on `line` with
    /// `close_by_own_line` and climb from it, if the rule is on and `pos` is
    /// still open with the stored showcase `analysis` the pass read.
    OwnMate { now: Ms, pos: PosId, child: PosId, line: Vec<String>, winner_white: bool, analysis: av2_model::BlobRef },
    /// Some positions of an accepted provari proof ([`proof_positions`]).
    ProofRows { now: Ms, part: proof_positions::Part },
    /// The mate lengths of positions the tables closed ([`table_lengths`]).
    TableLengths { now: Ms, rows: Vec<(PosId, u16)> },
    /// Open positions that our own tables decide ([`own_tables`]).
    OwnTables { now: Ms, rows: Vec<(PosId, av2_prepare::tb::PreparedTb)> },
    /// Positions with lines of their stored search that end in the tables
    /// ([`table_lines`]).
    TableLines { now: Ms, rows: Vec<table_lines::Row> },
    /// Positions with a mate that a quick look saw, proven ([`look_mates`]).
    LookMates { now: Ms, rows: Vec<look_mates::Proven> },
    /// Positions of provari proofs with a shorter mate below them, and
    /// whether they have all their moves unsaid ([`proof_lengths`]).
    ProofLengths { now: Ms, rows: Vec<(PosId, bool)> },
}

impl MaintInput {
    pub fn now(&self) -> Ms {
        match self {
            MaintInput::Ascent { now, .. }
            | MaintInput::AscentSlice { now, .. }
            | MaintInput::ClearReachable { now, .. }
            | MaintInput::MarkReachable { now, .. }
            | MaintInput::Regrade { now, .. }
            | MaintInput::RevokeUnwitnessed { now, .. }
            | MaintInput::FleetOwned { now }
            | MaintInput::Record { now, .. }
            | MaintInput::OwnMate { now, .. }
            | MaintInput::ProofRows { now, .. }
            | MaintInput::TableLengths { now, .. }
            | MaintInput::OwnTables { now, .. }
            | MaintInput::TableLines { now, .. }
            | MaintInput::LookMates { now, .. }
            | MaintInput::ProofLengths { now, .. } => *now,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum MaintOutput {
    Ascent {
        changed: u64,
        processed: u64,
        guard: Option<&'static str>,
    },
    /// An [`MaintInput::AscentSlice`] that has more to do.
    Paused(Box<AscentPause>),
    Cleared(u64),
    Marked(Vec<PosId>),
    Regraded(av2_closure::regrade::RegradeOutcome),
    /// The positions a revocation reopened (`None`: the row had changed).
    Revoked(Option<usize>),
    Fleet(Vec<u64>),
    Recorded,
    /// The own-mate pass closed the position (false: it changed meanwhile,
    /// or the rule is off).
    OwnMate(bool),
    ProofRows(av2_closure::proof_rows::RowsOut),
    /// How many positions got a new length.
    Lengths(u64),
    /// How many positions our own tables closed.
    OwnTables(u64),
    /// The positions that closed, and those where only a move did.
    TableLines {
        closed: u64,
        only_a_move: u64,
    },
    /// How many positions the quick looks' mates closed.
    LookMates(u64),
}

fn key_of(g: &dyn GraphRead) -> impl Fn(PosId) -> String + '_ {
    move |id: PosId| g.fen(id).map(|f| Key::of_canonical_fen(&f).to_hex()).unwrap_or_else(|| format!("id:{}", id.0))
}

fn opaque(kind: &str, data: &Value) -> Fact {
    Fact::Opaque(av2_facts::Opaque { kind: kind.into(), data: av2_facts::RawJson(data.to_string()) })
}

impl PipelineRules {
    /// The writer half of [`MaintInput`].
    pub(crate) fn maint_step(
        &mut self,
        g: &mut dyn GraphWrite,
        input: &MaintInput,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<MaintOutput, RulesError> {
        let n = g.len();
        match input {
            MaintInput::Ascent { .. } | MaintInput::AscentSlice { .. } => {
                let (now, at, open_only, generation, slice) = match input {
                    MaintInput::Ascent { now, seeds, open_only, generation } => {
                        let seeds: Vec<PosId> = seeds.iter().copied().filter(|p| p.0 < n).collect();
                        (now, AscentPause::start(&seeds), open_only, generation, u64::MAX)
                    }
                    MaintInput::AscentSlice { now, at, open_only, generation, slice } => {
                        (now, (**at).clone(), open_only, generation, *slice)
                    }
                    _ => unreachable!(),
                };
                let mut rec = Recorder::default();
                let (end, purchases) = {
                    let mut pc = ProofCalls::new(&mut rec);
                    let mut buyer = self.queue.quality_buyer(*now);
                    let r = {
                        let mut env = AscentEnv { cfg: &self.cfg, effects: &mut pc, tasks: &mut buyer, loops: &mut self.loops };
                        let opts = AscentOpts { max_plies: None, open_only: *open_only, generation: *generation };
                        climb(g, at, opts, &mut env, slice)?
                    };
                    calls.extend(pc.calls);
                    (r, buyer.finish_fact())
                };
                facts.extend(purchases);
                {
                    let key = key_of(g);
                    for c in &rec.closed {
                        facts.push(crate::projection::closure_fact(c, &key));
                    }
                    facts.extend(rec.events.iter().map(|e| e.to_fact(&key)));
                }
                self.closures(g, &rec, *now, facts);
                Ok(match end {
                    Climb::Done(r) => {
                        MaintOutput::Ascent { changed: r.changed, processed: r.processed, guard: r.guard.map(GuardReason::v1) }
                    }
                    Climb::Paused(p) => MaintOutput::Paused(p),
                })
            }
            MaintInput::ClearReachable { ids, .. } => {
                let mut cleared = 0;
                for &id in ids.iter().filter(|p| p.0 < n) {
                    let mut c = g.core(id);
                    if c.flag(av2_model::record::F_REACHABLE) {
                        c.set_flag(av2_model::record::F_REACHABLE, false);
                        g.put_core(id, c)?;
                        cleared += 1;
                    }
                }
                Ok(MaintOutput::Cleared(cleared))
            }
            MaintInput::MarkReachable { ids, .. } => {
                let mut marked = Vec::new();
                for &id in ids.iter().filter(|p| p.0 < n) {
                    let mut c = g.core(id);
                    if !c.flag(av2_model::record::F_REACHABLE) {
                        c.set_flag(av2_model::record::F_REACHABLE, true);
                        g.put_core(id, c)?;
                        marked.push(id);
                    }
                }
                Ok(MaintOutput::Marked(marked))
            }
            MaintInput::Regrade { now, regrade } => {
                if regrade.pos.0 >= n {
                    return Err(RulesError::Rejected(format!("no position {}", regrade.pos)));
                }
                let mut out = av2_closure::Out::default();
                let o = self.with_door(g, *now, facts, calls, &mut out, |g, env, out| {
                    av2_closure::regrade::apply_mate_regrade(g, env, out, regrade)
                })?;
                Ok(MaintOutput::Regraded(o))
            }
            MaintInput::RevokeUnwitnessed { now, pos, snapshot } => {
                if pos.0 >= n {
                    return Err(RulesError::Rejected(format!("no position {pos}")));
                }
                // The compare-and-swap of the command: only the row it read.
                if av2_closure::regrade::Snapshot::of(&*g, *pos) != *snapshot {
                    return Ok(MaintOutput::Revoked(None));
                }
                let mut out = av2_closure::Out::default();
                let rep = self.with_door(g, *now, facts, calls, &mut out, |g, env, out| {
                    av2_closure::revoke::revoke_closure(g, env, out, *pos, "mate-witness-unrecoverable", true, false)
                })?;
                Ok(MaintOutput::Revoked(Some(rep.revoked.len())))
            }
            MaintInput::FleetOwned { .. } => {
                use av2_queue::{SolveState, consts::ARM_DEBT};
                let mut v: Vec<u64> = self
                    .queue
                    .solves()
                    .filter(|s| s.arm == ARM_DEBT && matches!(s.state, SolveState::Pending | SolveState::Leased))
                    .map(|s| s.pos)
                    .collect();
                v.sort_unstable();
                v.dedup();
                Ok(MaintOutput::Fleet(v))
            }
            MaintInput::Record { kind, payload, .. } => {
                facts.push(opaque(kind, payload));
                Ok(MaintOutput::Recorded)
            }
            MaintInput::OwnMate { now, pos, child, line, winner_white, analysis } => {
                if pos.0 >= n || child.0 >= n {
                    return Err(RulesError::Rejected(format!("no position {pos} or {child}")));
                }
                // The compare-and-swap: only the row the pass read.
                if !self.own_mate || !g.core(*pos).is_open() || g.ext(*pos).unwrap_or_default().analysis != *analysis {
                    return Ok(MaintOutput::OwnMate(false));
                }
                let mut out = av2_closure::Out::default();
                let (pos, child, ww) = (*pos, *child, *winner_white);
                let closed = self.with_door(g, *now, facts, calls, &mut out, |g, env, out| {
                    let closed = av2_closure::mate::close_by_own_line(g, env, out, pos, child, line, ww)?;
                    if closed {
                        av2_rules::climb::climb(g, &[pos], &[pos], env)?;
                    }
                    Ok(closed)
                })?;
                Ok(MaintOutput::OwnMate(closed))
            }
            MaintInput::ProofRows { now, part: p } => {
                static SOLVE: Attribution = Attribution { source: av2_rules::effects::ClosureSource::Solve, provenance: None };
                let mut out = av2_closure::Out::default();
                let known = |j: u32| p.known.binary_search_by_key(&j, |k| k.0).ok().map(|i| p.known[i].1);
                let extra = [("proof_blob".to_string(), Value::from(p.proof.0))];
                let o = self.with_door(g, *now, facts, calls, &mut out, |g, env, _| {
                    env.attribution = &SOLVE;
                    av2_closure::proof_rows::write_rows(g, env, p.win, &p.rows.0, p.from, p.to, &known, &extra, p.climbs, p.root_margin)
                })?;
                Ok(MaintOutput::ProofRows(o))
            }
            MaintInput::TableLengths { now, rows } => {
                let rows: Vec<(PosId, u16)> = rows.iter().copied().filter(|r| r.0.0 < n).collect();
                let mut out = av2_closure::Out::default();
                let k = self.with_door(g, *now, facts, calls, &mut out, |g, env, _| av2_closure::tb::write_lengths(g, env, &rows))?;
                Ok(MaintOutput::Lengths(k))
            }
            MaintInput::ProofLengths { now, rows } => {
                let rows: Vec<(PosId, bool)> = rows.iter().copied().filter(|r| r.0.0 < n).collect();
                let mut out = av2_closure::Out::default();
                let k = self.with_door(g, *now, facts, calls, &mut out, |g, env, _| av2_closure::provari::shorten(g, env, &rows))?;
                Ok(MaintOutput::Lengths(k))
            }
            MaintInput::OwnTables { now, rows } => {
                let mut out = av2_closure::Out::default();
                let k = self.with_door(g, *now, facts, calls, &mut out, |g, env, out| {
                    let mut k = 0;
                    for (pos, p) in rows.iter().filter(|r| r.0.0 < n) {
                        k += u64::from(av2_closure::tb::apply_prepared_tb(g, env, out, *pos, p)?.is_some());
                    }
                    Ok(k)
                })?;
                Ok(MaintOutput::OwnTables(k))
            }
            MaintInput::TableLines { now, rows } => {
                let mut out = av2_closure::Out::default();
                let tables = self.tables.clone();
                let (closed, only_a_move) = self.with_door(g, *now, facts, calls, &mut out, |g, env, out| {
                    let (mut closed, mut only) = (0, 0);
                    for r in rows.iter().filter(|r| r.pos.0 < n) {
                        // The compare-and-swap: only the row the pass read.
                        if !g.core(r.pos).is_open() || g.ext(r.pos).unwrap_or_default().analysis != r.analysis {
                            continue;
                        }
                        let mut keys = Vec::new();
                        for (child, line) in &r.lines {
                            let o = av2_closure::mate::apply_prepared_line(g, env, out, r.pos, *child, line, true, tables.as_deref())?;
                            keys.extend(o.closed_keys);
                        }
                        if !keys.is_empty() {
                            av2_rules::climb::climb(g, &keys, &keys, env)?;
                        }
                        if g.core(r.pos).is_open() { only += 1 } else { closed += 1 }
                    }
                    Ok((closed, only))
                })?;
                Ok(MaintOutput::TableLines { closed, only_a_move })
            }
            MaintInput::LookMates { now, rows } => {
                let mut out = av2_closure::Out::default();
                let k = self.with_door(g, *now, facts, calls, &mut out, |g, env, _| {
                    let mut closed = Vec::new();
                    for p in rows.iter().filter(|p| p.pos.0 < n) {
                        if av2_closure::mate::close_by_proven_line(g, env, p.pos, &p.line, p.winner_white, p.worst_run)? {
                            closed.push(p.pos);
                        }
                    }
                    if !closed.is_empty() {
                        av2_rules::climb::climb(g, &closed, &closed, env)?;
                    }
                    Ok(closed.len() as u64)
                })?;
                Ok(MaintOutput::LookMates(k))
            }
        }
    }

    /// A closure door run as the commands run it (no ingest context: source
    /// `NONE`, no provenance), with its events, intents, closures and proof
    /// calls handled as for a solver result (`pipeline::solve`).
    fn with_door<T>(
        &mut self,
        g: &mut dyn GraphWrite,
        now: Ms,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
        out: &mut av2_closure::Out,
        door: impl FnOnce(&mut dyn GraphWrite, &mut av2_rules::climb::ClimbEnv, &mut av2_closure::Out) -> av2_closure::Result<T>,
    ) -> Result<T, RulesError> {
        let attribution = Attribution::default();
        let mut rec = Recorder::default();
        let r = {
            let mut pc = ProofCalls::new(&mut rec);
            let mut buyer = self.queue.quality_buyer(now);
            let mut z = av2_prepare::FsfZeroing;
            let r = {
                let mut env = av2_rules::climb::ClimbEnv {
                    cfg: &self.cfg,
                    effects: &mut pc,
                    zeroing: &mut z,
                    tasks: &mut buyer,
                    loops: &mut self.loops,
                    attribution: &attribution,
                };
                door(g, &mut env, out).map_err(|e| match e {
                    av2_closure::DoorError::Graph(g) => RulesError::Graph(g),
                    other => RulesError::Rejected(other.to_string()),
                })?
            };
            calls.extend(pc.calls);
            facts.extend(buyer.finish_fact());
            r
        };
        self.apply_intents(g, out, None, now, facts);
        {
            let key = key_of(g);
            for c in &rec.closed {
                facts.push(crate::projection::closure_fact(c, &key));
            }
            for e in &out.events {
                facts.push(opaque(e.kind, &e.payload));
            }
            facts.extend(rec.events.iter().map(|e| e.to_fact(&key)));
        }
        self.closures(g, &rec, now, facts);
        Ok(r)
    }
}

// ------------------------------------------------------------ the host

/// A logged `DBEvent` (the projection's `db_event` row).
#[derive(Clone, Debug, PartialEq)]
pub struct LoggedEvent {
    pub id: i64,
    /// Milliseconds since the epoch.
    pub ts: i64,
    pub payload: Value,
}

/// The event log the jobs read their history from, as v1 reads `DBEvent`:
/// the sweep's last receipt and the guard frontiers since, the mate
/// recertifications of a key.
pub trait EventLog: Send + Sync {
    /// The newest event of `kind` whose payload has `field`.
    fn last_with(&self, kind: &str, field: &str) -> Result<Option<LoggedEvent>, String>;
    /// Events of `kind` with `id > after` (all when `None`) and `from_ts <=
    /// ts <= until_ts`, in id order.
    fn since(&self, kind: &str, after: Option<i64>, from_ts: i64, until_ts: i64) -> Result<Vec<LoggedEvent>, String>;
    /// The time of event `id`, if it exists.
    fn ts_of(&self, id: i64) -> Result<Option<i64>, String>;
    /// Payloads of the events of `kind` about `key`.
    fn payloads_for_key(&self, kind: &str, key: &str) -> Result<Vec<Value>, String>;
}

/// The relational projection's `db_event` table (`--meta FILE`): v1's
/// events imported at the cut-over and every event v2 logged since.
pub struct MetaLog(pub Arc<av2_projection::MetaReader>);

fn row_event(r: &av2_projection::rusqlite::Row<'_>) -> av2_projection::rusqlite::Result<LoggedEvent> {
    let text: String = r.get(2)?;
    Ok(LoggedEvent { id: r.get(0)?, ts: r.get(1)?, payload: serde_json::from_str(&text).unwrap_or(Value::Null) })
}

impl EventLog for MetaLog {
    fn last_with(&self, kind: &str, field: &str) -> Result<Option<LoggedEvent>, String> {
        let path = format!("$.{field}");
        self.0
            .with(|c| {
                let mut st = c.prepare_cached(
                    "SELECT id, ts, payload FROM db_event WHERE kind = ?1 AND json_extract(payload, ?2) IS NOT NULL ORDER BY ts DESC, id DESC LIMIT 1",
                )?;
                let mut rows = st.query_map(av2_projection::rusqlite::params![kind, path], row_event)?;
                rows.next().transpose()
            })
            .map_err(|e| e.to_string())
    }

    fn since(&self, kind: &str, after: Option<i64>, from_ts: i64, until_ts: i64) -> Result<Vec<LoggedEvent>, String> {
        self.0
            .with(|c| {
                let mut st = c.prepare_cached(
                    "SELECT id, ts, payload FROM db_event WHERE kind = ?1 AND ts >= ?2 AND ts <= ?3 AND id > ?4 ORDER BY id",
                )?;
                let rows =
                    st.query_map(av2_projection::rusqlite::params![kind, from_ts, until_ts, after.unwrap_or(i64::MIN)], row_event)?;
                rows.collect::<Result<Vec<_>, _>>()
            })
            .map_err(|e| e.to_string())
    }

    fn ts_of(&self, id: i64) -> Result<Option<i64>, String> {
        self.0
            .with(|c| {
                let mut st = c.prepare_cached("SELECT ts FROM db_event WHERE id = ?1")?;
                let mut rows = st.query_map([id], |r| r.get::<_, i64>(0))?;
                rows.next().transpose()
            })
            .map_err(|e| e.to_string())
    }

    fn payloads_for_key(&self, kind: &str, key: &str) -> Result<Vec<Value>, String> {
        self.0
            .with(|c| {
                let mut st = c.prepare_cached("SELECT payload FROM db_event WHERE key = ?1 AND kind = ?2")?;
                let rows = st.query_map(av2_projection::rusqlite::params![key, kind], |r| r.get::<_, String>(0))?;
                let texts = rows.collect::<Result<Vec<_>, _>>()?;
                Ok(texts.iter().map(|t| serde_json::from_str(t).unwrap_or(Value::Null)).collect())
            })
            .map_err(|e| e.to_string())
    }
}

/// What a job runs against: the store's reader, the writer, the event log
/// and the clock.  The service is one host ([`ServiceHost`]); tests use an
/// in-memory one.
pub trait Host: Send + Sync {
    /// `f` on the committed graph.
    fn read(&self, f: &mut dyn FnMut(&dyn GraphRead));
    /// One input through the writer, durable when it returns.
    fn submit(&self, input: MaintInput) -> Result<MaintOutput, String>;
    /// One queue input through the writer (the backlog refill), durable
    /// when it returns.
    fn submit_queue(&self, _input: av2_queue::Input) -> Result<av2_queue::Output, String> {
        Err("this host has no queue".into())
    }
    /// A backup is copying the store: start no input.
    fn backup_running(&self) -> bool {
        false
    }
    fn log(&self) -> Option<&dyn EventLog> {
        None
    }
    fn now_ms(&self) -> i64;
    /// Sleep `d` unless asked to stop; false when stopping.
    fn sleep(&self, d: Duration, stop: &AtomicBool) -> bool;
}

/// `f` on the committed graph, returning its value.
///
/// The store's reader is a seqlock: it runs the closure again when a batch
/// was applied meanwhile, so `f` must be re-runnable (the last run's value
/// is the consistent one) and short: a long read under a busy writer would
/// be retried for ever.  Whole-table work goes through [`scan`].
pub fn read<R>(host: &dyn Host, mut f: impl FnMut(&dyn GraphRead) -> R) -> R {
    let mut out = None;
    host.read(&mut |g| out = Some(f(g)));
    out.expect("Host::read calls its closure")
}

/// Ids read per look at the store by [`scan`] (a few milliseconds).
pub const SCAN_WINDOW: u64 = 1 << 16;

/// `f` on every id of `[start, stop)` (clipped to the store), in windows of
/// [`SCAN_WINDOW`] ids, each window one short read; the `Some` values in id
/// order.
pub fn scan<T>(host: &dyn Host, start: u64, stop: u64, mut f: impl FnMut(&dyn GraphRead, PosId) -> Option<T>) -> Vec<T> {
    let mut out = Vec::new();
    let mut lo = start;
    loop {
        let n = read(host, |g| g.len());
        let hi = stop.min(n).min(lo.saturating_add(SCAN_WINDOW));
        if lo >= hi {
            return out;
        }
        out.extend(read(host, |g| (lo..hi.min(g.len())).filter_map(|i| f(g, PosId(i))).collect::<Vec<T>>()));
        lo = hi;
    }
}

pub fn wall_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Sleep in short steps so that a stop is seen within a second.
pub fn sleep_unless_stopped(d: Duration, stop: &AtomicBool) -> bool {
    let end = Instant::now() + d;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= end {
            return true;
        }
        std::thread::sleep((end - now).min(Duration::from_secs(1)));
    }
    false
}

type Svc = crate::Service<crate::pipeline::PipelineInput, crate::pipeline::PipelineOutput>;

/// The running service as a host.
pub struct ServiceHost {
    svc: std::sync::Weak<Svc>,
    reader: av2_store::Reader,
    log: Option<MetaLog>,
}

impl ServiceHost {
    pub fn new(svc: &Arc<Svc>, meta: Option<Arc<av2_projection::MetaReader>>) -> ServiceHost {
        ServiceHost { svc: Arc::downgrade(svc), reader: svc.reader(), log: meta.map(MetaLog) }
    }
}

impl Host for ServiceHost {
    fn read(&self, f: &mut dyn FnMut(&dyn GraphRead)) {
        self.reader.read(|v| f(v));
    }
    fn submit(&self, input: MaintInput) -> Result<MaintOutput, String> {
        let svc = self.svc.upgrade().ok_or("service stopped")?;
        match svc.submit_wait(crate::pipeline::PipelineInput::Maint(Box::new(input)))?.output {
            crate::pipeline::PipelineOutput::Maint(o) => Ok(o),
            other => Err(format!("unexpected output {other:?}")),
        }
    }
    fn submit_queue(&self, input: av2_queue::Input) -> Result<av2_queue::Output, String> {
        let svc = self.svc.upgrade().ok_or("service stopped")?;
        match svc.submit_wait(crate::pipeline::PipelineInput::Queue(Box::new(input)))?.output {
            crate::pipeline::PipelineOutput::Queue(o) => Ok(o),
            other => Err(format!("unexpected output {other:?}")),
        }
    }
    fn backup_running(&self) -> bool {
        self.svc.upgrade().is_some_and(|s| s.backup_running())
    }
    fn log(&self) -> Option<&dyn EventLog> {
        self.log.as_ref().map(|l| l as &dyn EventLog)
    }
    fn now_ms(&self) -> i64 {
        wall_ms()
    }
    fn sleep(&self, d: Duration, stop: &AtomicBool) -> bool {
        sleep_unless_stopped(d, stop)
    }
}

// ------------------------------------------------------------ pacing

/// Rows one writer input of a maintenance ascent decides, about: it stops
/// between two levels.  Up to 50,000 in one input held the writer for 9 to
/// 24 s (27-Dec-2026).
pub const ASCENT_SLICE: u64 = if cfg!(test) { 1 } else { 4_000 };

/// What every job shares while it runs: the stop flag, the pacing of its
/// writer inputs and its counters.
pub struct Ctx<'a> {
    pub host: &'a dyn Host,
    pub stop: &'a AtomicBool,
    pub metrics: &'a JobMetrics,
}

impl Ctx<'_> {
    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// One writer input, off the hot path: wait while a backup copies the
    /// store, submit, then rest at least as long as the input took (the
    /// writer spends at most half its time on maintenance).
    pub fn submit(&self, input: MaintInput) -> Result<MaintOutput, String> {
        self.paced(|| self.host.submit(input))
    }

    /// One backed ascent in writer inputs of about [`ASCENT_SLICE`] rows, so
    /// that the writer serves the rest of the site between two of them; the
    /// rows changed and the guard that cut it.  Asked to stop, it writes what
    /// is left in one input.  An error comes with the positions still to
    /// decide.
    pub fn ascent(&self, seeds: Vec<PosId>, open_only: bool, generation: u32) -> Result<(u64, Option<&'static str>), (Vec<PosId>, String)> {
        let mut at = Box::new(AscentPause::start(&seeds));
        loop {
            let rest = at.frontier().to_vec();
            let slice = if self.stopping() { u64::MAX } else { ASCENT_SLICE };
            match self.submit(MaintInput::AscentSlice { now: self.host.now_ms(), at, open_only, generation, slice }) {
                Ok(MaintOutput::Ascent { changed, guard, .. }) => return Ok((changed, guard)),
                Ok(MaintOutput::Paused(p)) => at = p,
                Ok(other) => return Err((rest, format!("unexpected output {other:?}"))),
                Err(e) => return Err((rest, e)),
            }
        }
    }

    /// [`submit`](Self::submit) for a queue input (the backlog refill).
    pub fn submit_queue(&self, input: av2_queue::Input) -> Result<av2_queue::Output, String> {
        self.paced(|| self.host.submit_queue(input))
    }

    fn paced<T>(&self, send: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        while self.host.backup_running() {
            if !self.host.sleep(Duration::from_secs(5), self.stop) {
                return Err("stopping".into());
            }
        }
        if self.stopping() {
            return Err("stopping".into());
        }
        let t = Instant::now();
        let r = send();
        let took = t.elapsed();
        self.metrics.inputs.inc(1);
        self.metrics.writer_us.inc(took.as_micros() as u64);
        self.host.sleep(took.max(Duration::from_millis(1)), self.stop);
        r
    }
}

// ------------------------------------------------------------ schedule

/// When a job runs (systemd timers and cron lines of v1, UTC).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cadence {
    /// `OnBootSec=first`, `OnUnitActiveSec=every` (from the previous start).
    Every { first: Duration, every: Duration },
    /// `OnCalendar=*-*-* HH:MM:00 UTC` / `MM HH * * *`.
    Daily { hour: u32, minute: u32 },
}

impl Cadence {
    /// Parse `HH:MM`.
    pub fn daily(at: &str) -> Option<Cadence> {
        let (h, m) = at.split_once(':')?;
        let (hour, minute) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
        (hour < 24 && minute < 60).then_some(Cadence::Daily { hour, minute })
    }

    /// Milliseconds from `now_ms` to the next start.  `last_start`: when the
    /// previous run started (`None` before the first one).
    pub fn wait_ms(&self, now_ms: i64, started_ms: i64, last_start: Option<i64>) -> i64 {
        match *self {
            Cadence::Every { first, every } => {
                let due = match last_start {
                    None => started_ms + first.as_millis() as i64,
                    Some(t) => t + every.as_millis() as i64,
                };
                (due - now_ms).max(0)
            }
            Cadence::Daily { hour, minute } => {
                const DAY: i64 = 86_400_000;
                let target = (hour as i64 * 3600 + minute as i64 * 60) * 1000;
                let mut wait = (target - now_ms.rem_euclid(DAY)).rem_euclid(DAY);
                // A run that started this very minute (or a clock step back)
                // does not run twice.
                if wait == 0 && last_start.is_some_and(|t| now_ms - t < 60_000) {
                    wait = DAY;
                }
                wait
            }
        }
    }
}

// ------------------------------------------------------------ metrics

/// Per-job counters for `/metrics` (`av2_maint_*{job="..."}`).
#[derive(Default)]
pub struct JobMetrics {
    pub runs: Counter,
    pub failures: Counter,
    /// Writer inputs sent and the time the writer spent on them.
    pub inputs: Counter,
    pub writer_us: Counter,
    /// Rows the job wrote (backed rows, marks, proofs graded or revoked).
    pub written: Counter,
    /// Positions the job looked at.
    pub checked: Counter,
    pub running: AtomicBool,
    pub last_start_ms: AtomicU64,
    pub last_seconds_ms: AtomicU64,
    /// The last run's one-line summary (logged and on `/status`).
    pub last_summary: Mutex<String>,
}

/// A job's body: one run, its one-line summary or why it failed.
type RunFn = Box<dyn FnMut(&Ctx) -> Result<String, String> + Send>;

/// One metric family of the jobs: name, type, help, value.
type Family = (&'static str, &'static str, &'static str, fn(&JobMetrics) -> f64);

/// The jobs' threads and their metrics handles.
pub type Spawned = (Vec<std::thread::JoinHandle<()>>, Vec<(&'static str, Arc<JobMetrics>)>);

pub struct Job {
    pub name: &'static str,
    pub cadence: Cadence,
    pub metrics: Arc<JobMetrics>,
    run: RunFn,
}

impl Job {
    pub fn new(name: &'static str, cadence: Cadence, run: impl FnMut(&Ctx) -> Result<String, String> + Send + 'static) -> Job {
        Job { name, cadence, metrics: Arc::new(JobMetrics::default()), run: Box::new(run) }
    }

    /// One run now (the scheduler's body; tests call it directly).
    pub fn run_once(&mut self, host: &dyn Host, stop: &AtomicBool) -> Result<String, String> {
        let m = self.metrics.clone();
        m.running.store(true, Ordering::Relaxed);
        m.last_start_ms.store(host.now_ms().max(0) as u64, Ordering::Relaxed);
        let t = Instant::now();
        let r = (self.run)(&Ctx { host, stop, metrics: &m });
        m.last_seconds_ms.store(t.elapsed().as_millis() as u64, Ordering::Relaxed);
        m.running.store(false, Ordering::Relaxed);
        m.runs.inc(1);
        match &r {
            Ok(s) => *m.last_summary.lock().unwrap() = s.clone(),
            Err(e) => {
                m.failures.inc(1);
                *m.last_summary.lock().unwrap() = format!("failed: {e}");
            }
        }
        r
    }
}

/// The Prometheus text of the jobs.
pub fn metrics_text(jobs: &[(&'static str, Arc<JobMetrics>)]) -> String {
    let mut s = String::new();
    let fams: [Family; 9] = [
        ("av2_maint_runs_total", "counter", "Maintenance runs finished", |m| m.runs.get() as f64),
        ("av2_maint_failures_total", "counter", "Maintenance runs that failed", |m| m.failures.get() as f64),
        ("av2_maint_inputs_total", "counter", "Writer inputs sent by maintenance", |m| m.inputs.get() as f64),
        ("av2_maint_writer_seconds_total", "counter", "Writer time spent on maintenance inputs", |m| m.writer_us.get() as f64 / 1e6),
        ("av2_maint_written_total", "counter", "Rows maintenance wrote", |m| m.written.get() as f64),
        ("av2_maint_checked_total", "counter", "Positions maintenance looked at", |m| m.checked.get() as f64),
        ("av2_maint_running", "gauge", "1 while the job runs", |m| m.running.load(Ordering::Relaxed) as u8 as f64),
        ("av2_maint_last_start_seconds", "gauge", "Start of the last run (unix time)", |m| {
            m.last_start_ms.load(Ordering::Relaxed) as f64 / 1e3
        }),
        ("av2_maint_last_duration_seconds", "gauge", "Duration of the last run", |m| {
            m.last_seconds_ms.load(Ordering::Relaxed) as f64 / 1e3
        }),
    ];
    for (name, kind, help, f) in fams {
        s.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
        for (job, m) in jobs {
            s.push_str(&format!("{name}{{job=\"{job}\"}} {}\n", f(m)));
        }
    }
    s
}

/// Run every job on its own thread, on its cadence, until `stop`, without
/// a run record (no catch-up after a restart).  See [`spawn_with`].
pub fn spawn(host: Arc<dyn Host>, jobs: Vec<Job>, stop: Arc<AtomicBool>) -> std::io::Result<Spawned> {
    spawn_with(host, jobs, stop, Arc::new(RunLog::memory()))
}

/// How long after the start a missed daily slot is caught up (the proof
/// tables rebuild and the projection catches up first).
pub const CATCH_UP_DELAY: Duration = Duration::from_secs(300);

/// When each job last started and last finished a run, kept across
/// restarts (`maint-runs.json` next to the store) so that a daily slot the
/// process missed, or a daily run a restart cut short, is caught up once
/// after the next start: systemd's `Persistent=true`, which v1's nightly
/// timers had.
pub struct RunLog {
    path: Option<std::path::PathBuf>,
    runs: Mutex<std::collections::BTreeMap<String, JobRuns>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct JobRuns {
    /// Start of the last run (ms).
    pub started_ms: i64,
    /// Start of the last run that finished (ms; 0 = none).
    pub finished_ms: i64,
    /// The daily slot (ms) whose catch-up run has already been started
    /// (0 = none).  A slot is caught up at most once: a catch-up that the
    /// next restart cuts short is not started again after every later
    /// restart (7-Dec-2026: an 8-hour recertification restarted with each
    /// of the day's deploys, slowing landings each time).  Missing in
    /// records written before the field existed: 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub caught_up_ms: i64,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

impl RunLog {
    pub fn memory() -> RunLog {
        RunLog { path: None, runs: Mutex::new(Default::default()) }
    }

    /// The record in `path` (an unreadable or missing file is an empty one).
    pub fn open(path: std::path::PathBuf) -> RunLog {
        let runs = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        RunLog { path: Some(path), runs: Mutex::new(runs) }
    }

    pub fn get(&self, job: &str) -> Option<JobRuns> {
        self.runs.lock().unwrap().get(job).copied()
    }

    fn update(&self, job: &str, f: impl FnOnce(&mut JobRuns)) {
        let mut runs = self.runs.lock().unwrap();
        f(runs.entry(job.to_string()).or_default());
        if let Some(path) = &self.path {
            let tmp = path.with_extension("json.tmp");
            let ok = serde_json::to_vec_pretty(&*runs)
                .ok()
                .and_then(|b| std::fs::write(&tmp, b).ok())
                .and_then(|_| std::fs::rename(&tmp, path).ok());
            if ok.is_none() {
                eprintln!("av2-server: maintenance: could not write {}", path.display());
            }
        }
    }

    pub fn started(&self, job: &str, at: i64) {
        self.update(job, |r| r.started_ms = at);
    }

    pub fn finished(&self, job: &str, started: i64) {
        self.update(job, |r| r.finished_ms = started);
    }

    /// The catch-up of the daily slot `slot` has been started.
    pub fn caught_up(&self, job: &str, slot: i64) {
        self.update(job, |r| r.caught_up_ms = slot);
    }
}

impl Cadence {
    /// The most recent daily slot at or before `now_ms` (None: not daily).
    pub fn last_slot(&self, now_ms: i64) -> Option<i64> {
        let Cadence::Daily { hour, minute } = *self else { return None };
        const DAY: i64 = 86_400_000;
        let target = (hour as i64 * 3600 + minute as i64 * 60) * 1000;
        let today = now_ms - now_ms.rem_euclid(DAY) + target;
        Some(if today <= now_ms { today } else { today - DAY })
    }

    /// A daily slot was missed: the job has run before (it has a record),
    /// no run that started at or after the most recent slot finished, and
    /// that slot has not been caught up yet.  A run a restart cut short
    /// counts as missed, once: a catch-up is never started twice for the
    /// same slot.  Interval jobs never owe a run (v1's `OnUnitActiveSec`
    /// timers had no `Persistent=`).
    pub fn missed(&self, now_ms: i64, runs: Option<JobRuns>) -> bool {
        let Some(slot) = self.last_slot(now_ms) else { return false };
        let Some(r) = runs else { return false };
        r.finished_ms < slot && r.caught_up_ms < slot
    }
}

/// [`spawn`] with a run record: each job on its own thread (no job waits
/// for another: a sweep that runs back to back never delays a daily job),
/// on its cadence, plus one catch-up run [`CATCH_UP_DELAY`] after the start
/// for a daily slot that was missed.
pub fn spawn_with(host: Arc<dyn Host>, jobs: Vec<Job>, stop: Arc<AtomicBool>, record: Arc<RunLog>) -> std::io::Result<Spawned> {
    let mut handles = Vec::new();
    let mut metrics = Vec::new();
    let started = host.now_ms();
    for mut job in jobs {
        metrics.push((job.name, job.metrics.clone()));
        let (host, stop, record) = (host.clone(), stop.clone(), record.clone());
        handles.push(std::thread::Builder::new().name(format!("av2-maint-{}", job.name)).spawn(move || {
            let mut last: Option<i64> = None;
            let mut catch_up = job.cadence.missed(started, record.get(job.name));
            loop {
                let wait = if catch_up {
                    (started + CATCH_UP_DELAY.as_millis() as i64 - host.now_ms()).max(0)
                } else {
                    job.cadence.wait_ms(host.now_ms(), started, last)
                };
                if !host.sleep(Duration::from_millis(wait as u64), &stop) {
                    return;
                }
                let at = host.now_ms();
                last = Some(at);
                if catch_up && let Some(slot) = job.cadence.last_slot(started) {
                    record.caught_up(job.name, slot);
                }
                record.started(job.name, at);
                eprintln!(
                    "av2-server: maintenance {}: started{}",
                    job.name,
                    if catch_up { " (catch-up of a missed daily slot)" } else { "" }
                );
                catch_up = false;
                match job.run_once(&*host, &stop) {
                    Ok(s) => {
                        record.finished(job.name, at);
                        eprintln!("av2-server: maintenance {}: {s}", job.name)
                    }
                    Err(e) => eprintln!("av2-server: maintenance {} failed: {e}", job.name),
                }
            }
        })?);
    }
    Ok((handles, metrics))
}

// ------------------------------------------------------------ helpers

/// The v1 key of a position (hex), as the events carry it.
pub fn hex_of(g: &dyn GraphRead, id: PosId) -> String {
    key_of(g)(id)
}

/// A v1 key (hex) back to the position, if the store has it.
pub fn id_of(g: &dyn GraphRead, hex: &str) -> Option<PosId> {
    let key = Key::from_hex(hex).ok()?;
    g.lookup(&key.fingerprint())
}

pub fn chunks<T: Clone>(items: &[T], size: usize) -> Vec<Vec<T>> {
    items.chunks(size.max(1)).map(|c| c.to_vec()).collect()
}
