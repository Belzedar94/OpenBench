//! The lease (Q-2.1..Q-2.29): recycling, replay, restart relief, the machine
//! cap, the service order and the pass sequence.
//!
//! v1 computes the order with a window function in SQL, locks candidates in
//! chunks with `SKIP LOCKED` and reads the head of each account's queue as
//! an optimisation (Q-2.20, Q-2.21).  In the single writer the order is
//! computed in memory over the live rows and the lease is "the first eligible
//! row in the total order" (OQ-16): no row is locked and skipped, and a slot
//! cannot hold two leases from two concurrent calls.

use crate::backlog::{MAIN_LINES_ARM, RELINES_ARM};
use crate::budget::white_lines;
use crate::consts::*;
use crate::env::QueueEnv;
use crate::input::*;
use crate::model::*;
use crate::selector::Refill;
use crate::state::QueueState;
use av2_model::Status;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

/// What one worker sees of the preferences (Q-2.14).
#[derive(Clone, Debug)]
pub(crate) struct ServeCtx {
    pub user: String,
    pub serve_order: ServeOrder,
    /// `Pref::mine_before_shared`, only while the order is `Own`.
    pub mine_before_shared: bool,
    pub serve_first: Vec<String>,
    pub personal: bool,
    pub personal_for: Vec<String>,
    pub campaign: Option<u32>,
    /// One of `config.house_accounts`: only its own USER rows (Q-2.15).
    pub house: bool,
    /// `WorkerMode::House`: every AUTO/FILL row before every USER row, each
    /// group in the order a `Server` machine sees it.
    pub house_first: bool,
    /// The share list names [`HOUSE`]: the AUTO/FILL rows come after the
    /// requests the account puts first and before everyone else's.
    pub share_house: bool,
}

/// In a share list, the server's own work: what `anonymous` is for requests
/// without an account (jean_heibig, 1-Jan-2027).
const HOUSE: &str = "house";

impl ServeCtx {
    pub(crate) fn new(q: &QueueState, user: &str, machine: &str) -> ServeCtx {
        let pref = q.pref(user);
        let mut serve_order = if user.is_empty() { ServeOrder::Own } else { pref.serve_order };
        let base: String = machine_base(machine).chars().take(64).collect();
        let (mode, pick, own_list) = if user.is_empty() {
            (WorkerMode::Account, None, None)
        } else {
            match q.serving.get(&(user.to_string(), base)) {
                Some(s) => (s.mode, s.campaign, s.serve_for.clone()),
                None => (WorkerMode::Account, None, None),
            }
        };
        // The machine's own share list, else the account's.
        let share = own_list.unwrap_or_else(|| pref.serve_for.clone());
        let mut serve_first = if user.is_empty() || serve_order == ServeOrder::Queue { Vec::new() } else { share.clone() };
        let pick = if user.is_empty() { None } else { pick.or(pref.serve_campaign) };
        let campaign = pick.filter(|&c| c > 0).map(|c| c as u32);
        let mut personal_for = Vec::new();
        match mode {
            // House falls back to exactly the Server machine's order.
            WorkerMode::Server | WorkerMode::House => {
                serve_order = ServeOrder::Queue;
                serve_first.clear();
            }
            WorkerMode::Personal => personal_for = if user.is_empty() { Vec::new() } else { share },
            WorkerMode::Account => {}
        }
        let listed = if mode == WorkerMode::Personal { &personal_for } else { &serve_first };
        let share_house = listed.iter().any(|n| n.eq_ignore_ascii_case(HOUSE));
        ServeCtx {
            user: user.to_string(),
            serve_order,
            mine_before_shared: pref.mine_before_shared && serve_order == ServeOrder::Own,
            serve_first,
            personal: mode == WorkerMode::Personal,
            personal_for,
            campaign,
            house: q.config.house_accounts.iter().any(|h| h == user),
            house_first: mode == WorkerMode::House,
            share_house,
        }
    }

    /// The first order key: 1 for a USER row that comes after every AUTO/FILL
    /// row, all of them on a House machine, and those of accounts that are
    /// not in the share list when the list has the House.  Else 0 (no effect:
    /// every other worker's order is unchanged).
    fn tier(&self, t: &Task) -> i8 {
        let after = self.house_first || self.share_house && self.listed_band().is_some_and(|b| self.own_first(t) < b);
        (t.source == Source::User && after) as i8
    }

    /// `own_q`: authored (exact) or backed by this account.
    pub(crate) fn own(&self, t: &Task) -> bool {
        t.requested_by == self.user || (!self.user.is_empty() && t.also.contains(&self.user))
    }

    /// `requester_q(names)`.
    pub(crate) fn requester(t: &Task, names: &[String]) -> bool {
        for name in names {
            if name.to_lowercase() == "anonymous" {
                if t.requested_by.is_empty() {
                    return true;
                }
            } else if iequal(&t.requested_by, name) {
                return true;
            }
        }
        names
            .iter()
            .filter(|n| !n.is_empty() && n.to_lowercase() != "anonymous")
            .any(|n| t.also.iter().any(|b| !b.is_empty() && iequal(b, n)))
    }

    fn listed_band(&self) -> Option<i8> {
        match self.serve_order {
            ServeOrder::Others => Some(2),
            ServeOrder::Own => Some(1),
            ServeOrder::Queue => None,
        }
    }

