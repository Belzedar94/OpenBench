//! v1's hourly capture, measured beside the writer: `capture_atomicdb_progress`
//! (systemd `openbench-atomicdb-progress.timer`, `*:03:00`) with its
//! `roots.capture` half, and the root extremes v1's PostgreSQL trigger keeps
//! (`atomicdb_root_extremes`, migrations 0050-0052).
//!
//! The measurer reads the committed graph in short slices (`Reader::read`,
//! never the writer's batch), the projection (`meta.sqlite`) and the proof
//! tables, and hands what it measured to the writer as people-door `Meta`
//! ops (`docs/projection.md` section 2): `progress`, `main_line`,
//! `watch_key`, `root_extreme`, `root_record`.  Values are v1's, column for
//! column.
//!
//! Two differences from v1, both about time, not values:
//!
//! - The extremes.  v1's trigger sees every change of a watched position;
//!   the measurer folds the current values in every [`EXTREMES_EVERY`]
//!   (v1's own `fold_extremes`, the path for a database without the
//!   trigger): a value that came and went between two looks is not seen,
//!   and a change is stamped with the look that saw it.
//! - The watch list.  v1 watches a position the moment its community name
//!   is approved (`watch_approved`) and the hourly capture adds anything
//!   missed (`sync_watched_keys`); here every look runs `sync_watched_keys`.
//!
//! It runs only where nothing else writes these rows: after the cut-over
//! (`--measure`), not while the v1 follower mirrors v1's own rows.

use crate::people::{PeopleInput, PeopleOutput, SharedPeople};
use av2_facts::meta::{MetaOp, Row};
use av2_model::{Closure, Core, Edge, GraphRead, Key, PosId, Proof, Status};
use av2_projection::query::{CLOSURE_SOURCES, Extreme, MetaReader, TaskTotals};
use av2_proof::graph::{Node, ProofGraph, ValueInfo};
use av2_proof::{SharedProofs, frontier};
use av2_store::Reader;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub type Ms = i64;

pub const HOUR_MS: Ms = 3_600_000;
/// The timer's `OnCalendar=*-*-* *:03:00`: the capture of an hour starts
/// three minutes into it.
pub const CAPTURE_OFFSET_MS: Ms = 3 * 60_000;
/// `capture_atomicdb_progress.FULL_BREAKDOWN_EVERY`.
pub const FULL_BREAKDOWN_EVERY_MS: Ms = 24 * HOUR_MS;
/// How often the extremes and the watch list are looked at.
pub const EXTREMES_EVERY: Duration = Duration::from_secs(10);
/// A failed capture is tried again after this (the unit's `RestartSec=15s`,
/// rounded up to a look).
pub const RETRY_AFTER_MS: Ms = 60_000;
/// Positions per read of the census: short, so that a read is not retried
/// for ever behind the writer's commits (`Reader::read` is a seqlock).
pub const CENSUS_SLICE: u64 = 1 << 16;
/// `ingest.DN_REPAIR_FLOOR`.
pub const DN_REPAIR_FLOOR: u64 = av2_queue::consts::DN_REPAIR_FLOOR;
/// `capture_atomicdb_progress.BREAKDOWN_FIELDS`: NULL in the rows that do
/// not measure the full breakdown.
pub const BREAKDOWN_FIELDS: [&str; 11] = [
    "positions_expanded",
    "closure_terminal",
    "closure_tb",
    "closure_mate_pv",
    "closure_minimax",
    "closure_unclassified",
    "trust_verified",
    "trust_andor",
    "trust_engine",
    "trust_disputed",
    "trust_unclassified",
];

/// `utc_hour`: the start of the UTC hour of `ms`.
pub fn utc_hour(ms: Ms) -> Ms {
    ms - ms.rem_euclid(HOUR_MS)
}

pub fn now_ms() -> Ms {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as Ms).unwrap_or(0)
}

// ------------------------------------------------------------- positions

/// The `Position` aggregate of the capture: `_status_counts` (total and
/// unknown) and, measured with `full`, `_full_position_counts`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub total: u64,
    pub unknown: u64,
    pub expanded: u64,
    pub terminal: u64,
    pub tb: u64,
    pub mate_pv: u64,
    pub minimax: u64,
    pub verified: u64,
    pub andor: u64,
    pub engine: u64,
    pub disputed: u64,
}

impl Counts {
    /// One position, through v1's filters.
    pub fn add_core(&mut self, c: &Core, full: bool) {
        self.total += 1;
        if c.status() == Status::Unknown {
            self.unknown += 1;
        }
        if !full {
            return;
        }
        self.expanded += u64::from(c.expanded());
        if c.status() == Status::Unknown {
            return;
        }
        let closure = c.closure();
        match closure {
            Closure::Terminal => self.terminal += 1,
            Closure::Tb => self.tb += 1,
            Closure::MatePv => self.mate_pv += 1,
            Closure::Minimax => self.minimax += 1,
            Closure::None | Closure::Solve => {}
        }
        if matches!(closure, Closure::Terminal | Closure::Tb) {
            self.verified += 1;
        } else {
            match c.proof() {
                // A provari proof is a checked proof: counted with ANDOR.
                Proof::AndOr | Proof::Provari => self.andor += 1,
                Proof::Engine | Proof::TbLine => self.engine += 1,
                Proof::Disputed => self.disputed += 1,
                Proof::None => {}
            }
        }
    }

    pub fn merge(&mut self, o: &Counts) {
        self.total += o.total;
        self.unknown += o.unknown;
        self.expanded += o.expanded;
        self.terminal += o.terminal;
        self.tb += o.tb;
        self.mate_pv += o.mate_pv;
        self.minimax += o.minimax;
        self.verified += o.verified;
        self.andor += o.andor;
        self.engine += o.engine;
        self.disputed += o.disputed;
    }

    pub fn closed(&self) -> u64 {
        self.total - self.unknown
    }

    /// The position columns of the row; the breakdown is NULL unless `full`.
    pub fn columns(&self, full: bool, row: &mut Row) {
        let closed = self.closed();
        row.insert("positions_total".into(), self.total.into());
        row.insert("positions_unknown".into(), self.unknown.into());
        row.insert("positions_closed".into(), closed.into());
        if !full {
            for f in BREAKDOWN_FIELDS {
                row.insert(f.into(), Value::Null);
            }
            return;
        }
        let rest = |minus: &[u64]| closed.saturating_sub(minus.iter().sum::<u64>());
        let cols: [(&str, u64); 11] = [
            ("positions_expanded", self.expanded),
            ("closure_terminal", self.terminal),
            ("closure_tb", self.tb),
            ("closure_mate_pv", self.mate_pv),
            ("closure_minimax", self.minimax),
            ("closure_unclassified", rest(&[self.terminal, self.tb, self.mate_pv, self.minimax])),
            ("trust_verified", self.verified),
            ("trust_andor", self.andor),
            ("trust_engine", self.engine),
            ("trust_disputed", self.disputed),
            ("trust_unclassified", rest(&[self.verified, self.andor, self.engine, self.disputed])),
        ];
        for (k, v) in cols {
            row.insert(k.into(), v.into());
        }
    }
}

