//! Writer state of the sweep and of the two history walks (Q-10.4, Q-10.8,
//! Q-10.11, Q-10.27, SOL-4.8).
//!
//! v1 kept this in files under `ATOMICDB_STATE_DIR` (`sweep16.json`,
//! `sweep16_cursor.json`, `idle_repair.json`, `autosolve.json`) plus module
//! caches, because several processes ran the arms.  Here it is part of the
//! queue state: in the snapshot, and every change is a [`Delta::Arms`] whose
//! payload is one [`ArmDelta`] (the plan only when it changes, a cursor on its
//! own, so a drip logs a few bytes and not the list).
//!
//! The memory of `_already_repaired` (Q-10.23) across retention is not here:
//! it is `QueueState::arm_searched` (`state::REMEMBERED_ARMS`, one record for
//! the repair and the deep-wins searches, Q-6.43), seeded at migration by
//! `import_arm_searched`.
//!
//! [`Delta::Arms`]: crate::state::Delta::Arms

use crate::consts::*;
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

/// Which walk down the completed searches (Q-10.27 / SOL-4.8; v1
/// `drip_backlog`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WalkArm {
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
}

/// One change to [`ArmState`], as logged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "a", rename_all = "snake_case")]
pub enum ArmDelta {
    Plan { plan: Option<SharedPlan> },
    SweepCursor { cursor: Option<SweepCursor> },
    Walk { arm: WalkArm, cursor: Option<u64> },
}

/// What changed in the current input (the `TxLog` part of the arms).
#[derive(Clone, Debug, Default)]
pub(crate) struct ArmTx {
    pub plan: bool,
    pub sweep_cursor: bool,
    pub walks: BTreeSet<WalkArm>,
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
        for &arm in &tx.walks {
            out.push(ArmDelta::Walk { arm, cursor: self.walk_cursor(arm) });
        }
        out
    }

    pub(crate) fn apply(&mut self, d: &ArmDelta) {
        match d {
            ArmDelta::Plan { plan } => self.plan = plan.clone(),
            ArmDelta::SweepCursor { cursor } => self.sweep_cursor = cursor.clone(),
            ArmDelta::Walk { arm, cursor } => *self.walk_cursor_mut(*arm) = *cursor,
        }
    }

    pub fn walk_cursor(&self, arm: WalkArm) -> Option<u64> {
        match arm {
            WalkArm::Repair => self.repair_cursor,
            WalkArm::Autosolve => self.autosolve_cursor,
        }
    }

    fn walk_cursor_mut(&mut self, arm: WalkArm) -> &mut Option<u64> {
        match arm {
            WalkArm::Repair => &mut self.repair_cursor,
            WalkArm::Autosolve => &mut self.autosolve_cursor,
        }
    }
}

impl QueueState {
    pub fn arm_state(&self) -> &ArmState {
        &self.arms
    }

    pub(crate) fn set_walk_cursor(&mut self, arm: WalkArm, cursor: Option<u64>) {
        let slot = self.arms.walk_cursor_mut(arm);
        if *slot != cursor {
            *slot = cursor;
            self.tx.arms_state.walks.insert(arm);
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

    /// `(position, arm)` of the searched rows of `REMEMBERED_ARMS` folded out
    /// of memory (`_already_repaired`, `_already_deep`).
    pub fn arm_searched(&self, pos: u64, arm: &str) -> bool {
        self.arm_searched.contains(&(pos, arm.to_string()))
    }

    /// Migration: a v1 sweep plan (`sweep16.json`) and its cursor.
    pub fn import_sweep(&mut self, plan: SweepPlan, cursor: Option<u64>) {
        let build_id = plan.build_id.clone();
        self.arms.plan = Some(SharedPlan(Arc::new(plan)));
        self.arms.sweep_cursor = cursor.map(|cursor| SweepCursor { build_id, cursor });
    }

    /// Migration: a walk cursor (`idle_repair.json` / `autosolve.json`).
    pub fn import_walk_cursor(&mut self, arm: WalkArm, cursor: Option<u64>) {
        *self.arms.walk_cursor_mut(arm) = cursor.filter(|&c| c > 0);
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
