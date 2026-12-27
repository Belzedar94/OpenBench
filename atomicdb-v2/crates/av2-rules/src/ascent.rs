//! Step 8 of the port: the backed ascent.
//!
//! - BKD-7.1 `backup_backed_evals`, the level loop
//! - BKD-7.2 `_decide_level` (steps 2, 4 and 7 are the loop rules' hooks,
//!   `loops::LoopRules`; with [`NoLoops`](crate::loops::NoLoops) they do
//!   nothing, as section 16 says for step 8)
//! - BKD-7.3 `_rows_that_wait`
//! - BKD-7.4 the revisit cap, BKD-7.5 the node budget, BKD-7.6 the settling
//!   look (its trigger, `returning`, only fills once the loop rules mark
//!   returning children)
//! - BKD-8.2 the parents to wake: every parent of every row the level
//!   rewrote.  v1's noise cut (BKD-8.1, `BACKED_EPSILON_CP` = 10 cp: a row
//!   whose value moved by less than 10 cp on the same move woke only the
//!   parents standing on it) is gone (owner decision D2, 30-Nov-2026): a
//!   climb is cheap in v2, so every backed value is the exact minimax of
//!   what its children hold, and the result no longer depends on how
//!   landings were batched.
//! - BKD-9.1 guard events; the ply-guard frontier is returned for BKD-9.2
//! - BKD-12.1 `stale_backed_rows`
//! - BKD-11 the purchases at the end of each level (`purchase.rs`)
//!
//! **Orders (owner decision D3).**  v1 reads a level's rows with no ORDER BY
//! and wakes parents from a Python set.  Neither changes a value (a level is
//! decided as a whole); they order the purchases of a level (which fit under
//! the arm's room) and the `rested`/`written` lists.  Here rows are read in
//! id order and woken parents are listed in id order.

use crate::backed::{Backed, ChildValue, Discrepancy, Row, Showcase, backed_for, children_of_with};
use crate::config::{BACKED_GUARD_KEYS, RulesConfig};
use crate::conv::status_eval;
use crate::effects::{Effects, Event, GuardReason};
use crate::loops::{LevelChildren, LoopRules, LoopsPause};
use crate::purchase::{TaskSink, queue_cycle_disambiguation, queue_quality_convergence};
use av2_model::record::NO_CP;
use av2_model::{Edge, GraphRead, GraphWrite, Move, PosId, Status};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The arguments of `backup_backed_evals` besides the seeds.
#[derive(Clone, Copy, Debug, Default)]
pub struct AscentOpts {
    /// `max_plies` (default `RulesConfig::backed_max_plies`).
    pub max_plies: Option<u64>,
    /// `open_only`: proven rows are left out of every level.
    pub open_only: bool,
    /// `generation`: how many times a cut frontier has been carried (BKD-9).
    pub generation: u32,
}

/// How an ascent ended (v1's `report` dict).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AscentReport {
    pub levels: u64,
    pub processed: u64,
    pub changed: u64,
    pub guard: Option<GuardReason>,
    /// `len(set(left) | set(dropped))`.
    pub left: u64,
    /// Rows decided and found already stored, in level order.
    pub rested_keys: Vec<PosId>,
    /// Rows rewritten, in level order.
    pub written_keys: Vec<PosId>,
    /// The frontier a ply-guard cut leaves (BKD-9.2 `carried_cuts`).
    pub carry: Vec<PosId>,
    /// Purchases that counted (BKD-11).
    pub bought: u64,
    /// Children read as loop echoes ([`loop_echo_child`]).
    pub loop_echoes: u64,
    /// Rows not rewritten because the value would return to one they
    /// already left in this ascent (`RulesConfig::hold_oscillations`).
    pub oscillations: u64,
}

