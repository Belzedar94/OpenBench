//! Budget sizing (PRI-5, also EXP-4): ladders, the visit ladder, the
//! short-mate clamp, MultiPV, the server-picked floor and the interior cap.
//! Pure functions of a position's columns.

use crate::consts::*;
use crate::env::PosInfo;

/// `(budget, multipv)` of a clamp (mate clamp or OR clamp).
pub type Clamp = (u64, u32);

/// `_mate_moves_to_plies(n, winner_is_white, stm_white)` (PRI-5.4).
pub fn mate_moves_to_plies(n: i64, winner_white: bool, stm_white: bool) -> Option<u32> {
    if n <= 0 {
        return Some(0);
    }
    let n = n as u64;
    Some(if winner_white == stm_white { (2 * n - 1) as u32 } else { (2 * n) as u32 })
}

/// `claimed_mate_plies(pos)` (PRI-5.4).
pub fn claimed_mate_plies(p: &PosInfo) -> Option<u32> {
    if let Some(m) = p.mate_in {
        return Some(m.max(0) as u32);
    }
    if let Some(mate) = p.first_line_mate {
        if mate != 0 {
            // Exactly as v1: `_mate_moves_to_plies(abs(mate), mate > 0, stm_white)`
            // (the sign is read as "White wins").
            return mate_moves_to_plies(mate.abs(), mate > 0, p.white_to_move);
        }
        return None;
    }
    if let Some(cp) = p.eval_cp {
        let a = cp.abs();
        if a > TB_CLAMP_CEILING && a < 10000 {
            return mate_moves_to_plies((10000 - a) as i64, cp > 0, p.white_to_move);
        }
    }
    None
}

/// `_short_mate_clamp(pos)` (PRI-5.4).
pub fn short_mate_clamp(p: &PosInfo) -> Option<Clamp> {
    let plies = claimed_mate_plies(p)?;
    if plies > MATE_CLAMP_PLIES {
        return None;
    }
    let budget = (MATE_CLAMP_NODES_PER_PLY * plies as u64).clamp(MATE_CLAMP_MIN_NODES, MATE_CLAMP_MAX_NODES);
    Some((budget, MATE_CLAMP_MULTIPV))
}

/// `budget_for(pos)` (PRI-5.3).
pub fn budget_for(p: &PosInfo) -> u64 {
    let mut budget = VISIT_LADDER[(p.visits.max(0) as usize).min(4)];
    if let Some((c, _)) = short_mate_clamp(p) {
        return budget.max(c);
    }
    if p.eval_cp.unwrap_or(0).abs() >= MATE_BAND {
        budget = budget.max(FIRST_SEARCH_NODES);
    }
    budget
}

/// `multipv_for(visits, budget_nodes, seeding, clamp)` (PRI-5.5).
pub fn multipv_for(visits: i32, budget: Option<u64>, seeding: bool, clamp: Option<Clamp>) -> u32 {
    if seeding {
        return 5;
    }
    if let (Some((cb, cm)), Some(b)) = (clamp, budget)
        && b <= cb
    {
        return cm;
    }
    if let Some(b) = budget
        && visits >= 1
        && b >= DEPTH_BUDGET_THRESHOLD
    {
        return DEPTH_MULTIPV;
    }
    if visits < 3 { 5 } else { 3 }
}

/// Whether [`white_lines`] is on.
static WHITE_LINES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set [`white_lines`] (server startup only; `AV2_WHITE_LINES`).
pub fn set_white_lines(on: bool) {
    WHITE_LINES.store(on, std::sync::atomic::Ordering::Relaxed)
}

