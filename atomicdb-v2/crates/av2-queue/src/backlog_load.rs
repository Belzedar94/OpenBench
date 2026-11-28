//! Filling the community backlogs (Q-6 / Q-10 loaders): v1
//! `backlog.py` "filling the lists" (`load_clear_wins`, `tier_clear_wins`,
//! `scan_shallow_step`/`scan_shallow`, `scan_deep_step`, `order_deep_wins`,
//! `deep_tree_match`, `walk_best_line`, `best_line_check`) and what the
//! `atomicdb_backlog` command does with them.
//!
//! # Reader side, writer side
//!
//! Every loader reads the graph (and the queue: its tasks, tombstones,
//! backlog rows) and then writes backlog rows.  Here the read is a pure
//! function over a **read copy** of the queue ([`QueueState`]), the graph
//! through [`QueueEnv`] or [`GraphRead`] (a reader thread, like
//! [`crate::sweep::build_plan`]), and, for the scans down the completed
//! searches, the task history rows of the window
//! ([`crate::history_walk::HistoryRow`], from the projection: the writer
//! folds COMPLETED rows out of memory an hour after they finish).  The
//! result goes to the writer as an input:
//!
//! | v1 | read here | input |
//! |---|---|---|
//! | `load_keys(name, keys)` (lost lines, shallow, deep wins, best line) | the functions below | `Input::BacklogLoad` |
//! | `load_clear_wins(keys)` | [`read_clear_wins`] | `Input::BacklogLoadClearWins` |
//! | `tier_clear_wins()` | [`tier_chunk`] / [`tier_clear_wins`] | `Input::BacklogTier` |
//!
//! The writer re-checks what it can without the graph: a row already on the
//! list is left as it is (`load_keys` is idempotent), and a tier move
//! applies only to a row still in the state the reader saw (v1's guarded
//! `UPDATE ... WHERE state=...`: "a concurrent adoption wins").  The graph
//! may move between the read and the write exactly as it could between v1's
//! read and its `bulk_create`; adoption checks every row again (Q-6.43).
//!
//! # What stays with the caller (v1's command)
//!
//! The state files (`--state-file`, `PATH.found.jsonl`, `PATH.walk`), the
//! `--skip`/`--limit` slices, `--max-steps`, `--dry-run` (a read without its
//! input) and the `--pause` between steps: orchestration, not rules.  A
//! scan's cursor is the caller's (v1: the command's state file), not writer
//! state.  v1 cut its loads in chunks of 2,000 keys ([`LOAD_CHUNK`]); a
//! caller may send one input per chunk or one for the lot, same rows.
//!
//! # Owner decision D1 (wall clock)
//!
//! - `load-deep-wins --tree` and `load-best-line` walk the tree with a
//!   `deadline` (`--tree-seconds`, default 1,800 s).  Dropped: the walks keep
//!   their step budgets, `max_nodes` (2.5M positions for the deep-wins tree,
//!   `TREE_MAX_NODES`; 5M for the best line, [`BEST_LINE_MAX_NODES`]) and
//!   `max_plies` (200), so `stopped: 'time'` is never produced (as
//!   `sweep::build_plan`).
//! - `--pause` seconds between scan steps: the caller's pacing.
//!
//! # Determinism (D3)
//!
//! - `scan_shallow_step` and `scan_deep_step` read
//!   `Position.objects.filter(key__in=keys)` without an order: the rows come
//!   in ascending position id here (as Q-7.11 / Q-7.12).  For the shallow
//!   scan that order is the order of the rows it adds; the deep scan's
//!   result is ordered afterwards by [`order_deep_wins`].
//! - `order_deep_wins` breaks the last tie by key in v1: by id here.

use crate::backlog::*;
use crate::env::QueueEnv;
use crate::history_walk::HistoryRow;
use crate::model::TState;
use crate::repair::REPAIR_MIN_NODES;
use crate::state::QueueState;
use crate::sweep::{TREE_MAX_NODES, TREE_MAX_PLIES, WalkStats, qualifies, walk_strategy_tree_by};
use av2_model::{GraphRead, Status};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// `load_keys(..., chunk=2_000)` and the loaders' default chunk.
pub const LOAD_CHUNK: usize = 2_000;
/// The scans' default `--batch` (task ids per step).
pub const SCAN_BATCH: u64 = 2_000;
/// `backlog.BEST_LINE_MAX_NODES`: the best-line walk's position budget.
pub const BEST_LINE_MAX_NODES: u64 = 5_000_000;

// ------------------------------------------------------------ clear wins

