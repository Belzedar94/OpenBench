//! Writer state of the sweep and of the two backlog walks (Q-10.4, Q-10.8,
//! Q-10.11, Q-10.23, Q-10.27, SOL-4.8).
//!
//! v1 kept this in files under `ATOMICDB_STATE_DIR` (`sweep16.json`,
//! `sweep16_cursor.json`, `idle_repair.json`, `autosolve.json`) plus module
//! caches, because several processes ran the arms.  Here it is part of the
//! queue state: in the snapshot, and every change is a [`Delta::Arms`] whose
//! payload is one [`ArmDelta`] (the plan only when it changes, a cursor on its
//! own, so a drip logs a few bytes and not the list).
//!
//! `repaired` is the memory of `_already_repaired` (Q-10.23) for the rows the
//! queue folds out of memory: a repair COMPLETED with `nodes_searched > 0`
//! is never bought again, ever, but retention drops the row an hour after it
//! completed.  Its position goes here first (`note_pruned`), and the
//! migration seeds it from v1 (`import_repaired`).
//!
//! [`Delta::Arms`]: crate::state::Delta::Arms

use crate::consts::*;
use crate::model::{TState, Task};
use crate::state::QueueState;
use crate::sweep::SweepPlan;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeSet;
use std::sync::Arc;

/// A sweep plan shared between clones of the state (the list holds millions
/// of keys; read copies and test snapshots clone the state).
#[derive(Clone, Debug, PartialEq)]
pub struct SharedPlan(pub Arc<SweepPlan>);

impl Serialize for SharedPlan {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.as_ref().serialize(s)
    }
}

impl<'de> Deserialize<'de> for SharedPlan {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        SweepPlan::deserialize(d).map(|p| SharedPlan(Arc::new(p)))
    }
}

/// Which backlog walk (Q-10.27 / SOL-4.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BacklogArm {
    Repair,
    Autosolve,
}

/// Where the sweep walk stands in a list (`sweep16_cursor.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepCursor {
    pub build_id: String,
    pub cursor: u64,
}

/// The arms' writer state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ArmState {
    #[serde(default)]
    pub plan: Option<SharedPlan>,
    #[serde(default)]
    pub sweep_cursor: Option<SweepCursor>,
    /// `idle_repair._backlog['cursor']`: the task id the next step reads
    /// below; `None` = from the newest search.
    #[serde(default)]
    pub repair_cursor: Option<u64>,
    /// `autosolve._backlog['cursor']`.
    #[serde(default)]
    pub autosolve_cursor: Option<u64>,
    /// Positions with a repair that ran, whose row was folded out of memory.
    #[serde(default)]
    pub repaired: BTreeSet<u64>,
}

/// One change to [`ArmState`], as logged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "a", rename_all = "snake_case")]
pub enum ArmDelta {
    Plan { plan: Option<SharedPlan> },
    SweepCursor { cursor: Option<SweepCursor> },
    Backlog { arm: BacklogArm, cursor: Option<u64> },
    Repaired { pos: u64 },
}

/// What changed in the current input (the `TxLog` part of the arms).
#[derive(Clone, Debug, Default)]
pub(crate) struct ArmTx {
    pub plan: bool,
    pub sweep_cursor: bool,
    pub backlog: BTreeSet<BacklogArm>,
    pub repaired: BTreeSet<u64>,
}

impl ArmState {
    pub(crate) fn deltas(&self, tx: &ArmTx) -> Vec<ArmDelta> {
        let mut out = Vec::new();
        if tx.plan {
            out.push(ArmDelta::Plan { plan: self.plan.clone() });
        }
        if tx.sweep_cursor {
            out.push(ArmDelta::SweepCursor { cursor: self.sweep_cursor.clone() });
        }
        for &arm in &tx.backlog {
            out.push(ArmDelta::Backlog { arm, cursor: self.backlog_cursor(arm) });
        }
        for &pos in &tx.repaired {
            out.push(ArmDelta::Repaired { pos });
        }
        out
    }

    pub(crate) fn apply(&mut self, d: &ArmDelta) {
        match d {
            ArmDelta::Plan { plan } => self.plan = plan.clone(),
            ArmDelta::SweepCursor { cursor } => self.sweep_cursor = cursor.clone(),
            ArmDelta::Backlog { arm, cursor } => *self.backlog_cursor_mut(*arm) = *cursor,
            ArmDelta::Repaired { pos } => {
                self.repaired.insert(*pos);
            }
        }
    }

