//! Autosolve (SOL-4.1 .. SOL-4.8): mates the engine already reported are
//! handed to the solver, once: one F0 pass of 8M for the position whose
//! showcase scores a mate and for the child each mate line goes through.
//!
//! Two buyers: at a landing (`QueueState::autosolve_from_landing`, called
//! from `Input::LandingArms` after the idle repair, as in v1) and the walk
//! down the backlog (`Input::Backlog` with `BacklogArm::Autosolve`).

use crate::arm_state::BacklogArm;
use crate::backlog::BacklogStep;
use crate::consts::*;
use crate::env::QueueEnv;
use crate::model::*;
use crate::showcase::{current_lines, py_int, py_int_not_bool};
use crate::state::QueueState;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// `AUTOSOLVE95_STAGE_NODES`.
pub const AUTOSOLVE_NODES: u64 = 8_000_000;
pub const AUTOSOLVE_STAGE: &str = "F0";
pub const AUTOSOLVE_QUEUE_CAP: usize = 32;
pub const AUTOSOLVE_BACKLOG_TARGET: usize = AUTOSOLVE_QUEUE_CAP / 2;
/// `AUTOSOLVE95_THRESHOLD`: defined, unused by the rules (= the clamp).
pub const AUTOSOLVE95_THRESHOLD: i32 = TB_CLAMP_CEILING;
pub const AUTOSOLVE_EVENT: &str = "AUTOSOLVE95_ENQUEUED";
pub const WHITE_WIN: &str = "WHITE_WIN";
pub const BLACK_WIN: &str = "BLACK_WIN";

/// What a target is (`OWN` / `CHILD`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Own,
    Child,
}

/// `(key, goal, kind)`.
pub type Target = (u64, &'static str, Kind);

/// What a showcase claims: `(own goal, [(move, goal)])`.
pub type Claims = (Option<&'static str>, Vec<(String, &'static str)>);

/// `mate_goal(line)` (SOL-4.1).
pub fn mate_goal(line: &Map<String, Value>) -> Option<&'static str> {
    let score = line.get("eval_cp").and_then(py_int_not_bool)?;
    if !(TB_CLAMP_CEILING as u64 + 1..10_000).contains(&score.unsigned_abs()) {
        return None;
    }
    if let Some(mate) = line.get("mate").and_then(py_int)
        && mate != 0
        && (mate > 0) != (score > 0)
    {
        return None;
    }
    Some(if score > 0 { WHITE_WIN } else { BLACK_WIN })
}

/// `mate_goal` of any JSON value (`None` unless a dict).
pub fn mate_goal_of(line: &Value) -> Option<&'static str> {
    line.as_object().and_then(mate_goal)
}