/// The counts of positions `from..to` of `g`.
pub fn count_range<G: GraphRead + ?Sized>(g: &G, from: u64, to: u64, full: bool) -> Counts {
    let mut c = Counts::default();
    for i in from..to.min(g.len()) {
        c.add_core(&g.core(PosId(i)), full);
    }
    c
}

/// Every position of the committed graph, [`CENSUS_SLICE`] per read.
pub fn count_positions(reader: &Reader, full: bool) -> Counts {
    let n = reader.read(|v| v.len());
    let mut c = Counts::default();
    let mut start = 0;
    while start < n {
        let end = (start + CENSUS_SLICE).min(n);
        c.merge(&reader.read(|v| count_range(v, start, end, full)));
        start = end;
    }
    c
}

/// [`count_positions`] of every position, and the store's open counter
/// halfway through: the positions change while they are counted.
pub fn census(reader: &Reader, full: bool) -> (Counts, i64) {
    let before = reader.read(|v| v.open_counter());
    let c = count_positions(reader, full);
    let after = reader.read(|v| v.open_counter());
    (c, before + (after - before) / 2)
}

/// The total and the open positions now, from a stored row and the store's
/// open counter: `None` for a row without the counter.
pub fn counts_since(reader: &Reader, row: &Value) -> Option<(Counts, i64)> {
    let (unknown, then) = (row.get("positions_unknown")?.as_i64()?, row.get("open_counter")?.as_i64()?);
    let (total, now) = reader.read(|v| (v.len(), v.open_counter()));
    let unknown = u64::try_from(unknown + (now - then)).ok().filter(|&u| u <= total)?;
    Some((Counts { total, unknown, ..Counts::default() }, now))
}

// ----------------------------------------------------------- proof numbers

/// A graph whose frontier tie-break is v1's `position_id` (the hex key):
/// the 96-bit fingerprint of the canonical FEN, computed for the rows the
/// listing compares only.
struct ByKey<'a, G: ?Sized>(&'a G);

impl<G: GraphRead + ?Sized> ProofGraph for ByKey<'_, G> {
    fn positions(&self) -> u64 {
        ProofGraph::positions(self.0)
    }
    fn node(&self, id: PosId) -> Node {
        ProofGraph::node(self.0, id)
    }
    fn edge_node(&self, parent: PosId, e: &Edge) -> Node {
        ProofGraph::edge_node(self.0, parent, e)
    }
    fn known_cp(&self, id: PosId) -> Option<i32> {
        ProofGraph::known_cp(self.0, id)
    }
    fn edge_known_cp(&self, parent: PosId, e: &Edge) -> Option<i32> {
        ProofGraph::edge_known_cp(self.0, parent, e)
    }
    fn reply_fallback_cp(&self, id: PosId) -> Option<i32> {
        ProofGraph::reply_fallback_cp(self.0, id)
    }
    fn pieces(&self, id: PosId) -> Option<u32> {
        ProofGraph::pieces(self.0, id)
    }
    fn pieces_after(&self, parent: PosId, e: &Edge) -> Option<u32> {
        ProofGraph::pieces_after(self.0, parent, e)
    }
    fn out_edges(&self, id: PosId, out: &mut Vec<Edge>) {
        ProofGraph::out_edges(self.0, id, out)
    }
    fn is_expanded(&self, id: PosId) -> bool {
        ProofGraph::is_expanded(self.0, id)
    }
    fn in_parents(&self, id: PosId, out: &mut Vec<PosId>) {
        ProofGraph::in_parents(self.0, id, out)
    }
    fn order_key(&self, id: PosId) -> u128 {
        match self.0.fen(id) {
            Some(fen) => {
                let fp = Key::of_canonical_fen(&fen).fingerprint();
                (u128::from(fp.hi64()) << 32) | u128::from(fp.lo32())
            }
            None => u128::from(id.0),
        }
    }
    fn fen_of(&self, id: PosId) -> Option<String> {
        ProofGraph::fen_of(self.0, id)
    }
    fn gate_row(&self, id: PosId) -> av2_proof::gate::GateRow {
        ProofGraph::gate_row(self.0, id)
    }
    fn value(&self, id: PosId) -> ValueInfo {
        ProofGraph::value(self.0, id)
    }
}

/// `proof.headline_numbers()` and `proof.frontier_dn_headline(floor)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProofHeadline {
    pub root_pn: Option<u64>,
    pub root_dn: Option<u64>,
    pub frontier: Option<frontier::DnStats>,
}

/// Frontier candidates per graph read of [`proof_headline`]: short, for the
/// same reason as [`CENSUS_SLICE`] (a row costs a node read and, on the
/// frontier, a FEN read and a hash, cold pages on a large store).
pub const FRONTIER_SLICE: usize = 1 << 12;

/// Something that runs a pure closure on a consistent snapshot of the
/// committed graph, possibly more than once ([`Reader::read`]).
pub trait GraphReads {
    fn read_graph<R>(&self, f: &mut dyn FnMut(&dyn GraphRead) -> R) -> R;
}

impl GraphReads for Reader {
    fn read_graph<R>(&self, f: &mut dyn FnMut(&dyn GraphRead) -> R) -> R {
        self.read(|v| f(v))
    }
}

/// The root numbers and the frontier statistics of the headline campaign.
///
/// Only the root numbers and a copy of the table's frontier candidates
/// ([`frontier::dn_candidates`], memory only) are taken under the proofs'
/// read lock.  The graph half of the statistics runs after the lock is
/// dropped, [`FRONTIER_SLICE`] candidates per graph read: it is a long run
/// of cold page faults on the mmapped store, and holding the read lock for
/// it stalled the writer (it takes the write lock after every batch) and,
/// behind the waiting writer, every request that reads the proofs.  The
/// pieces may come from different snapshots: these are display numbers, and
/// with a graph that did not move between them they are the one-pass ones.
pub fn proof_headline(reader: &Reader, proofs: &SharedProofs) -> ProofHeadline {
    proof_headline_by(reader, proofs, FRONTIER_SLICE, frontier::PROOF_FRONTIER_SCAN)
}