/// A clear win to add: its position and whether a NEW row starts held
/// (under the floor, `CLEAR_WINS_FLOOR_CP`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearWinRow {
    pub pos: u64,
    #[serde(default)]
    pub held: bool,
}

/// What [`read_clear_wins`] read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClearWinsRead {
    /// The keys that still qualify, in the list's order.
    pub rows: Vec<ClearWinRow>,
    /// The keys left out (no position, or no longer qualifying).
    pub left_out: usize,
}

/// The read half of `load_clear_wins(keys)`: the sweep's keys (the plan's
/// `keys`, or a file), each read again and left out if its position no
/// longer qualifies (`sweep.qualifies`, Q-10.1); a key under the floor
/// (`_tier_of` is `None`) is marked held.  Duplicates keep their first
/// place (`dict.fromkeys`).  v1 reads every position by key, tombstones
/// included (no `_OPEN` filter).
pub fn read_clear_wins(env: &dyn QueueEnv, keys: &[u64]) -> ClearWinsRead {
    let mut seen = BTreeSet::new();
    let mut out = ClearWinsRead::default();
    for &key in keys {
        if !seen.insert(key) {
            continue;
        }
        let p = env.pos(key);
        if !p.exists || !qualifies(&p) {
            out.left_out += 1;
            continue;
        }
        out.rows.push(ClearWinRow { pos: key, held: clear_win_tier(&p).is_none() });
    }
    out
}

/// One move of `tier_clear_wins`: the row, the state the reader saw, the
/// state it goes to.  The writer applies it only if the row is still in
/// `from`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierMove {
    pub item: u64,
    pub from: ItemState,
    pub to: ItemState,
}

/// One chunk of the tier pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TierChunk {
    pub moves: Vec<TierMove>,
    /// Rows read (`out['read']`).
    pub read: usize,
    /// The last row id read: where the next chunk starts (`id__gt=last`);
    /// `None` when nothing was left.
    pub last: Option<u64>,
}

/// One chunk of `tier_clear_wins(chunk)`: the OPEN and HELD clear-wins rows
/// with `id > after`, by id, at most `chunk`.  An open row whose position
/// still qualifies but sits under the floor is held; a held row whose
/// position climbed to the floor is opened; a held row that no longer
/// qualifies (closed, searched again, gone) is dropped as `done`.  Open rows
/// that no longer qualify are left to the next adoption.
pub fn tier_chunk(q: &QueueState, env: &dyn QueueEnv, after: u64, chunk: usize) -> TierChunk {
    use std::ops::Bound::{Excluded, Unbounded};
    let items: Vec<&BacklogItem> = q
        .backlog
        .items
        .range((Excluded(after), Unbounded))
        .map(|(_, i)| i)
        .filter(|i| i.backlog == CLEAR_WINS && matches!(i.state, ItemState::Open | ItemState::Held))
        .take(chunk.max(1))
        .collect();
    let mut out = TierChunk { read: items.len(), last: items.last().map(|i| i.id), ..Default::default() };
    for i in items {
        let p = env.pos(i.pos);
        let ok = p.exists && qualifies(&p);
        let tier = if ok { clear_win_tier(&p) } else { None };
        let to = match i.state {
            ItemState::Open if ok && tier.is_none() => ItemState::Held,
            ItemState::Held if !ok => ItemState::Dropped,
            ItemState::Held if tier.is_some() => ItemState::Open,
            _ => continue,
        };
        out.moves.push(TierMove { item: i.id, from: i.state, to });
    }
    out
}

/// The whole read of `tier_clear_wins(chunk)`: every chunk, in id order.
/// `(moves, rows read)`.  `--dry-run` counts the moves and sends nothing.
pub fn tier_clear_wins(q: &QueueState, env: &dyn QueueEnv, chunk: usize) -> (Vec<TierMove>, usize) {
    let (mut moves, mut read, mut after) = (Vec::new(), 0, 0);
    loop {
        let c = tier_chunk(q, env, after, chunk);
        let Some(last) = c.last else { break };
        read += c.read;
        moves.extend(c.moves);
        after = last;
    }
    (moves, read)
}

// ------------------------------------------------------------ scans down the completed searches

/// `1 + max(AnalysisTask.id)`: where a scan without a cursor starts.
pub fn scan_start(q: &QueueState) -> u64 {
    q.max_task_id() + 1
}

