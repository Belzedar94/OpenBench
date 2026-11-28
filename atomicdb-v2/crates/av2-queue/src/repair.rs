//! Idle repair (Q-10.20 .. Q-10.28): the idle fleet searches again the open
//! positions whose value nobody can trust: a shallow showcase (a search of
//! 128M or more that reported a depth under 18, not a mate) and a connector
//! (an open position never analysed between a searched parent and a searched
//! child).
//!
//! Two buyers: at a landing (`QueueState::repair_from_landing`, called from
//! `Input::LandingArms`) and the walk down the backlog (`Input::Backlog`
//! with `BacklogArm::Repair`).  Slot routing (`fits_slot`, Q-10.28) is in
//! `lease.rs`.

use crate::arm_state::BacklogArm;
use crate::backlog::BacklogStep;
use crate::budget::*;
use crate::consts::*;
use crate::env::QueueEnv;
use crate::model::*;
use crate::showcase::{current_lines, info_field, py_int};
use crate::state::QueueState;
use av2_model::Status;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// `REPAIR_MIN_NODES = BUDGET_LADDER[2]`.
pub const REPAIR_MIN_NODES: u64 = BUDGET_LADDER[2];
pub const REPAIR_SHALLOW_DEPTH: u64 = 18;
/// `REPAIR_MAX_RUNG = BUDGET_LADDER[3]`.
pub const REPAIR_MAX_RUNG: u64 = BUDGET_LADDER[3];
pub const REPAIR_OVERBID_PER_MILLE: u64 = 5;
pub const REPAIR_MULTIPV: u32 = DEPTH_MULTIPV;
pub const REPAIR_QUEUE_CAP: usize = 16;
pub const REPAIR_BACKLOG_TARGET: usize = REPAIR_QUEUE_CAP / 2;
pub const REPAIR_PARENTS_MAX: usize = 16;
pub const REPAIR_EVENT: &str = "IDLE_REPAIR";

/// What a target is (`SHALLOW` / `CONNECTOR`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Shallow,
    Connector,
}

/// `(key, kind, budget, multipv)`.
type Target = (u64, Kind, u64, u32);

/// `shallow_showcase(last_analysis)` (Q-10.20): the nodes of a shallow
/// showcase, else `None`.
pub fn shallow_showcase(last_analysis: Option<&Value>) -> Option<u64> {
    let top = *current_lines(last_analysis).first()?;
    let searched = top.get("_budget").and_then(py_int)?;
    if searched < REPAIR_MIN_NODES as i64 {
        return None;
    }
    let depth = info_field(top.get("raw"), "depth")?;
    if depth >= REPAIR_SHALLOW_DEPTH {
        return None;
    }
    let mate = top.get("mate").map(|m| !m.is_null()).unwrap_or(false);
    let score = top.get("eval_cp").and_then(py_int);
    match score {
        Some(s) if !mate && s.unsigned_abs() < MATE_BAND as u64 => Some(searched as u64),
        _ => None,
    }
}

/// `repair_budget(searched, interior)` (Q-10.21).
pub fn repair_budget(searched: u64, interior: bool, interior_deep_rungs: bool) -> Option<u64> {
    let rung = rung_matching(searched);
    if rung > REPAIR_MAX_RUNG {
        return None;
    }
    if interior && rung > AUTO_INTERIOR_MAX_NODES && !interior_deep_rungs {
        return None;
    }
    let budget = rung * (1000 + REPAIR_OVERBID_PER_MILLE) / 1000;
    (budget > searched).then_some(budget)
}

impl QueueState {
    /// `_OPEN`: open and not a tombstone (`priority > DEAD / 2`).
    pub(crate) fn open_alive(&self, pos: u64, env: &dyn QueueEnv) -> bool {
        let p = env.pos(pos);
        p.exists && p.status == Status::Unknown && self.queue_rank(pos, env) > DEAD / 2.0
    }

    /// `_connector_price()`: the server-picked floor at first-look width.
    fn connector_price(&self) -> (u64, u32) {
        let budget = server_picked_budget(REPAIR_MIN_NODES, None, None, self.config.interior_deep_rungs);
        (budget, multipv_for(0, Some(budget), false, None))
    }

    /// `_linked_to_searched(candidates)`: those with an open, searched parent.
    fn linked_to_searched(&self, candidates: &BTreeSet<u64>, env: &dyn QueueEnv) -> BTreeSet<u64> {
        candidates
            .iter()
            .copied()
            .filter(|&c| {
                env.parents(c).into_iter().any(|p| {
                    let pp = env.pos(p);
                    pp.status == Status::Unknown && pp.visits > 0
                })
            })
            .collect()
    }

