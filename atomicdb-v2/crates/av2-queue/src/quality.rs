//! The quality arm's purchases (Q-8.15): cycle disambiguation and quality
//! convergence.  WHEN they fire is the backed ascent's business (BKD-11, in
//! the rules crate): the ascent hands its picks / discrepancies to the queue
//! in `Input::Quality`, inside the same landing's processing, and the queue
//! applies the arm's hourly bag, its own stock cap and the task shape.
//!
//! Both buyers share arm `quality`, `QUALITY_QUEUE_CAP` (50) and one hourly
//! bag (`ATOMICDB_ARM_RATE_QUALITY`, 120).

use crate::budget::*;
use crate::consts::*;
use crate::env::QueueEnv;
use crate::model::*;
use crate::state::QueueState;
use av2_model::Status;
use serde::{Deserialize, Serialize};

/// One pick / discrepancy: v1's `(move_uci, parent_key, floor_quality)` for
/// the cycle disambiguation, `(move_uci, parent_key, own_quality)` for the
/// convergence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityPick {
    pub parent: u64,
    #[serde(rename = "move")]
    pub mv: String,
    /// `floor_quality` (cycle) or `own_quality` (convergence), in nodes.
    pub quality: u64,
}

/// What the backed ascent asks the quality arm to buy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "buyer", rename_all = "snake_case")]
pub enum QualityPurchase {
    /// `_queue_cycle_disambiguation(picks)`.
    CycleDisambiguation { picks: Vec<QualityPick> },
    /// `_queue_quality_convergence(discrepancies)`.
    Convergence { discrepancies: Vec<QualityPick> },
}

impl QueueState {
    /// Apply a quality purchase; how many rows it made or raised.
    pub(crate) fn quality_purchase(&mut self, p: &QualityPurchase, now: Ms, env: &dyn QueueEnv) -> usize {
        let (picks, cycle) = match p {
            QualityPurchase::CycleDisambiguation { picks } => (picks, true),
            QualityPurchase::Convergence { discrepancies } => (discrepancies, false),
        };
        if picks.is_empty() {
            return 0;
        }
        // The hourly bag goes before the stock cap, the same for both buyers.
        let hourly = self.take_arm_room(ARM_QUALITY, now).unwrap_or(usize::MAX);
        if hourly == 0 {
            return 0;
        }
        let pending = self.pending_of_arm(ARM_QUALITY);
        let room = hourly.min(QUALITY_QUEUE_CAP.saturating_sub(pending));
        if room == 0 {
            return 0;
        }
        let deep = self.config.interior_deep_rungs;
        let mut made = 0;
        for pick in picks {
            if made >= room {
                break;
            }
            // `Edge(parent, move).first()`: the first edge of that move.
            let Some(child) = env.children(pick.parent).into_iter().find(|(m, _)| *m == pick.mv).map(|(_, c)| c) else {
                continue;
            };
            let cp = env.pos(child);
            if cp.status != Status::Unknown {
                continue;
            }
            let budget = if cycle {
                // No `pos`: no interior cap (the child is interior by
                // construction), the floor only.
                server_picked_budget(rung_at_least(pick.quality.max(cp.nodes_invested + 1)), None, None, deep)
            } else {
                let mut b = rung_matching(pick.quality);
                if caps_interior(Some(&cp), b, deep) {
                    b = AUTO_INTERIOR_MAX_NODES;
                }
                if cp.nodes_invested >= b {
                    continue;
                }
                server_picked_budget(b, None, Some(&cp), deep)
            };
            match self.slot(child, cp.visits).map(|t| (t.id, t.state, t.budget, t.arm.clone(), t.created)) {
                None => {
                    let id = self.alloc_task_id();
                    let mut t = Task::new(id, child, cp.visits, budget, now);
                    t.multipv = multipv_for(cp.visits, Some(budget), false, None);
                    t.source = Source::Fill;
                    t.arm = ARM_QUALITY.to_string();
                    self.insert_task(t);
                    self.note_arm_created(ARM_QUALITY, now);
                    made += 1;
                }
                Some((id, TState::Pending, old, arm, created)) if old < budget => {
                    // Raised and adopted whatever its band (a pending request
                    // is demoted to FILL, as in v1: OQ-30).
                    self.update_task(id, |t| {
                        t.budget = budget;
                        t.source = Source::Fill;
                        t.arm = ARM_QUALITY.to_string();
                    });
                    self.rearm_log(&arm, created, ARM_QUALITY, created, now);
                    made += 1;
                }
                Some(_) => {}
            }
        }
        if made > 0 {
            if cycle {
                self.event("CYCLE_DISAMBIGUATION", serde_json::json!({"queued": made, "chosen_cycles": picks.len()}));
            } else {
                self.event("QUALITY_CONVERGENCE", serde_json::json!({"queued": made, "discrepancies": picks.len()}));
            }
        }
        made
    }
}
