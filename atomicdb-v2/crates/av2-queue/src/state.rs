//! The queue state of the single writer, its indexes, and its deltas.
//!
//! # Model
//!
//! `QueueState` holds every row the queue rules read: the analysis tasks that
//! can still matter (open, parked on the current visit, cancelled, or served
//! within the last hour), the proof tasks, worker pings, serving preferences,
//! tombstones, the arm hourly logs, receipt windows and the configuration.
//! Indexes are derived from the rows and rebuilt on load.
//!
//! # Deltas: how leases survive a restart
//!
//! Every input is applied by `QueueState::apply` (in `apply.rs`) to the
//! state, and every row the input changed is recorded.  When the input
//! finishes, `finish` turns those rows into [`Delta`]s: the full new value of
//! each changed row (or its removal).  The writer logs the input and its
//! deltas in the same frame as the rest of the batch (`fact::record`), so:
//!
//! - replaying the deltas of the log onto a snapshot gives back the exact
//!   state, without the graph and without the rules (`apply_deltas`);
//! - a LEASED row is in the log the moment its lease is acknowledged, with
//!   its token and heartbeat; after a restart the same worker heartbeats and
//!   submits against the same row, so a running 2B search is not lost.
//!
//! The deltas are idempotent (upserts of whole rows), so replaying a frame
//! twice is harmless, as for the store's redo records.

use crate::config::QueueConfig;
use crate::consts::*;
use crate::cow::{BucketMap, ShardedMap, ShardedSet};
use crate::model::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

/// Bought and searched rungs of the rows folded out of memory (Q-6.2):
/// `bought` = max `budget_nodes` over COMPLETED rows (absorbed included),
/// `searched` = max over COMPLETED rows with `nodes_searched > 0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ladder {
    #[serde(default)]
    pub bought: Option<u64>,
    #[serde(default)]
    pub searched: Option<u64>,
}

impl Ladder {
    /// The ladder fields of a position's ext record (`av2_model::Ext`).
    pub fn from_ext(e: &av2_model::Ext) -> Ladder {
        Ladder { bought: av2_model::Ext::ladder_nodes(e.ladder_bought), searched: e.searched_nodes() }
    }

    /// Write this ladder into an ext record (floored to 1,000 nodes, which
    /// keeps every comparison against a rung or a clamp exact).
    pub fn store_in(&self, e: &mut av2_model::Ext) {
        e.ladder_bought = self.bought.map(av2_model::Ext::ladder_units).unwrap_or(0);
        e.ladder_searched = self.searched.map(av2_model::Ext::ladder_units).unwrap_or(0);
        e.searched_exact = self.searched.unwrap_or(0);
    }

    fn merge(&mut self, o: &Ladder) {
        self.bought = self.bought.max(o.bought);
        self.searched = self.searched.max(o.searched);
    }

    fn fold(&mut self, t: &Task) {
        if t.state == TState::Completed {
            self.bought = Some(self.bought.map_or(t.budget, |b| b.max(t.budget)));
            if t.nodes_searched > 0 {
                self.searched = Some(self.searched.map_or(t.budget, |b| b.max(t.budget)));
            }
        }
    }
}

/// A change to the state, as logged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "d", rename_all = "snake_case")]
pub enum Delta {
    Task {
        task: Box<Task>,
    },
    DropTask {
        id: u64,
    },
    Solve {
        task: Box<SolveTask>,
    },
    Ping {
        machine: String,
        user: String,
        ping: Ping,
    },
    Pref {
        account: String,
        pref: Pref,
    },
    Serving {
        account: String,
        machine: String,
        serving: Serving,
    },
    Dead {
        pos: u64,
        dead: bool,
        #[serde(default)]
        revived: bool,
    },
    ArmLog {
        arm: String,
        created: Vec<Ms>,
    },
    Receipt {
        key: String,
        at: Ms,
    },
    Counters {
        next_task: u64,
        next_solve: u64,
        sweep_leases: u64,
    },
    SweepWaiting {
        waiting: Option<(bool, Ms)>,
    },
    Config {
        config: Box<QueueConfig>,
    },
    /// Sweep plan and cursor, history-walk cursors (`arm_state`).
    Arms {
        delta: crate::arm_state::ArmDelta,
    },
    /// A community backlog row (Q-6.42), whole.
    BacklogItem {
        item: Box<crate::backlog::BacklogItem>,
    },
    /// A backlog subscription (Q-6.45), whole.
    BacklogSub {
        sub: Box<crate::backlog::BacklogSub>,
    },
    /// A searched COMPLETED row of a remembered arm left memory
    /// (`state::REMEMBERED_ARMS`): the fact that it ran stays.
    ArmSearched {
        pos: u64,
        arm: String,
    },
    /// Cut-over import (`QueueState::import_deltas`): forget every row and
    /// memory, keep the configuration.  The deltas after it in the same
    /// import rebuild v1's queue whole.
    Reset,
}

/// Arms whose searched COMPLETED rows a rule asks about forever, so the
/// fact survives retention (`prune`): `idle_repair._already_repaired`
/// (`repair`) and `backlog._already_deep` (`deep25`), both read by the
/// backlog verdicts (Q-6.43).
pub const REMEMBERED_ARMS: &[&str] = &[ARM_REPAIR, crate::backlog::DEEP_ARM];

/// A log entry for the projection (v1 `DBEvent`), produced by an input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub kind: String,
    pub payload: serde_json::Value,
}

/// Ids per shard of `QueueState::tasks` (ids are dense): `2^8`.  A clone
/// of the queue (the read copies, `QueueCopy`) copies one handle per shard;
/// the writer's first change to a shard after it copies that shard.
pub(crate) const TASK_SHIFT: u32 = 8;
/// Milliseconds per shard of the `served` index: `2^18` (about 4 minutes).
pub(crate) const SERVED_SHIFT: u32 = 18;
/// Buckets of the per-position indexes (`by_pos`, `slots`): `2^16`.
pub(crate) const BUCKET_BITS: u32 = 16;