    pub fn backlog_cursor(&self, arm: BacklogArm) -> Option<u64> {
        match arm {
            BacklogArm::Repair => self.repair_cursor,
            BacklogArm::Autosolve => self.autosolve_cursor,
        }
    }

    fn backlog_cursor_mut(&mut self, arm: BacklogArm) -> &mut Option<u64> {
        match arm {
            BacklogArm::Repair => &mut self.repair_cursor,
            BacklogArm::Autosolve => &mut self.autosolve_cursor,
        }
    }
}

impl QueueState {
    pub fn arm_state(&self) -> &ArmState {
        &self.arms
    }

    pub(crate) fn set_backlog_cursor(&mut self, arm: BacklogArm, cursor: Option<u64>) {
        let slot = self.arms.backlog_cursor_mut(arm);
        if *slot != cursor {
            *slot = cursor;
            self.tx.arms_state.backlog.insert(arm);
        }
    }

    pub(crate) fn set_sweep_plan(&mut self, plan: Option<SharedPlan>) {
        self.arms.plan = plan;
        self.tx.arms_state.plan = true;
    }

    pub(crate) fn set_sweep_cursor(&mut self, cursor: Option<SweepCursor>) {
        if self.arms.sweep_cursor != cursor {
            self.arms.sweep_cursor = cursor;
            self.tx.arms_state.sweep_cursor = true;
        }
    }

    /// Retention hook: a repair that ran stays "repaired" after its row goes.
    pub(crate) fn note_pruned(&mut self, t: &Task) {
        if t.arm == ARM_REPAIR && t.state == TState::Completed && t.nodes_searched > 0 && self.arms.repaired.insert(t.pos) {
            self.tx.arms_state.repaired.insert(t.pos);
        }
    }

    /// Migration: a v1 position with a repair COMPLETED with `nodes_searched
    /// > 0` among the rows the queue does not import.
    pub fn import_repaired(&mut self, pos: u64) {
        self.arms.repaired.insert(pos);
    }

    /// Migration: a v1 sweep plan (`sweep16.json`) and its cursor.
    pub fn import_sweep(&mut self, plan: SweepPlan, cursor: Option<u64>) {
        let build_id = plan.build_id.clone();
        self.arms.plan = Some(SharedPlan(Arc::new(plan)));
        self.arms.sweep_cursor = cursor.map(|cursor| SweepCursor { build_id, cursor });
    }

    /// Migration: a backlog cursor (`idle_repair.json` / `autosolve.json`).
    pub fn import_backlog_cursor(&mut self, arm: BacklogArm, cursor: Option<u64>) {
        *self.arms.backlog_cursor_mut(arm) = cursor.filter(|&c| c > 0);
    }

    /// Migration (and tests): a row of `arm` created at `at` inside the last
    /// hour, which the hourly room counts (Q-8.3).
    pub fn import_arm_created(&mut self, arm: &str, at: Ms) {
        self.arm_log.entry(arm.to_string()).or_default().push_back(at);
    }

    /// Q-8.3 bookkeeping when a row's `(arm, created)` changes: v1 counts
    /// `rows with arm=X AND created >= now - 1h`, so a row moving from one
    /// arm to another (a promotion) or getting a new `created` (a sweep
    /// revive) leaves the count of the old pair and joins the new one.
    pub(crate) fn rearm_log(&mut self, old_arm: &str, old_created: Ms, new_arm: &str, new_created: Ms, now: Ms) {
        let horizon = now - ARM_RATE_WINDOW;
        if !old_arm.is_empty()
            && old_created >= horizon
            && let Some(d) = self.arm_log.get_mut(old_arm)
            && let Some(i) = d.iter().position(|&c| c == old_created)
        {
            d.remove(i);
            self.tx.arms.insert(old_arm.to_string());
        }
        if !new_arm.is_empty() && new_created >= horizon {
            let d = self.arm_log.entry(new_arm.to_string()).or_default();
            // Keep the log sorted (retention pops from the front).
            let i = d.partition_point(|&c| c <= new_created);
            d.insert(i, new_created);
            self.tx.arms.insert(new_arm.to_string());
        }
    }
}
