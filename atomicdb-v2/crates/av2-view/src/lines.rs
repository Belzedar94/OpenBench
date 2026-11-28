//! VIEW-3.1 `ingest.line_moves`: the moves of a row valued on a line.
//!
//! The same marking (LOOP-1.1) and valuation (LOOP-2.1) the backup runs,
//! from `av2_rules::repetition`, with the visitor's route as the line.
//! Nothing is written.  v1's wall-clock budgets (1 s per table, 1.5 s per
//! request) are counted budgets here (owner decision D1): one table may
//! spend `LoopCosts::cycle_budget` units, and the tables of one request share
//! a [`LineBudget`].

use av2_model::{GraphRead, Move, PosId};
use av2_rules::backed::children_of;
use av2_rules::loops::LevelChildren;
use av2_rules::repetition::{
    BACKED_CYCLE_MAX_PLIES, LOOP_COSTS, LineCtx, LoopCosts, Meter, SpineCache, VerdictMap, draw_cycling_children,
    resolve_returning_children,
};
use std::collections::BTreeMap;

/// `views.LINE_WALK_REQUEST_SECONDS` (1.5 s) in D1 units.
pub const LINE_WALK_REQUEST_UNITS: u64 = 1_500_000;

/// The budget the tables of one request share (`views._line_walk_budget`).
#[derive(Clone, Copy, Debug)]
pub struct LineBudget {
    pub remaining: u64,
    pub costs: LoopCosts,
}

impl Default for LineBudget {
    fn default() -> Self {
        LineBudget { remaining: LINE_WALK_REQUEST_UNITS, costs: LOOP_COSTS }
    }
}

impl LineBudget {
    /// A request whose tables each get the backup's own budget and no more.
    pub fn per_table() -> LineBudget {
        LineBudget { remaining: u64::MAX, costs: LOOP_COSTS }
    }
}

/// A move whose value depends on the line: `(value, repeats)` of v1, the
/// value from White's side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OnLine {
    pub value: Option<i32>,
    pub repeats: bool,
}

/// Where a returning move's line comes back and who leaves it (v1's
/// `detail[move]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Returning {
    /// `[(position, move)]` after the move until the line is back on a
    /// position it went through.
    pub path: Vec<(PosId, Move)>,
    /// `(index in path, move played instead, its value from White's side)`.
    pub exit: Option<(usize, Move, Option<i32>)>,
}

/// `line_moves(row, line, deadline, detail)`.  `line` is the positions the
/// line went through above `row` (empty: the row alone, as the backup reads
/// it).  Returns the moves valued on the line and, for each move valued at
/// its way out, where the line returns.  Spends from `budget`.
pub fn line_moves(
    g: &dyn GraphRead,
    row: PosId,
    line: &[PosId],
    budget: &mut LineBudget,
) -> (BTreeMap<Move, OnLine>, BTreeMap<Move, Returning>) {
    let mut out = BTreeMap::new();
    let mut detail = BTreeMap::new();
    if budget.remaining == 0 {
        return (out, detail); // the request's budget is spent: stored values
    }
    let mut children: LevelChildren = BTreeMap::new();
    children.insert(row, children_of(g, row, &mut Vec::new()));
    let mut cache = SpineCache::default();
    draw_cycling_children(g, &mut children, &mut cache, line, None, None);
    let marked: Vec<Move> = children[&row].iter().filter(|c| c.cycles).map(|c| c.mv).collect();
    if marked.is_empty() {
        return (out, detail);
    }
    let mut played: Vec<PosId> = line.to_vec();
    if !played.contains(&row) {
        played.push(row);
    }
    let mut paths: BTreeMap<Move, Vec<(PosId, Move)>> = BTreeMap::new();
    for c in &children[&row] {
        if c.cycles && !played.contains(&c.id) {
            paths.insert(c.mv, returning_path(c.id, &played, &cache));
        }
    }
    let mut unresolved: Vec<(PosId, Move)> = Vec::new();
    let mut verdicts: VerdictMap = VerdictMap::new();
    let limit = budget.costs.cycle_budget.min(budget.remaining);
    let used = {
        let mut ctx = LineCtx { g, cache: &mut cache, clock: Meter::new(limit), costs: budget.costs, verdicts: Some(&mut verdicts) };
        resolve_returning_children(&mut ctx, &mut children, line, None, None, Some(&mut unresolved));
        ctx.clock.used
    };
    budget.remaining = budget.remaining.saturating_sub(used);
    for c in &children[&row] {
        if !marked.contains(&c.mv) {
            continue;
        }
        if c.cycles {
            if unresolved.contains(&(row, c.mv)) {
                continue; // out of budget: the stored value is shown
            }
            out.insert(c.mv, OnLine { value: Some(0), repeats: true });
        } else if c.value.is_some() {
            out.insert(c.mv, OnLine { value: c.value, repeats: false });
            if let Some(path) = paths.get(&c.mv).filter(|p| !p.is_empty()) {
                detail.insert(c.mv, Returning { path: path.clone(), exit: line_exit(path, &played, &verdicts) });
            }
        }
    }
    (out, detail)
}

/// `_returning_path`: the walk from `key` back onto `played`, from the
/// cache the marking filled.  Empty when the pointers no longer lead back.
fn returning_path(key: PosId, played: &[PosId], cache: &SpineCache) -> Vec<(PosId, Move)> {
    let mut path = Vec::new();
    let mut seen: Vec<PosId> = Vec::new();
    let mut node = key;
    for _ in 0..BACKED_CYCLE_MAX_PLIES {
        let mv = cache.spines.get(&node).copied().unwrap_or(Move::NONE);
        let step = if mv.is_none() { None } else { cache.steps.get(&(node, mv)).copied() };
        let Some((below, _open)) = step else { return Vec::new() };
        if seen.contains(&node) {
            return Vec::new();
        }
        seen.push(node);
        path.push((node, mv));
        node = below;
        if played.contains(&node) {
            return path;
        }
    }
    Vec::new()
}

/// `_line_exit`: the first position of `path` whose choice on the line is
/// not the next step of the loop.
fn line_exit(path: &[(PosId, Move)], played: &[PosId], verdicts: &VerdictMap) -> Option<(usize, Move, Option<i32>)> {
    let mut played: Vec<PosId> = played.to_vec();
    for (index, &(key, mv)) in path.iter().enumerate() {
        let mut set = played.clone();
        set.sort();
        set.dedup();
        let &(chosen, value, repeats) = verdicts.get(&(key, set))?;
        if repeats || chosen.is_none() {
            return None;
        }
        if chosen != mv {
            return Some((index, chosen, value));
        }
        if !played.contains(&key) {
            played.push(key);
        }
    }
    None
}