#[derive(Default, Debug, Clone)]
pub(crate) struct Indexes {
    /// PENDING or LEASED (`CHARGED`).
    pub charged: BTreeSet<u64>,
    pub pending: BTreeSet<u64>,
    pub leased: BTreeSet<u64>,
    /// PENDING rows that once had a lease (Q-2.8 `_absorb_requeued` scope).
    pub requeued: BTreeSet<u64>,
    /// (position, generation) -> task (Q-1.3).
    pub slots: BucketMap<(u64, i32), u64, BUCKET_BITS>,
    /// Every retained task of a position.
    pub by_pos: BucketMap<u64, BTreeSet<u64>, BUCKET_BITS>,
    /// (leased_at, id) of LEASED or COMPLETED rows with a lease (Q-2.19).
    pub served: ShardedSet<(Ms, u64), SERVED_SHIFT>,
    /// PENDING rows by arm.
    pub pending_arm: BTreeMap<String, BTreeSet<u64>>,
    /// USER CHARGED rows by author (Q-5.4, Q-5.10).
    pub user_by_author: BTreeMap<String, BTreeSet<u64>>,
    /// USER CHARGED rows by effective account, in fair-share window order
    /// (Q-5.6): (running_first, background, queue_seq, id).
    pub user_by_eff: BTreeMap<String, BTreeSet<(u8, bool, i64, u64)>>,
    /// Partitions with rows whose keys are not a function of the partition
    /// alone (backed rows, lane rows, anonymous): count of such rows.
    pub user_irr_rows: BTreeMap<String, BTreeSet<u64>>,
    /// PENDING USER rows per effective account.
    pub user_pending_by_eff: BTreeMap<String, usize>,
    /// PENDING rows only their author's workers run (`Task::own_extra`),
    /// in window order.  They are in no `user_by_eff` partition, so the
    /// other workers never walk over them.
    pub own_extra: BTreeMap<String, BTreeSet<(u8, bool, i64, u64)>>,
    /// Non-USER CHARGED rows.
    pub other_charged: BTreeSet<u64>,
    pub solve_pending: BTreeSet<u64>,
    pub solve_leased: BTreeSet<u64>,
    pub solve_by_pos: HashMap<u64, BTreeSet<u64>>,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct TxLog {
    pub tasks: BTreeSet<u64>,
    pub solves: BTreeSet<u64>,
    pub pings: BTreeSet<(String, String)>,
    pub prefs: BTreeSet<String>,
    pub serving: BTreeSet<(String, String)>,
    /// Ladder writes for the writer (ext fields, rows folded out).
    pub ladder: BTreeMap<u64, Ladder>,
    pub dead: BTreeSet<u64>,
    pub arms: BTreeSet<String>,
    pub receipts: BTreeSet<String>,
    pub counters: bool,
    pub sweep: bool,
    pub config: bool,
    pub events: Vec<Event>,
    pub arms_state: crate::arm_state::ArmTx,
    pub backlog_items: BTreeSet<u64>,
    pub backlog_subs: BTreeSet<u64>,
    pub arm_searched: BTreeSet<(u64, String)>,
}

/// The queue: see the module documentation.
#[derive(Default, Debug, Clone)]
pub struct QueueState {
    pub(crate) config: QueueConfig,
    pub(crate) tasks: ShardedMap<u64, Task, TASK_SHIFT>,
    /// Where the next `prune` goes on (not saved: a start begins again).
    prune_from: u64,
    pub(crate) solves: BTreeMap<u64, SolveTask>,
    pub(crate) pings: BTreeMap<(String, String), Ping>,
    pub(crate) prefs: BTreeMap<String, Pref>,
    pub(crate) serving: BTreeMap<(String, String), Serving>,
    pub(crate) dead: BTreeSet<u64>,
    /// Tombstones revived since import: v1 wrote `priority = 0.0` (PRI-1.7).
    pub(crate) revived: BTreeSet<u64>,
    pub(crate) arm_log: BTreeMap<String, VecDeque<Ms>>,
    pub(crate) receipts: crate::receipts::Receipts,
    pub(crate) next_task: u64,
    pub(crate) next_solve: u64,
    pub(crate) sweep_leases: u64,
    pub(crate) sweep_waiting: Option<(bool, Ms)>,
    pub(crate) idx: Indexes,
    pub(crate) tx: TxLog,
    /// Sweep plan/cursor, history-walk cursors (Q-10, SOL-4.8).
    pub(crate) arms: crate::arm_state::ArmState,
    /// Community backlogs and subscriptions (Q-6.42..Q-6.45).
    pub(crate) backlog: crate::backlog::Backlogs,
    /// `(position, arm)` of searched COMPLETED rows of `REMEMBERED_ARMS`
    /// folded out of memory.
    pub(crate) arm_searched: BTreeSet<(u64, String)>,
    /// Account -> the connection it asks from, only for connections that
    /// more than one account uses (`set_connections`).  Not in the snapshot:
    /// the writer hands it over, and what it decides lands in the deltas.
    pub(crate) connections: std::sync::Arc<BTreeMap<String, u32>>,
}

/// Serialised form of the whole state (snapshot next to a checkpoint).
#[derive(Serialize, Deserialize)]
struct Snapshot {
    format: u32,
    config: QueueConfig,
    tasks: Vec<Task>,
    solves: Vec<SolveTask>,
    pings: Vec<(String, String, Ping)>,
    prefs: Vec<(String, Pref)>,
    serving: Vec<(String, String, Serving)>,
    dead: Vec<u64>,
    #[serde(default)]
    revived: Vec<u64>,
    arm_log: Vec<(String, Vec<Ms>)>,
    receipts: Vec<(String, Ms)>,
    next_task: u64,
    next_solve: u64,
    sweep_leases: u64,
    sweep_waiting: Option<(bool, Ms)>,
    #[serde(default)]
    arms: crate::arm_state::ArmState,
    #[serde(default)]
    backlog_items: Vec<crate::backlog::BacklogItem>,
    #[serde(default)]
    backlog_subs: Vec<crate::backlog::BacklogSub>,
    #[serde(default)]
    arm_searched: Vec<(u64, String)>,
}

/// 2: the folded ladder moved to the ext record (it is graph data now).
/// 3: the arms' writer state (`arms`), the community backlogs and
/// subscriptions, the remembered searched arms (`arm_searched`); a format-2
/// snapshot restores with them empty.
const SNAPSHOT_FORMAT: u32 = 3;
const SNAPSHOT_FORMATS_READ: [u32; 2] = [2, 3];

impl QueueState {
    pub fn new(config: QueueConfig) -> QueueState {
        QueueState { config, next_task: 1, next_solve: 1, ..Default::default() }
    }

    /// The accounts that share a connection: together they get the turns of
    /// one account (community vote, 28-Dec-2026).
    pub fn set_connections(&mut self, shared: std::sync::Arc<BTreeMap<String, u32>>) {
        self.connections = shared;
    }

