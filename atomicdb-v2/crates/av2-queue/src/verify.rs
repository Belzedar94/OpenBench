//! MPV-6.3 `_buy_verification`: what the Verify-PV walk (MPV-6, the writer
//! door in `av2-server`, the walk in `av2_landing::verify`) buys on one
//! position of the line.  The walk sends one [`crate::Input::VerifyBuy`]
//! per open position it reaches and reads the answer before its next step.

use crate::budget::{analysis_multipv, budget_for, short_mate_clamp};
use crate::consts::{Ms, REQUEST_BUDGET_LADDER};
use crate::env::QueueEnv;
use crate::model::{Source, TState, Task};
use crate::state::QueueState;
use serde::{Deserialize, Serialize};

/// What the purchase found (v1's three states; none is an error).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerifyState {
    /// A COMPLETED task of the position already reached the budget.
    Covered,
    /// Work of the position is already live in the queue.
    InFlight,
    /// Created, revived from a withdrawal, or promoted from autonomous work.
    Queued,
}

impl VerifyState {
    pub fn v1(self) -> &'static str {
        match self {
            VerifyState::Covered => "covered",
            VerifyState::InFlight => "in-flight",
            VerifyState::Queued => "queued",
        }
    }
}

impl QueueState {
    /// `_buy_verification(child, requested_by, route)` -> `(state, budget)`.
    pub(crate) fn buy_verification(&mut self, pos: u64, user: &str, route: &str, now: Ms, env: &dyn QueueEnv) -> (VerifyState, u64) {
        let p = env.pos(pos);
        let clamp = short_mate_clamp(&p);
        // The line at request grade, not budget_for's ladder; the short-mate
        // clamp asks for even less, and what is COMPLETED wins over both.
        let budget = if clamp.is_none() { REQUEST_BUDGET_LADDER[0] } else { budget_for(&p) };
        if self.completed_max_budget(pos, env).is_some_and(|done| done >= budget) {
            return (VerifyState::Covered, budget);
        }
        let multipv = analysis_multipv(p.white_to_move, p.visits, Some(budget), clamp);
        match self.slot(pos, p.visits).map(|t| (t.id, t.state, t.source)) {
            None => {
                let id = self.alloc_task_id();
                self.insert_task(Task::new(id, pos, p.visits, budget, now));
                self.update_task(id, |t| {
                    t.multipv = multipv;
                    t.source = Source::User;
                    t.requested_by = user.to_string();
                    t.route = route.to_string();
                    t.requested_at = Some(now);
                });
                self.apply_lifo(id, user);
                (VerifyState::Queued, budget)
            }
            Some((id, TState::Cancelled, _)) => {
                self.revive_withdrawn(id, budget, multipv, user, route, Source::User, false, now);
                self.apply_lifo(id, user);
                (VerifyState::Queued, budget)
            }
            Some((id, TState::Pending, source)) if source != Source::User => {
                self.update_task(id, |t| {
                    t.source = Source::User;
                    if !user.is_empty() && t.requested_by.is_empty() {
                        t.requested_by = user.to_string();
                    }
                    if !route.is_empty() && t.route.is_empty() {
                        t.route = route.to_string();
                    }
                    t.requested_at = Some(now);
                });
                self.apply_lifo(id, user);
                (VerifyState::Queued, budget)
            }
            Some(_) => (VerifyState::InFlight, budget),
        }
    }
}
