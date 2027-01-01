//! Community backlogs (Q-6.42 .. Q-6.45): lists of re-searches anyone signed
//! in can adopt as their own requests, and the subscriptions that top them
//! up every few minutes.  v1: `atomicdb/backlog.py`.
//!
//! # Where the rows live
//!
//! v1 keeps `BacklogItem` and `BacklogSubscription` as relational rows.  Here
//! they are **queue state** ([`Backlogs`], in the snapshot, every change a
//! whole-row [`crate::Delta::BacklogItem`] / [`crate::Delta::BacklogSub`]):
//! adoption reads the OPEN rows of a list in id order, mints tasks and moves
//! the rows in the same step, and the top-up reads and writes subscriptions
//! with the tasks it creates, so keeping them next to the tasks makes each
//! adoption one atomic, replayable writer step (v1: one `atomic()` with
//! `SKIP LOCKED`, which a single writer does not need: rows are taken in id
//! order, D3).  A row names its position by id; the loader maps v1's
//! `position_key` to the id (an unknown key has no position and v1 drops it
//! as `closed` at adoption anyway).
//!
//! # Predicates of other families
//!
//! The verdicts (Q-6.43) read `sweep.qualifies` (Q-10.1),
//! `idle_repair.shallow_showcase` (Q-10.20), `ingest.info_fields` and
//! `ingest._still_reachable`: the Q-10 port's own functions (`sweep`,
//! `repair`, `showcase`).
//!
//! # Floating point
//!
//! v1 counts places in Python floats (`places_of`: rung / 128M, so 1/16,
//! 1/4, 1, 4): exact binary fractions, so `f64` gives the same sums and the
//! same comparisons.

use crate::budget::{multipv_for, rung_matching};
use crate::consts::*;
use crate::cow::{BucketMap, ShardedMap};
use crate::env::{PosInfo, QueueEnv};
use crate::frontier::analysis_lines;
use crate::input::Output;
use crate::model::*;
use crate::showcase::{current_lines, info_field, quiet_top, truthy};
use crate::state::QueueState;
use av2_model::Status;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const LOST_LINES: &str = "lost-lines";
pub const SHALLOW: &str = "shallow";
pub const CLEAR_WINS: &str = "clear-wins";
pub const DEEP_WINS: &str = "deep-wins";
pub const BEST_LINE: &str = "best-line";
/// v2 only: the replies nobody searched that hold evals back (`held`).
pub const HELD_REPLIES: &str = "held-replies";
/// v2 only: the main lines the new net has not searched (`main_lines`).
pub const MAIN_LINES: &str = "main-lines";
/// `backlog.ORDER`, and v2's own lists.
pub const ORDER: [&str; 7] = [LOST_LINES, SHALLOW, CLEAR_WINS, DEEP_WINS, BEST_LINE, HELD_REPLIES, MAIN_LINES];
/// `backlog.DEEP_ARM`.
pub const DEEP_ARM: &str = "deep25";
pub const BEST_LINE_ARM: &str = "bestline";
pub const RELINES_ARM: &str = "relines";
pub const SHALLOW_ARM: &str = "shallow";
pub const HELD_REPLIES_ARM: &str = "heldreplies";
pub const MAIN_LINES_ARM: &str = "mainlines";
/// `backlog.ARMS`.
pub const ARMS: [&str; 7] = [RELINES_ARM, SHALLOW_ARM, ARM_SWEEP16, DEEP_ARM, BEST_LINE_ARM, HELD_REPLIES_ARM, MAIN_LINES_ARM];

/// `backlog.ADOPT_SIZES`.
pub const ADOPT_SIZES: &[i64] = &[25, 50, 100];
pub const DEEP_SIZES: &[i64] = &[5, 10, 20];
/// `idle_repair.REPAIR_MIN_NODES`, `REPAIR_OVERBID_PER_MILLE` (Q-10.20, Q-10.21).
pub use crate::repair::{REPAIR_MIN_NODES, REPAIR_OVERBID_PER_MILLE};
/// `backlog.ADOPT_BUDGET` = 128,640,000.
pub const ADOPT_BUDGET: u64 = REPAIR_MIN_NODES * (1000 + REPAIR_OVERBID_PER_MILLE) / 1000;
/// `backlog.DEEP_BUDGET` = 514,560,000.
pub const DEEP_BUDGET: u64 = crate::repair::REPAIR_MAX_RUNG * (1000 + REPAIR_OVERBID_PER_MILLE) / 1000;
pub const DEEP_MULTIPV: u32 = 1;
pub const DEEP_LOW_CP: i32 = 2500;
pub const DEEP_VISITS: i32 = 2;
pub const LOST_LINES_MULTIPV: u32 = 5;
pub const BEST_LINE_DEPTH: u64 = 14;
pub const LOST_LINES_REBID_PER_MILLE: i128 = 2;
pub const LOST_LINES_WANTED: usize = 5;
/// `backlog.ADOPT_WAITING_MAX` (places).
pub const ADOPT_WAITING_MAX: f64 = 500.0;
/// An account whose workers search a lot may have more waiting (seaside_cliff,
/// 27-Dec-2026): what they finish in this many hours at the pace of the last
/// one, up to `ADOPT_OWN_MAX` places.  What is past `ADOPT_WAITING_MAX` runs
/// on its own workers only.
pub const ADOPT_OWN_HOURS: f64 = 6.0;
pub const ADOPT_OWN_MAX: f64 = 10_000.0;
/// With no worker of the account seen for this long, those searches go back
/// to their list, at most `OWN_RELEASE_STEP` per account and top-up.
pub const OWN_IDLE: Ms = HOUR;
pub const OWN_RELEASE_STEP: usize = 100;
pub const ADOPT_SLACK: i64 = 25;
pub const ADOPT_SCAN_MAX: i64 = 600;
pub const CLEAR_WINS_SCAN_MAX: i64 = 2_000;
/// `backlog.CLEAR_WINS_TIERS`: (side-to-move value, budget), highest first.
pub const CLEAR_WINS_TIERS: [(i64, u64); 3] = [(5200, BUDGET_LADDER[0]), (3900, BUDGET_LADDER[1]), (3300, ADOPT_BUDGET)];
/// `sweep.SWEEP_MULTIPV`.
pub use crate::sweep::SWEEP_MULTIPV;

// Drop reasons (`backlog.CLOSED`..`HELD`).
pub const CLOSED: &str = "closed";
pub const DONE: &str = "done";
pub const QUEUED: &str = "queued";
pub const DEEP: &str = "deep";
pub const HELD: &str = "held";