/// [`proof_headline`] with `slice` candidates per graph read and the
/// statistics over the best `limit` rows.
pub fn proof_headline_by<R: GraphReads + ?Sized>(reads: &R, proofs: &SharedProofs, slice: usize, limit: usize) -> ProofHeadline {
    let (root_pn, root_dn, todo) = {
        let p = proofs.read().unwrap_or_else(|e| e.into_inner());
        let (root_pn, root_dn) = reads.read_graph(&mut |v| p.headline_numbers(v));
        let todo =
            av2_proof::campaign::headline_campaign(&p.campaigns).and_then(|c| p.table(c.id).map(|t| (c.goal, frontier::dn_candidates(t))));
        (root_pn, root_dn, todo)
    };
    let frontier = todo.map(|(goal, mut c)| {
        let slice = slice.max(1);
        // Lowest `pn` first, and stop when no later row can be among the ones
        // the statistics keep: reading the node and the FEN of every open row
        // was 130 GB of disk an hour (22-Dec-2026, 15 M rows for 20,000 kept).
        c.sort();
        let mut scan = frontier::DnScan::new(limit);
        let mut read = 0;
        for part in c.finite.chunks(slice) {
            if scan.worst_kept().is_some_and(|w| part[0].1 > w) {
                break;
            }
            read += part.len();
            scan.merge(reads.read_graph(&mut |v| {
                let mut s = frontier::DnScan::new(limit);
                s.add_finite(&ByKey(v), part);
                s
            }));
        }
        eprintln!("av2-measure: frontier statistics read {read} of {} open rows", c.finite.len());
        for part in c.impossible.chunks(slice) {
            scan.merge(reads.read_graph(&mut |v| {
                let mut s = frontier::DnScan::new(limit);
                s.add_impossible(&ByKey(v), part);
                s
            }));
        }
        scan.finish(goal, DN_REPAIR_FLOOR)
    });
    ProofHeadline { root_pn, root_dn, frontier }
}

// ------------------------------------------------------------------ rows

/// The parts of a `ProgressSnapshot` row that are not positions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Other {
    pub tasks: TaskTotals,
    pub rejections: u64,
    pub workers: av2_projection::query::WorkerMetrics,
    pub proof: ProofHeadline,
    pub closures: HashMap<Option<String>, u64>,
    pub human_close: (i64, u64),
}

/// `_snapshot_values`: the row `capture_progress` writes, v1's columns.
pub fn progress_row(bucket: Ms, captured_at: Ms, counts: &Counts, full: bool, o: &Other) -> Row {
    let mut row = Row::new();
    row.insert("bucket_start".into(), bucket.into());
    row.insert("captured_at".into(), captured_at.into());
    counts.columns(full, &mut row);
    let t = &o.tasks;
    let ints: [(&str, i64); 6] = [
        ("engine_nodes_total", t.engine_nodes_total),
        ("analyses_completed", t.analyses_completed),
        ("tasks_pending", t.tasks_pending),
        ("tasks_leased", t.tasks_leased),
        ("tasks_retried", t.tasks_retried),
        ("lease_retries_total", t.lease_retries_total),
    ];
    for (k, v) in ints {
        row.insert(k.into(), v.into());
    }
    row.insert("engine_seconds_total".into(), Value::from(t.engine_seconds_total));
    row.insert("recorded_rejections_total".into(), o.rejections.into());
    row.insert("active_workers".into(), o.workers.workers.into());
    row.insert("active_threads".into(), o.workers.cores.into());
    // The reported heartbeat sum, what this column has always held.
    row.insert("active_nps".into(), o.workers.nps_reported.into());
    row.insert("root_pn".into(), o.proof.root_pn.unwrap_or(0).into());
    row.insert("root_dn".into(), o.proof.root_dn.unwrap_or(0).into());
    let f = o.proof.frontier.unwrap_or(frontier::DnStats { and_nodes: 0, dn_median: 0, thin: 0, saturated: 0 });
    row.insert("frontier_and_nodes".into(), f.and_nodes.into());
    row.insert("frontier_dn_median".into(), f.dn_median.into());
    row.insert("frontier_dn_thin".into(), f.thin.into());
    row.insert("frontier_saturated".into(), f.saturated.into());
    for s in CLOSURE_SOURCES {
        let n = o.closures.get(&Some(s.to_string())).copied().unwrap_or(0);
        row.insert(format!("closures_{}", s.to_ascii_lowercase()), n.into());
    }
    row.insert("human_close_median_seconds".into(), o.human_close.0.into());
    row.insert("human_close_samples".into(), o.human_close.1.into());
    row
}

/// The task totals and the closures by source of a stored progress row and
/// the moment they reach to; `None` for a row that does not say.
fn facts_of(row: &Value) -> Option<(TaskTotals, HashMap<Option<String>, u64>, Ms)> {
    let n = |k: &str| row.get(k).and_then(Value::as_i64);
    let tasks = TaskTotals {
        engine_nodes_total: n("engine_nodes_total")?,
        engine_seconds_total: row.get("engine_seconds_total")?.as_f64()?,
        analyses_completed: n("analyses_completed")?,
        tasks_pending: 0,
        tasks_leased: 0,
        tasks_retried: n("tasks_retried")?,
        lease_retries_total: n("lease_retries_total")?,
    };
    let closures = CLOSURE_SOURCES
        .iter()
        .map(|s| Some((Some(s.to_string()), row.get(format!("closures_{}", s.to_ascii_lowercase()))?.as_u64()?)))
        .collect::<Option<_>>()?;
    Some((tasks, closures, n("facts_until")?))
}

/// The frontier statistics of a stored progress row, `None` when it has none.
pub fn frontier_of(row: &Value) -> Option<frontier::DnStats> {
    let n = |k: &str| row.get(k).and_then(Value::as_u64);
    Some(frontier::DnStats {
        and_nodes: n("frontier_and_nodes").filter(|&n| n > 0)?,
        dn_median: n("frontier_dn_median")?,
        thin: n("frontier_dn_thin")?,
        saturated: n("frontier_saturated")?,
    })
}

/// `roots.walk_main_line()` as the `main_line` op's row.
pub fn main_line_row(bucket: Ms, captured_at: Ms, m: &av2_view::roots::MainLine) -> Row {
    let mut row = Row::new();
    row.insert("bucket_start".into(), bucket.into());
    row.insert("captured_at".into(), captured_at.into());
    row.insert("value".into(), m.value.map(Value::from).unwrap_or(Value::Null));
    row.insert("status".into(), m.status.v1().into());
    row.insert("plies".into(), m.plies.into());
    row.insert("moves".into(), m.moves.join(" ").into());
    row.insert("san".into(), m.san.clone().into());
    row.insert("end_key".into(), m.end_key.clone().into());
    row.insert("end_value".into(), m.end_value.map(Value::from).unwrap_or(Value::Null));
    row.insert("end_status".into(), m.end_status.v1().into());
    row.insert("end_reason".into(), m.end_reason.v1().into());
    row
}