/// The positions of `AnalysisTask(id < cursor, id >= floor, state=COMPLETED,
/// nodes_searched >= min_nodes).order_by('-id')`, first occurrence kept
/// (`dict.fromkeys`).  The rows the queue holds are its own (they win over
/// the history: a row it holds in another state is not COMPLETED); the
/// others come from `history` (the projection).
pub fn completed_positions(q: &QueueState, history: &[HistoryRow], floor: u64, cursor: u64, min_nodes: u64) -> Vec<u64> {
    let mut rows: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    for h in history {
        if h.id >= floor && h.id < cursor && q.task(h.id).is_none() {
            rows.insert(h.id, (h.pos, h.nodes_searched));
        }
    }
    for (&id, t) in q.tasks.range(floor..cursor.max(floor)) {
        if t.state == TState::Completed {
            rows.insert(id, (t.pos, t.nodes_searched));
        }
    }
    let mut seen = BTreeSet::new();
    rows.into_values().rev().filter(|(_, n)| *n >= min_nodes).map(|(p, _)| p).filter(|p| seen.insert(*p)).collect()
}

/// One step of a scan: `(next cursor, positions read, found)`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanStep<T> {
    /// The floor of the window: where the following step starts (v1 stops
    /// when it is 0, or `stop_below`).
    pub next: u64,
    /// Distinct positions of the window's searches (`len(keys)`).
    pub read: usize,
    pub found: Vec<T>,
}

fn window_floor(cursor: u64, batch: u64, stop_below: u64) -> u64 {
    stop_below.max(cursor.saturating_sub(batch))
}

/// `_OPEN` on a position: `status='UNKNOWN'` and `priority > DEAD/2` (not a
/// tombstone; queue state here).
fn open_alive(q: &QueueState, env: &dyn QueueEnv, pos: u64) -> Option<crate::env::PosInfo> {
    let p = env.pos(pos);
    (p.exists && p.status == Status::Unknown && !q.is_dead(pos)).then_some(p)
}

/// `scan_shallow_step(cursor, batch, stop_below)`, the read: the searches of
/// 128M or more with ids in `[cursor - batch, cursor)`, then their open
/// positions whose shown search is a shallow 128M one (`shallow_now`), not
/// repaired yet (`idle_repair._already_repaired`).  `found` goes to
/// `Input::BacklogLoad { backlog: SHALLOW }`.
pub fn scan_shallow_step(
    q: &QueueState,
    env: &dyn QueueEnv,
    history: &[HistoryRow],
    cursor: u64,
    batch: u64,
    stop_below: u64,
) -> ScanStep<u64> {
    let floor = window_floor(cursor, batch, stop_below);
    let mut keys = completed_positions(q, history, floor, cursor, REPAIR_MIN_NODES);
    let read = keys.len();
    keys.sort_unstable();
    let found: BTreeSet<u64> =
        keys.into_iter().filter(|&k| open_alive(q, env, k).is_some() && shallow_now(env.analysis(k).as_ref())).collect();
    let repaired = q.already_repaired(&found);
    ScanStep { next: floor, read, found: found.into_iter().filter(|k| !repaired.contains(k)).collect() }
}

/// `scan_shallow(cursor, batch, max_steps, stop_below)` without the pause:
/// the steps from `cursor` (`None` = above the newest task) down to
/// `stop_below`.  Returns the last step's cursor, the steps taken, the
/// positions read and every step's `found`, in step order (loading them all
/// is what v1's steps do one by one; `load_keys` keeps the first).
pub fn scan_shallow(
    q: &QueueState,
    env: &dyn QueueEnv,
    history: &[HistoryRow],
    cursor: Option<u64>,
    batch: u64,
    max_steps: Option<usize>,
    stop_below: u64,
) -> (u64, usize, usize, Vec<u64>) {
    let mut cursor = cursor.unwrap_or_else(|| scan_start(q));
    let (mut steps, mut read, mut found) = (0, 0, Vec::new());
    while cursor > stop_below {
        if max_steps.is_some_and(|m| steps >= m) {
            break;
        }
        let s = scan_shallow_step(q, env, history, cursor, batch.max(1), stop_below);
        cursor = s.next;
        steps += 1;
        read += s.read;
        found.extend(s.found);
    }
    (cursor, steps, read, found)
}

/// A deep win the scan found: `(key, deep_value, selector priority)`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeepFound {
    pub pos: u64,
    /// `Coalesce('backed_eval', 'eval_cp')`, White's side.
    pub value: i32,
    /// The position's `priority` as v1 reads it (`QueueState::queue_rank`).
    pub priority: f64,
}