// Subscriptions.
pub const TOPUP_DIVISOR: i64 = 1;
pub const TOPUP_BATCHES_PER_PASS: usize = 2;
pub const TOPUP_MAX_SUBSCRIPTIONS: usize = 40;
/// Owner decision D1: v1 stops starting subscriptions after 30 s
/// (`TOPUP_SECONDS`, monotonic clock).  A pass of at most 40 subscriptions
/// ends well inside that, so the step budget is the subscription cap: every
/// subscription a pass reads is started.  The input may lower it.
pub const TOPUP_STEP_BUDGET: usize = TOPUP_MAX_SUBSCRIPTIONS;
pub const SUB_ADOPTED: &str = "adopted";
pub const SUB_ENOUGH: &str = "enough";
pub const SUB_EMPTY: &str = "empty";
pub const SUB_STOPPED: &str = "stopped";
pub const SUB_ACCOUNT: &str = "account-off";

/// `backlog.BACKLOGS[name]['arm']`; `None` for an unknown backlog.
pub fn arm_of(backlog: &str) -> Option<&'static str> {
    Some(match backlog {
        LOST_LINES => RELINES_ARM,
        SHALLOW => SHALLOW_ARM,
        CLEAR_WINS => ARM_SWEEP16,
        DEEP_WINS => DEEP_ARM,
        BEST_LINE => BEST_LINE_ARM,
        HELD_REPLIES => HELD_REPLIES_ARM,
        MAIN_LINES => MAIN_LINES_ARM,
        _ => return None,
    })
}

/// `sizes_of(backlog)`.
pub fn sizes_of(backlog: &str) -> &'static [i64] {
    if backlog == DEEP_WINS { DEEP_SIZES } else { ADOPT_SIZES }
}

/// The most one adoption takes: it is one step of the writer, and reading 100
/// positions took it up to 11 s on a busy disk (27-Dec-2026).  The page asks
/// several times for more.  A subscription keeps to [`sizes_of`].
pub const ADOPT_STEP_MAX: i64 = 100;

/// `default_size_of(backlog)`: the middle size.
pub fn default_size_of(backlog: &str) -> i64 {
    let s = sizes_of(backlog);
    s[s.len() / 2]
}

/// `weight_of(backlog)`.
pub fn weight_of(backlog: &str) -> f64 {
    match backlog {
        DEEP_WINS => 4.0,
        HELD_REPLIES | MAIN_LINES => places_of(FIRST_SEARCH_NODES),
        _ => 1.0,
    }
}

/// `places_of(budget)`: the rung over 128M.
pub fn places_of(budget: u64) -> f64 {
    rung_matching(budget) as f64 / REPAIR_MIN_NODES as f64
}

/// `min_places_of(backlog)`.
pub fn min_places_of(backlog: &str) -> f64 {
    if backlog == CLEAR_WINS { places_of(CLEAR_WINS_TIERS[0].1) } else { weight_of(backlog) }
}

fn known(backlog: &str) -> bool {
    arm_of(backlog).is_some()
}

/// `isinstance(v, int)` (bools included, as in Python), as an integer.
fn py_int(v: Option<&Value>) -> Option<i128> {
    match v? {
        Value::Bool(b) => Some(*b as i128),
        Value::Number(n) => n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from)),
        _ => None,
    }
}

/// `showcase_budget(last_analysis)`.
pub fn showcase_budget(analysis: Option<&Value>) -> i128 {
    current_lines(analysis).first().and_then(|top| py_int(top.get("_budget"))).unwrap_or(0)
}

/// `lines_short(fen, last_analysis)` with `legal = len(legal_moves(fen))`.
pub fn lines_short(legal: Option<usize>, analysis: Option<&Value>) -> bool {
    let Some(Value::Array(lines)) = analysis else { return false };
    let Some(legal) = legal else { return false };
    lines.len() < LOST_LINES_WANTED.min(legal)
}

/// `showcase_restricted(analysis_passes)`.
pub fn showcase_restricted(passes: Option<&Value>) -> bool {
    for entry in analysis_lines(passes) {
        if let Some(o) = entry.as_object()
            && o.get("showcase").map(truthy).unwrap_or(false)
        {
            return o.get("restricted").map(truthy).unwrap_or(false);
        }
    }
    false
}

/// `shallow_now(last_analysis)`.
pub fn shallow_now(analysis: Option<&Value>) -> bool {
    crate::repair::shallow_showcase(analysis).map(|s| s < ADOPT_BUDGET).unwrap_or(false)
}

/// `clear_win_tier(fen, backed_eval, eval_cp)`.
pub fn clear_win_tier(p: &PosInfo) -> Option<u64> {
    let mut value = p.backed_eval.or(p.eval_cp)? as i64;
    if !p.white_to_move {
        value = -value;
    }
    CLEAR_WINS_TIERS.iter().find(|(low, _)| value >= *low).map(|(_, b)| *b)
}

/// `deep_favoured(stm_white, value)`.
pub fn deep_favoured(stm_white: bool, value: Option<i32>) -> bool {
    match value {
        None => false,
        Some(v) => {
            if stm_white {
                v >= DEEP_LOW_CP
            } else {
                v <= -DEEP_LOW_CP
            }
        }
    }
}

/// `deep_win_now(row)`.
pub fn deep_win_now(p: &PosInfo) -> bool {
    p.status == Status::Unknown && p.visits == DEEP_VISITS && deep_favoured(p.white_to_move, p.backed_eval.or(p.eval_cp))
}

/// `best_line_shallow(last_analysis)`.
pub fn best_line_shallow(analysis: Option<&Value>) -> Option<i128> {
    let current = current_lines(analysis);
    let top = current.first()?;
    let searched = py_int(top.get("_budget"))?;
    if searched <= 0 || searched >= REPAIR_MIN_NODES as i128 {
        return None;
    }
    let depth = info_field(top.get("raw"), "depth")?;
    if depth >= BEST_LINE_DEPTH {
        return None;
    }
    if !quiet_top(top) {
        return None;
    }
    Some(searched)
}

fn base_budget(backlog: &str) -> u64 {
    match backlog {
        DEEP_WINS => DEEP_BUDGET,
        // A first search: no shown one to bid over.
        HELD_REPLIES | MAIN_LINES => FIRST_SEARCH_NODES,
        _ => ADOPT_BUDGET,
    }
}

/// `adopt_budget(backlog, last_analysis, base)`.
pub fn adopt_budget(backlog: &str, analysis: Option<&Value>, base: Option<u64>) -> u64 {
    let base = base.unwrap_or_else(|| base_budget(backlog));
    if !matches!(backlog, LOST_LINES | CLEAR_WINS | DEEP_WINS) || base < ADOPT_BUDGET {
        return base;
    }
    let shown = showcase_budget(analysis);
    let bid = (shown * (1000 + LOST_LINES_REBID_PER_MILLE)).div_euclid(1000);
    bid.max(base as i128).min(u64::MAX as i128) as u64
}

