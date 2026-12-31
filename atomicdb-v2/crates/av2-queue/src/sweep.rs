//! The +16 sweep (Q-10.1 .. Q-10.11): search again, once, the open positions
//! searched once at 64M or 128M whose value favours the side to move by +16 to
//! +90 pawns, White's strategy tree first.
//!
//! - **Plan** (Q-10.2..Q-10.4): a read of the graph, [`build_plan`], over
//!   any `GraphRead` (a reader thread, as v1's daily `sweep_plus16
//!   --rebuild`).  Its result goes to the writer in
//!   `Input::Sweep16 { op: SweepOp::Plan }`; the build id is made by the
//!   caller (v1: `uuid4`), `built_at` is the input's `now`.
//! - **Drip** (Q-10.5..Q-10.8): `SweepOp::Drip` in the writer, one step per
//!   selector pass, over the queue as it is and the graph through `QueueEnv`.
//! - **Fleet share and waiting flag** (Q-10.9, Q-10.10): `lease.rs`
//!   (`sweep_take_share`, `sweep_has_waiting`); the drip sets the flag.
//! - **Operator actions** (Q-10.11): `Forget`, `WithdrawPending`, `Rewind`
//!   and the read-only [`QueueState::sweep_status`].

use crate::arm_state::{SharedPlan, SweepCursor};
use crate::consts::*;
use crate::env::{PosInfo, QueueEnv};
use crate::model::*;
use crate::selector::still_reachable;
use crate::state::QueueState;
use av2_model::{Core, GraphRead, PosId, Status};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;

/// `sweep.SWEEP_NODES`: 128M plus the repair overbid (128,640,000).
pub const SWEEP_NODES: u64 = crate::repair::REPAIR_MIN_NODES * (1000 + crate::repair::REPAIR_OVERBID_PER_MILLE) / 1000;
pub const SWEEP_MULTIPV: u32 = 1;
pub const SWEEP_LOW_CP: i32 = 1600;
/// `MATE_BAND`, excluded.
pub const SWEEP_HIGH_CP: i32 = 9000;
pub const SEARCHED_MIN_NODES: u64 = 60_000_000;
pub const SEARCHED_MAX_NODES: u64 = 141_000_000;
pub const SWEEP_PENDING_CAP: usize = 256;
pub const SWEEP_USER_BACKLOG_MAX: i64 = 500;
pub const SWEEP_SCAN: usize = 2_048;
pub const SWEEP_BATCH: usize = 256;
pub const TREE_MAX_NODES: u64 = 2_500_000;
pub const TREE_MAX_PLIES: u32 = 200;
pub const SWEEP_EVENT: &str = "SWEEP16_ENQUEUED";

// ------------------------------------------------------------ the rule (Q-10.1)

/// `favoured_value(stm_white, value)`: +16..+90 for the side to move.
pub fn favoured_value(stm_white: bool, value: Option<i32>) -> bool {
    match value {
        None => false,
        Some(v) if stm_white => (SWEEP_LOW_CP..SWEEP_HIGH_CP).contains(&v),
        Some(v) => -SWEEP_HIGH_CP < v && v <= -SWEEP_LOW_CP,
    }
}

/// `searched_once(visits, nodes_invested)`.
pub fn searched_once(visits: i32, nodes_invested: u64) -> bool {
    visits == 1 && (SEARCHED_MIN_NODES..=SEARCHED_MAX_NODES).contains(&nodes_invested)
}

/// `qualifies(pos)`: the whole rule, on a position as the graph has it now.
pub fn qualifies(p: &PosInfo) -> bool {
    p.status == Status::Unknown && searched_once(p.visits, p.nodes_invested) && favoured_value(p.white_to_move, p.backed_eval.or(p.eval_cp))
}

// ------------------------------------------------------------ the plan (Q-10.2..Q-10.4)

/// `stats` of the tree walk.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkStats {
    pub nodes: u64,
    pub plies: u32,
    /// `exhausted`, `max_nodes` or `max_plies` (v1 also `time`, see
    /// `build_plan`).
    pub stopped: String,
}

