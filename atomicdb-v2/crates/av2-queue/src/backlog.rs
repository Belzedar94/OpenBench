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
//! `ingest._still_reachable`.  This crate's copies are in [`q10`] and are
//! pure functions of `PosInfo` and the `last_analysis` JSON; the Q-10 port
//! (`v2-queue-arms`) has its own: deduplicate at merge.
//!
//! # Floating point
//!
//! v1 counts places in Python floats (`places_of`: rung / 128M, so 1/16,
//! 1/4, 1, 4): exact binary fractions, so `f64` gives the same sums and the
//! same comparisons.

use crate::budget::{multipv_for, rung_matching};
use crate::consts::*;
use crate::env::{PosInfo, QueueEnv};
use crate::frontier::analysis_lines;
use crate::input::Output;
use crate::model::*;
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
/// `backlog.ORDER`.
pub const ORDER: [&str; 5] = [LOST_LINES, SHALLOW, CLEAR_WINS, DEEP_WINS, BEST_LINE];
/// `backlog.DEEP_ARM`.
pub const DEEP_ARM: &str = "deep25";
pub const BEST_LINE_ARM: &str = "bestline";
pub const RELINES_ARM: &str = "relines";
pub const SHALLOW_ARM: &str = "shallow";
/// `backlog.ARMS`.
pub const ARMS: [&str; 5] = [RELINES_ARM, SHALLOW_ARM, ARM_SWEEP16, DEEP_ARM, BEST_LINE_ARM];

/// `backlog.ADOPT_SIZES`.
pub const ADOPT_SIZES: &[i64] = &[25, 50, 100];
pub const DEEP_SIZES: &[i64] = &[5, 10, 20];
/// `idle_repair.REPAIR_MIN_NODES`.
pub const REPAIR_MIN_NODES: u64 = BUDGET_LADDER[2];
/// `idle_repair.REPAIR_SHALLOW_DEPTH`.
pub const REPAIR_SHALLOW_DEPTH: u128 = 18;
/// `idle_repair.REPAIR_OVERBID_PER_MILLE`.
pub const REPAIR_OVERBID_PER_MILLE: u64 = 5;
/// `backlog.ADOPT_BUDGET` = 128,640,000.
pub const ADOPT_BUDGET: u64 = REPAIR_MIN_NODES * (1000 + REPAIR_OVERBID_PER_MILLE) / 1000;
/// `backlog.DEEP_BUDGET` = 514,560,000.
pub const DEEP_BUDGET: u64 = BUDGET_LADDER[3] * (1000 + REPAIR_OVERBID_PER_MILLE) / 1000;
pub const DEEP_MULTIPV: u32 = 1;
pub const DEEP_LOW_CP: i32 = 2500;
pub const DEEP_VISITS: i32 = 2;
pub const LOST_LINES_MULTIPV: u32 = 5;
pub const BEST_LINE_DEPTH: u128 = 14;
pub const LOST_LINES_REBID_PER_MILLE: i128 = 2;
pub const LOST_LINES_WANTED: usize = 5;
/// `backlog.ADOPT_WAITING_MAX` (places).
pub const ADOPT_WAITING_MAX: f64 = 500.0;
pub const ADOPT_SLACK: i64 = 25;
pub const ADOPT_SCAN_MAX: i64 = 600;
pub const CLEAR_WINS_SCAN_MAX: i64 = 2_000;
/// `backlog.CLEAR_WINS_TIERS`: (side-to-move value, budget), highest first.
pub const CLEAR_WINS_TIERS: [(i64, u64); 3] = [(5200, BUDGET_LADDER[0]), (3900, BUDGET_LADDER[1]), (3300, ADOPT_BUDGET)];
/// `sweep.SWEEP_MULTIPV`.
pub const SWEEP_MULTIPV: u32 = 1;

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
        _ => return None,
    })
}

/// `sizes_of(backlog)`.
pub fn sizes_of(backlog: &str) -> &'static [i64] {
    if backlog == DEEP_WINS { DEEP_SIZES } else { ADOPT_SIZES }
}

/// `default_size_of(backlog)`: the middle size.
pub fn default_size_of(backlog: &str) -> i64 {
    let s = sizes_of(backlog);
    s[s.len() / 2]
}

/// `weight_of(backlog)`.
pub fn weight_of(backlog: &str) -> f64 {
    if backlog == DEEP_WINS { 4.0 } else { 1.0 }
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

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `isinstance(v, int)` (bools included, as in Python), as an integer.
fn py_int(v: Option<&Value>) -> Option<i128> {
    match v? {
        Value::Bool(b) => Some(*b as i128),
        Value::Number(n) => n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from)),
        _ => None,
    }
}

/// `_current_lines(last_analysis)`: dict lines that are not a prior pass.
pub fn current_lines(analysis: Option<&Value>) -> Vec<&serde_json::Map<String, Value>> {
    analysis_lines(analysis).iter().filter_map(|l| l.as_object()).filter(|o| !o.get("prior_pass").map(truthy).unwrap_or(false)).collect()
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
    q10::shallow_showcase(analysis).map(|s| s < ADOPT_BUDGET as i128).unwrap_or(false)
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
    let depth = q10::info_depth(top.get("raw"))?;
    if depth >= BEST_LINE_DEPTH {
        return None;
    }
    q10::quiet_score(top)?;
    Some(searched)
}