/// The `root_extreme` op's row.
pub fn extreme_row(e: &Extreme) -> Row {
    let mut row = Row::new();
    row.insert("key".into(), e.key.clone().into());
    row.insert("best_value".into(), e.best_value.into());
    row.insert("best_status".into(), e.best_status.clone().into());
    row.insert("best_at".into(), e.best_at.into());
    row.insert("worst_value".into(), e.worst_value.into());
    row.insert("worst_status".into(), e.worst_status.clone().into());
    row.insert("worst_at".into(), e.worst_at.into());
    row.insert("last_value".into(), e.last_value.into());
    row.insert("last_status".into(), e.last_status.clone().into());
    row.insert("changed_at".into(), e.changed_at.into());
    row.insert("changes".into(), e.changes.into());
    row.insert("since".into(), e.since.into());
    if let (Some(short), Some(long)) = (e.short_mate, e.long_mate) {
        row.insert("short_mate".into(), short.into());
        row.insert("short_at".into(), e.short_at.into());
        row.insert("long_mate".into(), long.into());
        row.insert("long_at".into(), e.long_at.into());
        row.insert("last_mate".into(), e.last_mate.map(Value::from).unwrap_or(Value::Null));
    }
    row
}

/// `roots.start_row`: a row's first value starts it and is not a change.
pub fn start_row(key: &str, value: i64, status: &str, mate: Option<i64>, at: Ms) -> Extreme {
    Extreme {
        key: key.into(),
        best_value: value,
        best_status: status.into(),
        best_at: at,
        worst_value: value,
        worst_status: status.into(),
        worst_at: at,
        last_value: value,
        last_status: status.into(),
        changed_at: at,
        changes: 0,
        since: at,
        short_mate: mate,
        short_at: if mate.is_some() { at } else { 0 },
        long_mate: mate,
        long_at: if mate.is_some() { at } else { 0 },
        last_mate: mate,
    }
}

/// Fold the mate length of a win in: the shortest and the longest since the
/// position was solved, each with the moment it was first reached.  A
/// position solved before lengths were recorded takes the moment it was
/// solved (`changed_at`) for its first length.
fn observe_mate(row: &mut Extreme, mate: i64, newly_solved: bool, at: Ms) {
    if newly_solved || row.short_mate.is_none() || row.long_mate.is_none() {
        let at = if newly_solved { at } else { row.changed_at };
        (row.short_mate, row.short_at, row.long_mate, row.long_at) = (Some(mate), at, Some(mate), at);
    }
    if row.short_mate.is_some_and(|m| mate < m) {
        (row.short_mate, row.short_at) = (Some(mate), at);
    }
    if row.long_mate.is_some_and(|m| mate > m) {
        (row.long_mate, row.long_at) = (Some(mate), at);
    }
    row.last_mate = Some(mate);
}

/// `roots.observe`: fold one value in; `true` if it was a change.  A
/// rewrite of the value and status already recorded changes nothing; best
/// and worst move only on a strict improvement, so they keep the moment the
/// value was first reached.
///
/// `mate` is the length of a win in plies ([`observe_mate`]).  A new length
/// alone is written (`true`), but it is not one of `changes`: those count
/// the value.
pub fn observe(row: &mut Extreme, value: i64, status: &str, mate: Option<i64>, at: Ms) -> bool {
    let same = row.last_value == value && row.last_status == status;
    // A length no longer known says nothing against the recorded one.
    if same && (mate.is_none() || row.last_mate == mate) {
        return false;
    }
    if let Some(m) = mate {
        observe_mate(row, m, row.last_status != status, at);
    } else if row.last_status != status {
        // The lengths of a proof that is gone say nothing of the next one.
        (row.short_mate, row.short_at, row.long_mate, row.long_at, row.last_mate) = (None, 0, None, 0, None);
    }
    if same {
        return true;
    }
    if value > row.best_value {
        (row.best_value, row.best_status, row.best_at) = (value, status.into(), at);
    }
    if value < row.worst_value {
        (row.worst_value, row.worst_status, row.worst_at) = (value, status.into(), at);
    }
    (row.last_value, row.last_status, row.changed_at) = (value, status.into(), at);
    row.changes += 1;
    true
}

/// The headline value of `key` (`roots.value_of`), with its status and, of a
/// win, its mate length in plies; `None` when the position is not in the
/// graph or has no value.
pub fn value_of_key<G: GraphRead + ?Sized>(g: &G, key: &str) -> Option<(i64, Status, Option<i64>)> {
    let fp = Key::from_hex(key).ok()?.fingerprint();
    let id = g.lookup(&fp)?;
    let c = g.core(id);
    let mate = av2_view::roots::mate_of(c.status(), c.mate()).map(i64::from);
    av2_view::roots::value_of(c.status(), c.backed().map(i32::from), c.eval().map(i32::from)).map(|v| (i64::from(v), c.status(), mate))
}

// -------------------------------------------------------------- measurer

/// Hands a people-door input to the writer.
pub type Submit = Box<dyn Fn(PeopleInput) -> Result<PeopleOutput, String> + Send + Sync>;

/// What one hourly capture did (v1's `--json` receipt, in short).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Receipt {
    /// The progress row written, if this hour had none.
    pub progress: Option<Row>,
    pub main_line: Option<Row>,
    pub watch_added: usize,
    pub extremes: (usize, usize),
    /// `(value, status, at)` of a record appended.
    pub record: Option<(i64, String, Ms)>,
}

#[derive(Default)]
struct State {
    /// The extremes as last written: loaded from the projection once, then
    /// kept here (nothing else writes them while the measurer runs).
    extremes: Option<HashMap<String, Extreme>>,
    /// The newest `RootRecord` of the start position, once read.
    newest_record: Option<Option<(i64, String)>>,
    last_progress: Option<Ms>,
    last_main_line: Option<Ms>,
}

