//! Requests, lanes and the people's queue controls (Q-5, Q-6, Q-8.16..Q-8.20).

use crate::budget::*;
use crate::consts::*;
use crate::env::{PosInfo, QueueEnv};
use crate::input::*;
use crate::model::*;
use crate::state::QueueState;
use av2_model::Status;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// What `_request_rung` / `request_analysis` answer (Q-6.1).
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Queued,
    AlreadyQueued {
        adopted: bool,
        /// The caller's own waiting request, asked for again, went to the
        /// front of their queue (promise to bmanbj, 1-Dec-2026).
        moved: bool,
    },
    AlreadySolved,
    AlreadyAnalyzed {
        completed_budget: Option<u64>,
    },
    LadderSpent,
    /// Internal sentinel `_LADDER_EXHAUSTED`: never returned to a caller.
    LadderExhausted,
    /// A walk below the position (Q-7.5 descent, Q-7.10 subtree):
    /// `expanded` or `saturated`, with its `RequestOutcome.detail`.
    Walked {
        expanded: bool,
        detail: Map<String, Value>,
    },
    /// The walk reached open positions that are not expanded: nothing was
    /// changed; the writer expands them (EXP-1) and applies the input again
    /// (see `frontier`).
    NeedsExpansion(Vec<u64>),
    /// v1 raises `ValueError` (no write): `budget_floor == 10B` together
    /// with `only_if_missing`, `one_search` or `only_unexplored`.
    Refused,
}

impl Outcome {
    pub fn status(&self) -> &'static str {
        match self {
            Outcome::Queued => "queued",
            Outcome::AlreadyQueued { moved: true, .. } => "moved-to-front",
            Outcome::AlreadyQueued { moved: false, .. } => "already-queued",
            Outcome::AlreadySolved => "already-solved",
            Outcome::AlreadyAnalyzed { .. } => "already-analyzed",
            Outcome::LadderSpent => "ladder-spent",
            Outcome::LadderExhausted => "ladder-exhausted",
            Outcome::Walked { expanded: true, .. } => "expanded",
            Outcome::Walked { expanded: false, .. } => "saturated",
            Outcome::NeedsExpansion(_) => "needs-expansion",
            Outcome::Refused => "refused",
        }
    }
}

/// Q-6.23 `notification_deserved(source, budget_nodes)`.
pub fn notification_deserved(source: Source, budget: u64) -> bool {
    source == Source::User || budget >= NOTIFY_MIN_BUDGET
}

/// `lanes.effective_account(author, backers, loads)` (Q-5.3).
pub fn effective_account(author: &str, backers: &[String], loads: &BTreeMap<String, u64>) -> String {
    let mut cands: Vec<&str> = Vec::new();
    if !author.is_empty() {
        cands.push(author);
    }
    for b in backers {
        if !b.is_empty() {
            cands.push(b);
        }
    }
    if cands.len() < 2 {
        return String::new();
    }
    let best = cands.iter().enumerate().min_by_key(|(i, n)| (loads.get(**n).copied().unwrap_or(0), *i)).map(|(_, n)| *n).unwrap();
    if best == author { String::new() } else { best.to_string() }
}

/// Open, and no engine has searched the position itself.  v1 (Q-8.16) also
/// left out a position with a search somewhere below it; math_god and
/// jean_heibig, 1-Jan-2027: an eval from below is not a search.
pub fn is_unexplored(p: &PosInfo) -> bool {
    p.status == Status::Unknown && p.nodes_invested == 0
}

/// `is_unjudged(child)` (Q-8.17).
pub fn is_unjudged(p: &PosInfo) -> bool {
    p.status == Status::Unknown && p.eval_cp.is_none() && p.backed_eval.is_none()
}

/// `unexplored_children(pos)` in edge order.
pub fn unexplored_children(env: &dyn QueueEnv, pos: u64) -> Vec<(String, u64)> {
    env.children(pos).into_iter().filter(|(m, c)| is_unexplored(&env.edge_pos(pos, m, *c))).collect()
}

/// `unjudged_children(pos)` in edge order.
pub fn unjudged_children(env: &dyn QueueEnv, pos: u64) -> Vec<(String, u64)> {
    env.children(pos).into_iter().filter(|(m, c)| is_unjudged(&env.edge_pos(pos, m, *c))).collect()
}

/// Q-6.13 `_merge_priority`: the new `background`, if it changes.
fn merged_background(current: bool, background: bool, fresh: bool) -> bool {
    if fresh { background } else { current && background }
}

impl QueueState {
    // ------------------------------------------------------------ lanes (Q-5)

    /// Q-5.1 `ran_a_worker(username)`: a delivery within 7 days.  (The
    /// `Profile.enabled` half of `may_choose` lives with the accounts.)
    pub fn ran_a_worker(&self, account: &str, now: Ms) -> bool {
        !account.is_empty()
            && self.pings.iter().any(|((_, u), p)| u == account && p.last_result_at.map(|t| t >= now - CONTRIBUTOR_WINDOW).unwrap_or(false))
    }

    /// Q-5.2 `chosen_rung_for(raw, user)`: `(chosen, invalid)`.  `may_choose`
    /// is the caller's verdict (staff, or enabled and `ran_a_worker`).
    pub fn chosen_rung(raw: &str, may_choose: bool) -> (Option<u64>, bool) {
        let s = raw.trim();
        if s.is_empty() {
            return (None, false);
        }
        let Some(v) = crate::protocol::py_int(s) else { return (None, true) };
        let v = v.max(0) as u64;
        if !crate::budget::request_sizes().contains(&v) && v != SUBTREE_REQUEST_NODES {
            return (None, true);
        }
        if !may_choose {
            return (None, false);
        }
        (Some(v), false)
    }