    /// Q-2.16.1.
    pub(crate) fn own_first(&self, t: &Task) -> i8 {
        if t.source != Source::User {
            return 0;
        }
        if self.mine_before_shared && self.own(t) {
            return 2;
        }
        if !self.serve_first.is_empty()
            && let Some(b) = self.listed_band()
            && Self::requester(t, &self.serve_first)
        {
            return b;
        }
        if self.own(t) {
            return match self.serve_order {
                ServeOrder::Own => 1,
                ServeOrder::Queue => 0,
                ServeOrder::Others => -1,
            };
        }
        0
    }

    /// `own_first` of a plain USER row authored by `author` (no backers).
    pub(crate) fn own_first_of_author(&self, author: &str) -> i8 {
        if self.mine_before_shared && author == self.user {
            return 2;
        }
        if !self.serve_first.is_empty()
            && let Some(b) = self.listed_band()
        {
            let listed =
                self.serve_first.iter().any(|n| if n.to_lowercase() == "anonymous" { author.is_empty() } else { iequal(author, n) });
            if listed {
                return b;
            }
        }
        if author == self.user {
            return match self.serve_order {
                ServeOrder::Own => 1,
                ServeOrder::Queue => 0,
                ServeOrder::Others => -1,
            };
        }
        0
    }

    /// `first_band` of the personal filter / campaign band.
    fn first_band(&self, t: &Task) -> bool {
        t.source == Source::User && (!self.personal || self.own(t) || Self::requester(t, &self.personal_for))
    }
}

/// Sortable image of an f64 (`-0.0` and `0.0` equal, as SQL compares them).
fn f64_key(x: f64) -> i64 {
    let x = x + 0.0;
    let b = x.to_bits() as i64;
    b ^ ((((b >> 63) as u64) >> 1) as i64)
}

/// The lease order keys of Q-2.16, ascending, behind the House tier
/// (`ServeCtx::tier`, 0 for every worker that is not a House machine).
type OrderKey = (i8, i8, i8, i8, i8, u64, i64, u32, i64, u64);

impl QueueState {
    /// Q-2.3 / Q-2.31: capacity touch.
    pub(crate) fn touch_worker(&mut self, now: Ms, account: &str, machine: &str, tel: &Telemetry) {
        let p = self.ping_mut(machine, account);
        p.threads = tel.threads.min(MAX_REPORTED_THREADS);
        p.hash_mb = tel.hash_mb;
        p.os = tel.os.chars().take(64).collect();
        p.last_seen = now;
        if let Some(b) = tel.worker_build.filter(|&b| (1..=MAX_WORKER_BUILD).contains(&b)) {
            p.worker_build = Some(b);
        }
    }

    /// Q-2.5 (and Q-2.6 under D8): requeue every lease silent for more than
    /// `LEASE_MINUTES` (strict `<`).  Returns the requeued ids.
    pub(crate) fn recycle_silent_leases(&mut self, now: Ms) -> Vec<u64> {
        let stale = now - LEASE_MINUTES;
        let ids: Vec<u64> = self
            .idx
            .leased
            .iter()
            .copied()
            .filter(|id| {
                let t = &self.tasks[id];
                t.leased_at.map(|l| l < stale).unwrap_or(true) && t.heartbeat_at.map(|h| h < stale).unwrap_or(true)
            })
            .collect();
        for &id in &ids {
            self.update_task(id, |t| t.requeue());
        }
        ids
    }

    /// Q-2.8 `_absorb_requeued`: every PENDING row that once had a lease and
    /// sits on a closed position is absorbed (global, OQ-18 kept as in v1).
    pub(crate) fn absorb_requeued(&mut self, now: Ms, env: &dyn QueueEnv) -> usize {
        let ids: Vec<u64> = self
            .idx
            .requeued
            .iter()
            .copied()
            .filter(|id| {
                let t = &self.tasks[id];
                !env.serves_task(t)
            })
            .collect();
        self.absorb(&ids, now)
    }

    /// Q-2.9: the live leases of exactly this slot, oldest first: one, or
    /// the rest of a batch.
    fn active_same_machine(&self, machine: &str, now: Ms) -> Vec<u64> {
        let stale = now - LEASE_MINUTES;
        let mut live: Vec<&Task> = self
            .idx
            .leased
            .iter()
            .map(|id| &self.tasks[id])
            .filter(|t| t.machine == machine)
            .filter(|t| match t.heartbeat_at {
                Some(h) => h >= stale,
                None => t.leased_at.map(|l| l >= stale).unwrap_or(false),
            })
            .collect();
        live.sort_by_key(|t| (t.leased_at, t.id));
        live.iter().map(|t| t.id).collect()
    }

    /// The searches a slot still holds of one lease, in the order it does
    /// them.
    pub(crate) fn batch_of(&self, machine: &str, token: &str) -> Vec<u64> {
        let mut rows: Vec<&Task> =
            self.idx.leased.iter().map(|id| &self.tasks[id]).filter(|t| t.machine == machine && t.token == token).collect();
        rows.sort_by_key(|t| (t.leased_at, t.id));
        rows.iter().map(|t| t.id).collect()
    }

