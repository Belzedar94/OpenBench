//! The walk down the completed searches shared by the idle repair and the
//! autosolve arms (Q-10.27, SOL-4.8).
//!
//! v1 read `AnalysisTask(id < cursor, id >= floor, state=COMPLETED)` newest
//! first, at most `scan` rows, and kept the cursor in a file per arm.  The
//! cursor is writer state here (`arm_state`).  The rows are the queue's own
//! retained rows plus the rows it folded out of memory (COMPLETED, a
//! generation below the position's visits: final), which live in the task
//! history (the projection), not in the writer.  So the step's input carries
//! the history rows of its window ([`WalkStep::history`]): the reader asks
//! [`QueueState::walk_window`] where the walk stands, reads the history in
//! `[floor, cursor)`, and sends the step.  The writer merges those rows with
//! the rows it still holds (its own copy wins), so the result is exactly
//! v1's read whatever the projection's lag.

use crate::arm_state::WalkArm;
use crate::consts::*;
use crate::model::TState;
use crate::state::QueueState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `REPAIR_BACKLOG_SCAN` / `AUTOSOLVE_BACKLOG_SCAN`.
pub const WALK_SCAN: usize = 200;
/// `REPAIR_BACKLOG_WINDOW` / `AUTOSOLVE_BACKLOG_WINDOW`.
pub const WALK_WINDOW: u64 = 2_000;

/// A COMPLETED task row of the history: `(id, position, nodes_searched)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct HistoryRow {
    pub id: u64,
    pub pos: u64,
    pub nodes_searched: u64,
}

/// One step of a history walk (`drip_backlog(target, scan, window)`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WalkStep {
    pub arm: WalkArm,
    pub target: usize,
    pub scan: usize,
    pub window: u64,
    /// The cursor the reader read the history for (`walk_window`).  A
    /// step whose cursor is not the writer's any more (an older read copy)
    /// does nothing.
    pub cursor: u64,
    /// COMPLETED rows with `floor <= id < cursor` the writer may no longer
    /// hold.  Rows it holds are taken from its own state.
    #[serde(default)]
    pub history: Vec<HistoryRow>,
}

impl WalkStep {
    /// The selector service's step with v1's defaults (repair target 8,
    /// autosolve target `--autosolve-cap 16`, scan 200, window 2,000).
    pub fn new(q: &QueueState, arm: WalkArm, history: Vec<HistoryRow>) -> WalkStep {
        let target = match arm {
            WalkArm::Repair => crate::repair::REPAIR_BACKLOG_TARGET,
            WalkArm::Autosolve => crate::autosolve::AUTOSOLVE_BACKLOG_TARGET,
        };
        let (cursor, _) = q.walk_window(arm, WALK_WINDOW);
        WalkStep { arm, target, scan: WALK_SCAN, window: WALK_WINDOW, cursor, history }
    }
}

/// The rows a step reads, newest first, and where the next step resumes.
pub(crate) struct Walk {
    pub rows: Vec<(u64, u64)>,
    pub resume: u64,
}

impl QueueState {
    /// `(cursor, floor)` of the next step of a walk: the saved cursor, else
    /// `1 + max(AnalysisTask.id)` (the next id the writer hands out).
    pub fn walk_window(&self, arm: WalkArm, window: u64) -> (u64, u64) {
        let cursor = self.arms.walk_cursor(arm).unwrap_or(self.max_task_id() + 1);
        (cursor, cursor.saturating_sub(window))
    }

    /// The rows `AnalysisTask(id < cursor, id >= floor, state=COMPLETED,
    /// nodes_searched >= min_nodes).order_by('-id')[:scan]` and the resume
    /// point (`rows[-1].id` when the scan filled, else the floor).
    pub(crate) fn walk_rows(&self, step: &WalkStep, min_nodes: u64) -> Walk {
        let (cursor, floor) = (step.cursor, step.cursor.saturating_sub(step.window));
        let mut rows: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        for h in &step.history {
            if h.id >= floor && h.id < cursor && !self.tasks.contains_key(&h.id) {
                rows.insert(h.id, (h.pos, h.nodes_searched));
            }
        }
        for (&id, t) in self.tasks.range(floor..cursor) {
            if t.state == TState::Completed {
                rows.insert(id, (t.pos, t.nodes_searched));
            }
        }
        let rows: Vec<(u64, u64)> =
            rows.into_iter().rev().filter(|(_, (_, n))| *n >= min_nodes).map(|(id, (pos, _))| (id, pos)).take(step.scan).collect();
        let resume = if rows.len() >= step.scan && !rows.is_empty() { rows[rows.len() - 1].0 } else { floor };
        Walk { rows, resume }
    }

    /// `_save_backlog(resume if resume > 0 else None)`.
    pub(crate) fn save_walk_cursor(&mut self, arm: WalkArm, resume: u64) {
        self.set_walk_cursor(arm, (resume > 0).then_some(resume));
    }

    /// Is this step for where the walk stands now?
    pub(crate) fn walk_current(&self, step: &WalkStep) -> bool {
        step.cursor == self.walk_window(step.arm, step.window).0
    }

    /// `idle_repair.reset_backlog_state()` / `autosolve.reset_backlog_state()`
    /// (operator): forget where the walk stands (v1 deleted
    /// `idle_repair.json` / `autosolve.json` and the process memory), so the
    /// next step starts again from the newest search.  The other walk's
    /// cursor is untouched (one file per arm in v1).
    pub(crate) fn reset_backlog_state(&mut self, arm: WalkArm) {
        self.set_walk_cursor(arm, None);
    }

    /// Apply a history-walk step.
    pub(crate) fn history_walk_step(&mut self, step: &WalkStep, now: Ms, env: &dyn crate::env::QueueEnv) -> usize {
        match step.arm {
            WalkArm::Repair => self.repair_walk(step, now, env),
            WalkArm::Autosolve => self.autosolve_walk(step, now, env),
        }
    }
}