    /// Q-5.4 `charged_loads`: by author, USER CHARGED rows on open positions.
    pub fn charged_loads(&self, names: &[String], env: &dyn QueueEnv) -> BTreeMap<String, u64> {
        let mut out = BTreeMap::new();
        for n in names {
            if out.contains_key(n) {
                continue;
            }
            if let Some(ids) = self.idx.user_by_author.get(n) {
                let s: u64 = ids.iter().map(|id| &self.tasks[id]).filter(|t| env.serves_task(t)).map(|t| t.budget).sum();
                out.insert(n.clone(), s);
            }
        }
        out
    }

    /// Q-5.5 `_resolve_lane_account`.
    fn resolve_lane_account(&mut self, id: u64, env: &dyn QueueEnv) {
        let t = &self.tasks[&id];
        let names: Vec<String> = std::iter::once(t.requested_by.clone()).chain(t.also.iter().cloned()).filter(|n| !n.is_empty()).collect();
        let loads = self.charged_loads(&names, env);
        let lane = effective_account(&t.requested_by, &t.also, &loads);
        if lane != t.lane_account {
            self.update_task(id, |t| t.lane_account = lane);
        }
    }

    /// Q-6.17 `front_of_own_queue`.
    pub fn front_of_own_queue(&self, id: u64) -> Option<i64> {
        let t = self.tasks.get(&id)?;
        let account = t.effective_account();
        if account.is_empty() {
            return None;
        }
        let rows = self.idx.user_by_eff.get(account)?;
        let front = rows
            .iter()
            .filter(|(rf, bg, _, rid)| *rf == 1 && *bg == t.background && *rid != id)
            .map(|(_, _, seq, rid)| (*seq, *rid))
            .next()?;
        if (t.queue_seq, t.id) < front {
            return None;
        }
        Some(front.0 - 1)
    }

    /// Whether "Move to front" on the website would move this request: it
    /// is behind another of the account's, it rides in the queue of another
    /// person who asked for it, or it is at script level (the click lifts it
    /// above every script request).
    pub fn site_can_move(&self, id: u64, account: &str) -> bool {
        self.tasks.get(&id).is_some_and(|t| t.background || t.effective_account() != account) || self.front_of_own_queue(id).is_some()
    }

    /// Whether `account` asked for this waiting request, first or later.
    fn waits_for(&self, id: u64, account: &str) -> bool {
        !account.is_empty()
            && self.tasks.get(&id).is_some_and(|t| t.source == Source::User && t.state == TState::Pending && t.asked_by(account))
    }

    /// Put a waiting request at the front of the queue of `account`, one of
    /// the people who asked for it.  A shared request that rides in another
    /// person's queue changes to this one (math_god, 26-Dec-2026): it takes
    /// a turn of `account`, so nobody else loses a place.  `false` when it
    /// is already first there.
    fn front_for(&mut self, id: u64, account: &str) -> bool {
        let t = &self.tasks[&id];
        let changes = t.effective_account() != account;
        if changes {
            let lane = if t.requested_by == account { String::new() } else { account.to_string() };
            self.update_task(id, |t| t.lane_account = lane);
        }
        let seq = self.front_of_own_queue(id);
        if let Some(seq) = seq {
            self.update_task(id, |t| t.queue_seq = seq);
        }
        changes || seq.is_some()
    }

    /// Q-6.15 `_record_requester`.
    fn record_requester(&mut self, id: u64, user: &str, now: Ms) -> bool {
        let t = &self.tasks[&id];
        if user.is_empty() || !t.state.charged() {
            return false;
        }
        if t.requested_by.is_empty() {
            self.update_task(id, |t| {
                t.requested_by = user.to_string();
                t.requested_at = Some(now);
            });
            return false;
        }
        if t.requested_by == user || t.also.iter().any(|a| a == user) {
            return false;
        }
        self.update_task(id, |t| t.also.push(user.to_string()));
        true
    }

    /// Q-6.16 `add_requester`.
    pub(crate) fn add_requester(&mut self, id: u64, user: &str, now: Ms, env: &dyn QueueEnv) -> bool {
        if !self.record_requester(id, user, now) {
            return false;
        }
        self.resolve_lane_account(id, env);
        if self.tasks[&id].state != TState::Pending {
            return true;
        }
        if let Some(seq) = self.front_of_own_queue(id) {
            self.update_task(id, |t| t.queue_seq = seq);
        }
        true
    }

    /// Q-6.18 `_apply_lifo_preference`.
    pub(crate) fn apply_lifo(&mut self, id: u64, user: &str) {
        if user.is_empty() || !self.prefs.get(user).map(|p| p.lifo_queue).unwrap_or(false) {
            return;
        }
        if let Some(seq) = self.front_of_own_queue(id) {
            self.update_task(id, |t| t.queue_seq = seq);
        }
    }

    /// A signed-in account asking again for a USER request it already has
    /// waiting, alone or with others, moves it to the front of its own queue,
    /// whatever its `lifo_queue` preference (promise to bmanbj, 1-Dec-2026).
    /// The same write as the bump door (Q-6.37).  `true` when it moved; a
    /// request already first stays where it is.
    fn rerequest_to_front(&mut self, id: u64, user: &str) -> bool {
        self.waits_for(id, user) && self.front_for(id, user)
    }