    /// Q-2.13 `_machine_at_lease_cap`: slots with a lease, a batch counts
    /// as one.
    pub(crate) fn machine_at_lease_cap(&self, machine: &str) -> bool {
        let base = machine_base(machine);
        if base.is_empty() {
            return false;
        }
        let prefix = format!("{base}#");
        let slots: BTreeSet<&str> =
            self.idx.leased.iter().map(|id| self.tasks[id].machine.as_str()).filter(|m| *m == base || m.starts_with(&prefix)).collect();
        slots.len() >= LEASES_PER_MACHINE
    }

    /// Q-2.24 `deep_lease_cap` and `_deep_capped_requesters`.
    pub fn deep_capped_requesters(&self, now: Ms) -> BTreeSet<String> {
        let live = self.pings.values().filter(|p| p.last_seen >= now - LIVE_WINDOW).count();
        let cap = DEEP_LEASES_FLOOR.max(live / DEEP_LEASES_POOL_SHARE);
        let mut held: BTreeMap<&str, usize> = BTreeMap::new();
        for id in &self.idx.leased {
            let t = &self.tasks[id];
            if t.source == Source::User && t.budget >= DEEP_TASK_NODES {
                *held.entry(t.requested_by.as_str()).or_default() += 1;
            }
        }
        held.into_iter().filter(|(_, n)| *n >= cap).map(|(a, _)| a.to_string()).collect()
    }

    /// Q-2.19 `served_rank`: account -> rank (0 = no stamp in the window).
    pub(crate) fn served_ranks(&self, now: Ms) -> BTreeMap<String, u32> {
        let cutoff = now - SERVED_WINDOW;
        let mut last: BTreeMap<&str, Ms> = BTreeMap::new();
        // The newest first: one stamp of each account is enough.
        for &(at, id) in self.idx.served.range((cutoff, 0)..).rev() {
            if last.len() == self.idx.user_by_eff.len() {
                break;
            }
            let t = &self.tasks[&id];
            if t.source != Source::User {
                continue;
            }
            let ok = t.state == TState::Leased || (t.state == TState::Completed && t.completed.map(|c| c >= cutoff).unwrap_or(false));
            if !ok {
                continue;
            }
            let acct = t.effective_account();
            if last.contains_key(acct) || !self.idx.user_by_eff.contains_key(acct) || self.on_own_machine(acct, t) {
                continue;
            }
            last.insert(acct, at);
        }
        let stamps: BTreeSet<Ms> = last.values().copied().collect();
        let rank: BTreeMap<Ms, u32> = stamps.iter().enumerate().map(|(i, s)| (*s, i as u32 + 1)).collect();
        last.into_iter().map(|(a, s)| (a.to_string(), rank[&s])).collect()
    }

    /// Does (or did) `account` run `t` on a machine of its own?  Such a
    /// search takes nothing from the others, so it does not count in the
    /// turns that the account gets on their machines (cz_eclipsia,
    /// 29-Dec-2026: with one search on each of many small workers the account
    /// got almost none).  Two accounts may use one machine name: a search
    /// whose holder is not certain counts.
    fn on_own_machine(&self, account: &str, t: &Task) -> bool {
        match t.state {
            TState::Leased => self.lease_account(t) == Some(account),
            TState::Completed => !account.is_empty() && t.delivered_by == account,
            _ => false,
        }
    }

    /// Whether a row passes this worker's row filter (house, personal,
    /// SERVEABLE), Q-2.15.
    fn passes(&self, ctx: &ServeCtx, t: &Task, env: &dyn QueueEnv) -> bool {
        if ctx.house && t.source == Source::User && t.requested_by != ctx.user {
            return false;
        }
        if ctx.personal {
            let in_campaign = ctx.campaign.map(|c| env.campaign(t.pos) == c).unwrap_or(false);
            let house = ctx.share_house && t.source != Source::User;
            if !(ctx.first_band(t) || in_campaign || house) {
                return false;
            }
        }
        env.serves_task(t)
    }

    /// `(n, i)` of every account with waiting requests whose connection other
    /// such accounts use too, and the served rank of that connection.  The
    /// `n` accounts take turns: `i` = 0 for the one served longest ago.  To
    /// the rest of the queue they are one account, served when any of them was.
    fn shared_parts(&self, ranks: &BTreeMap<String, u32>) -> BTreeMap<&str, ((u64, u64), u32)> {
        let mut of: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
        for (account, &c) in self.connections.iter() {
            if self.user_pending_of(account) > 0 {
                of.entry(c).or_default().push(account);
            }
        }
        let rank = |a: &str| ranks.get(a).copied().unwrap_or(0);
        let mut parts = BTreeMap::new();
        for v in of.values_mut().filter(|v| v.len() > 1) {
            v.sort_by_key(|a| rank(a));
            let (n, last) = (v.len() as u64, rank(v[v.len() - 1]));
            parts.extend(v.iter().enumerate().map(|(i, a)| (*a, ((n, i as u64), last))));
        }
        parts
    }