/// `_off_rung(backlog, last_analysis, base)`.
pub fn off_rung(backlog: &str, analysis: Option<&Value>, base: Option<u64>) -> bool {
    let b = base.unwrap_or_else(|| base_budget(backlog));
    rung_matching(adopt_budget(backlog, analysis, base)) > rung_matching(b)
}

/// `_multipv(backlog, visits)`.
pub fn adopt_multipv(backlog: &str, visits: i32) -> u32 {
    match backlog {
        LOST_LINES => LOST_LINES_MULTIPV,
        CLEAR_WINS => SWEEP_MULTIPV,
        DEEP_WINS => DEEP_MULTIPV,
        _ => multipv_for(visits, Some(ADOPT_BUDGET), false, None),
    }
}

/// White's value from which the search saw a mate or a win in the tables.
const SHOWN_WIN_CP: i32 = 9_000;

/// White is to move and wins by what the site shows, and one search has been
/// there: a second one often finds the moves that prove it (Max, 30-Dec-2026:
/// 11 of 60 such last replies closed with 16M nodes, 1 of the 140 others).
/// `shown` is the backed value, or the position's own.
pub fn second_look(white_to_move: bool, visits: i32, shown: Option<i32>) -> bool {
    white_to_move && visits == 1 && shown.is_some_and(|e| e >= SHOWN_WIN_CP)
}

/// `ingest._still_reachable(pos)`: no parents, or an open one.
pub fn still_reachable(pos: u64, env: &dyn QueueEnv) -> bool {
    let parents = env.parents(pos);
    parents.is_empty() || parents.iter().any(|&p| env.status(p) == Status::Unknown)
}

// ---------------------------------------------------------------- rows

/// `BacklogItem.State`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemState {
    Open,
    Adopted,
    Dropped,
    Held,
}

/// Rows per shard (2^n ids) and bucket bits of the lists: tens of thousands
/// of rows, cloned with every copy of the queue (`crate::cow`).
const ITEM_SHIFT: u32 = 6;
const KEY_BITS: u32 = 12;

/// `BacklogItem`: one position of a backlog.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BacklogItem {
    pub id: u64,
    pub backlog: String,
    /// v1 `position_key`, as the position id.
    pub pos: u64,
    pub state: ItemState,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub adopted_by: String,
    #[serde(default)]
    pub adopted_at: Option<Ms>,
    /// v1 `task_id`.
    #[serde(default)]
    pub task: Option<u64>,
    pub added: Ms,
    /// Its place among the OPEN rows of its list, before the id (v2, the
    /// `held` list only: 0 everywhere else).
    #[serde(default, skip_serializing_if = "is_first")]
    pub rank: crate::held::Rank,
}

fn is_first(rank: &crate::held::Rank) -> bool {
    *rank == 0
}

/// `BacklogSubscription`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BacklogSub {
    pub id: u64,
    pub username: String,
    pub backlog: String,
    pub batch_size: i64,
    pub active: bool,
    pub created: Ms,
    #[serde(default)]
    pub checked_at: Option<Ms>,
    #[serde(default)]
    pub last_status: String,
    #[serde(default)]
    pub adopted_total: u64,
}

/// `backlog.Adoption`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Adoption {
    pub status: String,
    pub adopted: usize,
    pub dropped: usize,
    pub task_ids: Vec<u64>,
    pub held: usize,
    pub places: f64,
}

impl Adoption {
    fn new(status: &str) -> Adoption {
        Adoption { status: status.to_string(), adopted: 0, dropped: 0, task_ids: Vec::new(), held: 0, places: 0.0 }
    }
}

/// `top_up()` summary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopUpSummary {
    pub checked: usize,
    pub topped_up: usize,
    pub adopted: usize,
    pub ended: usize,
    pub errors: usize,
    pub deferred: usize,
}

/// The backlog rows and their indexes (rebuilt on restore and replay).
#[derive(Clone, Debug, Default)]
pub struct Backlogs {
    pub(crate) items: ShardedMap<u64, BacklogItem, ITEM_SHIFT>,
    pub(crate) subs: BTreeMap<u64, BacklogSub>,
    /// OPEN rows per backlog, by `(rank, id)`.
    open: BTreeMap<String, BTreeSet<(crate::held::Rank, u64)>>,
    /// `(backlog, position)` -> row (`uniq_backlog_item`).
    by_key: BucketMap<(String, u64), u64, KEY_BITS>,
    /// `(username, backlog)` -> subscription (`uniq_backlog_subscription`).
    sub_of: BTreeMap<(String, String), u64>,
    next_item: u64,
    next_sub: u64,
}

impl Backlogs {
    fn index_item(&mut self, i: &BacklogItem) {
        if i.state == ItemState::Open {
            self.open.entry(i.backlog.clone()).or_default().insert((i.rank, i.id));
        }
        self.by_key.insert((i.backlog.clone(), i.pos), i.id);
    }

    fn unindex_item(&mut self, i: &BacklogItem) {
        if let Some(s) = self.open.get_mut(&i.backlog) {
            s.remove(&(i.rank, i.id));
            if s.is_empty() {
                self.open.remove(&i.backlog);
            }
        }
        self.by_key.remove(&(i.backlog.clone(), i.pos));
    }

    /// Upsert a whole row (also the replay of its delta).
    pub(crate) fn put_item(&mut self, item: BacklogItem) {
        if let Some(old) = self.items.remove(&item.id) {
            self.unindex_item(&old);
        }
        self.index_item(&item);
        self.next_item = self.next_item.max(item.id + 1);
        self.items.insert(item.id, item);
    }

    pub(crate) fn put_sub(&mut self, sub: BacklogSub) {
        if let Some(old) = self.subs.remove(&sub.id) {
            self.sub_of.remove(&(old.username.clone(), old.backlog.clone()));
        }
        self.sub_of.insert((sub.username.clone(), sub.backlog.clone()), sub.id);
        self.next_sub = self.next_sub.max(sub.id + 1);
        self.subs.insert(sub.id, sub);
    }