    /// Q-6.8 `_revive_withdrawn`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn revive_withdrawn(
        &mut self,
        id: u64,
        budget: u64,
        multipv: u32,
        user: &str,
        route: &str,
        source: Source,
        background: bool,
        now: Ms,
    ) {
        self.update_task(id, |t| {
            t.state = TState::Pending;
            t.completed = None;
            t.budget = budget;
            t.source = source;
            t.requested_by = user.to_string();
            t.also.clear();
            t.queue_seq = 0;
            t.route = route.to_string();
            t.multipv = multipv;
            t.background = background;
            t.requested_at = Some(now);
            t.own_only = false;
        });
    }

    /// Q-6.19 `withdraw_requester` (caller checked USER, PENDING, author).
    fn withdraw_requester(&mut self, id: u64, now: Ms, env: &dyn QueueEnv) -> &'static str {
        if !self.tasks[&id].also.is_empty() {
            self.update_task(id, |t| {
                let backers = std::mem::take(&mut t.also);
                t.requested_by = backers[0].clone();
                t.also = backers[1..].to_vec();
                t.queue_seq = 0;
            });
            self.resolve_lane_account(id, env);
            return "handed-over";
        }
        self.update_task(id, |t| {
            t.state = TState::Cancelled;
            t.completed = Some(now);
        });
        "cancelled"
    }

    /// Q-6.38 withdraw door.
    pub(crate) fn withdraw(&mut self, account: &str, id: u64, now: Ms, env: &dyn QueueEnv) -> &'static str {
        let ok = self
            .tasks
            .get(&id)
            .map(|t| t.source == Source::User && t.requested_by == account && t.state == TState::Pending)
            .unwrap_or(false);
        if !ok || account.is_empty() {
            return "not-yours";
        }
        self.withdraw_requester(id, now, env)
    }

    /// Q-6.38 undo door + Q-6.21 `restore_cancelled`.
    pub(crate) fn undo(&mut self, account: &str, id: u64, env: &dyn QueueEnv) -> &'static str {
        let ok = self
            .tasks
            .get(&id)
            .map(|t| t.source == Source::User && t.requested_by == account && t.state == TState::Cancelled)
            .unwrap_or(false);
        if !ok || account.is_empty() {
            return "nothing-to-undo";
        }
        if !env.serves_task(&self.tasks[&id]) {
            return "cannot-restore";
        }
        self.update_task(id, |t| {
            t.state = TState::Pending;
            t.completed = None;
        });
        "restored"
    }

    /// Q-6.20 `clear_own_queue`: `(withdrawn, handed over, left waiting)`.
    ///
    /// `max` bounds how many waiting requests this one input touches (the
    /// lowest ids first), so a queue of tens of thousands is cleared in
    /// several inputs whose records each fit a log frame.  Every request
    /// of `user_by_author` is USER and the account's own, so each one taken
    /// is either handed over or cancelled: the rest is exactly what is left.
    pub(crate) fn clear_own_queue(&mut self, account: &str, now: Ms, max: Option<usize>, env: &dyn QueueEnv) -> (usize, usize, usize) {
        if account.is_empty() {
            return (0, 0, 0);
        }
        let mut mine: Vec<u64> = self
            .idx
            .user_by_author
            .get(account)
            .into_iter()
            .flatten()
            .copied()
            .filter(|id| self.tasks[id].state == TState::Pending)
            .collect();
        let left = match max {
            Some(m) if mine.len() > m => {
                let left = mine.len() - m;
                mine.truncate(m);
                left
            }
            _ => 0,
        };
        let (mut handed, mut by_hand, mut cancelled) = (0, 0, 0);
        for &id in &mine {
            if !self.tasks[&id].also.is_empty() {
                if self.withdraw_requester(id, now, env) == "handed-over" {
                    handed += 1;
                } else {
                    by_hand += 1;
                }
            }
        }
        for &id in &mine {
            let t = &self.tasks[&id];
            if t.state == TState::Pending && t.requested_by == account && t.also.is_empty() && t.source == Source::User {
                self.update_task(id, |t| {
                    t.state = TState::Cancelled;
                    t.completed = Some(now);
                });
                cancelled += 1;
            }
        }
        (cancelled + by_hand, handed, left)
    }

    /// Q-6.37 bump door.
    ///
    /// `lift` (a click on the website): a script-level request first rises
    /// to website level, like asking for it there again does, and then
    /// takes the front of that level.  From the API a bump never crosses
    /// levels.
    pub(crate) fn bump(&mut self, account: &str, id: u64, lift: bool) -> &'static str {
        if !self.waits_for(id, account) {
            return "not-yours";
        }
        let lifted = lift && self.tasks[&id].background;
        if lifted {
            self.update_task(id, |t| t.background = false);
        }
        if self.front_for(id, account) || lifted { "moved" } else { "already-first" }
    }

    // ------------------------------------------------------------ purchase (Q-6.4..Q-6.12)

    fn new_task_on_slot(&mut self, pos: u64, generation: i32, budget: u64, now: Ms) -> u64 {
        let id = self.alloc_task_id();
        self.insert_task(Task::new(id, pos, generation, budget, now));
        id
    }

    /// `_request_rung`, as the walks below a position call it: a child the
    /// walk passes over keeps its place in the queue.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_rung(
        &mut self,
        pos: u64,
        user: &str,
        route: &str,
        budget_floor: Option<u64>,
        only_if_missing: bool,
        only_unexplored: bool,
        background: bool,
        now: Ms,
        env: &dyn QueueEnv,
    ) -> Outcome {
        self.request_rung_at(pos, user, route, budget_floor, only_if_missing, only_unexplored, background, false, now, env)
    }

    /// `_request_rung`.  `to_front`: the position itself was asked for, so
    /// the caller's own waiting request moves to the front of their queue.
    #[allow(clippy::too_many_arguments)]
    fn request_rung_at(
        &mut self,
        pos: u64,
        user: &str,
        route: &str,
        budget_floor: Option<u64>,
        only_if_missing: bool,
        only_unexplored: bool,
        background: bool,
        to_front: bool,
        now: Ms,
        env: &dyn QueueEnv,
    ) -> Outcome {
        let p = env.pos(pos);
        if !p.user_servable() {
            return Outcome::AlreadySolved;
        }
        if only_unexplored && !is_unexplored(&p) {
            return Outcome::AlreadyAnalyzed { completed_budget: self.searched_budget(pos, env) };
        }
        let mut target = None;
        if only_if_missing {
            let tgt = budget_floor.filter(|&b| b > 0).unwrap_or_else(|| self.first_size(pos, env));
            target = Some(tgt);
            if let Some(s) = self.searched_budget(pos, env)
                && s >= tgt
            {
                return Outcome::AlreadyAnalyzed { completed_budget: Some(s) };
            }
        }
        let completed_max = self.completed_max_budget(pos, env);
        if target.is_none() && completed_max.map(|c| c >= TOP_REQUEST_BUDGET).unwrap_or(false) {
            return Outcome::LadderExhausted;
        }
        let mut floor = next_rung(completed_max);
        let clamp = short_mate_clamp(&p);
        if let Some((cb, _)) = clamp
            && cb > completed_max.unwrap_or(0)
        {
            floor = cb;
        }
        floor = floor.max(budget_for(&p));
        if completed_max.is_none() && floor == FIRST_SEARCH_NODES {
            floor = self.first_size(pos, env);
            // Whoever picks 8M gets 8M, whatever the number of pieces
            // (jean_heibig, 31-Dec-2026).
            if let Some(b) = budget_floor.filter(|&b| b < floor && crate::budget::request_sizes().contains(&b)) {
                floor = b;
            }
        }
        if let Some(b) = budget_floor.filter(|&b| b > 0) {
            floor = floor.max(b);
        }
        if let Some(tgt) = target {
            floor = floor.min(tgt);
        }
        let generation = p.visits;
        let Some(existing) = self.slot(pos, generation).map(|t| t.id) else {
            let id = self.new_task_on_slot(pos, generation, floor, now);
            self.update_task(id, |t| {
                t.source = Source::User;
                t.requested_by = user.to_string();
                t.route = route.to_string();
                t.requested_at = Some(now);
                t.background = background;
                t.multipv = multipv_for(generation, Some(floor), false, clamp);
            });
            self.apply_lifo(id, user);
            return Outcome::Queued;
        };
        let t = self.tasks[&existing].clone();
        if t.state == TState::Cancelled || t.is_absorbed() {
            self.revive_withdrawn(
                existing,
                floor,
                multipv_for(generation, Some(floor), false, clamp),
                user,
                route,
                Source::User,
                background,
                now,
            );
            self.apply_lifo(existing, user);
            return Outcome::Queued;
        }
        match t.state {
            TState::Pending => {
                let adopted = !user.is_empty() && t.requested_by.is_empty() && t.source == Source::User;
                let promoted = t.source != Source::User;
                // Theirs before this call, or theirs now by adoption; never
                // when server work was just promoted, nor when the caller
                // only joins someone else's request.
                let own = to_front && !user.is_empty() && !promoted && (t.asked_by(user) || adopted);
                self.update_task(existing, |t| {
                    t.budget = t.budget.max(floor);
                    t.background = merged_background(t.background, background, promoted);
                    t.source = Source::User;
                    if !user.is_empty() && t.requested_by.is_empty() {
                        t.requested_by = user.to_string();
                    }
                    if !route.is_empty() && t.route.is_empty() {
                        t.route = route.to_string();
                    }
                    if promoted || adopted {
                        t.requested_at = Some(now);
                    }
                });
                self.add_requester(existing, user, now, env);
                if promoted {
                    // Server work the caller just bought is a new request of
                    // theirs: newest first puts it at the front (Q-6.18).
                    self.apply_lifo(existing, user);
                    return Outcome::Queued;
                }
                let moved = own && self.rerequest_to_front(existing, user);
                Outcome::AlreadyQueued { adopted, moved }
            }
            TState::Leased => {
                if t.budget < floor {
                    let follow = self
                        .idx
                        .by_pos
                        .get(&pos)
                        .into_iter()
                        .flatten()
                        .map(|id| &self.tasks[id])
                        .filter(|f| f.state == TState::Pending && f.generation > t.generation)
                        .min_by_key(|f| (f.generation, f.id))
                        .map(|f| f.id);
                    match follow {
                        None => {
                            let mut g = (generation + 1).max(t.generation + 1);
                            while self.slot(pos, g).is_some() {
                                g += 1;
                            }
                            let id = self.new_task_on_slot(pos, g, floor, now);
                            self.update_task(id, |n| {
                                n.source = Source::User;
                                n.requested_by = user.to_string();
                                n.route = route.to_string();
                                n.requested_at = Some(now);
                                n.background = background;
                                n.multipv = multipv_for(g, Some(floor), false, clamp);
                            });
                            self.apply_lifo(id, user);
                        }
                        Some(fid) => {
                            self.update_task(fid, |f| {
                                f.budget = f.budget.max(floor);
                                let fresh = f.source != Source::User;
                                f.background = merged_background(f.background, background, fresh);
                                if fresh || (!user.is_empty() && f.requested_by.is_empty()) {
                                    f.requested_at = Some(now);
                                }
                                f.source = Source::User;
                                if !user.is_empty() && f.requested_by.is_empty() {
                                    f.requested_by = user.to_string();
                                }
                                if !route.is_empty() && f.route.is_empty() {
                                    f.route = route.to_string();
                                }
                            });
                            // v2: somebody else's follow-up is joined like
                            // any waiting request (OQ-35: v1 forgot the
                            // second person; Eclipsia, 23-Dec-2026).
                            self.add_requester(fid, user, now, env);
                        }
                    }
                    return Outcome::Queued;
                }
                let fresh = t.source != Source::User;
                let bg = merged_background(t.background, background, fresh);
                if bg != t.background || fresh {
                    self.update_task(existing, |t| {
                        t.background = bg;
                        if fresh {
                            t.source = Source::User;
                            t.requested_at = Some(now);
                        }
                    });
                }
                self.add_requester(existing, user, now, env);
                Outcome::AlreadyQueued { adopted: false, moved: false }
            }
            // Q-6.12: delivered, not applied yet.
            _ => Outcome::AlreadyQueued { adopted: false, moved: false },
        }
    }

    /// Nodes of the search an "improve distance" request buys, which the button
    /// says: the next rung, and at least what the position's visits ask for.
    pub fn improve_budget(&self, pos: u64, env: &dyn QueueEnv) -> u64 {
        next_rung(self.completed_max_budget(pos, env)).max(budget_for(&env.pos(pos)))
    }

    /// The "improve distance" request on a measured or unmeasured win
    /// ([`PosInfo::improvable`](crate::env::PosInfo::improvable)): one USER search at
    /// the next rung (or the asked one), marked `improve`.  No ladder
    /// exhaustion and no walk: the user asks for this position's line.
    fn request_improve(&mut self, r: &RequestReq, now: Ms, env: &dyn QueueEnv) -> Outcome {
        let pos = r.pos;
        let p = env.pos(pos);
        let mut floor = self.improve_budget(pos, env);
        if let Some(b) = r.budget_floor.filter(|&b| b > 0) {
            floor = floor.max(b);
        }
        if r.only_if_missing {
            // As for an open position: the target, not the next rung.
            floor = floor.min(r.budget_floor.unwrap_or(REQUEST_BUDGET_LADDER[0]));
        }
        let generation = p.visits;
        let user = r.account.clone();
        let Some(existing) = self.slot(pos, generation).map(|t| t.id) else {
            let id = self.new_task_on_slot(pos, generation, floor, now);
            self.update_task(id, |t| {
                t.source = Source::User;
                t.requested_by = user.clone();
                t.route = r.route.clone();
                t.requested_at = Some(now);
                t.background = r.background;
                t.multipv = multipv_for(generation, Some(floor), false, None);
                t.improve = true;
            });
            self.apply_lifo(id, &user);
            return Outcome::Queued;
        };
        let t = self.tasks[&existing].clone();
        if t.state == TState::Cancelled || t.is_absorbed() {
            self.revive_withdrawn(
                existing,
                floor,
                multipv_for(generation, Some(floor), false, None),
                &user,
                &r.route,
                Source::User,
                r.background,
                now,
            );
            self.update_task(existing, |t| t.improve = true);
            self.apply_lifo(existing, &user);
            return Outcome::Queued;
        }
        let mut moved = false;
        if t.state == TState::Pending {
            let own = t.source == Source::User && t.asked_by(&user);
            self.update_task(existing, |t| {
                t.budget = t.budget.max(floor);
                t.source = Source::User;
                t.improve = true;
                if t.requested_by.is_empty() {
                    t.requested_by = user.clone();
                }
            });
            self.add_requester(existing, &user, now, env);
            moved = own && self.rerequest_to_front(existing, &user);
        }
        Outcome::AlreadyQueued { adopted: false, moved }
    }

    /// `request_analysis` (Q-6.22): the breadth swap (Q-7.6 -> Q-7.5) and
    /// the subtree request (Q-7.10) are in `frontier`.  Nothing here writes
    /// before a walk, so `NeedsExpansion` leaves the queue untouched.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_analysis(
        &mut self,
        pos: u64,
        user: &str,
        route: &str,
        budget_floor: Option<u64>,
        only_if_missing: bool,
        one_search: bool,
        only_unexplored: bool,
        background: bool,
        now: Ms,
        env: &dyn QueueEnv,
    ) -> Outcome {
        if budget_floor == Some(SUBTREE_REQUEST_NODES) {
            if only_if_missing || one_search || only_unexplored {
                return Outcome::Refused;
            }
            return self.request_subtree(pos, user, route, background, now, env);
        }
        let mut swapped = false;
        if budget_floor.is_none() && !only_if_missing && !one_search && !only_unexplored && self.breadth_swap_eligible(pos, env) {
            swapped = true;
            match self.descend_frontier(pos, user, route, background, now, env) {
                o @ Outcome::NeedsExpansion(_) => return o,
                Outcome::Walked { expanded: true, detail } => {
                    let mut payload = Map::new();
                    payload.insert("key".into(), json!(pos));
                    payload.insert("outcome".into(), json!("expanded"));
                    for (k, v) in &detail {
                        if v.is_i64() || v.is_u64() || v.is_string() {
                            payload.insert(k.clone(), v.clone());
                        }
                    }
                    self.event("BREADTH_SWAP", Value::Object(payload));
                    return Outcome::Walked { expanded: true, detail };
                }
                // Saturated: the classic ladder (the walk's detail is dropped, as in v1).
                _ => {}
            }
        }
        let o = self.request_rung_at(pos, user, route, budget_floor, only_if_missing, only_unexplored, background, true, now, env);
        if o != Outcome::LadderExhausted {
            return o;
        }
        if swapped {
            return Outcome::Walked { expanded: false, detail: Map::new() };
        }
        if one_search {
            return Outcome::LadderSpent;
        }
        self.request_subtree(pos, user, route, background, now, env)
    }

    // ------------------------------------------------------------ the door (Q-6.24..Q-6.27, Q-5.10)

    /// Q-5.10 `_account_queue_full`, against the account's own cap
    /// ([`QueueEnv::request_queue_cap`]: `REQUEST_QUEUE_MAX`, or
    /// `TRUSTED_REQUEST_QUEUE_MAX` for a trusted account).
    pub fn account_queue_full(&self, account: &str, env: &dyn QueueEnv) -> bool {
        let n = self
            .idx
            .user_by_author
            .get(account)
            .into_iter()
            .flatten()
            .filter(|id| {
                let t = &self.tasks[id];
                t.state == TState::Pending && env.serves_task(t)
            })
            .count();
        n >= env.request_queue_cap(account)
    }

    /// Q-5.11: the receipt, at most one per account and minute.  `cap` is
    /// the cap the account hit (its own, `QueueEnv::request_queue_cap`).
    pub(crate) fn lane_cap_receipt(&mut self, account: &str, cap: usize, now: Ms) {
        let key = format!("lane_cap:{account}");
        if self.receipts.get(&key).map(|at| at >= now - LANE_CAP_RECEIPT_WINDOW).unwrap_or(false) {
            return;
        }
        self.receipts.put(key.clone(), now);
        self.tx.receipts.insert(key);
        let shown = if account.is_empty() { "(anonymous)" } else { account };
        self.event("LANE_CAP_HIT", json!({"account": shown, "waiting": cap}));
    }

    /// One hour of `RequestLog(ip, position)` (Q-6.25), kept in receipts
    /// (which drop it once it is too old to count).
    fn recent_request(&self, ip: &str, pos: u64, now: Ms) -> bool {
        self.receipts.get(&format!("req:{ip}:{pos}")).map(|at| at >= now - HOUR).unwrap_or(false)
    }

    pub(crate) fn log_request(&mut self, ip: &str, pos: u64, now: Ms) {
        let key = format!("req:{ip}:{pos}");
        self.receipts.put(key.clone(), now);
        self.tx.receipts.insert(key);
    }

    /// `_api_moves_outcome`'s write: `UPDATE ... SET route = %s WHERE pk = %s
    /// AND route = ''` on a live request.
    pub(crate) fn label_route(&mut self, id: u64, route: &str) -> &'static str {
        let Some(t) = self.tasks.get(&id) else { return "not-live" };
        if !matches!(t.state, TState::Pending | TState::Leased) {
            return "not-live";
        }
        if !t.route.is_empty() || route.is_empty() {
            return "kept";
        }
        let route = route.to_string();
        self.update_task(id, |t| t.route = route);
        "labelled"
    }

    fn live_user_task_on(&self, pos: u64) -> bool {
        self.live_tasks_of(pos).iter().any(|t| t.source == Source::User)
    }

    /// `views._queue_request` + the `then_verify` stamp of Q-6.27.  `Err`
    /// carries the positions a walk needs expanded first (`frontier`); the
    /// queue is then unchanged.
    pub(crate) fn queue_request(&mut self, r: &RequestReq, env: &dyn QueueEnv) -> Result<RequestOut, Vec<u64>> {
        let now = r.now;
        let mut detail = Map::new();
        let p = env.pos(r.pos);
        // Q-6.24, and on a win that `improve` may search (cz_eclipsia,
        // 24-Dec-2026): both together search a won position only once.
        let improve = r.improve && !r.account.is_empty() && p.improvable();
        if r.only_if_missing && (p.status == Status::Unknown || improve) {
            let want = r.budget_floor.unwrap_or_else(|| if improve { REQUEST_BUDGET_LADDER[0] } else { self.first_size(r.pos, env) });
            if let Some(s) = self.searched_budget(r.pos, env).filter(|&s| s >= want) {
                detail.insert("completed_budget".into(), json!(s));
                self.task_fields(r, &mut detail);
                return Ok(RequestOut { status: "already-analyzed".into(), detail });
            }
        }
        // Q-6.25
        let recent = self.recent_request(&r.ip, r.pos, now);
        if recent && r.budget_floor.is_none() {
            let mut active = self.live_user_task_on(r.pos);
            if !active && ladder_exhausted(p.status == Status::Unknown, self.completed_max_budget(r.pos, env)) {
                active = env.children(r.pos).iter().any(|(_, c)| self.live_user_task_on(*c));
            }
            if active {
                if !r.background {
                    let ids: Vec<u64> =
                        self.live_tasks_of(r.pos).iter().filter(|t| t.source == Source::User && t.background).map(|t| t.id).collect();
                    for id in ids {
                        self.update_task(id, |t| t.background = false);
                    }
                }
                // Asked again from the same address within the hour: the
                // account's own waiting request still goes to the front.
                let own: Option<u64> = if r.account.is_empty() {
                    None
                } else {
                    self.live_tasks_of(r.pos)
                        .iter()
                        .find(|t| t.state == TState::Pending && t.source == Source::User && t.asked_by(&r.account))
                        .map(|t| t.id)
                };
                if let Some(id) = own
                    && self.rerequest_to_front(id, &r.account)
                {
                    return Ok(self.with_then_verify(r, "moved-to-front", detail));
                }
                // Why it stays (math_god, 29-Dec-2026): a script asks at the
                // low level, and there it can be first already.
                if let Some(id) = own {
                    let why = if self.tasks[&id].background {
                        "it is already the first of your low-priority requests, which wait behind your normal ones; send priority=normal to put it in front of all of them"
                    } else {
                        "it is already the first of your waiting requests"
                    };
                    detail.insert("reason".into(), json!(why));
                }
                return Ok(self.with_then_verify(r, "already-requested", detail));
            }
        }
        // Q-5.10 / Q-5.11
        if self.account_queue_full(&r.account, env) {
            self.lane_cap_receipt(&r.account, env.request_queue_cap(&r.account), now);
            detail.insert("retry_after".into(), json!(QUEUE_FULL_RETRY_AFTER_SECONDS));
            self.task_fields(r, &mut detail);
            return Ok(RequestOut { status: "queue-full-account".into(), detail });
        }
        // The "improve distance" request (owner, 1-Dec-2026): a user's search
        // of a measured win, marked so the lease keeps serving it and the
        // landing lets a shorter proven line replace the distance.  Also on
        // an unmeasured win (Eclipsia, 3-Dec-2026), where a proven line gives
        // it a distance; one search at the next rung, even past the ladder's
        // top, where a plain request only walks below.  The writer sets
        // `improve` only when its switch is on.
        if improve {
            let o = self.request_improve(r, now, env);
            return Ok(self.with_then_verify(r, o.status(), detail));
        }
        let o = self.request_analysis(
            r.pos,
            &r.account,
            &r.route,
            r.budget_floor,
            r.only_if_missing,
            r.one_search,
            r.only_unexplored,
            r.background,
            now,
            env,
        );
        match &o {
            Outcome::NeedsExpansion(positions) => {
                debug_assert!(self.tx.tasks.is_empty() && self.tx.events.is_empty(), "a walk asked for expansion after a write");
                return Err(positions.clone());
            }
            Outcome::AlreadyQueued { adopted: true, .. } => {
                detail.insert("adopted".into(), json!(true));
            }
            Outcome::AlreadyAnalyzed { completed_budget } => {
                detail.insert("completed_budget".into(), json!(completed_budget));
            }
            // The walks' counters (`RequestOutcome.detail`, merged by the view).
            Outcome::Walked { detail: d, .. } => {
                for (k, v) in d {
                    detail.insert(k.clone(), v.clone());
                }
            }
            Outcome::Refused => {
                detail.insert(
                    "reason".into(),
                    json!(
                        "the subtree request buys searches below the position; only_if_missing and one_search ask about the position itself"
                    ),
                );
            }
            _ => {}
        }
        // 'saturated' bought nothing but walked: one click, one receipt.
        if matches!(o, Outcome::Queued | Outcome::AlreadyQueued { .. } | Outcome::Walked { .. }) {
            self.log_request(&r.ip, r.pos, now);
        }
        // `ahead` (Q-5.8, `with_place`) is display only and v1 computes it
        // after the commit: the HTTP layer asks `user_queue_ahead` on a read
        // copy of the queue, so a deep queue never costs the writer.
        Ok(self.with_then_verify(r, o.status(), detail))
    }

    fn with_then_verify(&mut self, r: &RequestReq, status: &str, mut detail: Map<String, Value>) -> RequestOut {
        if r.then_verify && matches!(status, "queued" | "already-queued" | "moved-to-front" | "already-requested") {
            let ids: Vec<u64> = self.live_tasks_of(r.pos).iter().filter(|t| t.source == Source::User).map(|t| t.id).collect();
            let mut any = false;
            for id in ids {
                self.update_task(id, |t| t.then_verify = true);
                any = true;
            }
            if any {
                detail.insert("then_verify".into(), json!(true));
            }
        }
        self.task_fields(r, &mut detail);
        RequestOut { status: status.to_string(), detail }
    }

    /// The task fields of the API answer (api-contract 4.1): the live task of
    /// the position (lowest id), its budget, `waiting`/`searching`,
    /// `low`/`normal` and whether the caller backs it; all null without one.
    fn task_fields(&self, r: &RequestReq, detail: &mut Map<String, Value>) {
        let live = self.live_tasks_of(r.pos).first().map(|t| (*t).clone());
        match live {
            Some(t) => {
                detail.insert("task".into(), json!(t.id));
                detail.insert("budget_nodes".into(), json!(t.budget));
                detail.insert("task_state".into(), json!(if t.state == TState::Leased { "searching" } else { "waiting" }));
                detail.insert("priority".into(), json!(if t.background { "low" } else { "normal" }));
                detail.insert("backed".into(), json!(!r.account.is_empty() && t.also.contains(&r.account)));
            }
            None => {
                for k in ["task", "budget_nodes", "task_state", "priority"] {
                    detail.insert(k.into(), Value::Null);
                }
                detail.insert("backed".into(), json!(false));
            }
        }
    }

    // ------------------------------------------------------------ place in the queue (Q-5.8)

    /// `queue_ahead_pair(task)`: PENDING USER rows (on open positions) served
    /// before `id`, and how many of them are of the same account.  `None`
    /// when the task is not a PENDING USER row.
    pub fn queue_ahead(&self, id: u64, now: Ms, env: &dyn QueueEnv) -> Option<(usize, usize)> {
        let t = self.tasks.get(&id)?;
        if t.state != TState::Pending || t.source != Source::User || !env.serves_task(t) {
            return None;
        }
        let ctx = crate::lease::ServeCtx {
            user: String::new(),
            serve_order: ServeOrder::Queue,
            mine_before_shared: false,
            serve_first: Vec::new(),
            personal: false,
            personal_for: Vec::new(),
            campaign: None,
            house: false,
            house_first: false,
            share_house: false,
        };
        // With this neutral worker every USER row comes before AUTO/FILL.
        let mut order = self.merge(&ctx, now, env);
        let mine = t.effective_account();
        let mut ahead = 0;
        let mut same = 0;
        while let Some(rid) = order.pop() {
            if rid == id {
                return Some((ahead, same));
            }
            let r = &self.tasks[&rid];
            if r.source != Source::User {
                return None;
            }
            ahead += 1;
            if r.effective_account() == mine {
                same += 1;
            }
        }
        None
    }

    /// `_user_queue_ahead(pos)`: the place of the lowest-id PENDING USER task.
    pub fn user_queue_ahead(&self, pos: u64, now: Ms, env: &dyn QueueEnv) -> Option<usize> {
        let id = self.live_tasks_of(pos).iter().filter(|t| t.state == TState::Pending && t.source == Source::User).map(|t| t.id).min()?;
        self.queue_ahead(id, now, env).map(|(a, _)| a)
    }

    // ------------------------------------------------------------ bulk children (Q-8.18..Q-8.20)

    /// `enqueue_unexplored_children(pos, cap, source, requested_by, route,
    /// children)`; `children` defaults to `unexplored_children(pos)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enqueue_unexplored_children(
        &mut self,
        pos: u64,
        cap: usize,
        source: Source,
        user: &str,
        route: &str,
        children: Option<Vec<u64>>,
        now: Ms,
        env: &dyn QueueEnv,
    ) -> usize {
        let edges = env.children(pos);
        let kids: Vec<u64> = children.unwrap_or_else(|| unexplored_children(env, pos).into_iter().map(|(_, c)| c).collect());
        // With two edges to one child the last one read wins (v1 dict).
        let mut move_of: BTreeMap<u64, String> = BTreeMap::new();
        for (m, c) in &edges {
            move_of.insert(*c, m.clone());
        }
        let mut queued = 0;
        for child in kids {
            if queued >= cap {
                break;
            }
            let cp = env.pos(child);
            let clamp = short_mate_clamp(&cp);
            let mut budget = if clamp.is_none() { REQUEST_BUDGET_LADDER[0].max(budget_for(&cp)) } else { budget_for(&cp) };
            if source != Source::User {
                budget = self.server_budget(child, budget, clamp, &cp, env);
            } else if cp.visits == 0 && budget == FIRST_SEARCH_NODES {
                budget = self.first_size(child, env);
            }
            let multipv = multipv_for(cp.visits, Some(budget), false, clamp);
            let child_route = match move_of.get(&child) {
                Some(m) if !route.is_empty() => format!("{route},{m}"),
                _ => String::new(),
            };
            let live = self.live_tasks_of(child).first().map(|t| t.id);
            if let Some(vivo) = live {
                // The account's own waiting request, asked for again by the
                // click: to the front of its queue, as from the request
                // button (`rerequest_to_front`).
                let own = source == Source::User && {
                    let v = &self.tasks[&vivo];
                    v.state == TState::Pending && v.source == Source::User && !user.is_empty() && v.asked_by(user)
                };
                let backed = self.add_requester(vivo, user, now, env);
                let v = &self.tasks[&vivo];
                if v.state == TState::Pending && v.source != source {
                    let cr = child_route.clone();
                    self.update_task(vivo, |v| {
                        v.source = source;
                        if !cr.is_empty() && v.route.is_empty() {
                            v.route = cr;
                        }
                        if source == Source::User {
                            v.requested_at = Some(now);
                        }
                    });
                    // Server work bought by the click is a new request of
                    // the account: newest first puts it at the front.
                    if source == Source::User {
                        self.apply_lifo(vivo, user);
                    }
                    queued += 1;
                } else if backed {
                    queued += 1;
                } else if own {
                    self.rerequest_to_front(vivo, user);
                }
                continue;
            }
            match self.slot(child, cp.visits).map(|t| (t.id, t.state)) {
                None => {
                    let id = self.new_task_on_slot(child, cp.visits, budget, now);
                    self.update_task(id, |t| {
                        t.multipv = multipv;
                        t.source = source;
                        t.requested_by = user.to_string();
                        t.route = child_route.clone();
                        t.requested_at = if source == Source::User { Some(now) } else { None };
                    });
                    // Q-6.18 as for a single request: an account that wants
                    // its queue newest first gets the click's replies first.
                    if source == Source::User {
                        self.apply_lifo(id, user);
                    }
                    queued += 1;
                }
                Some((id, TState::Cancelled)) => {
                    self.revive_withdrawn(id, budget, multipv, user, &child_route, source, false, now);
                    if source == Source::User {
                        self.apply_lifo(id, user);
                    }
                    queued += 1;
                }
                // An absorbed or delivered row on the slot: skipped (OQ-38, as in v1).
                Some(_) => {}
            }
        }
        queued
    }
}