/// The list the drip walks down (`sweep16.json`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SweepPlan {
    pub build_id: String,
    pub built_at: Ms,
    pub tree_count: usize,
    pub rest_count: usize,
    pub tree_stats: WalkStats,
    /// Positions read by the scan of the rest.
    #[serde(default)]
    pub scanned: u64,
    /// Tree candidates first (shallowest first), then the rest by highest
    /// absolute value.
    pub keys: Vec<u64>,
}

fn ext_of<G: GraphRead + ?Sized>(g: &G, id: PosId) -> (i32, u64) {
    g.ext(id).map(|e| (e.visits, e.nodes_invested)).unwrap_or((0, 0))
}

fn shown(c: &Core) -> Option<i32> {
    c.backed().or(c.eval()).map(i32::from)
}

/// `known_eval_of(status, backed_eval, eval_cp)` (PRI-1.2).
fn known(c: &Core) -> Option<i32> {
    match c.status() {
        Status::WhiteWin => Some(10000),
        Status::BlackWin => Some(-10000),
        Status::Draw => Some(0),
        Status::Unknown => shown(c),
    }
}

/// `walk_strategy_tree(max_nodes, max_plies)` (Q-10.2) with the sweep's
/// own `match`.  Breadth first from `root`; at a White ply the move the
/// value stands on (`backed_move`), else the best known child (strict `>`,
/// the first child in edge order wins a tie, D3); at a Black ply every open
/// reply.  The ply parity assumes White to move at the root, as in v1.
pub fn walk_strategy_tree<G: GraphRead + ?Sized>(g: &G, root: u64, max_nodes: u64, max_plies: u32) -> (Vec<u64>, WalkStats) {
    walk_strategy_tree_by(
        g,
        root,
        max_nodes,
        max_plies,
        |visits, nodes, value| searched_once(visits, nodes) && favoured_value(true, value),
        |_| {},
    )
}

/// `walk_strategy_tree(..., match, on_level)`: the same walk with v1's two
/// hooks (PR #224, for the backlog loaders).  `matches(visits,
/// nodes_invested, value)` picks the candidates among the open White-to-move
/// replies (value = `backed_eval`, else `eval_cp`); `on_level(keys)` gets
/// every ply's open positions, both colours, as the walk reaches them.
pub fn walk_strategy_tree_by<G, M, L>(
    g: &G,
    root: u64,
    max_nodes: u64,
    max_plies: u32,
    mut matches: M,
    mut on_level: L,
) -> (Vec<u64>, WalkStats)
where
    G: GraphRead + ?Sized,
    M: FnMut(i32, u64, Option<i32>) -> bool,
    L: FnMut(&[u64]),
{
    let mut stats = WalkStats { nodes: 0, plies: 0, stopped: "exhausted".into() };
    if root >= g.len() || g.core(PosId(root)).status() != Status::Unknown {
        return (Vec::new(), stats);
    }
    let mut level = vec![root];
    let mut visited: BTreeSet<u64> = BTreeSet::from([root]);
    let mut found = Vec::new();
    let mut found_set = BTreeSet::new();
    let mut edges = Vec::new();
    let mut ran_out = true;
    for ply in 0..=max_plies {
        if level.is_empty() {
            ran_out = false;
            break;
        }
        if stats.nodes >= max_nodes {
            stats.stopped = "max_nodes".into();
            ran_out = false;
            break;
        }
        stats.nodes += level.len() as u64;
        stats.plies = ply;
        on_level(&level);
        let white = ply % 2 == 0;
        let mut next = Vec::new();
        for &key in &level {
            edges.clear();
            g.children(PosId(key), &mut edges);
            if white {
                let mv = g.core(PosId(key)).backed_move;
                // Only the edge the value stands on is read when there is a
                // backed move: the fallback "best child" then looks at that
                // (empty) set, exactly as the v1 query did.
                if !mv.is_none() {
                    edges.retain(|e| e.mv == mv);
                }
                let mut pick = None;
                if !mv.is_none() {
                    pick = edges.iter().find(|e| e.mv == mv).map(|e| e.child);
                }
                if pick.is_none() {
                    let mut best: Option<(i32, PosId)> = None;
                    for e in &edges {
                        if let Some(v) = known(&g.edge_core(PosId(key), e))
                            && best.map(|b| v > b.0).unwrap_or(true)
                        {
                            best = Some((v, e.child));
                        }
                    }
                    pick = best.map(|b| b.1);
                }
                let Some(pick) = pick else { continue };
                if g.core(pick).status() != Status::Unknown || visited.contains(&pick.0) {
                    continue;
                }
                visited.insert(pick.0);
                next.push(pick.0);
                continue;
            }
            for e in &edges {
                let c = g.edge_core(PosId(key), e);
                if c.status() != Status::Unknown {
                    continue;
                }
                let child = e.child.0;
                let (visits, nodes) = ext_of(g, e.child);
                if !found_set.contains(&child) && matches(visits, nodes, shown(&c)) {
                    found.push(child);
                    found_set.insert(child);
                }
                if visited.insert(child) {
                    next.push(child);
                }
            }
        }
        level = next;
    }
    if ran_out {
        stats.stopped = "max_plies".into();
    }
    (found, stats)
}