fn base_budget(backlog: &str) -> u64 {
    if backlog == DEEP_WINS { DEEP_BUDGET } else { ADOPT_BUDGET }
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

/// `ingest._still_reachable(pos)`: no parents, or an open one.
pub fn still_reachable(pos: u64, env: &dyn QueueEnv) -> bool {
    let parents = env.parents(pos);
    parents.is_empty() || parents.iter().any(|&p| env.status(p) == Status::Unknown)
}

/// Copies of predicates owned by family Q-10 (sweep16 and idle repair) and
/// of `ingest.info_fields`, as the backlog verdicts read them.  The Q-10
/// port in `v2-queue-arms` has its own: keep one at merge.
pub mod q10 {
    use super::*;

    /// `sweep.SWEEP_LOW_CP`, `SWEEP_HIGH_CP` (= `MATE_BAND`, excluded).
    pub const SWEEP_LOW_CP: i32 = 1600;
    /// `sweep.SEARCHED_MIN_NODES`, `SEARCHED_MAX_NODES`.
    pub const SEARCHED_MIN_NODES: u64 = 100_000_000;
    pub const SEARCHED_MAX_NODES: u64 = 141_000_000;

    /// `sweep.qualifies(pos)` (Q-10.1).
    pub fn sweep_qualifies(p: &PosInfo) -> bool {
        if p.status != Status::Unknown {
            return false;
        }
        if !(p.visits == 1 && (SEARCHED_MIN_NODES..=SEARCHED_MAX_NODES).contains(&p.nodes_invested)) {
            return false;
        }
        match p.backed_eval.or(p.eval_cp) {
            None => false,
            Some(v) => {
                if p.white_to_move {
                    (SWEEP_LOW_CP..MATE_BAND).contains(&v)
                } else {
                    -MATE_BAND < v && v <= -SWEEP_LOW_CP
                }
            }
        }
    }

    /// The top line has no mate and an int score outside the mate band
    /// (the tail of `shallow_showcase` and `best_line_shallow`).
    pub fn quiet_score(top: &serde_json::Map<String, Value>) -> Option<()> {
        if top.get("mate").map(|m| !m.is_null()).unwrap_or(false) {
            return None;
        }
        let score = py_int(top.get("eval_cp"))?;
        if score.abs() >= MATE_BAND as i128 {
            return None;
        }
        Some(())
    }

    /// `idle_repair.shallow_showcase(last_analysis)` (Q-10.20).
    pub fn shallow_showcase(analysis: Option<&Value>) -> Option<i128> {
        let current = current_lines(analysis);
        let top = current.first()?;
        let searched = py_int(top.get("_budget"))?;
        if searched < REPAIR_MIN_NODES as i128 {
            return None;
        }
        let depth = info_depth(top.get("raw"))?;
        if depth >= REPAIR_SHALLOW_DEPTH {
            return None;
        }
        quiet_score(top)?;
        Some(searched)
    }

    fn is_word(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    /// `ingest.info_fields(raw).get('depth')`: the regex
    /// `\b(depth|seldepth|nodes|nps|time|hashfull) (\d+)\b`, scanned left
    /// to right without overlap, the last `depth` winning (dict build).
    pub fn info_depth(raw: Option<&Value>) -> Option<u128> {
        const NAMES: [&str; 6] = ["depth", "seldepth", "nodes", "nps", "time", "hashfull"];
        let s = raw?.as_str()?;
        let c: Vec<char> = s.chars().collect();
        let mut depth = None;
        let mut i = 0;
        while i < c.len() {
            let mut next = i + 1;
            if (i == 0 || !is_word(c[i - 1])) && is_word(c[i]) {
                for name in NAMES {
                    let n: Vec<char> = name.chars().collect();
                    let j = i + n.len();
                    if j >= c.len() || c[i..j] != n[..] || c[j] != ' ' {
                        continue;
                    }
                    let mut k = j + 1;
                    while k < c.len() && c[k].is_ascii_digit() {
                        k += 1;
                    }
                    if k == j + 1 || (k < c.len() && is_word(c[k])) {
                        continue;
                    }
                    if name == "depth" {
                        let digits: String = c[j + 1..k].iter().collect();
                        depth = Some(digits.parse::<u128>().unwrap_or(u128::MAX));
                    }
                    next = k;
                    break;
                }
            }
            i = next;
        }
        depth
    }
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
    pub(crate) items: BTreeMap<u64, BacklogItem>,
    pub(crate) subs: BTreeMap<u64, BacklogSub>,
    /// OPEN rows per backlog, by id.
    open: BTreeMap<String, BTreeSet<u64>>,
    /// `(backlog, position)` -> row (`uniq_backlog_item`).
    by_key: HashMap<(String, u64), u64>,
    /// `(username, backlog)` -> subscription (`uniq_backlog_subscription`).
    sub_of: BTreeMap<(String, String), u64>,
    next_item: u64,
    next_sub: u64,
}

impl Backlogs {
    fn index_item(&mut self, i: &BacklogItem) {
        if i.state == ItemState::Open {
            self.open.entry(i.backlog.clone()).or_default().insert(i.id);
        }
        self.by_key.insert((i.backlog.clone(), i.pos), i.id);
    }

    fn unindex_item(&mut self, i: &BacklogItem) {
        if let Some(s) = self.open.get_mut(&i.backlog) {
            s.remove(&i.id);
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
    fn arm_ran(&self, pos: u64, arm: &str, live_counts: bool) -> bool {
        if self.arm_searched.contains(&(pos, arm.to_string())) {
            return true;
        }
        self.idx.by_pos.get(&pos).into_iter().flatten().map(|id| &self.tasks[id]).any(|t| {
            t.arm == arm && ((live_counts && t.state.charged()) || (t.state == TState::Completed && t.nodes_searched > 0))
        })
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
                if !q10::sweep_qualifies(&row.info) {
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
        if !known(backlog) || !sizes_of(backlog).contains(&size) {
            return Adoption::new("bad-request");
        }
        let lim = self.config.limits.clone();
        let room = lim.backlog_queue_max as i64 - self.user_waiting(user, env) as i64;
        if room <= 0 {
            self.lane_cap_receipt(user, now);
            return Adoption::new("queue-full");
        }
        let free = lim.adopt_waiting_max - self.adopted_waiting(user, env);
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
        while places < want && (out.adopted as i64) < room && !capped && scanned < scan_max {
            let ceil = -((-(want - places)) / smallest).floor();
            let take = (ceil as i64 + ADOPT_SLACK).min(room - out.adopted as i64 + ADOPT_SLACK).min(scan_max - scanned);
            let items: Vec<u64> = self.backlog.open.get(backlog).into_iter().flatten().take(take.max(0) as usize).copied().collect();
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
                if places >= want || out.adopted as i64 >= room {
                    break;
                }
                let pos = self.backlog.items[&id].pos;
                let row = rows.get(&pos);
                let mut reason = self.verdict(backlog, row, &repaired, env);
                let mut task = None;
                if reason.is_none() {
                    let row = row.unwrap();
                    let base = if backlog == CLEAR_WINS { clear_win_tier(&row.info) } else { None };
                    let budget = adopt_budget(backlog, row.analysis.as_ref(), base);
                    if places + places_of(budget) > free {
                        capped = true;
                        break;
                    }
                    let (visits, multipv) = (row.info.visits, adopt_multipv(backlog, row.info.visits));
                    task = self.backlog_mint(pos, visits, multipv, arm, user, now, budget);
                    match task {
                        None => reason = Some(QUEUED),
                        Some(t) => places += places_of(self.tasks[&t].budget),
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

    /// `load_keys(backlog, keys)` over position ids: idempotent, a position
    /// already on the list (any state) is left as it is.
    pub(crate) fn backlog_load(&mut self, backlog: &str, positions: &[u64], now: Ms) -> Output {
        if !known(backlog) {
            return Output::Status { status: "bad-request".into() };
        }
        let mut seen = BTreeSet::new();
        let valid: Vec<u64> = positions.iter().copied().filter(|p| seen.insert(*p)).collect();
        let mut added = 0;
        for pos in &valid {
            if self.backlog.by_key.contains_key(&(backlog.to_string(), *pos)) {
                continue;
            }
            let id = self.backlog.next_item.max(1);
            self.put_backlog_item(BacklogItem {
                id,
                backlog: backlog.to_string(),
                pos: *pos,
                state: ItemState::Open,
                reason: String::new(),
                adopted_by: String::new(),
                adopted_at: None,
                task: None,
                added: now,
            });
            added += 1;
        }
        Output::Loaded { added, known: valid.len() - added }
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
    fn top_up_one(&mut self, sub: &BacklogSub, enabled: &BTreeSet<String>, memo: &mut BTreeMap<String, bool>, now: Ms, env: &dyn QueueEnv) -> (String, usize, bool) {
        let (user, backlog, batch) = (sub.username.as_str(), sub.backlog.as_str(), sub.batch_size);
        if !known(backlog) || !sizes_of(backlog).contains(&batch) {
            return ("bad-request".into(), 0, false);
        }
        if !enabled.contains(user) {
            return (SUB_ACCOUNT.into(), 0, false);
        }
        let open = *memo.entry(backlog.to_string()).or_insert_with(|| self.backlog.has_open(backlog));
        if !open {
            return (SUB_EMPTY.into(), 0, false);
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
                        return (SUB_EMPTY.into(), 0, false);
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
    pub(crate) fn backlog_top_up(&mut self, active_accounts: &[String], max_subscriptions: Option<usize>, step_budget: Option<usize>, now: Ms, env: &dyn QueueEnv) -> TopUpSummary {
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