    /// The ordered PENDING candidates of Q-2.15/Q-2.16 for this worker.
    pub(crate) fn lease_order(&self, ctx: &ServeCtx, now: Ms, env: &dyn QueueEnv) -> Vec<(OrderKey, u64)> {
        let starved = now - STARVED_AFTER;
        let ranks = self.served_ranks(now);
        let mut out: Vec<(OrderKey, u64)> = Vec::with_capacity(self.idx.charged.len());
        let band = |t: &Task| -> i8 {
            match ctx.campaign {
                None => 0,
                Some(c) => {
                    if ctx.first_band(t) {
                        2
                    } else if env.campaign(t.pos) == c {
                        1
                    } else {
                        0
                    }
                }
            }
        };
        let parts = self.shared_parts(&ranks);
        for (acct, rows) in &self.idx.user_by_eff {
            let served = ranks.get(acct.as_str()).copied().unwrap_or(0);
            let (part, served) = parts.get(acct.as_str()).copied().unwrap_or(((1, 0), served));
            let mut cum: u64 = 0;
            for &(_, _, _, id) in rows {
                let t = &self.tasks[&id];
                if !self.passes(ctx, t, env) {
                    continue;
                }
                let ahead = lane_ahead(cum, part);
                if !self.on_own_machine(acct, t) {
                    cum = cum.saturating_add(t.budget);
                }
                if t.state != TState::Pending {
                    continue;
                }
                let named = !t.requested_by.is_empty() || t.created < starved;
                let key: OrderKey = (
                    ctx.tier(t),
                    -band(t),
                    -(Source::User.rank() as i8),
                    -ctx.own_first(t),
                    -(named as i8),
                    ahead,
                    -(t.backers() as i64),
                    served,
                    f64_key(-0.0),
                    t.id,
                );
                out.push((key, id));
            }
        }
        for &id in &self.idx.other_charged {
            let t = &self.tasks[&id];
            if t.state != TState::Pending || !self.passes(ctx, t, env) {
                continue;
            }
            let key: OrderKey =
                (ctx.tier(t), -band(t), -(t.source.rank() as i8), 0, 0, 0, 0, 0, f64_key(-self.queue_rank(t.pos, env)), t.id);
            out.push((key, id));
        }
        out
    }