pub struct Measurer {
    reader: Reader,
    meta: Arc<MetaReader>,
    proofs: SharedProofs,
    people: SharedPeople,
    submit: Submit,
    /// The clock of `captured_at` (the instant the row is written).
    pub clock: fn() -> Ms,
    standing: Vec<(String, &'static str)>,
    start_key: String,
    state: Mutex<State>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl Measurer {
    pub fn new(reader: Reader, meta: Arc<MetaReader>, proofs: SharedProofs, people: SharedPeople, submit: Submit) -> Measurer {
        let table = av2_view::roots::first_table();
        let start_key = table[0].key.clone();
        let standing = table.into_iter().map(|w| (w.key, if w.kind == "reply" { "reply" } else { "root" })).collect();
        Measurer { reader, meta, proofs, people, submit, clock: now_ms, standing, start_key, state: Mutex::new(State::default()) }
    }

    fn send(&self, now: Ms, op: MetaOp) -> Result<PeopleOutput, String> {
        (self.submit)(PeopleInput::Meta { now, op })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `needs_full_breakdown(bucket)`.
    pub fn needs_full_breakdown(&self, bucket: Ms) -> Result<bool, String> {
        Ok(!self.meta.progress_breakdown_between(bucket - FULL_BREAKDOWN_EVERY_MS, bucket).map_err(err)?)
    }

    /// The searches and the closures before the hour `until`: all of them, or
    /// the ones since `last`'s and `last`'s numbers.
    fn facts_until(&self, until: Ms, last: Option<&Value>) -> Result<(TaskTotals, HashMap<Option<String>, u64>), String> {
        let Some((t, mut closures, from)) = last.and_then(facts_of).filter(|l| l.2 <= until) else {
            return Ok((self.meta.task_totals(until).map_err(err)?, self.meta.closures_by_source(i64::MIN, until).map_err(err)?));
        };
        let new = self.meta.task_totals_between(from, until).map_err(err)?;
        for (source, n) in self.meta.closures_by_source(from, until).map_err(err)? {
            *closures.entry(source).or_default() += n;
        }
        let tasks = TaskTotals {
            engine_nodes_total: t.engine_nodes_total + new.engine_nodes_total,
            engine_seconds_total: t.engine_seconds_total + new.engine_seconds_total,
            analyses_completed: t.analyses_completed + new.analyses_completed,
            tasks_pending: new.tasks_pending,
            tasks_leased: new.tasks_leased,
            ..t
        };
        Ok((tasks, closures))
    }

    /// Everything of the row but the positions, observed at `now`.  `last` is
    /// the row before it, `None` to measure all again (once a day, with the
    /// full breakdown).
    ///
    /// The hours between repeat its frontier statistics: they read 10 of the
    /// 16 million open rows, 200 MB/s for ten minutes of every hour, with slow
    /// pages all that time (30-Dec-2026), for a line behind "More numbers".
    pub fn other_values(&self, now: Ms, last: Option<&Value>) -> Result<Other, String> {
        let (tasks, closures) = self.facts_until(utc_hour(now), last)?;
        let proof = match last.and_then(frontier_of) {
            Some(f) => {
                let (root_pn, root_dn) = self.reader.read(|v| self.proofs.read().unwrap_or_else(|e| e.into_inner()).headline_numbers(v));
                ProofHeadline { root_pn, root_dn, frontier: Some(f) }
            }
            None => proof_headline(&self.reader, &self.proofs),
        };
        Ok(Other {
            tasks,
            rejections: self.meta.event_count("TB_REJECTED").map_err(err)?,
            workers: self.meta.worker_metrics(now).map_err(err)?,
            proof,
            closures,
            human_close: self.meta.human_close_latency(now).map_err(err)?,
        })
    }

    /// `_snapshot_values(observed_at, full=full)` with the row's bucket.
    ///
    /// Every position is read once a day, with the breakdown: 50 GB, which
    /// cost the pages their place in memory every hour (30-Dec-2026).  The
    /// hours between go by the store's open counter.
    pub fn measure_progress(&self, now: Ms, full: bool) -> Result<Row, String> {
        let last = if full { None } else { self.meta.progress_latest().map_err(err)? };
        let since = last.as_ref().and_then(|row| counts_since(&self.reader, row));
        let (counts, open) = since.unwrap_or_else(|| census(&self.reader, full));
        let other = self.other_values(now, last.as_ref())?;
        let mut row = progress_row(utc_hour(now), (self.clock)(), &counts, full, &other);
        row.insert("open_counter".into(), open.into());
        row.insert("facts_until".into(), utc_hour(now).into());
        Ok(row)
    }

    /// `capture_progress(now, full)`: this hour once.  `full: None`
    /// measures the breakdown when no capture of the 24 hours before did.
    pub fn capture_progress(&self, now: Ms, full: Option<bool>) -> Result<Option<Row>, String> {
        let bucket = utc_hour(now);
        if self.state().last_progress == Some(bucket) || self.meta.progress_at(bucket).map_err(err)? {
            return Ok(None);
        }
        let full = match full {
            Some(f) => f,
            None => self.needs_full_breakdown(bucket)?,
        };
        let row = self.measure_progress(now, full)?;
        self.send(now, MetaOp::Progress { row: row.clone() })?;
        self.state().last_progress = Some(bucket);
        Ok(Some(row))
    }

    /// `roots.capture_main_line(now)`; `None` for an hour already recorded
    /// or a tree without the start position.
    pub fn capture_main_line(&self, now: Ms) -> Result<Option<Row>, String> {
        let bucket = utc_hour(now);
        if self.state().last_main_line == Some(bucket) || self.meta.main_line_at(bucket).map_err(err)? {
            return Ok(None);
        }
        let fp = Key::from_hex(&self.start_key).map_err(err)?.fingerprint();
        let line =
            self.reader.read(|v| v.lookup(&fp).map(|root| av2_view::roots::walk_main_line(v, root, av2_view::roots::MAIN_LINE_MAX_PLIES)));
        let Some(line) = line else { return Ok(None) };
        let row = main_line_row(bucket, (self.clock)(), &line);
        self.send(now, MetaOp::MainLine { row: row.clone() })?;
        self.state().last_main_line = Some(bucket);
        Ok(Some(row))
    }

    fn extremes(&self) -> Result<std::sync::MutexGuard<'_, State>, String> {
        let mut st = self.state();
        if st.extremes.is_none() {
            st.extremes = Some(self.meta.root_extremes().map_err(err)?);
        }
        Ok(st)
    }

    fn write_extreme(&self, now: Ms, e: Extreme, st: &mut State) -> Result<(), String> {
        self.send(now, MetaOp::RootExtreme { row: extreme_row(&e) })?;
        st.extremes.get_or_insert_with(HashMap::new).insert(e.key.clone(), e);
        Ok(())
    }

    /// `roots.sync_watched_keys(now)`: put on the watch list what the first
    /// table, the catalogue and the approved community names want and it
    /// lacks; a new key starts its extremes row at today's value.  How many
    /// keys were new.
    pub fn sync_watched_keys(&self, now: Ms) -> Result<usize, String> {
        let new: BTreeMap<String, &'static str> = {
            let p = self.people.read().unwrap_or_else(|e| e.into_inner());
            // First come, first served (`setdefault`): the first table, the
            // catalogue, then the approved names.
            let mut wanted: BTreeMap<String, &'static str> = BTreeMap::new();
            let mut want = |k: &str, source: &'static str| {
                wanted.entry(k.to_string()).or_insert(source);
            };
            for (k, s) in &self.standing {
                want(k, s);
            }
            for k in p.names.catalog.names.keys() {
                want(k, "catalog");
            }
            for s in p.names.suggestions.values() {
                if s.status == "APPROVED" {
                    want(&s.key, "community");
                }
            }
            wanted.into_iter().filter(|(k, _)| !p.watched.contains_key(k)).collect()
        };
        if new.is_empty() {
            return Ok(0);
        }
        for (key, source) in &new {
            self.send(now, MetaOp::WatchKey { key: key.clone(), source: (*source).into(), added: Some(now) })?;
        }
        let values: Vec<(String, Option<(i64, Status, Option<i64>)>)> =
            self.reader.read(|v| new.keys().map(|k| (k.clone(), value_of_key(v, k))).collect());
        let mut st = self.extremes()?;
        for (key, value) in values {
            let Some((value, status, mate)) = value else { continue };
            if st.extremes.as_ref().is_some_and(|m| m.contains_key(&key)) {
                continue;
            }
            self.write_extreme(now, start_row(&key, value, status.v1(), mate, now), &mut st)?;
        }
        Ok(new.len())
    }