/// The early echo (v2, 1-Dec-2026: the equal-value loop churn).  BKD-1.3
/// reads a backed value carried further than `BACKED_ECHO_PLIES` (256) as no
/// value, because a real pointer chain never repeats a position.  A pointer
/// loop longer than the repetition walk (`BACKED_CYCLE_MAX_PLIES` = 32) is
/// not caught by the loop rules, so its members, decided again level after
/// level, lengthened their distance by the loop's length on each lap (and
/// swapped between equal moves, the shorter distance winning the tie,
/// BKD-6.1) until the cut fired: up to the revisit cap of rewrites per row,
/// at one value.  Production, 1-Dec: 61% of the sweep's writes were such
/// move swaps, 29% distance-only changes above 64 plies, 7% value changes.
///
/// So the cut fires as soon as the loop is seen: when the decision would
/// stand on a borrowed child (not exact, with a pointer) with a distance
/// longer than both the repetition walk and what the row stores, and the
/// pointer chain from that move repeats a position within `echo_plies`
/// steps, that child is the echo.  Its index is returned; the caller reads
/// it as BKD-1.3 does (its own eval, or nothing) and decides the row again.
/// The values are the ones the creep ended in, reached in one climb.
pub fn loop_echo_child(g: &dyn GraphRead, id: PosId, kids: &[ChildValue], d: &Backed, stored_plies: i64, echo_plies: u16) -> Option<usize> {
    if d.value.is_none() || d.mv.is_none() || d.plies <= stored_plies || d.plies <= crate::repetition::BACKED_CYCLE_MAX_PLIES as i64 {
        return None;
    }
    let i = kids.iter().position(|c| c.mv == d.mv && !c.exact && !c.spine.is_none())?;
    // Walk up to four times the cut: the loops that churn are long (their
    // members stand 240 plies and more from their source).
    pointer_chain_loops(g, id, d.mv, echo_plies.saturating_mul(4)).then_some(i)
}

/// `RulesConfig::hold_oscillations`: value changes a row may make in one
/// ascent before a return to a value it already left counts as a cycle.
pub const OSCILLATION_WRITES: usize = 8;

/// Stickiness on a distance-only tie (v2, 1-Dec-2026, with the early echo):
/// when the decision would leave the stored `backed_move` for a child that
/// ties with it on everything before the distance (BKD-6.1: value,
/// grounding, proof rank, support), and both stand on borrowed chains longer
/// than the repetition walk, the row keeps its stored move.  Distances of
/// such chains are counted round loops the walk does not see; the shorter
/// one changes side lap after lap, and the row swapped moves each time
/// (61% of the boosted sweep's writes, 1-Dec).  D3's tie by id stays the
/// rule everywhere else; values never change (the tie is on the value).
pub fn sticky_tie(r: &Row, kids: &[ChildValue], d: &Backed, show: &Showcase) -> Option<Backed> {
    let stands = r.core.backed_move;
    if d.value.is_none() || d.mv.is_none() || stands.is_none() || stands == d.mv {
        return None;
    }
    let stm = crate::conv::stm_white(&r.core);
    let walk = crate::repetition::BACKED_CYCLE_MAX_PLIES as i64;
    let chosen = kids.iter().find(|c| c.mv == d.mv)?;
    let kept = kids.iter().find(|c| c.mv == stands)?;
    if kept.cycles || chosen.plies <= walk || kept.plies <= walk || !crate::backed::ties_before_distance(kept, chosen, stm) {
        return None;
    }
    if crate::backed::beats_certificate(kept.floor, kept.value?, kept.mv, show, stm) {
        return None;
    }
    Some(Backed { value: d.value, mv: stands, plies: 1 + kept.plies, quality: d.quality })
}

/// Does the pointer chain that leaves `id` by `mv` come back to `id` or to
/// any position it already went through, within `max` steps?
pub fn pointer_chain_loops(g: &dyn GraphRead, id: PosId, mv: Move, max: u16) -> bool {
    let mut seen: Vec<PosId> = vec![id];
    let mut buf: Vec<Edge> = Vec::new();
    let (mut at, mut m) = (id, mv);
    for _ in 0..max {
        buf.clear();
        g.children(at, &mut buf);
        let Some(next) = buf.iter().find(|e| e.mv == m).map(|e| e.child) else { return false };
        if seen.contains(&next) {
            return true;
        }
        let c = g.core(next);
        if c.status() != Status::Unknown || c.backed_move.is_none() || c.backed().is_none() {
            return false;
        }
        seen.push(next);
        at = next;
        m = c.backed_move;
    }
    false
}