    pub fn config(&self) -> &QueueConfig {
        &self.config
    }
    pub fn task(&self, id: u64) -> Option<&Task> {
        self.tasks.get(&id)
    }
    pub fn solve(&self, id: u64) -> Option<&SolveTask> {
        self.solves.get(&id)
    }
    pub fn tasks(&self) -> impl Iterator<Item = &Task> {
        self.tasks.values()
    }
    /// Rows of the queue's memory of receipts (metrics, tests).
    pub fn receipt_count(&self) -> usize {
        self.receipts.len()
    }
    pub fn solves(&self) -> impl Iterator<Item = &SolveTask> {
        self.solves.values()
    }
    /// Every `WorkerServing` row: `((account, machine base), serving)`.
    pub fn servings(&self) -> impl Iterator<Item = (&(String, String), &Serving)> {
        self.serving.iter()
    }
    pub fn ping(&self, machine: &str, user: &str) -> Option<&Ping> {
        self.pings.get(&(machine.to_string(), user.to_string()))
    }
    /// Every `WorkerPing`, keyed `(machine, account)` (api/my-workers).
    pub fn pings(&self) -> impl Iterator<Item = (&(String, String), &Ping)> {
        self.pings.iter()
    }
    /// The account whose worker holds a leased task: the ping of its machine
    /// that names the task as its current one, else the only account with a
    /// ping under that machine name.  `None` when unknown or ambiguous (two
    /// accounts may use the same machine name).
    pub fn lease_account(&self, t: &Task) -> Option<&str> {
        if t.machine.is_empty() {
            return None;
        }
        let rows = || self.pings.range((t.machine.clone(), String::new())..).take_while(|((m, _), _)| *m == t.machine);
        if let Some(((_, user), _)) = rows().find(|(_, p)| p.current_task == Some(t.id)) {
            return Some(user.as_str());
        }
        let mut users = rows().map(|((_, u), _)| u.as_str());
        let first = users.next()?;
        users.next().is_none().then_some(first)
    }
    pub fn pref(&self, account: &str) -> Pref {
        self.prefs.get(account).cloned().unwrap_or_default()
    }
    pub fn is_dead(&self, pos: u64) -> bool {
        self.dead.contains(&pos)
    }
    /// Highest task id handed out so far (`_task_counter`, PRI-4.4; 0 if none).
    pub fn max_task_id(&self) -> u64 {
        self.next_task.saturating_sub(1)
    }
    pub fn pending_count(&self) -> usize {
        self.idx.pending.len()
    }
    pub fn leased_count(&self) -> usize {
        self.idx.leased.len()
    }
    /// The LEASED rows, lowest id first (the website's workers page and "Now
    /// analyzing": v1's LEASED band of `state`, a few rows).
    pub fn leased_tasks(&self) -> impl Iterator<Item = &Task> {
        self.idx.leased.iter().filter_map(|id| self.tasks.get(id))
    }
    pub fn retained_count(&self) -> usize {
        self.tasks.len()
    }
    /// Every row the queue holds for a position, whatever its state, lowest id
    /// first.  A page that needs the rows of a few positions asks here: a walk
    /// over `tasks()` for each of them took a minute on a busy day.
    pub fn tasks_of(&self, pos: u64) -> impl Iterator<Item = &Task> {
        self.idx.by_pos.get(&pos).into_iter().flatten().filter_map(|id| self.tasks.get(id))
    }
    /// The PENDING and LEASED rows, lowest id first (`tasks()` also walks the
    /// finished ones, which are far more).
    pub fn live_tasks(&self) -> impl Iterator<Item = &Task> {
        let mut ids: Vec<u64> = self.idx.pending.iter().chain(self.idx.leased.iter()).copied().collect();
        ids.sort_unstable();
        ids.into_iter().filter_map(|id| self.tasks.get(&id))
    }
    /// Live (PENDING or LEASED) tasks of a position, lowest id first.
    pub fn live_tasks_of(&self, pos: u64) -> Vec<&Task> {
        self.idx.by_pos.get(&pos).into_iter().flatten().filter_map(|id| self.tasks.get(id)).filter(|t| t.state.charged()).collect()
    }
    /// `proof._has_live_task(pos)`: a PENDING or LEASED task, any generation.
    pub fn has_live_task(&self, pos: u64) -> bool {
        self.idx.by_pos.get(&pos).into_iter().flatten().any(|id| self.tasks.get(id).map(|t| t.state.charged()).unwrap_or(false))
    }
    /// The task on a slot, whatever its state (Q-1.3).
    pub fn slot(&self, pos: u64, generation: i32) -> Option<&Task> {
        self.idx.slots.get(&(pos, generation)).and_then(|id| self.tasks.get(id))
    }

    // ------------------------------------------------------------ ladder (Q-6.2)

    /// `_completed_max_budget(pos)`: the rung bought (absorbed rows included):
    /// the ext ladder of the rows folded out, and the rows still here.
    pub fn completed_max_budget(&self, pos: u64, env: &dyn crate::env::QueueEnv) -> Option<u64> {
        let mut l = env.ladder(pos);
        for id in self.idx.by_pos.get(&pos).into_iter().flatten() {
            l.fold(&self.tasks[id]);
        }
        l.bought
    }

    /// The size of the first search of `pos`.
    pub fn first_size(&self, pos: u64, env: &dyn crate::env::QueueEnv) -> u64 {
        crate::budget::first_search(|| env.men(pos))
    }

    /// `server_picked_budget`, where a first search has the size it has for
    /// this position.
    pub(crate) fn server_budget(
        &self,
        pos: u64,
        budget: u64,
        clamp: Option<crate::budget::Clamp>,
        p: &crate::env::PosInfo,
        env: &dyn crate::env::QueueEnv,
    ) -> u64 {
        let b = crate::budget::server_picked_budget(budget, clamp, Some(p), self.config.interior_deep_rungs);
        if b == crate::consts::FIRST_SEARCH_NODES && p.visits == 0 { self.first_size(pos, env) } else { b }
    }

    /// `searched_budget(pos)`: the deepest search that ran.
    pub fn searched_budget(&self, pos: u64, env: &dyn crate::env::QueueEnv) -> Option<u64> {
        let mut l = env.ladder(pos);
        for id in self.idx.by_pos.get(&pos).into_iter().flatten() {
            l.fold(&self.tasks[id]);
        }
        l.searched
    }

    // ------------------------------------------------------------ mutation helpers

