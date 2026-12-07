//! REV-3.1 `_queue_disputed_reanalysis(pos)`: the deep reanalysis of a
//! refuted witness.
//!
//! The rules decide WHEN (a new dispute, MPV-2.7, or a revocation, REV-1.1:
//! `plan_disputed_reanalysis` on the rules side); the writer then applies
//! [`crate::Input::DisputedReanalysis`] and this is the task write:
//!
//! - a PENDING task of the position (the one with the highest generation):
//!   its budget is raised to at least `BUDGET_LADDER[-1]` (2B) and its
//!   multipv set to `DEPTH_MULTIPV` (2), whatever its source or arm;
//! - otherwise a new AUTO task on the first generation not used by any task
//!   of the position from `max(visits, 0)` up, 2B, multipv 2, no arm.
//!
//! Never rate-limited; the server-picked floor and the interior cap do not
//! apply.  "Used" generations: retention only folds out rows below the
//! position's visits, so every generation from `visits` up that v1 would see
//! is still in memory.

use crate::consts::{BUDGET_LADDER, CLAIM_REANALYSIS_CAP, DEPTH_MULTIPV, Ms};
use crate::env::QueueEnv;
use crate::model::{TState, Task};
use crate::state::QueueState;

impl QueueState {
    /// Returns `(task id, created)`.
    pub(crate) fn disputed_reanalysis(&mut self, pos: u64, now: Ms, env: &dyn QueueEnv) -> (u64, bool) {
        let top = BUDGET_LADDER[BUDGET_LADDER.len() - 1];
        let rows: Vec<&Task> = self.idx.by_pos.get(&pos).into_iter().flatten().filter_map(|id| self.tasks.get(id)).collect();
        let pending =
            rows.iter().filter(|t| t.state == TState::Pending).max_by_key(|t| (t.generation, std::cmp::Reverse(t.id))).map(|t| t.id);
        if let Some(id) = pending {
            self.update_task(id, |t| {
                t.budget = t.budget.max(top);
                t.multipv = DEPTH_MULTIPV;
            });
            return (id, false);
        }
        let used: std::collections::BTreeSet<i32> =
            self.idx.by_pos.get(&pos).into_iter().flatten().filter_map(|id| self.tasks.get(id)).map(|t| t.generation).collect();
        let mut generation = env.visits(pos).max(0);
        while used.contains(&generation) {
            generation += 1;
        }
        let id = self.alloc_task_id();
        let mut t = Task::new(id, pos, generation, top, now);
        t.multipv = DEPTH_MULTIPV;
        self.insert_task(t);
        (id, true)
    }

    /// `Input::ClaimReanalysis`: the trusted re-search of a pending claim's
    /// searched position.  Returns `(task id, created)`, or `None` when
    /// nothing was written:
    ///
    /// - the position is unknown or already closed (its claims resolve with
    ///   the closure, CAS-7.1);
    /// - [`CLAIM_REANALYSIS_CAP`] PENDING `trusted_only` rows already wait.
    ///
    /// Otherwise the position's PENDING row with the highest generation (any
    /// source) becomes `trusted_only` with at least the budget of the task
    /// that delivered the claim (no duplicate row); with no PENDING row, a
    /// new AUTO row on the first generation not used from `max(visits, 0)`
    /// up, as `disputed_reanalysis` places it.  The budget is the delivering
    /// task's, else the first rung of the ladder.
    pub(crate) fn claim_reanalysis(&mut self, pos: u64, task: Option<u64>, now: Ms, env: &dyn QueueEnv) -> Option<(u64, bool)> {
        let info = env.pos(pos);
        if !info.exists || info.status != av2_model::Status::Unknown {
            return None;
        }
        let waiting =
            self.idx.charged.iter().filter_map(|id| self.tasks.get(id)).filter(|t| t.trusted_only && t.state == TState::Pending).count();
        if waiting >= CLAIM_REANALYSIS_CAP {
            return None;
        }
        let budget = task.and_then(|id| self.tasks.get(&id)).map(|t| t.budget).filter(|&b| b > 0).unwrap_or(BUDGET_LADDER[0]);
        let rows: Vec<&Task> = self.idx.by_pos.get(&pos).into_iter().flatten().filter_map(|id| self.tasks.get(id)).collect();
        let pending =
            rows.iter().filter(|t| t.state == TState::Pending).max_by_key(|t| (t.generation, std::cmp::Reverse(t.id))).map(|t| t.id);
        if let Some(id) = pending {
            self.update_task(id, |t| {
                t.trusted_only = true;
                t.budget = t.budget.max(budget);
            });
            return Some((id, false));
        }
        let used: std::collections::BTreeSet<i32> = rows.iter().map(|t| t.generation).collect();
        let mut generation = env.visits(pos).max(0);
        while used.contains(&generation) {
            generation += 1;
        }
        let id = self.alloc_task_id();
        let mut t = Task::new(id, pos, generation, budget, now);
        t.trusted_only = true;
        self.insert_task(t);
        Some((id, true))
    }
}