    /// `connector_parents(parent_keys)` (Q-10.22): sorted, at most 16 parents
    /// looked at (by id, v1 by key: D3).
    pub fn connector_parents(&self, parents: &[u64], env: &dyn QueueEnv) -> Vec<u64> {
        let keys: BTreeSet<u64> = parents.iter().copied().collect();
        let unsearched: BTreeSet<u64> =
            keys.into_iter().take(REPAIR_PARENTS_MAX).filter(|&k| env.visits(k) == 0 && self.open_alive(k, env)).collect();
        self.linked_to_searched(&unsearched, env).into_iter().collect()
    }

    /// `_connectors_of(child_keys)`: `{searched position: [its connector
    /// parents]}`, parents in the order they were added (v1: row order).
    fn connectors_of(&self, children: &[u64], env: &dyn QueueEnv) -> BTreeMap<u64, Vec<u64>> {
        let mut rows: Vec<(u64, u64)> = Vec::new();
        for &child in children {
            for parent in env.parents(child) {
                let p = env.pos(parent);
                if p.status == Status::Unknown && p.visits == 0 && self.queue_rank(parent, env) > DEAD / 2.0 {
                    rows.push((child, parent));
                }
            }
        }
        let linked = self.linked_to_searched(&rows.iter().map(|r| r.1).collect(), env);
        let mut found: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        for (child, parent) in rows {
            if linked.contains(&parent) {
                found.entry(child).or_default().push(parent);
            }
        }
        found
    }

    /// `_already_repaired(keys)` (Q-10.23): a repair PENDING or LEASED, or
    /// COMPLETED with nodes (the rows in memory, and those folded out).
    pub fn already_repaired(&self, keys: &BTreeSet<u64>) -> BTreeSet<u64> {
        keys.iter()
            .copied()
            .filter(|k| {
                self.arms.repaired.contains(k)
                    || self.idx.by_pos.get(k).into_iter().flatten().any(|id| {
                        let t = &self.tasks[id];
                        t.arm == ARM_REPAIR && (t.state.charged() || (t.state == TState::Completed && t.nodes_searched > 0))
                    })
            })
            .collect()
    }

    /// `_room(cap, reserve)` (Q-10.24): `(room, pending)`; pending counts
    /// repairs on open positions only.
    fn repair_room(&mut self, cap: usize, reserve: usize, now: Ms, env: &dyn QueueEnv) -> (usize, usize) {
        let pending = self
            .idx
            .pending_arm
            .get(ARM_REPAIR)
            .into_iter()
            .flatten()
            .filter(|id| env.status(self.tasks[id].pos) == Status::Unknown)
            .count();
        let room = cap.saturating_sub(pending);
        if room == 0 {
            return (0, pending);
        }
        let hourly = self.take_arm_room(ARM_REPAIR, now).unwrap_or(usize::MAX).saturating_sub(reserve);
        (room.min(hourly), pending)
    }

    /// `_mint(targets, room)` (Q-10.25): the made `(key, kind)`.
    fn repair_mint(&mut self, targets: &[Target], room: usize, now: Ms, env: &dyn QueueEnv) -> Vec<(u64, Kind)> {
        let mut made = Vec::new();
        for &(key, kind, budget, multipv) in targets {
            if made.len() >= room {
                break;
            }
            if !self.open_alive(key, env) {
                continue;
            }
            let visits = env.visits(key);
            if kind == Kind::Connector && visits != 0 {
                continue;
            }
            if self.slot(key, visits).is_some() {
                continue;
            }
            let id = self.alloc_task_id();
            let mut t = Task::new(id, key, visits, budget, now);
            t.multipv = multipv;
            t.source = Source::Auto;
            t.arm = ARM_REPAIR.to_string();
            self.insert_task(t);
            self.note_arm_created(ARM_REPAIR, now);
            made.push((key, kind));
        }
        made
    }

