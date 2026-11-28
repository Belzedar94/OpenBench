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

use crate::consts::{BUDGET_LADDER, DEPTH_MULTIPV, Ms};
use crate::env::QueueEnv;
use crate::model::{TState, Task};
use crate::state::QueueState;

impl QueueState {
    /// Returns `(task id, created)`.
    pub(crate) fn disputed_reanalysis(&mut self, pos: u64, now: Ms, env: &dyn QueueEnv) -> (u64, bool) {
        let top = BUDGET_LADDER[BUDGET_LADDER.len() - 1];
        let rows: Vec<&Task> = self.idx.by_pos.get(&pos).into_iter().flatten().filter_map(|id| self.tasks.get(id)).collect();
        let pending = rows
            .iter()
            .filter(|t| t.state == TState::Pending)
            .max_by_key(|t| (t.generation, std::cmp::Reverse(t.id)))
            .map(|t| t.id);
        if let Some(id) = pending {
            self.update_task(id, |t| {
                t.budget = t.budget.max(top);
                t.multipv = DEPTH_MULTIPV;
            });
            return (id, false);
        }
        let used: std::collections::BTreeSet<i32> = self
            .idx
            .by_pos
            .get(&pos)
            .into_iter()
            .flatten()
            .filter_map(|id| self.tasks.get(id))
            .map(|t| t.generation)
            .collect();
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
}