/// `scan_candidates(exclude)` (Q-10.3): every qualifying position outside
/// `exclude`, highest absolute value first, ties by id (v1: by key; D3).
/// Returns the keys and how many positions were read.
pub fn scan_candidates<G: GraphRead + ?Sized>(g: &G, exclude: &BTreeSet<u64>) -> (Vec<u64>, u64) {
    let mut found: Vec<(i32, u64)> = Vec::new();
    for id in 0..g.len() {
        let c = g.core(PosId(id));
        if c.status() != Status::Unknown || exclude.contains(&id) {
            continue;
        }
        let (visits, nodes) = ext_of(g, PosId(id));
        let v = shown(&c);
        if searched_once(visits, nodes) && favoured_value(!c.black_to_move(), v) {
            found.push((v.unwrap().abs(), id));
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    (found.into_iter().map(|x| x.1).collect(), g.len())
}

/// `build_plan(max_nodes, max_plies, save=False)` (Q-10.4): the walk, then
/// the scan of the rest.  v1's shared two-hour wall-clock deadline is not
/// here (D1): `max_nodes` is the step budget of the walk, and the scan is a
/// pass over the ids.
pub fn build_plan<G: GraphRead + ?Sized>(g: &G, root: u64, max_nodes: u64, max_plies: u32, build_id: String, now: Ms) -> SweepPlan {
    let (tree, tree_stats) = walk_strategy_tree(g, root, max_nodes, max_plies);
    let exclude: BTreeSet<u64> = tree.iter().copied().collect();
    let (rest, scanned) = scan_candidates(g, &exclude);
    let mut keys = tree;
    let tree_count = keys.len();
    let rest_count = rest.len();
    keys.extend(rest);
    SweepPlan { build_id, built_at: now, tree_count, rest_count, tree_stats, scanned, keys }
}

// ------------------------------------------------------------ the writer side

/// What the writer does with the sweep (`Input::Sweep16`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SweepOp {
    /// `save_plan(plan)`: a new list, walked from its head.
    Plan { plan: SharedPlan },
    /// `forget_plan()` (`--stop`): the sweep stops.
    Forget,
    /// `withdraw_pending()`: hard delete of the sweep's own PENDING rows.
    WithdrawPending,
    /// `rewind()`: back to the head of the current list.
    Rewind,
    /// `drip(cap, user_backlog_max, scan)`; a negative `user_backlog_max`
    /// skips that gate.
    Drip { cap: usize, user_backlog_max: i64, scan: usize },
}

impl SweepOp {
    pub fn plan(plan: SweepPlan) -> SweepOp {
        SweepOp::Plan { plan: SharedPlan(Arc::new(plan)) }
    }
    /// The selector service's step with its production flags
    /// (`--sweep16-cap 256 --sweep16-user-backlog 500`).
    pub fn drip_default() -> SweepOp {
        SweepOp::Drip { cap: SWEEP_PENDING_CAP, user_backlog_max: SWEEP_USER_BACKLOG_MAX, scan: SWEEP_SCAN }
    }
}

/// `sweep.status()` minus the counts v1 read over the whole task history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SweepStatus {
    pub rate_per_hour: u32,
    pub pending: usize,
    pub adopted_pending: usize,
    pub leased: usize,
    /// COMPLETED rows of the arm still retained in memory (v1 counted every
    /// one ever made).
    pub completed_retained: usize,
    pub user_backlog: usize,
    pub build_id: Option<String>,
    pub built_at: Option<Ms>,
    pub tree_count: usize,
    pub rest_count: usize,
    pub cursor: u64,
    pub left: u64,
}