    /// The indexes equal a rebuild from the rows.
    pub(crate) fn check(&self) -> Result<(), String> {
        let mut fresh = Backlogs::default();
        for i in self.items.values() {
            fresh.put_item(i.clone());
        }
        for s in self.subs.values() {
            fresh.put_sub(s.clone());
        }
        if fresh.open != self.open || fresh.by_key != self.by_key || fresh.sub_of != self.sub_of {
            return Err("backlog indexes differ from a rebuild".into());
        }
        // The counters are derived from the rows (rows are never deleted).
        if fresh.next_item != self.next_item || fresh.next_sub != self.next_sub {
            return Err(format!("backlog counters {}/{} vs rows {}/{}", self.next_item, self.next_sub, fresh.next_item, fresh.next_sub));
        }
        Ok(())
    }

    fn has_open(&self, backlog: &str) -> bool {
        self.open.get(backlog).map(|s| !s.is_empty()).unwrap_or(false)
    }
}

/// A position as the adoption reads it (`rows` of `adopt`).
struct Row {
    pos: u64,
    info: PosInfo,
    analysis: Option<Value>,
    passes: Option<Value>,
}

impl QueueState {
    fn put_backlog_item(&mut self, item: BacklogItem) {
        self.tx.backlog_items.insert(item.id);
        self.backlog.put_item(item);
    }

    fn put_backlog_sub(&mut self, sub: BacklogSub) {
        self.tx.backlog_subs.insert(sub.id);
        self.backlog.put_sub(sub);
    }

    pub fn backlog_item(&self, id: u64) -> Option<&BacklogItem> {
        self.backlog.items.get(&id)
    }
    pub fn backlog_items(&self) -> impl Iterator<Item = &BacklogItem> {
        self.backlog.items.values()
    }
    pub fn backlog_subs(&self) -> impl Iterator<Item = &BacklogSub> {
        self.backlog.subs.values()
    }
    /// `subscriptions_of(username)` for one backlog.
    pub fn backlog_subscription(&self, username: &str, backlog: &str) -> Option<&BacklogSub> {
        self.backlog.sub_of.get(&(username.to_string(), backlog.to_string())).and_then(|id| self.backlog.subs.get(id))
    }
    /// The accounts with an active subscription (what the top-up's caller
    /// checks for `User.is_active`).
    pub fn backlog_subscribers(&self) -> BTreeSet<String> {
        self.backlog.subs.values().filter(|s| s.active).map(|s| s.username.clone()).collect()
    }

    /// `counts()`: `{backlog: (open, adopted, adopters, held)}`.
    pub fn backlog_counts(&self) -> BTreeMap<String, (usize, usize, usize, usize)> {
        let mut out: BTreeMap<String, (usize, usize, BTreeSet<String>, usize)> = BTreeMap::new();
        for name in ORDER {
            out.insert(name.to_string(), (0, 0, BTreeSet::new(), 0));
        }
        for i in self.backlog.items.values() {
            let Some(e) = out.get_mut(&i.backlog) else { continue };
            match i.state {
                ItemState::Open => e.0 += 1,
                ItemState::Adopted => {
                    e.1 += 1;
                    if !i.adopted_by.is_empty() {
                        e.2.insert(i.adopted_by.clone());
                    }
                }
                ItemState::Held => e.3 += 1,
                ItemState::Dropped => {}
            }
        }
        out.into_iter().map(|(k, (o, a, p, h))| (k, (o, a, p.len(), h))).collect()
    }

    /// `_places_waiting(username, arms)`: places of PENDING USER rows of the
    /// account with an arm among `arms`, on open positions.
    fn places_waiting(&self, user: &str, arms: &[&str], env: &dyn QueueEnv) -> f64 {
        self.idx
            .user_by_author
            .get(user)
            .into_iter()
            .flatten()
            .map(|id| &self.tasks[id])
            .filter(|t| t.state == TState::Pending && arms.contains(&t.arm.as_str()) && env.status(t.pos) == Status::Unknown)
            .map(|t| places_of(t.budget))
            .sum()
    }

    /// `adopted_waiting(username)`.
    pub fn adopted_waiting(&self, user: &str, env: &dyn QueueEnv) -> f64 {
        if user.is_empty() {
            return 0.0;
        }
        self.places_waiting(user, &ARMS, env)
    }

    /// The places an account has for adopted searches.
    pub fn adopt_places(&self, user: &str, now: Ms) -> f64 {
        let lim = &self.config.limits;
        if user.is_empty() {
            return lim.adopt_waiting_max;
        }
        let done: f64 = self
            .idx
            .served
            .range((now - HOUR, 0)..)
            .map(|(_, id)| &self.tasks[id])
            .filter(|t| t.state == TState::Completed && t.nodes_searched > 0 && t.delivered_by == user)
            .map(|t| places_of(t.budget))
            .sum();
        (done * ADOPT_OWN_HOURS).floor().min(lim.adopt_own_max).max(lim.adopt_waiting_max)
    }

    /// Places of the adopted searches that any worker may run.
    fn common_waiting(&self, user: &str, env: &dyn QueueEnv) -> f64 {
        let own = self.idx.own_extra.get(user).into_iter().flatten().map(|&(_, _, _, id)| &self.tasks[&id]);
        let own: f64 =
            own.filter(|t| ARMS.contains(&t.arm.as_str()) && env.status(t.pos) == Status::Unknown).map(|t| places_of(t.budget)).sum();
        self.adopted_waiting(user, env) - own
    }

    /// Give back the searches kept for the workers of an account that has
    /// none running: they leave the queue and are on their list again.
    fn release_own_extra(&mut self, now: Ms) -> usize {
        let idle: Vec<String> = self
            .idx
            .own_extra
            .keys()
            .filter(|user| !self.pings.iter().any(|((_, account), p)| account == *user && p.last_seen >= now - OWN_IDLE))
            .cloned()
            .collect();
        let mut released = 0;
        for user in idle {
            let ids: Vec<u64> = self.idx.own_extra[&user].iter().take(OWN_RELEASE_STEP).map(|&(_, _, _, id)| id).collect();
            for id in ids {
                self.update_task(id, |t| {
                    t.state = TState::Cancelled;
                    t.completed = Some(now);
                });
                let (pos, arm) = (self.tasks[&id].pos, self.tasks[&id].arm.clone());
                let item = ORDER
                    .iter()
                    .filter(|b| arm_of(b) == Some(arm.as_str()))
                    .find_map(|b| self.backlog.by_key.get(&(b.to_string(), pos)))
                    .map(|i| self.backlog.items[i].clone())
                    .filter(|i| i.state == ItemState::Adopted && i.task == Some(id));
                if let Some(mut item) = item {
                    item.state = ItemState::Open;
                    item.adopted_by.clear();
                    item.adopted_at = None;
                    item.task = None;
                    self.put_backlog_item(item);
                }
                released += 1;
            }
        }
        released
    }