    fn unindex(&mut self, t: &Task) {
        let idx = &mut self.idx;
        idx.charged.remove(&t.id);
        idx.pending.remove(&t.id);
        idx.leased.remove(&t.id);
        idx.requeued.remove(&t.id);
        if idx.slots.get(&(t.pos, t.generation)) == Some(&t.id) {
            idx.slots.remove(&(t.pos, t.generation));
        }
        if let Some(s) = idx.by_pos.get_mut(&t.pos) {
            s.remove(&t.id);
            if s.is_empty() {
                idx.by_pos.remove(&t.pos);
            }
        }
        if let Some(at) = t.leased_at {
            idx.served.remove(&(at, t.id));
        }
        if let Some(s) = idx.pending_arm.get_mut(&t.arm) {
            s.remove(&t.id);
        }
        if let Some(s) = idx.user_by_author.get_mut(&t.requested_by) {
            s.remove(&t.id);
            if s.is_empty() {
                idx.user_by_author.remove(&t.requested_by);
            }
        }
        let eff = t.effective_account().to_string();
        if let Some(s) = idx.user_by_eff.get_mut(&eff) {
            if s.remove(&window_key(t)) {
                if irregular(t) {
                    let r = idx.user_irr_rows.get_mut(&eff).unwrap();
                    r.remove(&t.id);
                    if r.is_empty() {
                        idx.user_irr_rows.remove(&eff);
                    }
                }
                if t.state == TState::Pending {
                    let n = idx.user_pending_by_eff.get_mut(&eff).unwrap();
                    *n -= 1;
                    if *n == 0 {
                        idx.user_pending_by_eff.remove(&eff);
                    }
                }
            }
            if s.is_empty() {
                idx.user_by_eff.remove(&eff);
            }
        }
        if let Some(s) = idx.own_extra.get_mut(&t.requested_by) {
            s.remove(&window_key(t));
            if s.is_empty() {
                idx.own_extra.remove(&t.requested_by);
            }
        }
        idx.other_charged.remove(&t.id);
    }

    fn index(&mut self, t: &Task) {
        let idx = &mut self.idx;
        idx.slots.insert((t.pos, t.generation), t.id);
        idx.by_pos.get_or_default(t.pos).insert(t.id);
        match t.state {
            TState::Pending => {
                idx.charged.insert(t.id);
                idx.pending.insert(t.id);
                if t.leased_at.is_some() && t.machine.is_empty() && t.heartbeat_at.is_none() {
                    idx.requeued.insert(t.id);
                }
                idx.pending_arm.entry(t.arm.clone()).or_default().insert(t.id);
            }
            TState::Leased => {
                idx.charged.insert(t.id);
                idx.leased.insert(t.id);
            }
            _ => {}
        }
        if matches!(t.state, TState::Leased | TState::Completed)
            && let Some(at) = t.leased_at
        {
            idx.served.insert((at, t.id));
        }
        if t.state.charged() {
            if t.source == Source::User {
                idx.user_by_author.entry(t.requested_by.clone()).or_default().insert(t.id);
                if t.own_extra() {
                    if t.state == TState::Pending {
                        idx.own_extra.entry(t.requested_by.clone()).or_default().insert(window_key(t));
                    }
                    return;
                }
                idx.user_by_eff.entry(t.effective_account().to_string()).or_default().insert(window_key(t));
                if irregular(t) {
                    idx.user_irr_rows.entry(t.effective_account().to_string()).or_default().insert(t.id);
                }
                if t.state == TState::Pending {
                    *idx.user_pending_by_eff.entry(t.effective_account().to_string()).or_default() += 1;
                }
            } else {
                idx.other_charged.insert(t.id);
            }
        }
    }

    /// Insert a new row (the caller checked the slot is free).
    pub(crate) fn insert_task(&mut self, t: Task) {
        debug_assert!(!self.tasks.contains_key(&t.id));
        debug_assert!(!self.idx.slots.contains_key(&(t.pos, t.generation)), "slot taken");
        self.index(&t);
        self.tx.tasks.insert(t.id);
        self.tasks.insert(t.id, t);
    }

    /// Allocate the next task id.
    pub(crate) fn alloc_task_id(&mut self) -> u64 {
        let id = self.next_task.max(1);
        self.next_task = id + 1;
        self.tx.counters = true;
        id
    }

    pub(crate) fn alloc_solve_id(&mut self) -> u64 {
        let id = self.next_solve.max(1);
        self.next_solve = id + 1;
        self.tx.counters = true;
        id
    }

    /// Change a row in place; indexes and the delta log follow.
    pub(crate) fn update_task<R>(&mut self, id: u64, f: impl FnOnce(&mut Task) -> R) -> Option<R> {
        let mut t = self.tasks.remove(&id)?;
        self.unindex(&t);
        let r = f(&mut t);
        self.index(&t);
        self.tasks.insert(id, t);
        self.tx.tasks.insert(id);
        Some(r)
    }

    pub(crate) fn drop_task(&mut self, id: u64) {
        if let Some(t) = self.tasks.remove(&id) {
            self.unindex(&t);
            self.tx.tasks.insert(id);
        }
    }

    fn unindex_solve(&mut self, s: &SolveTask) {
        self.idx.solve_pending.remove(&s.id);
        self.idx.solve_leased.remove(&s.id);
        if let Some(v) = self.idx.solve_by_pos.get_mut(&s.pos) {
            v.remove(&s.id);
        }
    }
    fn index_solve(&mut self, s: &SolveTask) {
        match s.state {
            SolveState::Pending => {
                self.idx.solve_pending.insert(s.id);
            }
            SolveState::Leased => {
                self.idx.solve_leased.insert(s.id);
            }
            _ => {}
        }
        self.idx.solve_by_pos.entry(s.pos).or_default().insert(s.id);
    }

    pub(crate) fn insert_solve(&mut self, s: SolveTask) {
        self.index_solve(&s);
        self.tx.solves.insert(s.id);
        self.solves.insert(s.id, s);
    }

    pub(crate) fn update_solve<R>(&mut self, id: u64, f: impl FnOnce(&mut SolveTask) -> R) -> Option<R> {
        let mut s = self.solves.remove(&id)?;
        self.unindex_solve(&s);
        let r = f(&mut s);
        self.index_solve(&s);
        self.solves.insert(id, s);
        self.tx.solves.insert(id);
        Some(r)
    }

    pub(crate) fn ping_mut(&mut self, machine: &str, user: &str) -> &mut Ping {
        let key = (machine.to_string(), user.to_string());
        self.tx.pings.insert(key.clone());
        self.pings.entry(key).or_default()
    }

    pub(crate) fn ping_mut_existing(&mut self, machine: &str, user: &str) -> Option<&mut Ping> {
        let key = (machine.to_string(), user.to_string());
        if self.pings.contains_key(&key) {
            self.tx.pings.insert(key.clone());
        }
        self.pings.get_mut(&key)
    }

    /// PRI-1.7 revival: the tombstone goes and v1's stored priority becomes 0.0.
    pub(crate) fn revive(&mut self, pos: u64) {
        let was = self.dead.remove(&pos);
        let new = self.revived.insert(pos);
        if was || new {
            self.tx.dead.insert(pos);
        }
    }