/// The lines a search goes out with (math_god, 31-Dec-2026).  With White to
/// move one winning move is enough, and 5 lines took twice the nodes of 2 to
/// find it: at most 2 from 128M on and 1 from 2B on.  The first look of 64M
/// keeps its 5, for the candidate moves.  With Black to move every reply must
/// fall, and fewer lines saved nothing.
pub fn white_lines(white_to_move: bool, budget: u64, lines: u32) -> u32 {
    let most = match budget {
        _ if !white_to_move || !WHITE_LINES.load(std::sync::atomic::Ordering::Relaxed) => return lines,
        0..WHITE_TWO_LINES_FROM => return lines,
        WHITE_TWO_LINES_FROM..WHITE_ONE_LINE_FROM => 2,
        _ => 1,
    };
    lines.min(most)
}

/// `caps_interior(pos, budget)` (PRI-5.7).
pub fn caps_interior(p: Option<&PosInfo>, budget: u64, interior_deep_rungs: bool) -> bool {
    match p {
        Some(p) => budget > AUTO_INTERIOR_MAX_NODES && p.backed_move && !interior_deep_rungs,
        None => false,
    }
}

/// The pieces whose first search is small: `lowest << 8 | highest`, 0: none.
static SMALL_FIRST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The numbers of pieces whose first search is [`SMALL_FIRST_NODES`]
/// (`AV2_SMALL_FIRST`, read once at startup; off by default).
pub fn small_first() -> Option<(u32, u32)> {
    let v = SMALL_FIRST.load(std::sync::atomic::Ordering::Relaxed);
    (v != 0).then_some((v >> 8, v & 0xff))
}

/// Set [`small_first`] (server startup only).
pub fn set_small_first(men: Option<(u32, u32)>) {
    SMALL_FIRST.store(men.map_or(0, |(lo, hi)| lo << 8 | hi), std::sync::atomic::Ordering::Relaxed)
}

/// `AV2_SMALL_FIRST`: `2-12` (from 2 to 12 pieces), `all`, or nothing.
pub fn parse_small_first(raw: &str) -> Result<Option<(u32, u32)>, String> {
    let bad = || format!("AV2_SMALL_FIRST={raw}: want `all`, `0` or two numbers of pieces such as `2-12`");
    match raw.trim() {
        "" | "0" => Ok(None),
        "all" => Ok(Some((2, 32))),
        s => {
            let (lo, hi) = s.split_once('-').ok_or_else(bad)?;
            let (lo, hi): (u32, u32) = (lo.trim().parse().map_err(|_| bad())?, hi.trim().parse().map_err(|_| bad())?);
            if (2..=hi).contains(&lo) && hi <= 32 { Ok(Some((lo, hi))) } else { Err(bad()) }
        }
    }
}

/// The size of the first search of a position with this number of pieces.
pub fn first_search(men: impl FnOnce() -> Option<u32>) -> u64 {
    match small_first() {
        Some((lo, hi)) if men().is_some_and(|n| (lo..=hi).contains(&n)) => SMALL_FIRST_NODES,
        _ => FIRST_SEARCH_NODES,
    }
}

/// The sizes a request may name: [`REQUEST_BUDGET_LADDER`], and the small
/// first search where there is one.
pub fn request_sizes() -> Vec<u64> {
    small_first().map(|_| SMALL_FIRST_NODES).into_iter().chain(REQUEST_BUDGET_LADDER).collect()
}

/// `server_picked_budget(budget, clamp, pos)` (PRI-5.6).
pub fn server_picked_budget(budget: u64, clamp: Option<Clamp>, p: Option<&PosInfo>, interior_deep_rungs: bool) -> u64 {
    if let Some((cb, _)) = clamp
        && budget <= cb
    {
        return budget;
    }
    let mut b = budget;
    if caps_interior(p, b, interior_deep_rungs) {
        b = AUTO_INTERIOR_MAX_NODES;
    }
    b.max(SERVER_PICKED_MIN_NODES)
}

/// `_next_rung(completed_max)` (PRI-5.8, Q-6.3).
pub fn next_rung(completed_max: Option<u64>) -> u64 {
    match completed_max {
        None => REQUEST_BUDGET_LADDER[0],
        Some(c) => REQUEST_BUDGET_LADDER.iter().copied().find(|&r| r > c).unwrap_or(TOP_REQUEST_BUDGET),
    }
}