/// Everything an ascent needs besides the graph.
pub struct AscentEnv<'a> {
    pub cfg: &'a RulesConfig,
    pub effects: &'a mut dyn Effects,
    pub tasks: &'a mut dyn TaskSink,
    pub loops: &'a mut dyn LoopRules,
}

/// One level, decided and not yet written (`_LevelDecision`).
pub struct LevelDecision {
    pub children: LevelChildren,
    pub decided: BTreeMap<PosId, Backed>,
    pub waiting: BTreeSet<PosId>,
    pub wake: Vec<PosId>,
    pub returning: Vec<PosId>,
    pub discrepancies: Vec<Discrepancy>,
    pub cycle_picks: Vec<Discrepancy>,
    /// Children read as loop echoes (`loop_echo_child`).
    pub loop_echoes: u64,
}

fn row_of(g: &dyn GraphRead, id: PosId) -> Row {
    Row { id, core: g.core(id), nodes_invested: g.ext(id).map(|e| e.nodes_invested).unwrap_or(0) }
}

fn stored_of(g: &dyn GraphRead, id: PosId) -> Backed {
    Backed::stored(&g.core(id), &g.ext(id).unwrap_or_default())
}

/// BKD-7.2 `_decide_level`: what one level writes for `rows`, without
/// writing or buying anything.
pub fn decide_level(
    g: &dyn GraphRead,
    rows: &[Row],
    loops: &mut dyn LoopRules,
    echo_plies: u16,
    early_echo: bool,
    sticky: bool,
) -> LevelDecision {
    let mut buf: Vec<Edge> = Vec::new();
    let mut children: LevelChildren = BTreeMap::new();
    for r in rows {
        let kids = children_of_with(g, r.id, &mut buf, echo_plies);
        if !kids.is_empty() {
            children.insert(r.id, kids);
        }
    }
    let open_rows: Vec<PosId> = rows.iter().filter(|r| status_eval(r.core.status()).is_none()).map(|r| r.id).collect();
    // Step 2: mark returning children (LOOP-1.1).
    let (marked, elsewhere) = loops.mark_returning(g, &mut children);
    let returning: Vec<PosId> = {
        let mut v: Vec<PosId> = marked.into_iter().filter(|p| open_rows.contains(p)).collect();
        v.sort();
        v.dedup();
        v
    };
    // Step 3: returns / circular for the ties of this level (BKD-6.4).
    let elsewhere: HashSet<(PosId, Move)> = elsewhere.into_iter().collect();
    for (parent, kids) in children.iter_mut() {
        for k in kids.iter_mut() {
            k.returns = k.cycles;
            k.circular = elsewhere.contains(&(*parent, k.mv));
        }
    }
    // Step 4: value returning children on the line that returns (LOOP-2.1).
    loops.value_returning(g, &mut children, &open_rows);
    // Step 5: the showcases of the rows with a gap (the bound from the derived
    // word, the lines from the text only when a floor beats it: `derived.rs`).
    let mut showcases: BTreeMap<PosId, Showcase> = BTreeMap::new();
    for r in rows {
        let kids: &[ChildValue] = children.get(&r.id).map(Vec::as_slice).unwrap_or(&[]);
        let gap = !r.core.expanded() || kids.iter().any(|c| c.value.is_none() || c.floor);
        if gap {
            showcases.insert(r.id, crate::derived::showcase_for_row(g, r.id, kids, crate::conv::stm_white(&r.core)));
        }
    }
    // Step 6: decide each row.
    let mut discrepancies = Vec::new();
    let mut cycle_picks = Vec::new();
    let mut decided: BTreeMap<PosId, Backed> = BTreeMap::new();
    let empty = Showcase::default();
    let mut loop_echoes = 0u64;
    for r in rows {
        loops.wrote(r.id, r.core.backed_move);
        let show = showcases.get(&r.id).unwrap_or(&empty);
        let mut none: Vec<ChildValue> = Vec::new();
        let kids = children.get_mut(&r.id).unwrap_or(&mut none);
        let (mut disc, mut picks) = (Vec::new(), Vec::new());
        let mut d = backed_for(r, kids, Some(&mut disc), show, Some(&mut picks));
        if early_echo {
            // A loop echo (see `loop_echo_child`): the child is read as an
            // echo now, as BKD-1.3 would read it once its distance passed
            // the cut, and the row is decided again.
            let stored_plies = r.core.backed_plies as i64;
            for _ in 0..kids.len() {
                let Some(i) = loop_echo_child(g, r.id, kids, &d, stored_plies, echo_plies) else { break };
                kids[i] = crate::backed::echo_read(g, r.id, &kids[i]);
                loop_echoes += 1;
                disc.clear();
                picks.clear();
                d = backed_for(r, kids, Some(&mut disc), show, Some(&mut picks));
            }
        }
        if sticky && let Some(stuck) = sticky_tie(r, kids, &d, show) {
            d = stuck;
        }
        discrepancies.extend(disc);
        cycle_picks.extend(picks);
        loops.wrote(r.id, d.mv);
        decided.insert(r.id, d);
    }
    // Step 7: pointer loops (LOOP-3.1, LOOP-4.1).
    let verdict = loops.open_pointer_loops(g, rows, &mut children, &mut decided, &showcases, &mut cycle_picks);
    let ruled: HashSet<PosId> = verdict.ruled.into_iter().collect();
    // Step 8: rows that wait (BKD-7.3).
    let stored: HashMap<PosId, Backed> = rows.iter().map(|r| (r.id, stored_of(g, r.id))).collect();
    let waiting = rows_that_wait(rows, &children, &decided, &stored, &ruled);
    LevelDecision { children, decided, waiting, wake: verdict.wake, returning, discrepancies, cycle_picks, loop_echoes }
}