    /// `Position.priority` as the lease reads it for AUTO/FILL rows (Q-2.16
    /// key 8).  Exact port (default): what v1 has stored today, i.e. `DEAD`
    /// for a tombstone, 0.0 for a revived one, else the value the last pass
    /// left (production has run `--no-priorities` since 29-Aug), which the
    /// environment provides.  With `computed_priority` on (a later switch):
    /// the priority computed in memory (D5).
    pub fn queue_rank(&self, pos: u64, env: &dyn crate::env::QueueEnv) -> f64 {
        if self.dead.contains(&pos) {
            return DEAD;
        }
        if self.config.computed_priority {
            return env.computed_priority(pos).unwrap_or(0.0);
        }
        if self.revived.contains(&pos) {
            return 0.0;
        }
        env.queue_rank(pos)
    }

    pub fn is_revived(&self, pos: u64) -> bool {
        self.revived.contains(&pos)
    }

    pub(crate) fn set_dead(&mut self, pos: u64, dead: bool) {
        let changed = if dead { self.dead.insert(pos) } else { self.dead.remove(&pos) };
        if changed {
            self.tx.dead.insert(pos);
        }
    }

    pub(crate) fn note_arm_created(&mut self, arm: &str, at: Ms) {
        self.arm_log.entry(arm.to_string()).or_default().push_back(at);
        self.tx.arms.insert(arm.to_string());
    }

    pub(crate) fn event(&mut self, kind: &str, payload: serde_json::Value) {
        self.tx.events.push(Event { kind: kind.to_string(), payload });
    }

    /// Absorb (Q-1.11) the PENDING rows among `ids`; returns how many.
    pub(crate) fn absorb(&mut self, ids: &[u64], now: Ms) -> usize {
        let mut n = 0;
        for &id in ids {
            if self.tasks.get(&id).map(|t| t.state == TState::Pending).unwrap_or(false) {
                self.update_task(id, |t| t.absorb(now));
                n += 1;
            }
        }
        n
    }

    /// `Input::AbsorbCovered`: the PENDING rows among `ids` (any source:
    /// USER, AUTO, FILL) whose position already has a search at their
    /// budget or deeper.
    pub(crate) fn absorb_covered(&mut self, ids: &[u64], now: Ms, env: &dyn crate::env::QueueEnv) -> usize {
        let covered: Vec<u64> = ids
            .iter()
            .copied()
            .filter(|id| {
                self.tasks.get(id).is_some_and(|t| {
                    t.state == TState::Pending
                        && matches!(t.source, Source::User | Source::Auto | Source::Fill)
                        && self.searched_budget(t.pos, env).is_some_and(|s| s >= t.budget)
                })
            })
            .collect();
        self.absorb(&covered, now)
    }

    // ------------------------------------------------------------ deltas

    /// Close the current input: the deltas of every row it changed, in a
    /// fixed order, and the events it produced.
    pub(crate) fn finish(&mut self) -> (Vec<Delta>, Vec<Event>, Vec<(u64, Ladder)>) {
        let tx = std::mem::take(&mut self.tx);
        let mut out = Vec::new();
        if tx.config {
            out.push(Delta::Config { config: Box::new(self.config.clone()) });
        }
        for id in tx.tasks {
            match self.tasks.get(&id) {
                Some(t) => out.push(Delta::Task { task: Box::new(t.clone()) }),
                None => out.push(Delta::DropTask { id }),
            }
        }
        for id in tx.solves {
            if let Some(s) = self.solves.get(&id) {
                out.push(Delta::Solve { task: Box::new(s.clone()) });
            }
        }
        for (m, u) in tx.pings {
            if let Some(p) = self.pings.get(&(m.clone(), u.clone())) {
                out.push(Delta::Ping { machine: m, user: u, ping: p.clone() });
            }
        }
        for a in tx.prefs {
            out.push(Delta::Pref { pref: self.prefs.get(&a).cloned().unwrap_or_default(), account: a });
        }
        for (a, m) in tx.serving {
            out.push(Delta::Serving {
                serving: self.serving.get(&(a.clone(), m.clone())).cloned().unwrap_or_default(),
                account: a,
                machine: m,
            });
        }
        for pos in tx.dead {
            out.push(Delta::Dead { pos, dead: self.dead.contains(&pos), revived: self.revived.contains(&pos) });
        }
        for arm in tx.arms {
            let created = self.arm_log.get(&arm).map(|d| d.iter().copied().collect()).unwrap_or_default();
            out.push(Delta::ArmLog { arm, created });
        }
        for key in tx.receipts {
            if let Some(at) = self.receipts.get(&key) {
                out.push(Delta::Receipt { key, at });
            }
        }
        if tx.sweep {
            out.push(Delta::SweepWaiting { waiting: self.sweep_waiting });
        }
        if tx.counters {
            out.push(Delta::Counters { next_task: self.next_task, next_solve: self.next_solve, sweep_leases: self.sweep_leases });
        }
        out.extend(self.arms.deltas(&tx.arms_state).into_iter().map(|delta| Delta::Arms { delta }));
        for id in tx.backlog_items {
            if let Some(item) = self.backlog.items.get(&id) {
                out.push(Delta::BacklogItem { item: Box::new(item.clone()) });
            }
        }
        for id in tx.backlog_subs {
            if let Some(sub) = self.backlog.subs.get(&id) {
                out.push(Delta::BacklogSub { sub: Box::new(sub.clone()) });
            }
        }
        for (pos, arm) in tx.arm_searched {
            out.push(Delta::ArmSearched { pos, arm });
        }
        (out, tx.events, tx.ladder.into_iter().collect())
    }

    /// Discard the changes recorded so far without producing deltas (used by
    /// the read-only queries that share code with the writer).
    pub(crate) fn forget_tx(&mut self) {
        self.tx = TxLog::default();
    }