    /// `roots.fold_extremes(now)`: fold the current values of the watched
    /// positions in; `(new, changed)`.
    pub fn fold_extremes(&self, now: Ms) -> Result<(usize, usize), String> {
        let keys: Vec<String> = self.people.read().unwrap_or_else(|e| e.into_inner()).watched.keys().cloned().collect();
        let values: Vec<(String, Option<(i64, Status, Option<i64>)>)> =
            self.reader.read(|v| keys.iter().map(|k| (k.clone(), value_of_key(v, k))).collect());
        let mut st = self.extremes()?;
        let (mut created, mut changed) = (0, 0);
        for (key, value) in values {
            let Some((value, status, mate)) = value else { continue };
            let current = st.extremes.as_ref().and_then(|m| m.get(&key)).cloned();
            match current {
                None => {
                    self.write_extreme(now, start_row(&key, value, status.v1(), mate, now), &mut st)?;
                    created += 1;
                }
                Some(mut row) => {
                    if observe(&mut row, value, status.v1(), mate, now) {
                        self.write_extreme(now, row, &mut st)?;
                        changed += 1;
                    }
                }
            }
        }
        Ok((created, changed))
    }

    /// `roots.capture_best_record()`: append the start position's best to
    /// `RootRecord` when it differs from the newest row, stamped `best_at`.
    pub fn capture_best_record(&self, now: Ms) -> Result<Option<(i64, String, Ms)>, String> {
        let mut st = self.extremes()?;
        let Some(best) = st.extremes.as_ref().and_then(|m| m.get(&self.start_key)).cloned() else { return Ok(None) };
        if st.newest_record.is_none() {
            let rows = self.meta.root_records(&self.start_key).map_err(err)?;
            // Newest by `at` (`order_by('-at')`).
            st.newest_record = Some(rows.into_iter().max_by_key(|r| r.0).map(|(_, v, s)| (v, s)));
        }
        if st.newest_record.as_ref().and_then(|r| r.as_ref()) == Some(&(best.best_value, best.best_status.clone())) {
            return Ok(None);
        }
        self.send(
            now,
            MetaOp::RootRecord {
                key: self.start_key.clone(),
                value: best.best_value,
                status: best.best_status.clone(),
                at_ms: best.best_at,
            },
        )?;
        st.newest_record = Some(Some((best.best_value, best.best_status.clone())));
        Ok(Some((best.best_value, best.best_status, best.best_at)))
    }

    /// One look at the watch list and the extremes.
    pub fn look(&self, now: Ms) -> Result<(usize, (usize, usize)), String> {
        let added = self.sync_watched_keys(now)?;
        let folded = self.fold_extremes(now)?;
        Ok((added, folded))
    }

    /// The command's `handle`: the progress row, then (in their own steps:
    /// whatever happens to them cannot cost this hour's counters) the main
    /// line, the watch list and the extremes, then the start position's
    /// record, read from the extremes once they are current.
    pub fn capture(&self, now: Ms) -> Result<Receipt, String> {
        let progress = self.capture_progress(now, None)?;
        let main_line = self.capture_main_line(now)?;
        let (watch_added, extremes) = self.look(now)?;
        let record = self.capture_best_record(now)?;
        Ok(Receipt { progress, main_line, watch_added, extremes, record })
    }
}