/// BKD-7.3 `_rows_that_wait`.
pub fn rows_that_wait(
    rows: &[Row],
    children: &LevelChildren,
    decided: &BTreeMap<PosId, Backed>,
    stored: &HashMap<PosId, Backed>,
    ruled: &HashSet<PosId>,
) -> BTreeSet<PosId> {
    let changed: HashSet<PosId> = decided.iter().filter(|(k, v)| stored[*k] != **v).map(|(k, _)| *k).collect();
    let moved: HashSet<PosId> = changed
        .iter()
        .copied()
        .filter(|k| {
            let (d, s) = (decided[k], stored[k]);
            (d.value, d.plies, d.quality) != (s.value, s.plies, s.quality)
        })
        .collect();
    let mut stands_on: BTreeMap<PosId, PosId> = BTreeMap::new();
    for r in rows {
        let mv = decided[&r.id].mv;
        if !changed.contains(&r.id) || mv.is_none() || ruled.contains(&r.id) {
            continue;
        }
        if let Some(c) = children.get(&r.id).and_then(|ks| ks.iter().find(|c| c.mv == mv))
            && moved.contains(&c.id)
            && !c.cycles
            && !c.returns
        {
            stands_on.insert(r.id, c.id);
        }
    }
    let mut writes: HashMap<PosId, bool> = HashMap::new();
    for &start in stands_on.keys() {
        let mut chain: Vec<PosId> = Vec::new();
        let mut node = start;
        while stands_on.contains_key(&node) && !writes.contains_key(&node) && !chain.contains(&node) {
            chain.push(node);
            node = stands_on[&node];
        }
        let mut below;
        if let Some(at) = chain.iter().position(|&k| k == node) {
            for &k in &chain[at..] {
                writes.insert(k, true);
            }
            chain.truncate(at);
            below = true;
        } else {
            below = writes.get(&node).copied().unwrap_or(true);
        }
        for &k in chain.iter().rev() {
            below = !below;
            writes.insert(k, below);
        }
    }
    writes.into_iter().filter(|(_, w)| !w).map(|(k, _)| k).collect()
}

/// BKD-8.2 `_parents_to_wake`, in id order: every parent of every rewritten
/// row.  (v1 split the rows by its noise cut, BKD-8.1, and woke only the
/// parents standing on a row whose value moved by less than
/// `BACKED_EPSILON_CP`; D2 dropped the cut.)
pub fn parents_to_wake(g: &dyn GraphRead, written: &[PosId]) -> Vec<PosId> {
    let mut keys: Vec<PosId> = written.to_vec();
    keys.sort();
    keys.dedup();
    let mut out: BTreeSet<PosId> = BTreeSet::new();
    let mut pbuf = Vec::new();
    for child in keys {
        pbuf.clear();
        g.parents(child, &mut pbuf);
        out.extend(pbuf.iter().copied());
    }
    out.into_iter().collect()
}