    /// Replay deltas from the log (recovery, standby, tests).
    pub fn apply_deltas(&mut self, deltas: &[Delta]) {
        for d in deltas {
            match d {
                Delta::Task { task } => {
                    if let Some(old) = self.tasks.remove(&task.id) {
                        self.unindex(&old);
                    }
                    self.index(task);
                    self.tasks.insert(task.id, (**task).clone());
                }
                Delta::DropTask { id } => {
                    if let Some(old) = self.tasks.remove(id) {
                        self.unindex(&old);
                    }
                }
                Delta::Solve { task } => {
                    if let Some(old) = self.solves.remove(&task.id) {
                        self.unindex_solve(&old);
                    }
                    self.index_solve(task);
                    self.solves.insert(task.id, (**task).clone());
                }
                Delta::Ping { machine, user, ping } => {
                    self.pings.insert((machine.clone(), user.clone()), ping.clone());
                }
                Delta::Pref { account, pref } => {
                    self.prefs.insert(account.clone(), pref.clone());
                }
                Delta::Serving { account, machine, serving } => {
                    self.serving.insert((account.clone(), machine.clone()), serving.clone());
                }
                Delta::Dead { pos, dead, revived } => {
                    if *revived {
                        self.revived.insert(*pos);
                    } else {
                        self.revived.remove(pos);
                    }
                    if *dead {
                        self.dead.insert(*pos);
                    } else {
                        self.dead.remove(pos);
                    }
                }
                Delta::ArmLog { arm, created } => {
                    self.arm_log.insert(arm.clone(), created.iter().copied().collect());
                }
                Delta::Receipt { key, at } => {
                    self.receipts.put(key.clone(), *at);
                }
                Delta::Counters { next_task, next_solve, sweep_leases } => {
                    self.next_task = *next_task;
                    self.next_solve = *next_solve;
                    self.sweep_leases = *sweep_leases;
                }
                Delta::SweepWaiting { waiting } => self.sweep_waiting = *waiting,
                Delta::Config { config } => self.config = (**config).clone(),
                Delta::Arms { delta } => self.arms.apply(delta),
                Delta::BacklogItem { item } => self.backlog.put_item((**item).clone()),
                Delta::BacklogSub { sub } => self.backlog.put_sub((**sub).clone()),
                Delta::ArmSearched { pos, arm } => {
                    self.arm_searched.insert((*pos, arm.clone()));
                }
                Delta::Reset => {
                    let config = std::mem::take(&mut self.config);
                    *self = QueueState::new(config);
                }
            }
        }
        self.tx = TxLog::default();
    }

    // ------------------------------------------------------------ snapshot

    pub fn snapshot(&self) -> Vec<u8> {
        let snap = Snapshot {
            format: SNAPSHOT_FORMAT,
            config: self.config.clone(),
            tasks: self.tasks.values().cloned().collect(),
            solves: self.solves.values().cloned().collect(),
            pings: self.pings.iter().map(|((m, u), p)| (m.clone(), u.clone(), p.clone())).collect(),
            prefs: self.prefs.iter().map(|(a, p)| (a.clone(), p.clone())).collect(),
            serving: self.serving.iter().map(|((a, m), s)| (a.clone(), m.clone(), s.clone())).collect(),
            dead: self.dead.iter().copied().collect(),
            revived: self.revived.iter().copied().collect(),
            arm_log: self.arm_log.iter().map(|(a, d)| (a.clone(), d.iter().copied().collect())).collect(),
            receipts: self.receipts.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            next_task: self.next_task,
            next_solve: self.next_solve,
            sweep_leases: self.sweep_leases,
            sweep_waiting: self.sweep_waiting,
            arms: self.arms.clone(),
            backlog_items: self.backlog.items.values().cloned().collect(),
            backlog_subs: self.backlog.subs.values().cloned().collect(),
            arm_searched: self.arm_searched.iter().cloned().collect(),
        };
        serde_json::to_vec(&snap).expect("snapshot serialises")
    }

    pub fn restore(bytes: &[u8]) -> Result<QueueState, String> {
        let s: Snapshot = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if !SNAPSHOT_FORMATS_READ.contains(&s.format) {
            return Err(format!("queue snapshot format {} (expected {SNAPSHOT_FORMAT})", s.format));
        }
        let mut q = QueueState::new(s.config);
        for t in s.tasks {
            q.index(&t);
            q.tasks.insert(t.id, t);
        }
        for t in s.solves {
            q.index_solve(&t);
            q.solves.insert(t.id, t);
        }
        q.pings = s.pings.into_iter().map(|(m, u, p)| ((m, u), p)).collect();
        q.prefs = s.prefs.into_iter().collect();
        q.serving = s.serving.into_iter().map(|(a, m, v)| ((a, m), v)).collect();
        q.dead = s.dead.into_iter().collect();
        q.revived = s.revived.into_iter().collect();
        q.arm_log = s.arm_log.into_iter().map(|(a, d)| (a, d.into_iter().collect())).collect();
        q.receipts = s.receipts.into_iter().collect();
        q.next_task = s.next_task;
        q.next_solve = s.next_solve;
        q.sweep_leases = s.sweep_leases;
        q.sweep_waiting = s.sweep_waiting;
        q.arms = s.arms;
        for item in s.backlog_items {
            q.backlog.put_item(item);
        }
        for sub in s.backlog_subs {
            q.backlog.put_sub(sub);
        }
        q.arm_searched = s.arm_searched.into_iter().collect();
        Ok(q)
    }