    /// The same order as `lease_order`, produced lazily (the lease usually
    /// needs only its first rows).
    ///
    /// Inside one fair-share partition `lane_ahead` strictly grows along the
    /// window order (budgets are positive), so among the partition's rows
    /// that share the keys before it (band, source, own first, named) the
    /// lease order IS the window order, and the keys after it (backers,
    /// served rank, id) never decide.  So each partition is walked once, in
    /// window order, and only the head of each of its *classes* (own first,
    /// named) is in the heap.  The classes present are known up front from
    /// the plain-row count and the short list of irregular rows (backed, lane
    /// or anonymous), so no walk goes further than the rows it hands out.
    /// AUTO/FILL rows, and workers with a personal filter or a campaign band,
    /// go through the full computation.  A House machine (no campaign) puts
    /// every AUTO/FILL row ahead of every USER row (`ServeCtx::tier`), so its
    /// partitions are not even opened (nor the served ranks read) until the
    /// AUTO/FILL rows run out: a lease that takes one of those costs only
    /// the short `other_charged` scan.  `lazy_order_equals_full_order`
    /// (tests/properties.rs) checks the equivalence.
    pub(crate) fn merge<'a>(&'a self, ctx: &'a ServeCtx, now: Ms, env: &'a dyn QueueEnv) -> Merge<'a> {
        let mut m =
            Merge { q: self, ctx, env, now, starved: now - STARVED_AFTER, heap: BinaryHeap::new(), walkers: Vec::new(), deferred: false };
        if ctx.personal || ctx.campaign.is_some() {
            m.heap.extend(self.lease_order(ctx, now, env).into_iter().map(|(k, id)| Reverse((k, id, usize::MAX, (0, 0)))));
            return m;
        }
        if ctx.house_first {
            m.deferred = true;
        } else {
            m.open_partitions();
        }
        for &id in &self.idx.other_charged {
            let t = &self.tasks[&id];
            if t.state != TState::Pending || !self.passes(ctx, t, env) {
                continue;
            }
            let key: OrderKey = (0, 0, -(t.source.rank() as i8), 0, 0, 0, 0, 0, f64_key(-self.queue_rank(t.pos, env)), t.id);
            m.heap.push(Reverse((key, id, usize::MAX, (0, 0))));
        }
        m
    }

    /// Both orders, for the equivalence test.
    #[doc(hidden)]
    pub fn orders_for_test(&self, account: &str, machine: &str, now: Ms, env: &dyn QueueEnv) -> (Vec<u64>, Vec<u64>) {
        let ctx = ServeCtx::new(self, account, machine);
        let mut full = self.lease_order(&ctx, now, env);
        full.sort_unstable();
        let mut lazy = Vec::new();
        let mut m = self.merge(&ctx, now, env);
        while let Some(id) = m.pop() {
            lazy.push(id);
        }
        (full.into_iter().map(|x| x.1).collect(), lazy)
    }

    /// Q-2.22: a follow-up (a generation past the position's `visits`) waits
    /// for the search before it.  One that was withdrawn or absorbed brings
    /// no visit, so it is not waited for: math_god, 23-Dec-2026, a request
    /// asked again after a cancel took the generation after the cancelled
    /// row and waited two days for a visit nobody was going to make.
    fn waits_for_a_visit(&self, t: &Task, visits: i32) -> bool {
        t.generation > visits
            && self
                .idx
                .by_pos
                .get(&t.pos)
                .into_iter()
                .flatten()
                .map(|id| &self.tasks[id])
                .any(|o| (visits..t.generation).contains(&o.generation) && o.state != TState::Cancelled && !o.is_absorbed())
    }

    /// `choose_pending` (Q-2.20..Q-2.27): the first eligible row.
    pub(crate) fn choose_pending(
        &self,
        r: &LeaseReq,
        ctx: &ServeCtx,
        env: &dyn QueueEnv,
        honour_deep_cap: bool,
        sweep_only: bool,
    ) -> Option<u64> {
        let capped = if honour_deep_cap { self.deep_capped_requesters(r.now) } else { BTreeSet::new() };
        // A pending claim's re-search goes only to a trusted account's worker.
        let trusted = env.account_trusted(&r.account);
        let mut first = None;
        let mut gate = |id: u64| -> Option<Option<u64>> {
            let t = &self.tasks[&id];
            if !self.may_run(r, t, trusted, env) {
                return None;
            }
            if t.budget >= DEEP_TASK_NODES && t.source == Source::User && capped.contains(&t.requested_by) {
                return None;
            }
            if first.is_none() {
                first = Some(id);
            }
            if r.tb || !env.tb_applicable(t.pos) {
                return Some(Some(id));
            }
            None
        };
        if sweep_only {
            let ids: Vec<u64> = self.sweep_waiting_tasks(env);
            for id in ids {
                if let Some(Some(id)) = gate(id) {
                    return Some(id);
                }
            }
            return first;
        }
        let mut order = self.merge(ctx, r.now, env);
        while let Some(id) = order.pop() {
            if let Some(Some(id)) = gate(id) {
                return Some(id);
            }
        }
        first
    }

    /// The rows that come with `first`, a small search: what the next leases
    /// of this worker would get, up to the first that is not small, so a
    /// batch never passes over a row (Max, 29-Dec-2026).
    fn choose_with(&self, r: &LeaseReq, ctx: &ServeCtx, env: &dyn QueueEnv, first: u64) -> Vec<u64> {
        let small = |t: &Task| t.budget <= LEASE_BATCH_NODES && !t.improve;
        let more = r.batch.min(LEASE_BATCH_MAX).saturating_sub(1);
        if more == 0 || !small(&self.tasks[&first]) {
            return Vec::new();
        }
        let trusted = env.account_trusted(&r.account);
        let mut taken = vec![first];
        let mut order = self.merge(ctx, r.now, env);
        let mut normal = None;
        while taken.len() <= more {
            while normal.is_none()
                && let Some(id) = order.pop()
            {
                let t = &self.tasks[&id];
                if !taken.contains(&id) && self.may_run(r, t, trusted, env) && (r.tb || !env.tb_applicable(t.pos)) {
                    normal = Some(id);
                }
            }
            let Some(id) = self.own_extra_before(r, ctx, env, normal, &taken).or(normal) else { break };
            if !small(&self.tasks[&id]) {
                break;
            }
            if normal == Some(id) {
                normal = None;
            }
            taken.push(id);
        }
        taken.split_off(1)
    }

    /// A search that a machine with an old net does not get: somebody else's
    /// request larger than a first search (math_god, 31-Dec-2026: 512M nodes
    /// that he had asked for ran with the old net, and the site does not
    /// search the same size again), and the main lines, which are there for
    /// the evals of the new one.
    fn wants_the_new_net(r: &LeaseReq, t: &Task) -> bool {
        !t.asked_by(&r.account) && (t.budget > FIRST_SEARCH_NODES || t.arm == MAIN_LINES_ARM)
    }

    /// Whether this worker may run this row at all.
    fn may_run(&self, r: &LeaseReq, t: &Task, trusted: bool, env: &dyn QueueEnv) -> bool {
        (!t.trusted_only || trusted)
            && !r.max_budget.is_some_and(|m| t.budget > m)
            && !(r.old_net && Self::wants_the_new_net(r, t))
            && env.serves_task(t)
            && !self.waits_for_a_visit(t, env.visits(t.pos))
            && fits_slot(t, r.telemetry.threads)
            && !env.server_tables_cover(t.pos)
    }

    /// What the worker takes instead of `normal`: a search kept for its
    /// account's own workers (`Task::own_extra`).  They come after the rows
    /// the account put first and before all else; a machine that follows the
    /// shared queue, or helps others first, takes them when no request waits.
    /// `taken`: the rows this lease has already.
    fn own_extra_before(&self, r: &LeaseReq, ctx: &ServeCtx, env: &dyn QueueEnv, normal: Option<u64>, taken: &[u64]) -> Option<u64> {
        let rows = self.idx.own_extra.get(&ctx.user)?;
        if let Some(n) = normal.map(|id| &self.tasks[&id]) {
            let first = match n.source {
                Source::User => ctx.serve_order != ServeOrder::Own || ctx.own_first(n) > 0,
                _ => ctx.house_first || ctx.share_house && ctx.serve_order != ServeOrder::Own,
            };
            if first {
                return None;
            }
        }
        let trusted = env.account_trusted(&r.account);
        rows.iter().map(|&(_, _, _, id)| id).find(|id| {
            let t = &self.tasks[id];
            !taken.contains(id) && self.may_run(r, t, trusted, env) && (r.tb || !env.tb_applicable(t.pos))
        })
    }

    /// One lease in so many goes to the main lines, whatever else waits, so
    /// that they get done while people ask for more than the workers can do
    /// (Max; yes of jean_heibig, 1-Jan-2027).  Not before a request that the
    /// account put first, its own or those of its share list, and not on a
    /// machine that works for these only, or for a campaign.
    fn main_line_before(&self, r: &LeaseReq, ctx: &ServeCtx, env: &dyn QueueEnv, normal: Option<u64>) -> Option<u64> {
        let first = normal.is_some_and(|id| ctx.own_first(&self.tasks[&id]) > 0);
        if !r.main_line || first || ctx.personal || ctx.campaign.is_some() {
            return None;
        }
        let trusted = env.account_trusted(&r.account);
        self.idx.pending_arm.get(MAIN_LINES_ARM)?.iter().copied().find(|id| {
            let t = &self.tasks[id];
            self.may_run(r, t, trusted, env) && (r.tb || !env.tb_applicable(t.pos))
        })
    }

    /// `sweep.waiting_tasks()`: PENDING sweep16 FILL rows on open positions, oldest first.
    pub(crate) fn sweep_waiting_tasks(&self, env: &dyn QueueEnv) -> Vec<u64> {
        self.idx
            .pending_arm
            .get(ARM_SWEEP16)
            .into_iter()
            .flatten()
            .copied()
            .filter(|id| {
                let t = &self.tasks[id];
                t.source == Source::Fill && env.status(t.pos) == Status::Unknown
            })
            .collect()
    }

    /// `sweep.take_share()` (Q-2.28.1), with the waiting flag and the lease
    /// counter as writer state (the 60 s flag is kept as in v1, OQ-12).
    fn sweep_take_share(&mut self, now: Ms, env: &dyn QueueEnv) -> bool {
        let share = self.config.sweep_share();
        if share <= 0.0 || !self.sweep_has_waiting(now, env) {
            return false;
        }
        if share >= 1.0 {
            return true;
        }
        self.sweep_leases += 1;
        self.tx.counters = true;
        let n = self.sweep_leases as f64;
        (n * share).floor() != ((n - 1.0) * share).floor()
    }

    fn sweep_has_waiting(&mut self, now: Ms, env: &dyn QueueEnv) -> bool {
        if let Some((w, until)) = self.sweep_waiting
            && now < until
        {
            return w;
        }
        let w = !self.sweep_waiting_tasks(env).is_empty();
        self.sweep_note_waiting(w, now);
        w
    }

    pub(crate) fn sweep_note_waiting(&mut self, waiting: bool, now: Ms) {
        self.sweep_waiting = Some((waiting, now + MINUTE));
        self.tx.sweep = true;
    }

    /// The search a lease gives, and the ones that come with it.
    fn choose(&mut self, r: &LeaseReq, env: &dyn QueueEnv, refill: &mut dyn Refill) -> (Option<u64>, Vec<u64>) {
        let now = r.now;
        let mut chosen = None;
        let ctx = ServeCtx::new(self, &r.account, &r.machine);
        // Community poll, 3-Dec-2026: the server's clear-wins re-searches
        // (the sweep16 share) run only when no user request is waiting.
        // "Waiting" = the normal order would hand THIS lease a USER row
        // (same gates, deep cap honoured: a capped requester's deep row is
        // served after server work anyway).  Only then is the share
        // skipped, and its counter does not move, so the share is a
        // fraction of the leases that had no user request to serve.
        let normal = self.choose_pending(r, &ctx, env, true, false);
        let normal = self.own_extra_before(r, &ctx, env, normal, &[]).or(normal);
        if let Some(line) = self.main_line_before(r, &ctx, env, normal) {
            return (Some(line), Vec::new());
        }
        let user_waiting = normal.map(|id| self.tasks[&id].source == Source::User).unwrap_or(false);
        if !user_waiting && !ctx.personal && self.sweep_take_share(now, env) {
            chosen = self.choose_pending(r, &ctx, env, true, true);
            if chosen.is_none() {
                self.sweep_note_waiting(false, now);
            }
        }
        if chosen.is_none() {
            chosen = normal;
        }
        if chosen.is_none() && !ctx.personal && r.max_budget.map(|m| m >= SERVER_PICKED_MIN_NODES).unwrap_or(true) {
            let plan = refill.next_tasks(self, env, TASK_REFILL_COUNT, now);
            self.apply_mint(&plan, now, env);
            chosen = self.choose_pending(r, &ctx, env, true, false);
        }
        if chosen.is_none() {
            chosen = self.choose_pending(r, &ctx, env, false, false);
        }
        let with = chosen.map_or_else(Vec::new, |first| self.choose_with(r, &ctx, env, first));
        (chosen, with)
    }

    /// The first search of `pos` that waits and that this worker may run.
    fn waiting_at(&self, r: &LeaseReq, pos: u64, env: &dyn QueueEnv) -> Option<u64> {
        let trusted = env.account_trusted(&r.account);
        let mut ids: Vec<u64> = self.idx.by_pos.get(&pos).into_iter().flatten().copied().collect();
        ids.sort_unstable();
        ids.into_iter().find(|id| {
            let t = &self.tasks[id];
            t.state == TState::Pending && self.may_run(r, t, trusted, env) && (r.tb || !env.tb_applicable(pos))
        })
    }

    /// The lease (Q-2.1..Q-2.29).
    pub(crate) fn lease(&mut self, r: &LeaseReq, env: &dyn QueueEnv, refill: &mut dyn Refill) -> LeaseOut {
        // D8: a build that cannot hold a token gets nothing (and leaves no ping).
        if r.build < LEASE_TOKEN_BUILD {
            return LeaseOut::UpgradeRequired;
        }
        let now = r.now;
        self.touch_worker(now, &r.account, &r.machine, &r.telemetry);
        self.recycle_silent_leases(now);
        self.absorb_requeued(now, env);

        let mut held = None;
        let mut chosen = None;
        let mut with = Vec::new();
        let mut replayed = Vec::new();
        for active in self.active_same_machine(&r.machine, now) {
            let t = &self.tasks[&active];
            if !r.session.is_empty() && t.session == r.session {
                replayed.push(active);
            } else {
                let beat = t.heartbeat_at.or(t.leased_at);
                if beat.map(|b| b < now - RESTART_RECYCLE_MINUTES).unwrap_or(false) {
                    self.update_task(active, |t| t.requeue());
                } else {
                    held = held.or(Some(active));
                }
            }
        }
        if replayed.is_empty() && held.is_none() && !self.machine_at_lease_cap(&r.machine) {
            (chosen, with) = match r.only {
                Some(pos) => (self.waiting_at(r, pos, env), Vec::new()),
                None => self.choose(r, env, refill),
            };
        }
        let again = !replayed.is_empty();
        let ids: Vec<u64> = if again { replayed } else { chosen.into_iter().chain(with).collect() };
        if let Some(&first) = ids.first() {
            for (i, &id) in ids.iter().enumerate().filter(|_| !again) {
                let white = env.pos(self.tasks[&id].pos).white_to_move;
                self.update_task(id, |t| {
                    t.state = TState::Leased;
                    // "Lost lines" searches again for the lines themselves.
                    if t.arm != RELINES_ARM {
                        t.multipv = white_lines(white, t.budget, t.multipv);
                    }
                    t.machine = r.machine.clone();
                    // A millisecond apart: the order the worker searches a
                    // batch in, for `batch_of`.
                    t.leased_at = Some(now + i as Ms);
                    t.heartbeat_at = Some(now);
                    t.token = r.token.clone();
                    t.session = r.session.clone();
                    t.attempts += 1;
                });
            }
            let mut grants: Vec<LeaseGrant> = ids.iter().map(|id| grant_of(&self.tasks[id], again)).collect();
            let p = self.ping_mut(&r.machine, &r.account);
            p.current_task = Some(first);
            p.last_nps = 0;
            p.nps_updated = None;
            p.last_seen = now;
            return if grants.len() == 1 { LeaseOut::Task { grant: grants.remove(0) } } else { LeaseOut::Batch { grants } };
        }
        let p = self.ping_mut(&r.machine, &r.account);
        p.last_seen = now;
        if let Some(h) = held {
            p.current_task = Some(h);
            return LeaseOut::Busy { held: h };
        }
        p.current_task = None;
        p.last_nps = 0;
        p.nps_updated = None;
        LeaseOut::Empty
    }

    /// What the next lease of this worker would get, without changing
    /// anything (tests and the estimator): the order and the gates only.
    pub fn peek_lease(&self, r: &LeaseReq, env: &dyn QueueEnv) -> Option<u64> {
        let ctx = ServeCtx::new(self, &r.account, &r.machine);
        let normal = self.choose_pending(r, &ctx, env, true, false);
        self.own_extra_before(r, &ctx, env, normal, &[]).or(normal).or_else(|| self.choose_pending(r, &ctx, env, false, false))
    }
}