fn write_backed(g: &mut dyn GraphWrite, id: PosId, b: &Backed) -> Result<(), av2_model::graph::GraphError> {
    let mut core = g.core(id);
    core.backed_eval = b.value.map(|v| v as i16).unwrap_or(NO_CP);
    core.backed_move = b.mv;
    core.backed_plies = b.plies.clamp(0, u16::MAX as i64) as u16;
    g.put_core(id, core)?;
    let ext = g.ext(id);
    if ext.is_some() || b.quality != 0 {
        let mut e = ext.unwrap_or_default();
        e.backed_nodes = b.quality;
        g.put_ext(id, e)?;
    }
    Ok(())
}

fn dedup_in_order(v: impl IntoIterator<Item = PosId>) -> Vec<PosId> {
    let mut seen = HashSet::new();
    v.into_iter().filter(|k| seen.insert(*k)).collect()
}

// The arguments are the fields of v1's guard event, passed through as they are.
#[allow(clippy::too_many_arguments)]
fn guard_event(
    effects: &mut dyn Effects,
    reason: GuardReason,
    keys: &[PosId],
    processed: u64,
    plies: u64,
    seeds: usize,
    generation: u32,
    dropped: Option<u64>,
) {
    let mut k: Vec<PosId> = keys.to_vec();
    k.sort();
    k.dedup();
    let left = k.len() as u64;
    k.truncate(BACKED_GUARD_KEYS);
    effects.event(Event::BackedGuard { reason, processed, plies, seed_count: seeds as u64, generation, left, keys: k, dropped });
}

/// An ascent between two levels: everything it remembers.  [`climb`] starts
/// from one and may stop at another, so that a long ascent is written in
/// several batches and other work gets in between.  With no other write in
/// between the result is that of the ascent in one go.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AscentPause {
    frontier: Vec<PosId>,
    visits: HashMap<PosId, u32>,
    left_values: HashMap<PosId, Vec<Option<i32>>>,
    report: AscentReport,
    dropped: Vec<PosId>,
    returning: BTreeSet<PosId>,
    settling: bool,
    looked: HashSet<PosId>,
    plies: u64,
    seeds: usize,
    loops: LoopsPause,
}

impl AscentPause {
    /// An ascent that has not begun.
    pub fn start(seeds: &[PosId]) -> AscentPause {
        AscentPause { frontier: dedup_in_order(seeds.iter().copied()), seeds: seeds.len(), ..Default::default() }
    }

    /// The positions still to decide.
    pub fn frontier(&self) -> &[PosId] {
        &self.frontier
    }
}

/// How a call of [`climb`] ended.
pub enum Climb {
    Done(AscentReport),
    Paused(Box<AscentPause>),
}

/// BKD-7.1 `backup_backed_evals`: recompute the backed value from `seeds` and
/// climb while it matters.
pub fn backup_backed_evals(
    g: &mut dyn GraphWrite,
    seeds: &[PosId],
    opts: AscentOpts,
    env: &mut AscentEnv,
) -> Result<AscentReport, av2_model::graph::GraphError> {
    match climb(g, AscentPause::start(seeds), opts, env, u64::MAX)? {
        Climb::Done(r) => Ok(r),
        Climb::Paused(_) => unreachable!("an ascent without a slice does not pause"),
    }
}