    /// `backlog_waiting(username, backlog)`: in the batch's unit, rounded to
    /// two decimals when not whole (Python `round`, half to even).
    pub fn backlog_waiting(&self, user: &str, backlog: &str, env: &dyn QueueEnv) -> f64 {
        let Some(arm) = arm_of(backlog) else { return 0.0 };
        let units = self.places_waiting(user, &[arm], env) / weight_of(backlog);
        if units == units.trunc() { units } else { (units * 100.0).round_ties_even() / 100.0 }
    }

    /// `_queue_room`'s count: PENDING USER rows of the account on open positions.
    fn user_waiting(&self, user: &str, env: &dyn QueueEnv) -> usize {
        self.idx
            .user_by_author
            .get(user)
            .into_iter()
            .flatten()
            .filter(|id| {
                let t = &self.tasks[id];
                t.state == TState::Pending && env.status(t.pos) == Status::Unknown
            })
            .count()
    }

    /// `idle_repair._already_repaired` / `backlog._already_deep` for one
    /// position: a row of `arm` that ran (or, for `repair`, waits).
    pub(crate) fn arm_ran(&self, pos: u64, arm: &str, live_counts: bool) -> bool {
        if self.arm_searched.contains(&(pos, arm.to_string())) {
            return true;
        }
        self.idx
            .by_pos
            .get(&pos)
            .into_iter()
            .flatten()
            .map(|id| &self.tasks[id])
            .any(|t| t.arm == arm && ((live_counts && t.state.charged()) || (t.state == TState::Completed && t.nodes_searched > 0)))
    }