    /// A canonical digest of the whole state (equal states, equal digests).
    pub fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(self.snapshot()))
    }

    // ------------------------------------------------------------ import

    /// Load a v1 row (migration).  Ids must be unique; the slot rule is not
    /// re-checked (v1 enforced it).
    pub fn import_task(&mut self, t: Task) {
        self.next_task = self.next_task.max(t.id + 1);
        if let Some(old) = self.tasks.remove(&t.id) {
            self.unindex(&old);
        }
        self.index(&t);
        self.tasks.insert(t.id, t);
    }
    pub fn import_solve(&mut self, s: SolveTask) {
        self.next_solve = self.next_solve.max(s.id + 1);
        if let Some(old) = self.solves.remove(&s.id) {
            self.unindex_solve(&old);
        }
        self.index_solve(&s);
        self.solves.insert(s.id, s);
    }
    pub fn import_dead(&mut self, pos: u64) {
        self.dead.insert(pos);
    }
    pub fn import_pref(&mut self, account: &str, pref: Pref) {
        self.prefs.insert(account.to_string(), pref);
    }
    pub fn import_serving(&mut self, account: &str, machine_base: &str, s: Serving) {
        self.serving.insert((account.to_string(), machine_base.to_string()), s);
    }
    pub fn import_ping(&mut self, machine: &str, user: &str, p: Ping) {
        self.pings.insert((machine.to_string(), user.to_string()), p);
    }
    /// A v1 `BacklogItem` row (migration).
    pub fn import_backlog_item(&mut self, item: crate::backlog::BacklogItem) {
        self.backlog.put_item(item);
    }
    /// A v1 `BacklogSubscription` row (migration).
    pub fn import_backlog_sub(&mut self, sub: crate::backlog::BacklogSub) {
        self.backlog.put_sub(sub);
    }
    /// A searched COMPLETED v1 row of a `REMEMBERED_ARMS` arm that is not
    /// imported as a task (migration: `export.sql` must list them).
    pub fn import_arm_searched(&mut self, pos: u64, arm: &str) {
        self.arm_searched.insert((pos, arm.to_string()));
    }
    /// A tombstone revived after the stored priorities were read (v1 wrote
    /// `priority = 0.0`, PRI-1.7): the lease ranks it 0.0.
    pub fn import_revived(&mut self, pos: u64) {
        self.dead.remove(&pos);
        self.revived.insert(pos);
    }
    /// Tombstones (`priority <= DEAD / 2` at import, minus revivals).
    pub fn dead_positions(&self) -> impl Iterator<Item = u64> + '_ {
        self.dead.iter().copied()
    }
    /// Positions revived since import (`Input::Revive`, `import_revived`).
    pub fn revived_positions(&self) -> impl Iterator<Item = u64> + '_ {
        self.revived.iter().copied()
    }

    /// The whole state as deltas, for the cut-over import
    /// (`fact::import_facts`): `Delta::Reset` first, then every row and
    /// memory, the counters last.  Applied to any state, they leave a state
    /// whose `digest` equals this one's (the configuration is the
    /// receiver's: `Reset` keeps it, and none is sent).
    pub fn import_deltas(&self) -> Vec<Delta> {
        let mut out = vec![Delta::Reset];
        let marked: BTreeSet<u64> = self.dead.iter().chain(self.revived.iter()).copied().collect();
        for pos in marked {
            out.push(Delta::Dead { pos, dead: self.dead.contains(&pos), revived: self.revived.contains(&pos) });
        }
        for (account, pref) in &self.prefs {
            out.push(Delta::Pref { account: account.clone(), pref: pref.clone() });
        }
        for ((account, machine), serving) in &self.serving {
            out.push(Delta::Serving { account: account.clone(), machine: machine.clone(), serving: serving.clone() });
        }
        for ((machine, user), ping) in &self.pings {
            out.push(Delta::Ping { machine: machine.clone(), user: user.clone(), ping: ping.clone() });
        }
        for (arm, created) in &self.arm_log {
            out.push(Delta::ArmLog { arm: arm.clone(), created: created.iter().copied().collect() });
        }
        for (key, at) in self.receipts.iter() {
            out.push(Delta::Receipt { key: key.clone(), at: *at });
        }
        if self.sweep_waiting.is_some() {
            out.push(Delta::SweepWaiting { waiting: self.sweep_waiting });
        }
        use crate::arm_state::{ArmDelta, WalkArm};
        if self.arms.plan.is_some() {
            out.push(Delta::Arms { delta: ArmDelta::Plan { plan: self.arms.plan.clone() } });
        }
        if self.arms.sweep_cursor.is_some() {
            out.push(Delta::Arms { delta: ArmDelta::SweepCursor { cursor: self.arms.sweep_cursor.clone() } });
        }
        for arm in [WalkArm::Repair, WalkArm::Autosolve] {
            if let Some(cursor) = self.arms.walk_cursor(arm) {
                out.push(Delta::Arms { delta: ArmDelta::Walk { arm, cursor: Some(cursor) } });
            }
        }
        for (pos, arm) in &self.arm_searched {
            out.push(Delta::ArmSearched { pos: *pos, arm: arm.clone() });
        }
        for item in self.backlog.items.values() {
            out.push(Delta::BacklogItem { item: Box::new(item.clone()) });
        }
        for sub in self.backlog.subs.values() {
            out.push(Delta::BacklogSub { sub: Box::new(sub.clone()) });
        }
        for s in self.solves.values() {
            out.push(Delta::Solve { task: Box::new(s.clone()) });
        }
        for t in self.tasks.values() {
            out.push(Delta::Task { task: Box::new(t.clone()) });
        }
        out.push(Delta::Counters { next_task: self.next_task, next_solve: self.next_solve, sweep_leases: self.sweep_leases });
        out
    }

    // ------------------------------------------------------------ backfill (Q-3.25)

    /// True if `done` (a COMPLETED row) covers a PENDING row of its position.
    fn shadows_pending(&self, done: &Task) -> bool {
        let Some(completed) = done.completed else { return false };
        self.idx.by_pos.get(&done.pos).into_iter().flatten().any(|id| {
            self.tasks.get(id).map(|p| p.state == TState::Pending && done.budget >= p.budget && completed >= p.created).unwrap_or(false)
        })
    }

    /// `manage.py absorb_shadowed_tasks` (Q-3.25): (a) PENDING tasks on a
    /// position that is not UNKNOWN; (b) PENDING tasks on an UNKNOWN position
    /// with a COMPLETED task of the same position (absorbed rows included, as
    /// in v1) of at least their budget, completed at or after their creation.
    /// The two classes are disjoint; both are absorbed (Q-3.14).  Returns
    /// `(closed, shadowed)`.
    pub(crate) fn backfill(&mut self, now: Ms, env: &dyn crate::env::QueueEnv) -> (usize, usize) {
        let mut closed = Vec::new();
        let mut shadowed = Vec::new();
        for &id in &self.idx.pending {
            let t = &self.tasks[&id];
            if !env.serves_task(t) {
                closed.push(id);
                continue;
            }
            let covered = self.idx.by_pos.get(&t.pos).into_iter().flatten().any(|o| {
                self.tasks
                    .get(o)
                    .map(|c| c.state == TState::Completed && c.budget >= t.budget && c.completed.map(|at| at >= t.created).unwrap_or(false))
                    .unwrap_or(false)
            });
            if covered {
                shadowed.push(id);
            }
        }
        (self.absorb(&closed, now), self.absorb(&shadowed, now))
    }

    // ------------------------------------------------------------ retention

    /// Fold out of memory the rows no rule can read again: COMPLETED rows on
    /// a generation below the position's visits (never revived, Q-6.8: every
    /// revive path works on `generation = visits`), served more than an hour
    /// ago (Q-2.19).  Their bought and searched rungs go to the position's ext
    /// ladder (`Applied::ladder`: the writer writes them in the same batch).
    /// With them go the requests that a solved position ended without a
    /// search, an hour later too, and the CANCELLED rows (undo, Q-6.21) after
    /// [`KEEP_CANCELLED`]: on 29-Dec-2026 there were a million of the two.
    ///
    /// Each call goes on where the last one ended and asks the graph about at
    /// most [`PRUNE_STEP`] rows: the first one after a start finds nothing in
    /// memory, and nobody can write while it reads the disk.
    pub(crate) fn prune(&mut self, now: Ms, env: &dyn crate::env::QueueEnv) -> usize {
        let cutoff = now - SERVED_WINDOW;
        let (mut drop, mut unsearched, mut asked) = (Vec::new(), BTreeSet::new(), 0);
        let mut next = 0;
        for (&id, t) in self.tasks.range(self.prune_from..) {
            if asked == PRUNE_STEP {
                next = id;
                break;
            }
            let before = |at: Ms| t.completed.is_none_or(|c| c < at);
            match t.state {
                TState::Completed if before(cutoff) => {
                    asked += 1;
                    if t.generation < env.visits(t.pos) {
                        drop.push(id);
                    } else if t.is_absorbed() && env.status(t.pos) != av2_model::Status::Unknown {
                        drop.push(id);
                        unsearched.insert(id);
                    }
                }
                TState::Cancelled if before(now - KEEP_CANCELLED) => {
                    asked += 1;
                    drop.push(id);
                    unsearched.insert(id);
                }
                _ => {}
            }
        }
        self.prune_from = next;
        // Q-3.25 needs every COMPLETED row that still shadows a PENDING row of
        // its position (`budget >= theirs`, completed at or after their
        // creation): keep those until the backfill has absorbed the request.
        drop.retain(|id| !self.shadows_pending(&self.tasks[id]));
        for id in &drop {
            if unsearched.contains(id) {
                self.drop_task(*id);
                continue;
            }
            let t = self.tasks[id].clone();
            let base = env.ladder(t.pos);
            let l = self.tx.ladder.entry(t.pos).or_insert(base);
            l.merge(&base);
            l.fold(&t);
            if t.nodes_searched > 0 && REMEMBERED_ARMS.contains(&t.arm.as_str()) {
                let key = (t.pos, t.arm.clone());
                if self.arm_searched.insert(key.clone()) {
                    self.tx.arm_searched.insert(key);
                }
            }
            self.drop_task(*id);
        }
        // Arm logs only matter for an hour.
        let horizon = now - ARM_RATE_WINDOW;
        let arms: Vec<String> = self.arm_log.keys().cloned().collect();
        for arm in arms {
            let d = self.arm_log.get_mut(&arm).unwrap();
            let before = d.len();
            while d.front().map(|&c| c < horizon).unwrap_or(false) {
                d.pop_front();
            }
            if d.len() != before {
                self.tx.arms.insert(arm);
            }
        }
        drop.len()
    }

    // ------------------------------------------------------------ invariants

    /// Check every invariant the rules promise.  Used by the property tests;
    /// returns the first violation.
    pub fn check_invariants(&self) -> Result<(), String> {
        let mut slots: HashMap<(u64, i32), u64> = HashMap::new();
        for t in self.tasks.values() {
            if let Some(other) = slots.insert((t.pos, t.generation), t.id) {
                return Err(format!("slot ({}, {}) held by {} and {}", t.pos, t.generation, other, t.id));
            }
            if t.state == TState::Leased {
                if t.machine.is_empty() {
                    return Err(format!("task {} LEASED without machine", t.id));
                }
                if t.leased_at.is_none() || t.attempts == 0 {
                    return Err(format!("task {} LEASED without lease fields", t.id));
                }
            }
            if t.state == TState::Pending && !t.machine.is_empty() {
                return Err(format!("task {} PENDING with machine {}", t.id, t.machine));
            }
            if t.also.iter().any(|a| a.is_empty() || *a == t.requested_by) {
                return Err(format!("task {} backers {:?} vs author {:?}", t.id, t.also, t.requested_by));
            }
            let mut seen = BTreeSet::new();
            if !t.also.iter().all(|a| seen.insert(a)) {
                return Err(format!("task {} duplicate backer", t.id));
            }
            if t.id >= self.next_task {
                return Err(format!("task {} beyond counter {}", t.id, self.next_task));
            }
        }
        // Rebuilt indexes equal the maintained ones.
        let mut fresh = QueueState::new(self.config.clone());
        for t in self.tasks.values() {
            fresh.index(t);
        }
        for s in self.solves.values() {
            fresh.index_solve(s);
        }
        let a = &self.idx;
        let b = &fresh.idx;
        if a.charged != b.charged
            || a.pending != b.pending
            || a.leased != b.leased
            || a.requeued != b.requeued
            || a.served != b.served
            || a.user_by_eff != b.user_by_eff
            || a.user_irr_rows != b.user_irr_rows
            || a.own_extra != b.own_extra
            || a.user_pending_by_eff != b.user_pending_by_eff
            || a.user_by_author != b.user_by_author
            || a.other_charged != b.other_charged
            || a.solve_pending != b.solve_pending
            || a.solve_leased != b.solve_leased
            || a.slots != b.slots
        {
            return Err("indexes differ from a rebuild".into());
        }
        let pa: BTreeMap<_, _> = a.pending_arm.iter().filter(|(_, v)| !v.is_empty()).collect();
        let pb: BTreeMap<_, _> = b.pending_arm.iter().filter(|(_, v)| !v.is_empty()).collect();
        if pa != pb {
            return Err("pending-by-arm index differs from a rebuild".into());
        }
        self.backlog.check()?;
        // One live proof lease per machine identity is NOT a v1 invariant
        // (Q-2.55 only prevents a second one at acquire time), so not checked.
        Ok(())
    }
}