/// [`backup_backed_evals`] from `at`, pausing before a level once this call
/// has decided `slice` rows.
pub fn climb(
    g: &mut dyn GraphWrite,
    at: AscentPause,
    opts: AscentOpts,
    env: &mut AscentEnv,
    slice: u64,
) -> Result<Climb, av2_model::graph::GraphError> {
    let cfg = env.cfg;
    let max_plies = opts.max_plies.unwrap_or(cfg.backed_max_plies);
    let AscentPause {
        mut frontier,
        mut visits,
        mut left_values,
        mut report,
        mut dropped,
        mut returning,
        mut settling,
        mut looked,
        mut plies,
        seeds,
        loops,
    } = at;
    let mut guard: Option<GuardReason> = None;
    let mut left: Vec<PosId> = Vec::new();
    if plies == 0 {
        env.loops.begin_ascent();
    } else {
        env.loops.resume_ascent(&*g, loops);
    }
    let stop_at = report.processed.saturating_add(slice.max(1));
    let n = g.len();
    loop {
        if frontier.is_empty() {
            break;
        }
        if report.processed >= stop_at && plies < max_plies {
            let loops = env.loops.pause_ascent();
            return Ok(Climb::Paused(Box::new(AscentPause {
                frontier,
                visits,
                left_values,
                report,
                dropped,
                returning,
                settling,
                looked,
                plies,
                seeds,
                loops,
            })));
        }
        if plies >= max_plies {
            guard = Some(GuardReason::PlyGuard);
            left = frontier.clone();
            break;
        }
        plies += 1;
        // Rows of the frontier, in id order (D3), proven ones out with open_only.
        let mut ids: Vec<PosId> = frontier.iter().copied().filter(|k| k.0 < n).collect();
        ids.sort();
        let rows: Vec<Row> =
            ids.into_iter().map(|id| row_of(&*g, id)).filter(|r| !opts.open_only || r.core.status() == Status::Unknown).collect();
        if rows.is_empty() {
            break;
        }
        report.processed += rows.len() as u64;
        let mut level = decide_level(&*g, &rows, &mut *env.loops, env.cfg.echo_plies, env.cfg.early_loop_echo, env.cfg.sticky_long_ties);
        report.loop_echoes += level.loop_echoes;
        if !env.cfg.waiting {
            level.waiting.clear();
        }
        returning.extend(level.returning.iter().copied());
        let mut dirty: Vec<(PosId, Backed)> = Vec::new();
        for r in &rows {
            if level.waiting.contains(&r.id) {
                env.loops.wrote(r.id, r.core.backed_move);
                continue;
            }
            let d = level.decided[&r.id];
            let stored = stored_of(&*g, r.id);
            if stored == d {
                report.rested_keys.push(r.id);
                // BKD-3.5: the last reply's search may leave the value as it
                // was and still make it one the parents can take.
                if d.value.is_some() && crate::backed::replies_searched(&*g, r.id) {
                    level.wake.extend(parents_to_wake(&*g, &[r.id]));
                }
                continue;
            }
            if cfg.hold_oscillations && d.value != stored.value {
                // A value this row already left in this ascent: the climb
                // is going round a cycle of values (see `RulesConfig::
                // hold_oscillations`); the row keeps what it stores.
                let left = left_values.entry(r.id).or_default();
                // A few returns are a level-by-level climb settling (a row
                // decided from a child before another child's news arrives);
                // a cycle comes back again and again.
                if left.len() >= OSCILLATION_WRITES && left.contains(&d.value) {
                    report.oscillations += 1;
                    env.loops.wrote(r.id, r.core.backed_move);
                    report.rested_keys.push(r.id);
                    continue;
                }
                left.push(stored.value);
            }
            env.loops.wrote(r.id, d.mv);
            dirty.push((r.id, d));
        }
        if !dirty.is_empty() {
            for (id, d) in &dirty {
                write_backed(g, *id, d)?;
            }
            report.changed += dirty.len() as u64;
            report.written_keys.extend(dirty.iter().map(|(k, _)| *k));
        }
        report.bought += queue_quality_convergence(&*g, &level.discrepancies, cfg, &mut *env.tasks, &mut *env.effects);
        report.bought += queue_cycle_disambiguation(&*g, &level.cycle_picks, cfg, &mut *env.tasks, &mut *env.effects);
        let mut wake: Vec<PosId> = {
            let mut w: Vec<PosId> = level.wake.clone();
            w.sort();
            w.dedup();
            w.into_iter().filter(|k| !looked.contains(k)).collect()
        };
        looked.extend(wake.iter().copied());
        wake.extend(level.waiting.iter().copied());
        if dirty.is_empty() {
            if !wake.is_empty() {
                frontier = wake;
                continue;
            }
            // BKD-7.6 the settling look.
            if settling || returning.is_empty() {
                frontier.clear();
                break;
            }
            frontier = std::mem::take(&mut returning).into_iter().collect();
            settling = true;
            continue;
        }
        settling = false;
        let written: Vec<PosId> = dirty.iter().map(|(k, _)| *k).collect();
        let woken = parents_to_wake(&*g, &written);
        if report.processed >= cfg.backed_max_nodes {
            guard = Some(GuardReason::NodeBudget);
            left = woken.into_iter().chain(wake).collect();
            break;
        }
        frontier = Vec::new();
        for k in dedup_in_order(woken.into_iter().chain(wake)) {
            let seen = visits.get(&k).copied().unwrap_or(0);
            if seen < cfg.backed_max_revisits {
                visits.insert(k, seen + 1);
                frontier.push(k);
            } else {
                dropped.push(k);
            }
        }
    }
    report.levels = plies;
    if let Some(reason) = guard {
        guard_event(&mut *env.effects, reason, &left, report.processed, plies, seeds, opts.generation, None);
        if reason == GuardReason::PlyGuard {
            report.carry = left.clone();
        }
    }
    if !dropped.is_empty() {
        guard_event(
            &mut *env.effects,
            GuardReason::RevisitCap,
            &dropped,
            report.processed,
            plies,
            seeds,
            opts.generation,
            Some(dropped.len() as u64),
        );
    }
    report.guard = guard.or(if dropped.is_empty() { None } else { Some(GuardReason::RevisitCap) });
    let mut all: HashSet<PosId> = left.iter().copied().collect();
    all.extend(dropped.iter().copied());
    report.left = all.len() as u64;
    Ok(Climb::Done(report))
}