impl QueueState {
    /// Apply a sweep operation.  `(made or withdrawn, rewound build id)`.
    pub(crate) fn sweep_op(&mut self, op: &SweepOp, now: Ms, env: &dyn QueueEnv) -> crate::input::Output {
        use crate::input::Output;
        match op {
            SweepOp::Plan { plan } => {
                let build_id = plan.0.build_id.clone();
                self.set_sweep_plan(Some(plan.clone()));
                self.set_sweep_cursor(Some(SweepCursor { build_id, cursor: 0 }));
                Output::Ok
            }
            SweepOp::Forget => {
                if self.arms.plan.is_some() {
                    self.set_sweep_plan(None);
                }
                self.set_sweep_cursor(None);
                Output::Ok
            }
            SweepOp::WithdrawPending => Output::Made { count: self.sweep_withdraw_pending() },
            SweepOp::Rewind => {
                let build_id = self.arms.plan.as_ref().map(|p| p.0.build_id.clone());
                if let Some(b) = &build_id {
                    self.set_sweep_cursor(Some(SweepCursor { build_id: b.clone(), cursor: 0 }));
                }
                Output::Rewound { build_id }
            }
            SweepOp::Drip { cap, user_backlog_max, scan } => {
                Output::Made { count: self.sweep_drip(*cap, *user_backlog_max, *scan, now, env) }
            }
        }
    }

    /// `pending_count()`: the sweep's own waiting rows (FILL; adopted USER
    /// rows of the arm are somebody's request).
    pub fn sweep_pending(&self) -> usize {
        self.sweep_pending_ids(Source::Fill).len()
    }

    fn sweep_pending_ids(&self, source: Source) -> Vec<u64> {
        self.idx.pending_arm.get(ARM_SWEEP16).into_iter().flatten().copied().filter(|id| self.tasks[id].source == source).collect()
    }

    /// `user_backlog()`: PENDING USER rows, every account.
    pub fn user_backlog(&self) -> usize {
        self.idx.user_pending_by_eff.values().sum()
    }

    /// `_load_cursor(build_id)`: 0 for a list the cursor is not for.
    fn sweep_cursor_for(&self, build_id: &str) -> u64 {
        match &self.arms.sweep_cursor {
            Some(c) if c.build_id == build_id => c.cursor,
            _ => 0,
        }
    }

    /// `withdraw_pending()` (Q-10.11).
    fn sweep_withdraw_pending(&mut self) -> usize {
        let ids = self.sweep_pending_ids(Source::Fill);
        for &id in &ids {
            self.drop_task(id);
        }
        ids.len()
    }

    /// `_revive(task)` (Q-10.7): the sweep's own absorbed row back to PENDING,
    /// created now, at today's budget.
    fn sweep_revive(&mut self, id: u64, now: Ms) -> bool {
        let t = &self.tasks[&id];
        if t.arm != ARM_SWEEP16 || t.source != Source::Fill || !t.is_absorbed() {
            return false;
        }
        let old_created = t.created;
        self.update_task(id, |t| {
            t.state = TState::Pending;
            t.completed = None;
            t.created = now;
            t.budget = t.budget.max(SWEEP_NODES);
        });
        self.rearm_log(ARM_SWEEP16, old_created, ARM_SWEEP16, now, now);
        true
    }