/// `_rung_at_least(nodes)` (PRI-5.8).
pub fn rung_at_least(nodes: u64) -> u64 {
    BUDGET_LADDER.iter().copied().find(|&r| r >= nodes).unwrap_or(TOP_REQUEST_BUDGET)
}

/// `_rung_matching(nodes)` (PRI-5.8): first rung with `nodes <= rung * 1.01`.
pub fn rung_matching(nodes: u64) -> u64 {
    BUDGET_LADDER.iter().copied().find(|&r| (nodes as f64) <= (r as f64) * (1.0 + RUNG_OVERSHOOT_TOLERANCE)).unwrap_or(TOP_REQUEST_BUDGET)
}

/// What the value walker quotes (PRI-4.8 `value_budget`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValueArm {
    Rung,
    Cycle,
    Backup,
    Explore,
    Spine,
    Bottleneck,
    Other(String),
}

pub fn value_budget(arm: &ValueArm, floor_nodes: Option<u64>) -> u64 {
    match arm {
        ValueArm::Rung => next_rung(floor_nodes),
        // v1 raises on None; 0 gives the first rung.
        ValueArm::Cycle => rung_at_least(floor_nodes.unwrap_or(0)),
        ValueArm::Backup => VALUE_BACKUP_NODES,
        ValueArm::Explore => VALUE_EXPLORE_NODES,
        _ => VALUE_SPINE_NODES,
    }
}

/// `ladder_exhausted` (Q-6.3) given the bought rung.
pub fn ladder_exhausted(open: bool, completed_max: Option<u64>) -> bool {
    open && completed_max.map(|c| c >= TOP_REQUEST_BUDGET).unwrap_or(false)
}