/// BKD-12.1 `stale_backed_rows`: the open rows among `keys` that one level
/// of the ascent would rewrite now, as `(key, stored, decided)` in id order.
/// Writes and buys nothing.
pub fn stale_backed_rows(g: &dyn GraphRead, keys: &[PosId], loops: &mut dyn LoopRules) -> Vec<(PosId, Backed, Backed)> {
    stale_backed_rows_with(g, keys, loops, true)
}

/// [`stale_backed_rows`] with `early_loop_echo` as the ascent's
/// `RulesConfig::early_loop_echo` (the replay probe compares both).
pub fn stale_backed_rows_with(
    g: &dyn GraphRead,
    keys: &[PosId],
    loops: &mut dyn LoopRules,
    early_loop_echo: bool,
) -> Vec<(PosId, Backed, Backed)> {
    stale_rows(g, keys, loops, crate::config::BACKED_ECHO_PLIES, early_loop_echo, true)
}

/// [`stale_backed_rows`] deciding the level exactly as an ascent run with
/// `cfg` does (`echo_plies`, `early_loop_echo`, `sticky_long_ties`): a row
/// that ascent would rewrite with what it stores is not reported.  The
/// sweep's check (BKD-12.2) uses this, so that what it finds stale is what
/// its repair ascent changes.
pub fn stale_backed_rows_for(
    g: &dyn GraphRead,
    keys: &[PosId],
    loops: &mut dyn LoopRules,
    cfg: &RulesConfig,
) -> Vec<(PosId, Backed, Backed)> {
    stale_rows(g, keys, loops, cfg.echo_plies, cfg.early_loop_echo, cfg.sticky_long_ties)
}

fn stale_rows(
    g: &dyn GraphRead,
    keys: &[PosId],
    loops: &mut dyn LoopRules,
    echo_plies: u16,
    early_loop_echo: bool,
    sticky_long_ties: bool,
) -> Vec<(PosId, Backed, Backed)> {
    let mut ids: Vec<PosId> = dedup_in_order(keys.iter().copied()).into_iter().filter(|k| k.0 < g.len()).collect();
    ids.sort();
    let rows: Vec<Row> = ids.into_iter().map(|id| row_of(g, id)).filter(|r| r.core.status() == Status::Unknown).collect();
    if rows.is_empty() {
        return Vec::new();
    }
    loops.begin_ascent();
    let level = decide_level(g, &rows, loops, echo_plies, early_loop_echo, sticky_long_ties);
    rows.iter()
        .filter_map(|r| {
            let stored = stored_of(g, r.id);
            let d = level.decided[&r.id];
            (d != stored).then_some((r.id, stored, d))
        })
        .collect()
}