/// (own first, named) of a USER row: the keys before `lane_ahead` that can
/// differ inside one partition (band and source do not, in the lazy path).
type Class = (i8, i8);

/// The nodes ahead of a row in its account's lane.  Account `i` of the `n`
/// on one connection moves at a `n`-th of the pace and starts `i` searches
/// later, so the `n` lanes together take the turns of one account.  It grows
/// with `cum`, which is what `merge` needs.
fn lane_ahead(cum: u64, (n, i): (u64, u64)) -> u64 {
    cum.saturating_mul(n).saturating_add(i.saturating_mul(REQUEST_BUDGET_LADDER[0]))
}

fn class_of(ctx: &ServeCtx, t: &Task, starved: Ms) -> Class {
    (ctx.own_first(t), (!t.requested_by.is_empty() || t.created < starved) as i8)
}

/// One partition walked once in window order, handing its rows out by class.
pub(crate) struct Walker<'a> {
    iter: std::collections::btree_set::Iter<'a, (u8, bool, i64, u64)>,
    account: &'a str,
    cum: u64,
    /// Its part of the connection's turns (`shared_parts`).
    part: (u64, u64),
    served: u32,
    /// PENDING rows of each class not walked yet.
    remaining: BTreeMap<Class, usize>,
    /// Walked candidates of each class, in window order.
    queues: BTreeMap<Class, std::collections::VecDeque<(OrderKey, u64)>>,
}