    /// `drip(cap, user_backlog_max, scan)` (Q-10.5 .. Q-10.8).
    pub(crate) fn sweep_drip(&mut self, cap: usize, user_backlog_max: i64, scan: usize, now: Ms, env: &dyn QueueEnv) -> usize {
        if cap == 0 || self.config.arm_rate(ARM_SWEEP16) == Some(0) {
            return 0;
        }
        let Some(plan) = self.arms.plan.clone() else { return 0 };
        let keys = &plan.0.keys;
        if keys.is_empty() {
            return 0;
        }
        let pending = self.sweep_pending();
        let mut room = cap.saturating_sub(pending);
        if room == 0 {
            return 0;
        }
        if user_backlog_max >= 0 && self.config.sweep_share() <= 0.0 && self.user_backlog() as i64 > user_backlog_max {
            return 0;
        }
        if let Some(hourly) = self.take_arm_room(ARM_SWEEP16, now) {
            room = room.min(hourly);
        }
        if room == 0 {
            return 0;
        }
        let build_id = plan.0.build_id.clone();
        let start = self.sweep_cursor_for(&build_id) as usize;
        let mut cursor = start;
        let mut made = 0;
        while made < room && cursor < keys.len() && cursor - start < scan {
            let end = (cursor + SWEEP_BATCH.min(scan - (cursor - start))).min(keys.len());
            let batch = &keys[cursor..end];
            // `live` is read once per batch, before the purchases, as in v1.
            let live: BTreeSet<u64> = batch.iter().copied().filter(|&k| self.has_live_task(k)).collect();
            let mut used = 0;
            for &key in batch {
                if made >= room {
                    break;
                }
                used += 1;
                let p = env.pos(key);
                if !p.exists || live.contains(&key) || !qualifies(&p) || !still_reachable(env, key) {
                    continue;
                }
                match self.slot(key, p.visits).map(|t| t.id) {
                    None => {
                        let id = self.alloc_task_id();
                        let mut t = Task::new(id, key, p.visits, SWEEP_NODES, now);
                        t.multipv = SWEEP_MULTIPV;
                        t.source = Source::Fill;
                        t.arm = ARM_SWEEP16.to_string();
                        self.insert_task(t);
                        self.note_arm_created(ARM_SWEEP16, now);
                        made += 1;
                    }
                    Some(id) => {
                        if self.sweep_revive(id, now) {
                            made += 1;
                        }
                    }
                }
            }
            cursor += used;
        }
        self.set_sweep_cursor(Some(SweepCursor { build_id, cursor: cursor as u64 }));
        if made > 0 {
            self.sweep_note_waiting(true, now);
            self.event(
                SWEEP_EVENT,
                serde_json::json!({"queued": made, "pending_before": pending, "cap": cap, "cursor": cursor, "total": keys.len()}),
            );
        }
        made
    }

    /// The cached `has_waiting` flag and when it expires (Q-10.10).
    pub fn sweep_waiting_flag(&self) -> Option<(bool, Ms)> {
        self.sweep_waiting
    }

    /// `sweep.status()` (Q-10.11), read-only.
    pub fn sweep_status(&self) -> SweepStatus {
        let count = |state: TState| self.tasks.values().filter(|t| t.arm == ARM_SWEEP16 && t.state == state).count();
        let plan: Option<&SweepPlan> = self.arms.plan.as_ref().map(|p| &*p.0);
        let cursor = plan.map(|p| self.sweep_cursor_for(&p.build_id)).unwrap_or(0);
        SweepStatus {
            rate_per_hour: self.config.arm_rate(ARM_SWEEP16).unwrap_or(0),
            pending: self.sweep_pending(),
            adopted_pending: self.sweep_pending_ids(Source::User).len(),
            leased: count(TState::Leased),
            completed_retained: count(TState::Completed),
            user_backlog: self.user_backlog(),
            build_id: plan.map(|p| p.build_id.clone()),
            built_at: plan.map(|p| p.built_at),
            tree_count: plan.map(|p| p.tree_count).unwrap_or(0),
            rest_count: plan.map(|p| p.rest_count).unwrap_or(0),
            cursor,
            left: plan.map(|p| (p.keys.len() as u64).saturating_sub(cursor)).unwrap_or(0),
        }
    }
}