/// `claims(last_analysis)` (SOL-4.2): `(own goal, [(move, goal)])`, the
/// moves shortest mate first (stable on ties).
pub fn claims(last_analysis: Option<&Value>) -> Claims {
    let lines = current_lines(last_analysis);
    let Some(first) = lines.first() else { return (None, Vec::new()) };
    let mut found: Vec<(String, (i64, &'static str))> = Vec::new();
    for line in &lines {
        let (Some(goal), Some(Value::String(mv))) = (mate_goal(line), line.get("move")) else { continue };
        if found.iter().any(|(m, _)| m == mv) {
            continue;
        }
        let score = line.get("eval_cp").and_then(py_int_not_bool).unwrap_or(0);
        found.push((mv.clone(), (score.unsigned_abs() as i64, goal)));
    }
    found.sort_by_key(|(_, (s, _))| -s);
    (mate_goal(first), found.into_iter().map(|(m, (_, g))| (m, g)).collect())
}

/// `_children(pairs)`: `{(parent, move): child}` for the pairs asked (the
/// first edge of that move; `(parent, move)` is unique).
fn children_of(pairs: &[(u64, String)], env: &dyn QueueEnv) -> BTreeMap<(u64, String), u64> {
    let mut out = BTreeMap::new();
    let mut by_parent: BTreeMap<u64, Vec<(String, u64)>> = BTreeMap::new();
    for (parent, mv) in pairs {
        let edges = by_parent.entry(*parent).or_insert_with(|| env.children(*parent));
        if let Some((_, child)) = edges.iter().find(|(m, _)| m == mv) {
            out.entry((*parent, mv.clone())).or_insert(*child);
        }
    }
    out
}

/// `_targets(parent, own, moves, children, alive)` (SOL-4.3).
fn targets_of(
    parent: u64,
    own: Option<&'static str>,
    moves: &[(String, &'static str)],
    children: &BTreeMap<(u64, String), u64>,
    alive: &BTreeSet<u64>,
) -> Vec<Target> {
    if !alive.contains(&parent) {
        return Vec::new();
    }
    let mut out: Vec<Target> = own.map(|g| vec![(parent, g, Kind::Own)]).unwrap_or_default();
    let mut seen = BTreeSet::from([parent]);
    for (mv, goal) in moves {
        if let Some(&child) = children.get(&(parent, mv.clone()))
            && alive.contains(&child)
            && seen.insert(child)
        {
            out.push((child, goal, Kind::Child));
        }
    }
    out
}

impl QueueState {
    /// `_already_asked(goals)` (SOL-4.4).
    pub fn already_asked(&self, goals: &BTreeMap<u64, &'static str>) -> BTreeSet<u64> {
        let mut asked = BTreeSet::new();
        for (&key, &goal) in goals {
            for id in self.idx.solve_by_pos.get(&key).into_iter().flatten() {
                let s = &self.solves[id];
                if s.arm == ARM_AUTOSOLVE95
                    || matches!(s.state, SolveState::Pending | SolveState::Leased)
                    || (s.state == SolveState::Completed && s.budget >= AUTOSOLVE_NODES && s.goal == goal)
                {
                    asked.insert(key);
                }
            }
        }
        asked
    }

    /// `_room(cap, reserve)` (SOL-4.5): pending counts every PENDING pass of
    /// the arm, closed positions included.
    fn autosolve_room(&mut self, cap: usize, reserve: usize, now: Ms) -> (usize, usize) {
        let pending = self.idx.solve_pending.iter().filter(|id| self.solves[id].arm == ARM_AUTOSOLVE95).count();
        let room = cap.saturating_sub(pending);
        if room == 0 {
            return (0, pending);
        }
        let hourly = self.take_arm_room(ARM_AUTOSOLVE95, now).unwrap_or(usize::MAX).saturating_sub(reserve);
        (room.min(hourly), pending)
    }

    /// `_mint(targets)` + `_receipt` (SOL-4.6).
    fn autosolve_mint(&mut self, targets: &[Target], pending: usize, cap: usize, extra: Value, now: Ms) -> usize {
        for &(key, goal, _) in targets {
            self.insert_solve_task(key, goal, AUTOSOLVE_STAGE, AUTOSOLVE_NODES, ARM_AUTOSOLVE95, now);
        }
        if !targets.is_empty() {
            let mut payload = serde_json::json!({
                "queued": targets.len(),
                "own": targets.iter().filter(|t| t.2 == Kind::Own).count(),
                "child": targets.iter().filter(|t| t.2 == Kind::Child).count(),
                "keys": targets.iter().map(|t| t.0).collect::<Vec<_>>(),
                "pending_before": pending,
                "cap": cap,
            });
            if let (Some(p), Some(e)) = (payload.as_object_mut(), extra.as_object()) {
                for (k, v) in e {
                    p.insert(k.clone(), v.clone());
                }
            }
            self.event(AUTOSOLVE_EVENT, payload);
        }
        targets.len()
    }

    fn autosolve_rate(&self) -> Option<u32> {
        match self.config.arm_rate(ARM_AUTOSOLVE95) {
            Some(0) => None,
            Some(r) => Some(r),
            None => Some(u32::MAX),
        }
    }

    /// `autosolve.queue_from_landing(pos)` (SOL-4.7).
    pub(crate) fn autosolve_from_landing(&mut self, pos: u64, now: Ms, env: &dyn QueueEnv) -> usize {
        if self.autosolve_rate().is_none() {
            return 0;
        }
        let analysis = env.last_analysis(pos);
        let (own, moves) = claims(analysis.as_ref());
        if own.is_none() && moves.is_empty() {
            return 0;
        }
        let pairs: Vec<(u64, String)> = moves.iter().map(|(m, _)| (pos, m.clone())).collect();
        let children = children_of(&pairs, env);
        let alive: BTreeSet<u64> =
            std::iter::once(pos).chain(children.values().copied()).filter(|&k| self.open_alive(k, env)).collect();
        let mut targets = targets_of(pos, own, &moves, &children, &alive);
        if targets.is_empty() {
            return 0;
        }
        let goals: BTreeMap<u64, &'static str> = targets.iter().map(|t| (t.0, t.1)).collect();
        let asked = self.already_asked(&goals);
        targets.retain(|t| !asked.contains(&t.0));
        if targets.is_empty() {
            return 0;
        }
        let (room, pending) = self.autosolve_room(AUTOSOLVE_QUEUE_CAP, 0, now);
        targets.truncate(room);
        self.autosolve_mint(&targets, pending, AUTOSOLVE_QUEUE_CAP, serde_json::json!({"via": "landing", "key": pos}), now)
    }

    /// `autosolve.drip_backlog(target, scan, window)` (SOL-4.8).
    pub(crate) fn autosolve_backlog(&mut self, step: &BacklogStep, now: Ms, env: &dyn QueueEnv) -> usize {
        let Some(rate) = self.autosolve_rate() else { return 0 };
        let target = step.target.min(AUTOSOLVE_BACKLOG_TARGET);
        if target == 0 {
            return 0;
        }
        let reserve = (rate - rate / 2) as usize;
        let (room, pending) = self.autosolve_room(target, reserve, now);
        if room == 0 || !self.backlog_current(step) {
            return 0;
        }
        let walk = self.backlog_rows(step, 0);
        let mut resume = walk.resume;
        let mut keys: Vec<u64> = Vec::new();
        for &(_, key) in &walk.rows {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        let mut claimed: BTreeMap<u64, Claims> = BTreeMap::new();
        for &key in &keys {
            if self.open_alive(key, env) {
                let (own, moves) = claims(env.last_analysis(key).as_ref());
                if own.is_some() || !moves.is_empty() {
                    claimed.insert(key, (own, moves));
                }
            }
        }
        let pairs: Vec<(u64, String)> =
            claimed.iter().flat_map(|(k, (_, moves))| moves.iter().map(move |(m, _)| (*k, m.clone()))).collect();
        let children = children_of(&pairs, env);
        let mut alive: BTreeSet<u64> = claimed.keys().copied().collect();
        alive.extend(children.values().copied().filter(|&c| self.open_alive(c, env)));
        // The newest search of each position, and what its showcase buys.
        let mut found: Vec<(u64, Vec<Target>)> = Vec::new();
        for &(task_id, key) in &walk.rows {
            if let Some((own, moves)) = claimed.remove(&key) {
                found.push((task_id, targets_of(key, own, &moves, &children, &alive)));
            }
        }
        // A position two parents claim keeps the goal of the first claim.
        let mut goals: BTreeMap<u64, &'static str> = BTreeMap::new();
        for (_, targets) in &found {
            for &(key, goal, _) in targets {
                goals.entry(key).or_insert(goal);
            }
        }
        let mut asked = self.already_asked(&goals);
        let mut batch: Vec<Target> = Vec::new();
        for (task_id, targets) in &found {
            for &item in targets {
                if asked.insert(item.0) {
                    batch.push(item);
                }
            }
            if batch.len() >= room {
                batch.truncate(room);
                resume = task_id + 1;
                break;
            }
        }
        let made = self.autosolve_mint(
            &batch,
            pending,
            target,
            serde_json::json!({"via": "backlog", "cursor": resume, "scanned": walk.rows.len()}),
            now,
        );
        self.save_backlog(BacklogArm::Autosolve, resume);
        made
    }
}