    /// Q-6.43 `_verdict(backlog, row, repaired)`.
    fn verdict(&self, backlog: &str, row: Option<&Row>, repaired: &BTreeSet<u64>, env: &dyn QueueEnv) -> Option<&'static str> {
        let Some(row) = row else { return Some(CLOSED) };
        let la = row.analysis.as_ref();
        match backlog {
            BEST_LINE => {
                if best_line_shallow(la).is_none() {
                    return Some(DONE);
                }
                if !still_reachable(row.pos, env) {
                    return Some(CLOSED);
                }
                return None;
            }
            DEEP_WINS => {
                if !deep_win_now(&row.info) || repaired.contains(&row.pos) {
                    return Some(DONE);
                }
                if off_rung(backlog, la, None) {
                    return Some(DEEP);
                }
                if !still_reachable(row.pos, env) {
                    return Some(CLOSED);
                }
                return None;
            }
            CLEAR_WINS => {
                if !crate::sweep::qualifies(&row.info) {
                    return Some(DONE);
                }
                let Some(base) = clear_win_tier(&row.info) else { return Some(HELD) };
                if off_rung(backlog, la, Some(base)) {
                    return Some(DEEP);
                }
                if !still_reachable(row.pos, env) {
                    return Some(CLOSED);
                }
                return None;
            }
            HELD_REPLIES | MAIN_LINES => {
                let i = &row.info;
                let again = backlog == HELD_REPLIES && second_look(i.white_to_move, i.visits, i.backed_eval.or(i.eval_cp));
                if i.visits > 0 && !again {
                    return Some(DONE);
                }
                if !still_reachable(row.pos, env) {
                    return Some(CLOSED);
                }
                return None;
            }
            _ => {}
        }
        if backlog == LOST_LINES {
            if off_rung(backlog, la, None) {
                return Some(DEEP);
            }
        } else if showcase_budget(la) >= ADOPT_BUDGET as i128 {
            return Some(DEEP);
        }
        if backlog == LOST_LINES {
            if !lines_short(env.legal_move_count(row.pos), la) || showcase_restricted(row.passes.as_ref()) {
                return Some(DONE);
            }
        } else if repaired.contains(&row.pos) || !shallow_now(la) {
            return Some(DONE);
        }
        None
    }

    /// Q-6.44 `_mint(key, visits, multipv, arm, username, now, budget)`.
    #[allow(clippy::too_many_arguments)]
    fn backlog_mint(&mut self, pos: u64, visits: i32, multipv: u32, arm: &str, user: &str, now: Ms, budget: u64) -> Option<u64> {
        let Some(t) = self.slot(pos, visits).cloned() else {
            let id = self.alloc_task_id();
            let mut t = Task::new(id, pos, visits, budget, now);
            t.multipv = multipv;
            t.source = Source::User;
            t.requested_by = user.to_string();
            t.requested_at = Some(now);
            t.arm = arm.to_string();
            self.insert_task(t);
            return Some(id);
        };
        if t.state == TState::Cancelled || t.is_absorbed() {
            self.revive_withdrawn(t.id, budget, multipv, user, "", Source::User, false, now);
            self.update_task(t.id, |t| t.arm = arm.to_string());
            return Some(t.id);
        }
        if t.state == TState::Pending && t.source != Source::User && (t.requested_by.is_empty() || t.requested_by == user) {
            self.update_task(t.id, |t| {
                t.source = Source::User;
                t.requested_by = user.to_string();
                t.budget = t.budget.max(budget);
                t.requested_at = Some(now);
                if t.arm.is_empty() {
                    t.arm = arm.to_string();
                }
            });
            return Some(t.id);
        }
        None
    }

    /// Q-6.42 `adopt(username, backlog, size)`.
    pub(crate) fn backlog_adopt(&mut self, user: &str, backlog: &str, size: i64, now: Ms, env: &dyn QueueEnv) -> Adoption {
        if user.is_empty() {
            return Adoption::new("sign-in");
        }
        if !known(backlog) || !(1..=ADOPT_STEP_MAX).contains(&size) {
            return Adoption::new("bad-request");
        }
        let lim = self.config.limits.clone();
        // A raised per-account cap (a trusted account) replaces the limit;
        // otherwise the configured `views.REQUEST_QUEUE_MAX` stands.
        let account_cap = env.request_queue_cap(user);
        let cap = if account_cap > crate::consts::REQUEST_QUEUE_MAX { account_cap } else { lim.backlog_queue_max };
        let room = cap as i64 - self.user_waiting(user, env) as i64;
        if room <= 0 {
            self.lane_cap_receipt(user, cap, now);
            return Adoption::new("queue-full");
        }
        let free = self.adopt_places(user, now) - self.adopted_waiting(user, env);
        let mut common = lim.adopt_waiting_max - self.common_waiting(user, env);
        let smallest = min_places_of(backlog);
        if free < smallest {
            return Adoption::new("adopted-full");
        }
        let want = (size as f64 * weight_of(backlog)).min(free);
        let scan_max = if backlog == CLEAR_WINS { CLEAR_WINS_SCAN_MAX } else { ADOPT_SCAN_MAX };
        let arm = arm_of(backlog).unwrap();
        let mut out = Adoption::new("adopted");
        let mut scanned: i64 = 0;
        let mut places: f64 = 0.0;
        let mut capped = false;
        // First searches come in two sizes: no more of the small one than asked for.
        let most = if matches!(backlog, HELD_REPLIES | MAIN_LINES) { size.min(room) } else { room };
        while places < want && (out.adopted as i64) < most && !capped && scanned < scan_max {
            let ceil = -((-(want - places)) / smallest).floor();
            let take = (ceil as i64 + ADOPT_SLACK).min(room - out.adopted as i64 + ADOPT_SLACK).min(scan_max - scanned);
            let items: Vec<u64> =
                self.backlog.open.get(backlog).into_iter().flatten().take(take.max(0) as usize).map(|&(_, id)| id).collect();
            if items.is_empty() {
                break;
            }
            scanned += items.len() as i64;
            // `Position.objects.filter(key__in=keys, **_OPEN)`.
            let mut rows: HashMap<u64, Row> = HashMap::new();
            for id in &items {
                let pos = self.backlog.items[id].pos;
                let info = env.pos(pos);
                if !info.exists || info.status != Status::Unknown || self.is_dead(pos) {
                    continue;
                }
                rows.insert(pos, Row { pos, analysis: env.analysis(pos), passes: env.analysis_passes(pos), info });
            }
            let repaired: BTreeSet<u64> = match backlog {
                SHALLOW => rows.keys().copied().filter(|&p| self.arm_ran(p, ARM_REPAIR, true)).collect(),
                DEEP_WINS => rows.keys().copied().filter(|&p| self.arm_ran(p, DEEP_ARM, false)).collect(),
                _ => BTreeSet::new(),
            };
            for id in items {
                if places >= want || out.adopted as i64 >= most {
                    break;
                }
                let pos = self.backlog.items[&id].pos;
                let row = rows.get(&pos);
                let mut reason = self.verdict(backlog, row, &repaired, env);
                let mut task = None;
                if reason.is_none() {
                    let row = row.unwrap();
                    let base = match backlog {
                        CLEAR_WINS => clear_win_tier(&row.info),
                        HELD_REPLIES | MAIN_LINES if row.info.visits == 0 => Some(self.first_size(pos, env)),
                        _ => None,
                    };
                    let budget = adopt_budget(backlog, row.analysis.as_ref(), base);
                    if places + places_of(budget) > free {
                        capped = true;
                        break;
                    }
                    let (visits, multipv) = (row.info.visits, adopt_multipv(backlog, row.info.visits));
                    task = self.backlog_mint(pos, visits, multipv, arm, user, now, budget);
                    match task {
                        None => reason = Some(QUEUED),
                        Some(t) => {
                            let p = places_of(self.tasks[&t].budget);
                            places += p;
                            let own_only = p > common;
                            if !own_only {
                                common -= p;
                            }
                            if self.tasks[&t].own_only != own_only {
                                self.update_task(t, |t| t.own_only = own_only);
                            }
                        }
                    }
                }
                let mut item = self.backlog.items[&id].clone();
                if reason == Some(HELD) {
                    item.state = ItemState::Held;
                    out.held += 1;
                } else if let Some(t) = task {
                    item.state = ItemState::Adopted;
                    item.adopted_by = user.to_string();
                    item.adopted_at = Some(now);
                    item.task = Some(t);
                    out.adopted += 1;
                    out.task_ids.push(t);
                } else {
                    item.state = ItemState::Dropped;
                    item.reason = reason.unwrap_or_default().to_string();
                    out.dropped += 1;
                }
                self.put_backlog_item(item);
            }
        }
        out.places = places;
        if out.adopted == 0 {
            out.status = if capped { "adopted-full" } else { "empty" }.to_string();
        }
        out
    }

    /// The server searches the lists of a walk itself (jean_heibig,
    /// 31-Dec-2026): their best rows become FILL searches of nobody, which run
    /// where no request waits, and first on a machine set to House first.  At
    /// most `cap` wait at a time, from the first of `lists` that has any.  One
    /// step reads at most `ADOPT_STEP_MAX` rows; the caller repeats it until
    /// it takes none.
    pub(crate) fn backlog_house(&mut self, lists: &[String], cap: usize, now: Ms, env: &dyn QueueEnv) -> Adoption {
        let mut out = Adoption::new("empty");
        let lists: Vec<&String> = lists.iter().filter(|l| matches!(l.as_str(), HELD_REPLIES | MAIN_LINES)).collect();
        let waiting: usize = lists.iter().map(|l| self.house_waiting(l)).sum();
        let room = cap.saturating_sub(waiting).min(ADOPT_STEP_MAX as usize);
        for backlog in lists {
            let items: Vec<u64> = self.backlog.open.get(backlog.as_str()).into_iter().flatten().take(room).map(|&(_, id)| id).collect();
            if items.is_empty() {
                continue;
            }
            let arm = arm_of(backlog).unwrap();
            for id in items {
                let mut item = self.backlog.items[&id].clone();
                let info = env.pos(item.pos);
                let open = info.exists && info.status == Status::Unknown && !self.is_dead(item.pos);
                let visits = info.visits;
                let row = open.then(|| Row { pos: item.pos, analysis: None, passes: None, info });
                let mut reason = self.verdict(backlog, row.as_ref(), &BTreeSet::new(), env);
                let budget = self.first_size(item.pos, env);
                let task = if reason.is_none() {
                    self.house_mint(item.pos, visits, adopt_multipv(backlog, visits), arm, now, budget)
                } else {
                    None
                };
                if let Some(t) = task {
                    item.state = ItemState::Adopted;
                    item.adopted_at = Some(now);
                    item.task = Some(t);
                    out.adopted += 1;
                    out.task_ids.push(t);
                    out.places += places_of(budget);
                } else {
                    item.state = ItemState::Dropped;
                    item.reason = reason.take().unwrap_or(QUEUED).to_string();
                    out.dropped += 1;
                }
                self.put_backlog_item(item);
            }
            out.status = "adopted".into();
            break;
        }
        out
    }

    /// The searches of a list that the server queued itself and that wait.
    pub fn house_waiting(&self, backlog: &str) -> usize {
        let ids = arm_of(backlog).and_then(|arm| self.idx.pending_arm.get(arm));
        ids.into_iter().flatten().filter(|id| self.tasks[*id].source == Source::Fill).count()
    }

    /// `backlog_mint` for the server: a FILL row of nobody, or none when the
    /// position has a search waiting, running or done.
    fn house_mint(&mut self, pos: u64, visits: i32, multipv: u32, arm: &str, now: Ms, budget: u64) -> Option<u64> {
        let Some(t) = self.slot(pos, visits).cloned() else {
            let id = self.alloc_task_id();
            let mut t = Task::new(id, pos, visits, budget, now);
            t.multipv = multipv;
            t.source = Source::Fill;
            t.arm = arm.to_string();
            self.insert_task(t);
            return Some(id);
        };
        if t.state != TState::Cancelled && !t.is_absorbed() {
            return None;
        }
        self.revive_withdrawn(t.id, budget, multipv, "", "", Source::Fill, false, now);
        self.update_task(t.id, |t| t.arm = arm.to_string());
        Some(t.id)
    }

    /// `load_keys(backlog, keys)` over position ids: idempotent, a position
    /// already on the list (any state) is left as it is.
    pub(crate) fn backlog_load(&mut self, backlog: &str, positions: &[u64], now: Ms) -> Output {
        let rows: Vec<(u64, ItemState)> = positions.iter().map(|&p| (p, ItemState::Open)).collect();
        self.backlog_load_rows(backlog, &rows, now)
    }

    /// `load_keys` where each NEW row has its own first state (OPEN, or HELD
    /// for a clear win under the floor); a row already there is left alone.
    fn backlog_load_rows(&mut self, backlog: &str, rows: &[(u64, ItemState)], now: Ms) -> Output {
        if !known(backlog) {
            return Output::Status { status: "bad-request".into() };
        }
        let mut seen = BTreeSet::new();
        let valid: Vec<(u64, ItemState)> = rows.iter().copied().filter(|(p, _)| seen.insert(*p)).collect();
        let mut added = 0;
        for &(pos, state) in &valid {
            if self.backlog.by_key.contains_key(&(backlog.to_string(), pos)) {
                continue;
            }
            let id = self.backlog.next_item.max(1);
            self.put_backlog_item(BacklogItem {
                id,
                backlog: backlog.to_string(),
                pos,
                state,
                reason: String::new(),
                adopted_by: String::new(),
                adopted_at: None,
                task: None,
                added: now,
                rank: 0,
            });
            added += 1;
        }
        Output::Loaded { added, known: valid.len() - added }
    }

    /// The write half of `load_clear_wins(keys)` (`backlog_load::read_clear_wins`
    /// is the read): the qualifying keys in the list's order, a new row under
    /// the floor added HELD (v1: added, then `update(state=HELD)` on the rows
    /// that were not there before, which are still OPEN).
    pub(crate) fn backlog_load_clear_wins(&mut self, rows: &[crate::backlog_load::ClearWinRow], now: Ms) -> Output {
        let rows: Vec<(u64, ItemState)> = rows.iter().map(|r| (r.pos, if r.held { ItemState::Held } else { ItemState::Open })).collect();
        self.backlog_load_rows(CLEAR_WINS, &rows, now)
    }

    /// The write half of `tier_clear_wins()` (`backlog_load::tier_chunk` is
    /// the read): each move applies only to a clear-wins row still in the
    /// state the reader saw (`filter(pk__in=..., state=...).update(...)`),
    /// and only open -> held, held -> open, held -> dropped (`done`).
    pub(crate) fn backlog_tier(&mut self, moves: &[crate::backlog_load::TierMove]) -> Output {
        let (mut held, mut opened, mut dropped) = (0, 0, 0);
        for m in moves {
            let Some(item) = self.backlog.items.get(&m.item) else { continue };
            if item.backlog != CLEAR_WINS || item.state != m.from {
                continue;
            }
            let counter = match (m.from, m.to) {
                (ItemState::Open, ItemState::Held) => &mut held,
                (ItemState::Held, ItemState::Open) => &mut opened,
                (ItemState::Held, ItemState::Dropped) => &mut dropped,
                _ => continue,
            };
            *counter += 1;
            let mut item = item.clone();
            item.state = m.to;
            if m.to == ItemState::Dropped {
                item.reason = DONE.to_string();
            }
            self.put_backlog_item(item);
        }
        Output::Tiered { held, opened, dropped }
    }

    /// Is a search of `pos` waiting, running or just done?  (`held` and
    /// `main_lines` list only positions nobody searched.)
    fn held_waits(&self, pos: u64) -> bool {
        self.is_dead(pos) || self.has_live_task(pos) || self.slot(pos, 0).is_some_and(|t| t.state == TState::Completed)
    }

    /// Is `pos` an OPEN row of `backlog`?
    pub fn backlog_offers(&self, backlog: &str, pos: u64) -> bool {
        self.backlog.by_key.get(&(backlog.to_string(), pos)).is_some_and(|id| self.backlog.items[id].state == ItemState::Open)
    }

    /// What the walk of a list changes in it: `(rows to write, OPEN rows to
    /// drop)`.  A row that left the list (its search was withdrawn or
    /// failed) and is still needed comes back.
    pub fn held_changes(&self, backlog: &str, found: &[crate::held::HeldRow]) -> (Vec<crate::held::HeldRow>, Vec<u64>) {
        let row_of = |pos: u64| self.backlog.by_key.get(&(backlog.to_string(), pos)).map(|id| &self.backlog.items[id]);
        let write = found
            .iter()
            .filter(|r| match row_of(r.pos) {
                Some(i) if i.state == ItemState::Open => crate::held::out_of_place(i.rank, r.rank),
                _ => !self.held_waits(r.pos),
            })
            .copied()
            .collect();
        let found: std::collections::HashSet<u64> = found.iter().map(|r| r.pos).collect();
        let open = self.backlog.open.get(backlog).into_iter().flatten().map(|(_, id)| &self.backlog.items[id]);
        (write, open.filter(|i| !found.contains(&i.pos)).map(|i| i.id).collect())
    }

    /// The write half of [`held_changes`](Self::held_changes); what a
    /// concurrent adoption took meanwhile stays taken.
    pub(crate) fn backlog_held(&mut self, backlog: &str, rows: &[crate::held::HeldRow], gone: &[u64], now: Ms) -> Output {
        if !matches!(backlog, HELD_REPLIES | MAIN_LINES) {
            return Output::Status { status: "bad-request".into() };
        }
        let (mut opened, mut dropped) = (0, 0);
        for r in rows {
            let old = self.backlog.by_key.get(&(backlog.to_string(), r.pos)).map(|id| self.backlog.items[id].clone());
            let open = old.as_ref().is_some_and(|i| i.state == ItemState::Open);
            if (open && old.as_ref().is_some_and(|i| i.rank == r.rank)) || (!open && self.held_waits(r.pos)) {
                continue;
            }
            self.put_backlog_item(BacklogItem {
                id: old.as_ref().map_or(self.backlog.next_item.max(1), |i| i.id),
                backlog: backlog.to_string(),
                pos: r.pos,
                state: ItemState::Open,
                reason: String::new(),
                adopted_by: String::new(),
                adopted_at: None,
                task: None,
                added: old.map_or(now, |i| i.added),
                rank: r.rank,
            });
            opened += 1;
        }
        for id in gone {
            let Some(item) = self.backlog.items.get(id).filter(|i| i.backlog == backlog && i.state == ItemState::Open) else {
                continue;
            };
            let mut item = item.clone();
            item.state = ItemState::Dropped;
            item.reason = DONE.to_string();
            self.put_backlog_item(item);
            dropped += 1;
        }
        Output::Tiered { held: 0, opened, dropped }
    }

    /// Is `pos` on `backlog`, in any state (`load_keys`'s "already there",
    /// what a `--dry-run` subtracts)?
    pub fn backlog_has(&self, backlog: &str, pos: u64) -> bool {
        self.backlog.by_key.contains_key(&(backlog.to_string(), pos))
    }

    /// Q-6.45 `subscribe(username, backlog, size)`.
    pub(crate) fn backlog_subscribe(&mut self, user: &str, backlog: &str, size: i64, now: Ms) -> &'static str {
        if user.is_empty() {
            return "sign-in";
        }
        if !known(backlog) || !sizes_of(backlog).contains(&size) {
            return "bad-request";
        }
        let sub = match self.backlog_subscription(user, backlog).cloned() {
            Some(mut s) => {
                s.batch_size = size;
                s.active = true;
                s.last_status = String::new();
                s
            }
            None => BacklogSub {
                id: self.backlog.next_sub.max(1),
                username: user.to_string(),
                backlog: backlog.to_string(),
                batch_size: size,
                active: true,
                created: now,
                checked_at: None,
                last_status: String::new(),
                adopted_total: 0,
            },
        };
        self.put_backlog_sub(sub);
        "subscribed"
    }

    /// Q-6.45 `unsubscribe(username, backlog)`.
    pub(crate) fn backlog_unsubscribe(&mut self, user: &str, backlog: &str) -> &'static str {
        if user.is_empty() {
            return "sign-in";
        }
        if !known(backlog) {
            return "bad-request";
        }
        if let Some(mut s) = self.backlog_subscription(user, backlog).cloned()
            && s.active
        {
            s.active = false;
            s.last_status = SUB_STOPPED.to_string();
            self.put_backlog_sub(s);
        }
        "unsubscribed"
    }

    /// `_top_up_one(sub, enabled, has_open)`: `(status, adopted, active)`.
    /// `memo` is the pass's `open_now` (stale on purpose, as in v1).
    fn top_up_one(
        &mut self,
        sub: &BacklogSub,
        enabled: &BTreeSet<String>,
        memo: &mut BTreeMap<String, bool>,
        now: Ms,
        env: &dyn QueueEnv,
    ) -> (String, usize, bool) {
        let (user, backlog, batch) = (sub.username.as_str(), sub.backlog.as_str(), sub.batch_size);
        if !known(backlog) || !sizes_of(backlog).contains(&batch) {
            return ("bad-request".into(), 0, false);
        }
        if !enabled.contains(user) {
            return (SUB_ACCOUNT.into(), 0, false);
        }
        let open = *memo.entry(backlog.to_string()).or_insert_with(|| self.backlog.has_open(backlog));
        // An empty list may fill again: the subscription waits for it
        // (celierra, 28-Dec-2026).
        if !open {
            return (SUB_EMPTY.into(), 0, true);
        }
        let waiting = self.backlog_waiting(user, backlog, env);
        if waiting >= (batch.div_euclid(TOPUP_DIVISOR)) as f64 {
            return (SUB_ENOUGH.into(), 0, true);
        }
        let (mut adopted, mut units, mut status) = (0usize, 0.0f64, SUB_ENOUGH.to_string());
        for _ in 0..TOPUP_BATCHES_PER_PASS {
            if waiting + units >= (TOPUP_BATCHES_PER_PASS as i64 * batch) as f64 {
                break;
            }
            let o = self.backlog_adopt(user, backlog, batch, now, env);
            if o.status == "empty" {
                if adopted == 0 {
                    let fresh = self.backlog.has_open(backlog);
                    memo.insert(backlog.to_string(), fresh);
                    if !fresh {
                        return (SUB_EMPTY.into(), 0, true);
                    }
                }
                break;
            }
            if o.adopted == 0 {
                if adopted == 0 {
                    status = o.status;
                }
                break;
            }
            status = o.status.clone();
            adopted += o.adopted;
            units += o.places / weight_of(backlog);
        }
        (status, adopted, true)
    }

    /// Q-6.45 `top_up(max_subscriptions, seconds)`.
    pub(crate) fn backlog_top_up(
        &mut self,
        active_accounts: &[String],
        max_subscriptions: Option<usize>,
        step_budget: Option<usize>,
        now: Ms,
        env: &dyn QueueEnv,
    ) -> TopUpSummary {
        self.release_own_extra(now);
        let limit = max_subscriptions.unwrap_or(TOPUP_MAX_SUBSCRIPTIONS);
        let budget = step_budget.unwrap_or(TOPUP_STEP_BUDGET);
        let mut subs: Vec<&BacklogSub> = self.backlog.subs.values().filter(|s| s.active).collect();
        // `order_by(F('checked_at').asc(nulls_first=True), 'id')`.
        subs.sort_by_key(|s| (s.checked_at.is_some(), s.checked_at, s.id));
        let subs: Vec<BacklogSub> = subs.into_iter().take(limit).cloned().collect();
        let enabled: BTreeSet<String> = active_accounts.iter().cloned().collect();
        let mut summary = TopUpSummary::default();
        let mut memo: BTreeMap<String, bool> = BTreeMap::new();
        for (index, sub) in subs.iter().enumerate() {
            if index >= budget {
                summary.deferred = subs.len() - index;
                break;
            }
            summary.checked += 1;
            let (status, adopted, active) = self.top_up_one(sub, &enabled, &mut memo, now, env);
            if adopted > 0 {
                summary.topped_up += 1;
                summary.adopted += adopted;
            }
            if !active {
                summary.ended += 1;
            }
            // Only if it is still on (an untick during the pass wins).
            if let Some(mut s) = self.backlog.subs.get(&sub.id).cloned()
                && s.active
            {
                s.checked_at = Some(now);
                s.last_status = status;
                s.active = active;
                s.adopted_total += adopted as u64;
                self.put_backlog_sub(s);
            }
        }
        summary
    }
}