/// The lease order, popped one row at a time.
pub(crate) struct Merge<'a> {
    q: &'a QueueState,
    ctx: &'a ServeCtx,
    env: &'a dyn QueueEnv,
    now: Ms,
    starved: Ms,
    heap: BinaryHeap<Reverse<(OrderKey, u64, usize, Class)>>,
    walkers: Vec<Walker<'a>>,
    /// A House machine's USER partitions, not opened yet: the heap holds
    /// only AUTO/FILL rows, all ahead of them.
    deferred: bool,
}

impl Merge<'_> {
    /// Open every fair-share partition with a PENDING USER row: the head of
    /// each of its classes goes in the heap.
    fn open_partitions(&mut self) {
        let (q, ctx) = (self.q, self.ctx);
        let ranks = q.served_ranks(self.now);
        let parts = q.shared_parts(&ranks);
        for (acct, rows) in &q.idx.user_by_eff {
            let pending = q.idx.user_pending_by_eff.get(acct).copied().unwrap_or(0);
            if pending == 0 {
                continue;
            }
            let mut remaining: BTreeMap<Class, usize> = BTreeMap::new();
            let mut irregular_pending = 0;
            for id in q.idx.user_irr_rows.get(acct).into_iter().flatten() {
                let t = &q.tasks[id];
                if t.state == TState::Pending {
                    irregular_pending += 1;
                    *remaining.entry(class_of(ctx, t, self.starved)).or_default() += 1;
                }
            }
            if pending > irregular_pending {
                // A plain row: authored by `acct`, nobody backing it, named.
                *remaining.entry((ctx.own_first_of_author(acct), 1)).or_default() += pending - irregular_pending;
            }
            let served = ranks.get(acct.as_str()).copied().unwrap_or(0);
            let (part, served) = parts.get(acct.as_str()).copied().unwrap_or(((1, 0), served));
            let w = self.walkers.len();
            self.walkers.push(Walker { iter: rows.iter(), account: acct, cum: 0, part, served, remaining, queues: BTreeMap::new() });
            let classes: Vec<Class> = self.walkers[w].remaining.keys().copied().collect();
            for c in classes {
                self.refill(w, c);
            }
        }
    }

    /// Put the next row of class `c` of walker `w` in the heap, walking the
    /// partition as far as needed (and no further than its last such row).
    fn refill(&mut self, w: usize, c: Class) {
        let (q, ctx, env, starved) = (self.q, self.ctx, self.env, self.starved);
        let walker = &mut self.walkers[w];
        loop {
            if let Some(front) = walker.queues.get_mut(&c).and_then(|v| v.pop_front()) {
                self.heap.push(Reverse((front.0, front.1, w, c)));
                return;
            }
            if walker.remaining.get(&c).copied().unwrap_or(0) == 0 {
                return;
            }
            let Some(&(_, _, _, id)) = walker.iter.next() else { return };
            let t = &q.tasks[&id];
            let pending = t.state == TState::Pending;
            let class = if pending { Some(class_of(ctx, t, starved)) } else { None };
            if let Some(k) = class {
                *walker.remaining.get_mut(&k).expect("class counted up front") -= 1;
            }
            if !q.passes(ctx, t, env) {
                continue;
            }
            let ahead = lane_ahead(walker.cum, walker.part);
            if !q.on_own_machine(walker.account, t) {
                walker.cum = walker.cum.saturating_add(t.budget);
            }
            if let Some(k) = class {
                let key: OrderKey = (
                    ctx.tier(t),
                    0,
                    -(Source::User.rank() as i8),
                    -k.0,
                    -k.1,
                    ahead,
                    -(t.backers() as i64),
                    walker.served,
                    f64_key(-0.0),
                    t.id,
                );
                walker.queues.entry(k).or_default().push_back((key, id));
            }
        }
    }

    pub(crate) fn pop(&mut self) -> Option<u64> {
        if self.deferred && self.heap.is_empty() {
            self.deferred = false;
            self.open_partitions();
        }
        let Reverse((_, id, w, c)) = self.heap.pop()?;
        if w != usize::MAX {
            self.refill(w, c);
        }
        Some(id)
    }
}