/// `scan_deep_step(cursor, batch, stop_below)`: the completed searches with
/// ids in `[cursor - batch, cursor)` (any nodes), then their positions that
/// qualify now (`deep_wins_q`: open, not a tombstone, `visits == 2`, the
/// side to move at +25 or more).  Adds nothing.
pub fn scan_deep_step(
    q: &QueueState,
    env: &dyn QueueEnv,
    history: &[HistoryRow],
    cursor: u64,
    batch: u64,
    stop_below: u64,
) -> ScanStep<DeepFound> {
    let floor = window_floor(cursor, batch, stop_below);
    let mut keys = completed_positions(q, history, floor, cursor, 0);
    let read = keys.len();
    keys.sort_unstable();
    let found = keys
        .into_iter()
        .filter_map(|k| {
            let p = open_alive(q, env, k)?;
            if !deep_win_now(&p) {
                return None;
            }
            Some(DeepFound { pos: k, value: p.backed_eval.or(p.eval_cp)?, priority: q.queue_rank(k, env) })
        })
        .collect();
    ScanStep { next: floor, read, found }
}

/// `deep_tree_match(visits, nodes_invested, value)`: the deep-wins rule for
/// a White-to-move position of the tree walk.
pub fn deep_tree_match(visits: i32, _nodes_invested: u64, value: Option<i32>) -> bool {
    visits == DEEP_VISITS && deep_favoured(true, value)
}

/// `sweep.walk_strategy_tree(match=backlog.deep_tree_match)` (`--tree`),
/// v1's defaults `TREE_MAX_NODES` / `TREE_MAX_PLIES`; no deadline (D1).
pub fn walk_deep_tree<G: GraphRead + ?Sized>(g: &G, root: u64, max_nodes: Option<u64>, max_plies: Option<u32>) -> (Vec<u64>, WalkStats) {
    walk_strategy_tree_by(g, root, max_nodes.unwrap_or(TREE_MAX_NODES), max_plies.unwrap_or(TREE_MAX_PLIES), deep_tree_match, |_| {})
}

/// `order_deep_wins(found, tree, below_mate)`: `found` maps a position to
/// `(value, priority)` (the scan's finds, later ones winning).  First the
/// keys of `tree` in the walk's order, then the rest, the highest absolute
/// value first, the higher priority breaking ties, then the id (v1: key).
/// `below_mate` leaves out the values in the mate band.
pub fn order_deep_wins(found: &BTreeMap<u64, (i32, f64)>, tree: &[u64], below_mate: bool) -> Vec<u64> {
    let kept: BTreeMap<u64, (i32, f64)> =
        found.iter().filter(|(_, (v, _))| !below_mate || v.abs() < crate::consts::MATE_BAND).map(|(k, e)| (*k, *e)).collect();
    let mut seen = BTreeSet::new();
    let head: Vec<u64> = tree.iter().copied().filter(|k| kept.contains_key(k) && seen.insert(*k)).collect();
    let mut rest: Vec<(u64, i32, f64)> = kept.iter().filter(|(k, _)| !seen.contains(k)).map(|(k, (v, p))| (*k, *v, *p)).collect();
    rest.sort_by(|a, b| b.1.abs().cmp(&a.1.abs()).then(b.2.total_cmp(&a.2)).then(a.0.cmp(&b.0)));
    head.into_iter().chain(rest.into_iter().map(|r| r.0)).collect()
}

// ------------------------------------------------------------ white's best line

/// `walk_best_line(on_level, max_plies, max_nodes)`: the sweep's walk of
/// White's strategy tree keeping every ply's open positions, both colours,
/// the shallowest first (`match=_never`).  Defaults `BEST_LINE_MAX_NODES`
/// and `TREE_MAX_PLIES`; no deadline (D1).  `(positions, stats)`.
pub fn walk_best_line<G: GraphRead + ?Sized>(g: &G, root: u64, max_nodes: Option<u64>, max_plies: Option<u32>) -> (Vec<u64>, WalkStats) {
    let mut keys = Vec::new();
    let (_, stats) = walk_strategy_tree_by(
        g,
        root,
        max_nodes.unwrap_or(BEST_LINE_MAX_NODES),
        max_plies.unwrap_or(TREE_MAX_PLIES),
        |_, _, _| false,
        |level| keys.extend_from_slice(level),
    );
    (keys, stats)
}

/// `best_line_check(keys)`: the keys that qualify for the best line now, in
/// order: open positions (`_OPEN`) whose shown search ran under 128M,
/// reached a depth under 14 and found no mate (`best_line_shallow`).
pub fn best_line_check(q: &QueueState, env: &dyn QueueEnv, keys: &[u64]) -> Vec<u64> {
    keys.iter().copied().filter(|&k| open_alive(q, env, k).is_some() && best_line_shallow(env.analysis(k).as_ref()).is_some()).collect()
}