static REBUY_GUARD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// jean, 20-Dec-2026: an automatic search never buys again a budget the
/// position has already been searched at (v1, and v2 until then, pick the
/// budget by visit count alone, so a second or third visit re-bought the
/// 128M floor over a 128M search).  On by default; the server reads
/// `AV2_AUTO_REBUY_GUARD` (`0` turns it off) once at startup.  The minted
/// tasks are logged as tasks, so a replay does not depend on the switch.
pub fn rebuy_guard() -> bool {
    REBUY_GUARD.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set [`rebuy_guard`] (server startup only).
pub fn set_rebuy_guard(on: bool) {
    REBUY_GUARD.store(on, std::sync::atomic::Ordering::Relaxed)
}

/// The automatic budget after [`rebuy_guard`]: `budget` (the server's pick)
/// when it is above the position's deepest search `searched`; otherwise the
/// first rung of [`BUDGET_LADDER`] above that search, through the same
/// server pick; `None` when even that pick cannot go above it (an interior
/// position held at the first search, or the top rung), and the selector looks
/// elsewhere.  A mate clamp's budget is the proof's own and is left as is.
pub fn past_searched(
    budget: u64,
    searched: Option<u64>,
    clamp: Option<Clamp>,
    p: Option<&PosInfo>,
    interior_deep_rungs: bool,
) -> Option<u64> {
    let Some(s) = searched else { return Some(budget) };
    if clamp.is_some() || budget > s || !rebuy_guard() {
        return Some(budget);
    }
    let up = BUDGET_LADDER.iter().copied().find(|&r| r > s)?;
    let b = server_picked_budget(up, None, p, interior_deep_rungs);
    (b > s).then_some(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos() -> PosInfo {
        PosInfo { exists: true, white_to_move: true, ..Default::default() }
    }

    /// The first search is 64M (poll of 25-Dec-2026): what the smaller size
    /// must not set off, and the positions searched at 128M before it.
    #[test]
    fn a_first_search_of_64m() {
        use crate::{backlog, repair, sweep};
        assert_eq!(next_rung(None), 64_000_000);
        assert_eq!(next_rung(Some(64_000_000)), 128_000_000);
        assert_eq!(next_rung(Some(128_000_000)), 512_000_000, "searched before the change");
        // Inside a line one search is enough, of either size.
        let interior = PosInfo { backed_move: true, ..pos() };
        for searched in [64_000_000, 128_000_000] {
            assert_eq!(past_searched(64_000_000, Some(searched), None, Some(&interior), false), None);
        }
        // Low depth at 64M is no reason to repeat it; at 128M it still is.
        let shown = |b: u64| serde_json::json!([{"_budget": b, "eval_cp": 30, "mate": null, "raw": "info depth 15 multipv 1 score cp 30 pv e2e4", "pv": ["e2e4"]}]);
        assert_eq!(repair::shallow_showcase(Some(&shown(64_000_000))), None);
        assert_eq!(repair::shallow_showcase(Some(&shown(128_000_000))), Some(128_000_000));
        // The sweep takes both; a backlog place is still 128M.
        assert!(sweep::searched_once(1, 64_000_700) && sweep::searched_once(1, 128_001_500));
        assert_eq!((backlog::places_of(64_000_000), backlog::places_of(backlog::ADOPT_BUDGET)), (0.5, 1.0));
    }

    #[test]
    fn an_automatic_search_steps_past_what_is_searched() {
        let p = pos();
        let leaf = Some(&p);
        // Nothing searched, or a pick above the search: unchanged.
        assert_eq!(past_searched(128_000_000, None, None, leaf, false), Some(128_000_000));
        assert_eq!(past_searched(512_000_000, Some(128_000_000), None, leaf, false), Some(512_000_000));
        // A second 128M over a 128M (23c8c1d5, 19-Dec): the next rung.
        assert_eq!(past_searched(128_000_000, Some(128_000_000), None, leaf, false), Some(512_000_000));
        assert_eq!(past_searched(128_000_000, Some(200_000_000), None, leaf, false), Some(512_000_000));
        // The top rung already searched: nothing to buy.
        assert_eq!(past_searched(2_000_000_000, Some(2_000_000_000), None, leaf, false), None);
        // An interior position is held at 128M: nothing to buy over a 128M...
        let interior = PosInfo { backed_move: true, ..pos() };
        assert_eq!(past_searched(128_000_000, Some(128_000_000), None, Some(&interior), false), None);
        // ...unless interior positions may climb the rungs.
        assert_eq!(past_searched(128_000_000, Some(128_000_000), None, Some(&interior), true), Some(512_000_000));
        // A mate clamp's budget is the proof's own.
        assert_eq!(past_searched(4_000_000, Some(128_000_000), Some((4_000_000, 1)), leaf, false), Some(4_000_000));
    }

    #[test]
    fn ladders_and_rungs() {
        assert_eq!(next_rung(None), 64_000_000);
        assert_eq!(next_rung(Some(128_000_000)), 512_000_000);
        assert_eq!(next_rung(Some(200_000_000)), 512_000_000);
        assert_eq!(next_rung(Some(2_000_000_000)), 2_000_000_000);
        assert_eq!(rung_at_least(9_000_000), 32_000_000);
        assert_eq!(rung_at_least(3_000_000_000), 2_000_000_000);
        // test_backlog.py::Adopting::test_the_price_beats_the_search_it_redoes
        assert_eq!(rung_matching(512_000_099), 512_000_000);
        assert_eq!(rung_matching(517_120_000), 512_000_000);
        assert_eq!(rung_matching(517_120_001), 2_000_000_000);
    }

    #[test]
    fn multipv_policy() {
        // test_multipv_policy.py::MultipvPolicyTests
        assert_eq!(multipv_for(0, Some(2_000_000_000), false, None), 5);
        assert_eq!(multipv_for(1, Some(512_000_000), false, None), 2);
        assert_eq!(multipv_for(1, Some(128_000_000), false, None), 5);
        assert_eq!(multipv_for(3, Some(128_000_000), false, None), 3);
        assert_eq!(multipv_for(3, None, true, None), 5);
        assert_eq!(multipv_for(2, Some(8_000_000), false, Some((8_000_000, 1))), 1);
        assert_eq!(multipv_for(2, Some(128_000_000), false, Some((8_000_000, 1))), 5);
    }

    #[test]
    fn short_mate_clamp_shape() {
        // test_mate_clamp.py::ShortMateClampShapeTests
        let mut p = pos();
        p.mate_in = Some(1);
        assert_eq!(short_mate_clamp(&p), Some((4_000_000, 1)));
        p.mate_in = Some(0);
        assert_eq!(short_mate_clamp(&p), Some((2_000_000, 1)));
        p.mate_in = Some(6);
        assert_eq!(short_mate_clamp(&p), Some((24_000_000, 1)));
        p.mate_in = Some(7);
        assert_eq!(short_mate_clamp(&p), None);
        // A first line `mate 2` with the side to move winning: 3 plies.
        let mut q = pos();
        q.first_line_mate = Some(2);
        assert_eq!(claimed_mate_plies(&q), Some(3));
        q.first_line_mate = Some(-2);
        assert_eq!(claimed_mate_plies(&q), Some(4));
        // The first current line has no mate: no distance, even with a mate eval.
        q.first_line_mate = Some(0);
        q.eval_cp = Some(9_997);
        assert_eq!(claimed_mate_plies(&q), None);
        // Band above the tables, below a proven win.
        let mut r = pos();
        r.eval_cp = Some(9_998);
        assert_eq!(claimed_mate_plies(&r), Some(3));
        // test_mate_clamp.py::MateDistanceUnitTests::test_a_proven_win_without_a_stated_distance_is_not_a_claim
        r.eval_cp = Some(10_000);
        assert_eq!(claimed_mate_plies(&r), None);
    }

    #[test]
    fn budget_for_carve_out() {
        // test_mate_clamp.py::BudgetForCarveOutTests
        let mut p = pos();
        p.eval_cp = Some(9_998);
        assert_eq!(budget_for(&p), 12_000_000); // short claim replaces the band jump
        p.eval_cp = Some(9_200);
        assert_eq!(budget_for(&p), 64_000_000); // band without distance keeps the jump
        p.eval_cp = Some(50);
        assert_eq!(budget_for(&p), 8_000_000);
        p.visits = 4;
        p.eval_cp = Some(9_998);
        assert_eq!(budget_for(&p), 2_000_000_000); // the visit ladder takes over
    }

    #[test]
    fn server_floor_and_interior() {
        // test_idle_pool_budget.py::RuleTests, test_sweep.py::InteriorRungRuleTests
        let mut p = pos();
        assert_eq!(server_picked_budget(8_000_000, None, Some(&p), false), 64_000_000);
        assert_eq!(server_picked_budget(4_000_000, Some((4_000_000, 1)), Some(&p), false), 4_000_000);
        assert_eq!(server_picked_budget(32_000_000, Some((4_000_000, 1)), Some(&p), false), 64_000_000);
        p.backed_move = true;
        assert_eq!(server_picked_budget(2_000_000_000, None, Some(&p), false), 64_000_000);
        assert_eq!(server_picked_budget(2_000_000_000, None, None, false), 2_000_000_000);
        assert_eq!(server_picked_budget(2_000_000_000, None, Some(&p), true), 2_000_000_000);
        p.backed_move = false;
        assert_eq!(server_picked_budget(512_000_000, None, Some(&p), false), 512_000_000);
    }

    #[test]
    fn value_budgets() {
        assert_eq!(value_budget(&ValueArm::Rung, None), 64_000_000);
        assert_eq!(value_budget(&ValueArm::Rung, Some(128_000_000)), 512_000_000);
        assert_eq!(value_budget(&ValueArm::Cycle, Some(100_000_000)), 128_000_000);
        assert_eq!(value_budget(&ValueArm::Backup, None), 32_000_000);
        assert_eq!(value_budget(&ValueArm::Explore, None), 8_000_000);
        assert_eq!(value_budget(&ValueArm::Spine, None), 64_000_000);
    }
}