/// The measurer's thread: a look every [`EXTREMES_EVERY`], and the hour's
/// capture once it is [`CAPTURE_OFFSET_MS`] old and not captured yet (a
/// service started late in an hour captures it then, like the timer's
/// `Persistent=true`).  Stops when `stop` is set.
pub fn spawn(m: Arc<Measurer>, stop: Arc<AtomicBool>) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("av2-measure".into()).spawn(move || {
        let mut last_look: Option<std::time::Instant> = None;
        let mut captured: Option<Ms> = None;
        let mut retry_at: Ms = 0;
        while !stop.load(Ordering::Acquire) {
            let now = (m.clock)();
            if last_look.is_none_or(|t| t.elapsed() >= EXTREMES_EVERY) {
                last_look = Some(std::time::Instant::now());
                if let Err(e) = m.look(now) {
                    eprintln!("av2-measure: extremes: {e}");
                }
            }
            let bucket = utc_hour(now);
            if captured != Some(bucket) && now - bucket >= CAPTURE_OFFSET_MS && now >= retry_at {
                match m.capture(now) {
                    Ok(r) => {
                        captured = Some(bucket);
                        if let Some(p) = &r.progress {
                            eprintln!(
                                "av2-measure: captured UTC bucket {bucket} positions={} closed={} analyses={}",
                                p["positions_total"], p["positions_closed"], p["analyses_completed"]
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!("av2-measure: capture of {bucket}: {e}");
                        retry_at = now + RETRY_AFTER_MS;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::GraphWrite;
    use av2_store::mem::MemGraph;

    fn core(status: Status, closure: Closure, proof: Proof, expanded: bool) -> Core {
        let mut c = Core::default();
        c.set_status(status, closure, proof);
        c.set_flag(av2_model::record::F_EXPANDED, expanded);
        c
    }

    /// `_full_position_counts`: closures and trust over closed rows only,
    /// SOLVE and NULL closures unclassified, TB_LINE counted as engine.
    #[test]
    fn the_breakdown_counts_closed_rows_like_v1() {
        let rows = [
            core(Status::Unknown, Closure::None, Proof::None, true),
            core(Status::Unknown, Closure::Terminal, Proof::AndOr, false),
            core(Status::WhiteWin, Closure::Terminal, Proof::AndOr, true),
            core(Status::BlackWin, Closure::Tb, Proof::None, false),
            core(Status::Draw, Closure::MatePv, Proof::AndOr, false),
            core(Status::WhiteWin, Closure::Minimax, Proof::Engine, false),
            core(Status::WhiteWin, Closure::Minimax, Proof::TbLine, false),
            core(Status::BlackWin, Closure::Solve, Proof::Disputed, false),
            core(Status::WhiteWin, Closure::None, Proof::None, false),
        ];
        let mut c = Counts::default();
        for r in &rows {
            c.add_core(r, true);
        }
        let mut row = Row::new();
        c.columns(true, &mut row);
        let get = |k: &str| row[k].as_u64().unwrap();
        assert_eq!((get("positions_total"), get("positions_unknown"), get("positions_closed")), (9, 2, 7));
        assert_eq!(get("positions_expanded"), 2);
        assert_eq!(
            [get("closure_terminal"), get("closure_tb"), get("closure_mate_pv"), get("closure_minimax"), get("closure_unclassified")],
            [1, 1, 1, 2, 2]
        );
        assert_eq!(
            [get("trust_verified"), get("trust_andor"), get("trust_engine"), get("trust_disputed"), get("trust_unclassified")],
            [2, 1, 2, 1, 1]
        );
        // The hourly rows: exact totals, the breakdown NULL ("not measured").
        let mut light = Counts::default();
        for r in &rows {
            light.add_core(r, false);
        }
        let mut row = Row::new();
        light.columns(false, &mut row);
        assert_eq!((row["positions_total"].as_u64(), row["positions_closed"].as_u64()), (Some(9), Some(7)));
        assert!(BREAKDOWN_FIELDS.iter().all(|f| row[*f].is_null()));
    }

    #[test]
    fn counts_over_a_graph_in_ranges_add_up() {
        let mut g = MemGraph::new();
        for i in 0..10u64 {
            let s = if i % 3 == 0 { Status::WhiteWin } else { Status::Unknown };
            let fp = Key::of_canonical_fen(&format!("fen {i}")).fingerprint();
            g.create(fp, None, core(s, Closure::Minimax, Proof::Engine, false)).unwrap();
        }
        let whole = count_range(&g, 0, 10, true);
        let mut parts = count_range(&g, 0, 4, true);
        parts.merge(&count_range(&g, 4, 99, true));
        assert_eq!(whole, parts);
        assert_eq!((whole.total, whole.closed(), whole.minimax), (10, 4, 4));
    }

    /// `roots.observe` (test_roots.py `ExtremesTests`): a rewrite changes
    /// nothing; best and worst move only on strict improvements.
    #[test]
    fn extremes_fold_like_the_trigger() {
        let mut r = start_row("k", 50, "UNKNOWN", None, 1);
        assert!(!observe(&mut r, 50, "UNKNOWN", None, 2));
        assert_eq!((r.changes, r.changed_at), (0, 1));
        assert!(observe(&mut r, 80, "UNKNOWN", None, 3));
        assert!(observe(&mut r, 20, "UNKNOWN", None, 4));
        assert!(observe(&mut r, 80, "UNKNOWN", None, 5));
        assert_eq!((r.best_value, r.best_at, r.worst_value, r.worst_at), (80, 3, 20, 4));
        assert_eq!((r.last_value, r.changed_at, r.changes, r.since), (80, 5, 3, 1));
        // Same value, new status: a change, not a new best.
        assert!(observe(&mut r, 80, "WHITE_WIN", None, 6));
        assert_eq!((r.best_status.as_str(), r.last_status.as_str(), r.changes), ("UNKNOWN", "WHITE_WIN", 4));
    }

    /// The shortest and the longest mate of a solved position, with their
    /// moments.  A length alone is written but is not a change of the value,
    /// and the values recorded before the proof stay.
    #[test]
    fn a_solved_position_records_its_mates() {
        let mates = |r: &Extreme| (r.short_mate, r.short_at, r.long_mate, r.long_at, r.last_mate);
        let mut r = start_row("k", 500, "UNKNOWN", None, 1);
        assert_eq!(mates(&r), (None, 0, None, 0, None));
        assert!(observe(&mut r, 10_000, "WHITE_WIN", Some(59), 2));
        assert_eq!(mates(&r), (Some(59), 2, Some(59), 2, Some(59)));
        assert!(!observe(&mut r, 10_000, "WHITE_WIN", Some(59), 3));
        assert!(observe(&mut r, 10_000, "WHITE_WIN", Some(53), 4));
        assert_eq!(mates(&r), (Some(53), 4, Some(59), 2, Some(53)));
        assert!(observe(&mut r, 10_000, "WHITE_WIN", Some(61), 5));
        assert_eq!(mates(&r), (Some(53), 4, Some(61), 5, Some(61)));
        // A length no longer known changes nothing.
        assert!(!observe(&mut r, 10_000, "WHITE_WIN", None, 6));
        assert_eq!(mates(&r), (Some(53), 4, Some(61), 5, Some(61)));
        assert_eq!((r.worst_value, r.worst_at, r.best_value, r.best_at, r.changes, r.changed_at), (500, 1, 10_000, 2, 1, 2));
        // The proof falls and another closes it: its mates start again.
        assert!(observe(&mut r, 700, "UNKNOWN", None, 7));
        assert_eq!(mates(&r), (None, 0, None, 0, None));
        assert!(observe(&mut r, 10_000, "WHITE_WIN", Some(57), 8));
        assert_eq!(mates(&r), (Some(57), 8, Some(57), 8, Some(57)));

        // Solved before lengths were recorded: the first one has the moment
        // the position was solved.
        let mut b = start_row("k", -10_000, "BLACK_WIN", None, 1);
        assert!(observe(&mut b, -10_000, "BLACK_WIN", Some(40), 2));
        assert_eq!((mates(&b), b.changes), ((Some(40), 1, Some(40), 1, Some(40)), 0));
        assert!(observe(&mut b, -10_000, "BLACK_WIN", Some(44), 3));
        assert_eq!(mates(&b), (Some(40), 1, Some(44), 3, Some(44)));
    }

    // ------------------------------------------------- proof headline lock

    use av2_proof::frontier::{DnScan, DnStats, Saturation};
    use av2_proof::{Campaign, Goal, PROOF_INFINITY, Proofs, RefreshConfig};
    use std::cell::RefCell;
    use std::sync::RwLock;

    /// `n` positions, black to move on the odd ones, every fifth closed;
    /// rows of every kind: finite, impossible, proved, refuted.
    fn proof_fixture(n: u64) -> (MemGraph, SharedProofs) {
        let mut g = MemGraph::new();
        for i in 0..n {
            let s = if i % 5 == 4 { Status::WhiteWin } else { Status::Unknown };
            let mut c = core(s, Closure::Minimax, Proof::Engine, false);
            c.set_flag(av2_model::record::F_BLACK_TO_MOVE, i % 2 == 1);
            let fen = format!("fen {i}");
            g.create(Key::of_canonical_fen(&fen).fingerprint(), Some(&fen), c).unwrap();
        }
        let mut p = Proofs::new(vec![Campaign::default_for(1, PosId(0))], RefreshConfig::default());
        let t = p.table_mut(1).unwrap();
        for i in 0..n {
            let row = match i % 7 {
                5 => av2_proof::Row { pn: 3, dn: PROOF_INFINITY, ..av2_proof::Row::PROVED },
                6 if i % 2 == 0 => av2_proof::Row::PROVED,
                6 => av2_proof::Row::REFUTED,
                _ => av2_proof::Row { pn: 1 + (i * 37) % 11, dn: 1 + (i * 13) % 9, ..av2_proof::Row::PROVED },
            };
            t.put(PosId(i), row);
        }
        (g, Arc::new(RwLock::new(p)))
    }

    /// v1's formula, the one `frontier_dn_stats` had before it was split.
    fn one_pass(g: &MemGraph, p: &Proofs, limit: usize) -> DnStats {
        let t = p.table(1).unwrap();
        let saturated = frontier::saturated_open_count(&ByKey(g), t, Saturation::Impossible);
        let mut dns: Vec<u64> = frontier::frontier_and_rows(&ByKey(g), t, Goal::WhiteWin, limit).iter().map(|r| r.dn).collect();
        if dns.is_empty() {
            return DnStats { and_nodes: 0, dn_median: 0, thin: 0, saturated };
        }
        dns.sort_unstable();
        let m = dns.len() / 2;
        let median = if dns.len() % 2 == 1 { dns[m] } else { (dns[m - 1] + dns[m]) / 2 };
        let thin = dns.iter().filter(|&&d| d <= DN_REPAIR_FLOOR).count() as u64;
        DnStats { and_nodes: dns.len() as u64, dn_median: median, thin, saturated }
    }

    /// Graph reads that record whether the proofs' lock was held during
    /// each of them (a writer's `try_write` fails while a reader holds it).
    struct Probe<'a> {
        g: &'a MemGraph,
        proofs: &'a SharedProofs,
        locked: RefCell<Vec<bool>>,
    }

    impl GraphReads for Probe<'_> {
        fn read_graph<R>(&self, f: &mut dyn FnMut(&dyn GraphRead) -> R) -> R {
            self.locked.borrow_mut().push(self.proofs.try_write().is_err());
            f(self.g)
        }
    }

    /// The hourly stall: the frontier scan used to run inside the proofs'
    /// read lock.  Only the first (root numbers) read may hold it now; every
    /// scan read runs without it, and the numbers are the one-pass ones.
    #[test]
    fn the_proof_headline_scans_the_graph_without_the_proofs_lock() {
        let (g, proofs) = proof_fixture(300);
        let probe = Probe { g: &g, proofs: &proofs, locked: RefCell::new(Vec::new()) };
        let h = proof_headline_by(&probe, &proofs, 16, frontier::PROOF_FRONTIER_SCAN);
        let locked = probe.locked.into_inner();
        assert!(locked.len() > 10, "{locked:?}");
        assert!(locked[0], "the root numbers are read under the lock");
        assert!(locked[1..].iter().all(|l| !l), "a scan read held the proofs' lock: {locked:?}");

        let p = proofs.read().unwrap();
        let want = one_pass(&g, &p, frontier::PROOF_FRONTIER_SCAN);
        assert!(want.and_nodes > 0 && want.saturated > 0, "{want:?}");
        assert_eq!(h.frontier, Some(want));
        let (pn, dn) = p.headline_numbers(&g);
        assert_eq!((h.root_pn, h.root_dn), (pn, dn));
        // One read or many: the same numbers.
        drop(p);
        let whole = proof_headline_by(
            &Probe { g: &g, proofs: &proofs, locked: RefCell::new(Vec::new()) },
            &proofs,
            usize::MAX,
            frontier::PROOF_FRONTIER_SCAN,
        );
        assert_eq!(whole, h);
    }

    /// The scan stops once no row left can be kept, and the numbers are still
    /// the one-pass ones, ties in `pn` included (they go by the key).
    #[test]
    fn the_headline_scan_stops_early_with_the_same_numbers() {
        let (g, proofs) = proof_fixture(5000);
        let reads = |limit: usize| {
            let probe = Probe { g: &g, proofs: &proofs, locked: RefCell::new(Vec::new()) };
            let h = proof_headline_by(&probe, &proofs, 16, limit);
            assert_eq!(h.frontier, Some(one_pass(&g, &proofs.read().unwrap(), limit)), "limit {limit}");
            probe.locked.into_inner().len()
        };
        let all = reads(usize::MAX);
        for limit in [0, 1, 5, 100, 400, 1000, 2500, frontier::PROOF_FRONTIER_SCAN] {
            let n = reads(limit);
            assert!(n <= all, "limit {limit}: {n} reads of {all}");
            assert!(limit > 400 || n < all / 2, "limit {limit}: {n} reads of {all}");
        }
    }

    /// The scan in pieces keeps the best `limit` rows, the rows one pass
    /// selects, also when the pieces are trimmed on the way.
    #[test]
    fn the_frontier_scan_in_pieces_matches_one_pass() {
        let (g, proofs) = proof_fixture(5000);
        let p = proofs.read().unwrap();
        let c = frontier::dn_candidates(p.table(1).unwrap());
        for limit in [0, 1, 5, 400, frontier::PROOF_FRONTIER_SCAN] {
            let mut scan = DnScan::new(limit);
            for part in c.finite.chunks(97) {
                let mut s = DnScan::new(limit);
                s.add_finite(&ByKey(&g), part);
                scan.merge(s);
            }
            scan.add_impossible(&ByKey(&g), &c.impossible);
            assert_eq!(scan.finish(Goal::WhiteWin, DN_REPAIR_FLOOR), one_pass(&g, &p, limit), "limit {limit}");
            let t = p.table(1).unwrap();
            assert_eq!(frontier::frontier_dn_stats(&ByKey(&g), t, Goal::WhiteWin, DN_REPAIR_FLOOR, limit), one_pass(&g, &p, limit));
        }
    }

    #[test]
    fn buckets_are_utc_hours() {
        let t = 1_764_439_200_000; // 2025-11-29 18:00:00 UTC
        assert_eq!(utc_hour(t + 16 * 60_000 + 31_794), t);
        assert_eq!(utc_hour(t), t);
        assert_eq!(utc_hour(t - 1), t - HOUR_MS);
    }
}