/// A USER row whose order keys depend on more than its partition.
fn irregular(t: &Task) -> bool {
    !t.also.is_empty() || t.requested_by.is_empty() || (!t.lane_account.is_empty() && t.lane_account != t.requested_by)
}

/// Fair-share window order inside a partition (Q-5.6).
pub(crate) fn window_key(t: &Task) -> (u8, bool, i64, u64) {
    (if t.state == TState::Leased { 0 } else { 1 }, t.background, t.queue_seq, t.id)
}

#[cfg(test)]
mod lease_account_tests {
    use super::QueueState;
    use crate::model::{Ping, TState, Task};

    /// math_god, 16-Dec-2026: the account behind a leased task, for the
    /// pages' "Searching now on ..." lines.
    #[test]
    fn the_account_of_a_lease() {
        let mut q = QueueState::default();
        let lease = |id: u64, machine: &str| {
            let mut t = Task::new(id, id, 0, 128_000_000, 0);
            t.state = TState::Leased;
            t.machine = machine.into();
            t
        };
        q.import_ping("cascade", "gannet", Ping { current_task: Some(1), ..Default::default() });
        // Two accounts under one machine name: the one naming the task wins.
        q.import_ping("box", "amy", Ping { current_task: Some(2), ..Default::default() });
        q.import_ping("box", "bob", Ping::default());
        q.import_ping("solo", "cid", Ping::default());
        assert_eq!(q.lease_account(&lease(1, "cascade")), Some("gannet"));
        assert_eq!(q.lease_account(&lease(2, "box")), Some("amy"));
        assert_eq!(q.lease_account(&lease(3, "box")), None, "ambiguous");
        assert_eq!(q.lease_account(&lease(4, "solo")), Some("cid"), "the only account with that name");
        assert_eq!(q.lease_account(&lease(5, "nowhere")), None);
        assert_eq!(q.lease_account(&lease(6, "")), None);
        // A machine name that is a prefix of another is not that machine.
        assert_eq!(q.lease_account(&lease(7, "bo")), None);
    }
}