    fn repair_receipt(&mut self, made: &[(u64, Kind)], pending: usize, cap: usize, extra: serde_json::Value) {
        let mut payload = serde_json::json!({
            "queued": made.len(),
            "shallow": made.iter().filter(|m| m.1 == Kind::Shallow).count(),
            "connector": made.iter().filter(|m| m.1 == Kind::Connector).count(),
            "keys": made.iter().map(|m| m.0).collect::<Vec<_>>(),
            "pending_before": pending,
            "cap": cap,
        });
        if let (Some(p), Some(e)) = (payload.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                p.insert(k.clone(), v.clone());
            }
        }
        self.event(REPAIR_EVENT, payload);
    }

    fn repair_rate(&self) -> Option<u32> {
        match self.config.arm_rate(ARM_REPAIR) {
            Some(0) => None,
            Some(r) => Some(r),
            // No ceiling configured: v1 always has one; treat as unbounded.
            None => Some(u32::MAX),
        }
    }

    /// `idle_repair.queue_from_landing(pos, parent_keys)` (Q-10.26).
    pub(crate) fn repair_from_landing(&mut self, pos: u64, parents: &[u64], now: Ms, env: &dyn QueueEnv) -> usize {
        if self.repair_rate().is_none() {
            return 0;
        }
        let p = env.pos(pos);
        let mut targets: Vec<Target> = Vec::new();
        let analysis = env.last_analysis(pos);
        if let Some(searched) = shallow_showcase(analysis.as_ref())
            && let Some(budget) = repair_budget(searched, p.backed_move, self.config.interior_deep_rungs)
        {
            targets.push((pos, Kind::Shallow, budget, REPAIR_MULTIPV));
        }
        if !parents.is_empty() {
            let (budget, mpv) = self.connector_price();
            for parent in self.connector_parents(parents, env) {
                targets.push((parent, Kind::Connector, budget, mpv));
            }
        }
        if targets.is_empty() {
            return 0;
        }
        let repaired = self.already_repaired(&targets.iter().map(|t| t.0).collect());
        targets.retain(|t| !repaired.contains(&t.0));
        if targets.is_empty() {
            return 0;
        }
        let (room, pending) = self.repair_room(REPAIR_QUEUE_CAP, 0, now, env);
        let made = self.repair_mint(&targets, room, now, env);
        if !made.is_empty() {
            self.repair_receipt(&made, pending, REPAIR_QUEUE_CAP, serde_json::json!({"via": "landing", "key": pos}));
        }
        made.len()
    }

    /// `idle_repair.drip_backlog(target, scan, window)` (Q-10.27).
    pub(crate) fn repair_backlog(&mut self, step: &BacklogStep, now: Ms, env: &dyn QueueEnv) -> usize {
        let Some(rate) = self.repair_rate() else { return 0 };
        let reserve = (rate - rate / 2) as usize;
        let (room, pending) = self.repair_room(step.target, reserve, now, env);
        if room == 0 || !self.backlog_current(step) {
            return 0;
        }
        let walk = self.backlog_rows(step, REPAIR_MIN_NODES);
        let mut resume = walk.resume;
        let mut keys: Vec<u64> = Vec::new();
        for &(_, key) in &walk.rows {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        let mut showcases: BTreeMap<u64, Option<Value>> = BTreeMap::new();
        let mut interior = BTreeSet::new();
        for &key in &keys {
            if self.open_alive(key, env) {
                showcases.insert(key, env.last_analysis(key));
                if env.pos(key).backed_move {
                    interior.insert(key);
                }
            }
        }
        let connectors = if keys.is_empty() { BTreeMap::new() } else { self.connectors_of(&keys, env) };
        let mut ask: BTreeSet<u64> = showcases.keys().copied().collect();
        ask.extend(connectors.values().flatten().copied());
        let mut seen = self.already_repaired(&ask);
        let (cbudget, cmpv) = self.connector_price();
        let mut made: Vec<(u64, Kind)> = Vec::new();
        for &(task_id, key) in &walk.rows {
            let mut targets: Vec<Target> = Vec::new();
            if let Some(showcase) = showcases.get(&key)
                && !seen.contains(&key)
                && let Some(searched) = shallow_showcase(showcase.as_ref())
                && let Some(budget) = repair_budget(searched, interior.contains(&key), self.config.interior_deep_rungs)
            {
                targets.push((key, Kind::Shallow, budget, REPAIR_MULTIPV));
            }
            for &parent in connectors.get(&key).into_iter().flatten() {
                if !seen.contains(&parent) {
                    targets.push((parent, Kind::Connector, cbudget, cmpv));
                }
            }
            seen.extend(targets.iter().map(|t| t.0));
            let got = self.repair_mint(&targets, room - made.len(), now, env);
            made.extend(got);
            if made.len() >= room {
                // This search may hold more than the room took: it is read
                // again next time, and what it already bought is skipped.
                resume = task_id + 1;
                break;
            }
        }
        if !made.is_empty() {
            self.repair_receipt(
                &made,
                pending,
                step.target,
                serde_json::json!({"via": "backlog", "cursor": resume, "scanned": walk.rows.len()}),
            );
        }
        self.save_backlog(BacklogArm::Repair, resume);
        made.len()
    }
}