/// `idle_repair.fits_slot` (Q-2.25).
pub fn fits_slot(t: &Task, threads: u32) -> bool {
    if t.arm != ARM_REPAIR || t.source != Source::Auto {
        return true;
    }
    threads > 0 && threads <= REPAIR_MAX_THREADS
}

fn grant_of(t: &Task, replayed: bool) -> LeaseGrant {
    LeaseGrant {
        id: t.id,
        pos: t.pos,
        budget: t.budget,
        multipv: t.multipv,
        token: t.token.clone(),
        source: t.source,
        requested_by: t.requested_by.clone(),
        route: t.route.clone(),
        replayed,
        improve: t.improve,
    }
}

/// `_live_moves` (Q-2.29.1): the moves whose child is still open, only when
/// some but not all children are closed.  Edge order (OQ-14 / D3).
pub fn searchmoves(env: &dyn QueueEnv, pos: u64) -> Vec<String> {
    let p = env.pos(pos);
    if !p.expanded {
        return Vec::new();
    }
    let edges = env.children(pos);
    let live: Vec<String> = edges.iter().filter(|(_, c)| env.status(*c) == Status::Unknown).map(|(m, _)| m.clone()).collect();
    if !live.is_empty() && live.len() < edges.len() { live } else { Vec::new() }
}
