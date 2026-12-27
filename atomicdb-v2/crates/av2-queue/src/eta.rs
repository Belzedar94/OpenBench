//! Estimated time for a request: how long a waiting one should wait before
//! a worker takes it, and how long a running one has left.
//!
//! The v1 rules of `live_request._wait_text` / `_seconds_left`, restored in
//! v2 (the estimate disappeared with the move to v2 on 30-Nov-2026):
//!
//! - **Waiting**: `ahead / rate`, where `ahead` is the place in the visitor
//!   queue ([`QueueState::queue_ahead`]) and `rate` the visitor requests the
//!   fleet started in the last [`WAIT_RATE_WINDOW`].  v1 counted completions
//!   over the same window; v2 counts leases (the `served` index, a range
//!   read), which is the rate at which the waiting rows actually leave the
//!   queue and equals the completion rate in steady state.
//! - **Running**: `(budget - elapsed * nps) / nps` with the live speed of
//!   the slot that holds the lease, only while that speed is fresh
//!   ([`NPS_FRESH`]).
//!
//! Both are silent (`None`) rather than invented: below
//! [`WAIT_RATE_MIN_SAMPLE`] starts in the window there is no measured pace,
//! and above [`MAX_PROMISE_SECS`] the number is a broken reading, not a
//! long wait.  It is an estimate, never a promise: the fair share moves a
//! row when another account queues, and the pace moves with the fleet.

use crate::consts::*;
use crate::env::QueueEnv;
use crate::model::*;
use crate::state::QueueState;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// v1's twenty seconds of shared cache on a place (`queue_ahead_pair`):
/// the service order is merged at most once per this window per cache.
pub const PLACES_TTL: Ms = 20 * SECOND;

/// The place of every waiting visitor row, from one merge of the service
/// order at `at` ([`QueueState::queue_places`]).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Places {
    pub at: Ms,
    pub map: HashMap<u64, (usize, usize)>,
}

impl Places {
    /// The place of `id` now: its place at `at` minus the visitor requests
    /// started since (`served_since`, [`QueueState::user_starts_since`] over
    /// `now - at`): every row served in between was served before it.
    /// `None` for a row that was not waiting in the band at `at` (a request
    /// made since shows no place until the next merge).
    pub fn ahead(&self, id: u64, served_since: usize) -> Option<usize> {
        self.map.get(&id).map(|&(a, _)| a.saturating_sub(served_since))
    }

    /// How many waiting requests of the same account are served before `id`,
    /// as of the merge.
    pub fn own_ahead(&self, id: u64) -> Option<usize> {
        self.map.get(&id).map(|&(_, same)| same)
    }

    /// Visitor requests started since this merge, to pass to [`Places::ahead`].
    pub fn served_since(&self, q: &QueueState, now: Ms) -> usize {
        if now <= self.at { 0 } else { q.user_starts_since(now, now - self.at) }
    }
}

/// [`Places`] shared across requests, recomputed at most once per `ttl`:
/// while one caller merges, the others read the previous value (or `None`
/// on the very first merge) instead of merging too.
///
/// The merge runs inside `compute`, under whatever lock the caller holds on
/// its queue copy; the writer's publisher takes that copy's write lock once
/// a second, so this bounds how often a reader can delay it to once per
/// `ttl`, for the time of one merge.
#[derive(Debug)]
pub struct PlacesCache {
    ttl: Ms,
    slot: Mutex<Option<Arc<Places>>>,
    busy: AtomicBool,
}

impl Default for PlacesCache {
    fn default() -> Self {
        PlacesCache::new(PLACES_TTL)
    }
}

impl PlacesCache {
    pub fn new(ttl: Ms) -> PlacesCache {
        PlacesCache { ttl, slot: Mutex::new(None), busy: AtomicBool::new(false) }
    }

    fn current(&self) -> Option<Arc<Places>> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn fresh(&self, p: &Option<Arc<Places>>, now: Ms) -> bool {
        p.as_ref().is_some_and(|p| now >= p.at && now - p.at < self.ttl)
    }

    /// The places, merged by `compute` only when the cached ones are older
    /// than the ttl and no other caller is merging.
    pub fn get(&self, now: Ms, compute: impl FnOnce() -> HashMap<u64, (usize, usize)>) -> Option<Arc<Places>> {
        let cur = self.current();
        if self.fresh(&cur, now) || self.busy.swap(true, Ordering::AcqRel) {
            return cur;
        }
        struct Release<'a>(&'a AtomicBool);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _release = Release(&self.busy);
        // Another caller may have finished a merge between the two reads.
        let cur = self.current();
        if self.fresh(&cur, now) {
            return cur;
        }
        let fresh = Arc::new(Places { at: now, map: compute() });
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(fresh.clone());
        Some(fresh)
    }
}

/// v1 `live_request.WAIT_RATE_MINUTES`: the window the pace is measured on.
pub const WAIT_RATE_WINDOW: Ms = 10 * MINUTE;
/// v1 `live_request.WAIT_RATE_MIN_SAMPLE`: starts needed in the window for
/// the pace to mean something.
pub const WAIT_RATE_MIN_SAMPLE: usize = 20;
/// v1 `live_request.MAX_PROMISE_SECONDS`: above this nothing is said.
pub const MAX_PROMISE_SECS: u64 = 6 * 3600;
/// v1 `live_request.PROMISE_FRESH_SECONDS`: how old a slot's speed may be.
pub const NPS_FRESH: Ms = 180 * SECOND;

/// Seconds a waiting request with `ahead` requests before it should wait,
/// given `started` requests started in the last `window` ms.  `None` when
/// the sample is too small or the result passes [`MAX_PROMISE_SECS`].
pub fn wait_secs(ahead: usize, started: usize, window: Ms) -> Option<u64> {
    if started < WAIT_RATE_MIN_SAMPLE || window <= 0 {
        return None;
    }
    let secs = (ahead as u128 * window as u128) / (started as u128 * SECOND as u128);
    u64::try_from(secs).ok().filter(|&s| s <= MAX_PROMISE_SECS)
}

/// The window an account's own pace is measured on (Max, 27-Dec-2026: "show
/// each person their own wait time"): most workers serve their owner first,
/// so the whole fleet's pace says little about one account's requests.
pub const OWN_RATE_WINDOW: Ms = HOUR;
/// Starts of the account needed in [`OWN_RATE_WINDOW`] for a pace.
pub const OWN_RATE_MIN_SAMPLE: usize = 3;
/// Above this nothing is said of an account's own wait.
pub const MAX_OWN_WAIT_SECS: u64 = 60 * 86_400;

/// Seconds until `before` requests of an account are started, when the
/// workers started `started` of that account in the last [`OWN_RATE_WINDOW`].
pub fn own_wait_secs(before: usize, started: usize) -> Option<u64> {
    if started < OWN_RATE_MIN_SAMPLE {
        return None;
    }
    let secs = (before as u128 * OWN_RATE_WINDOW as u128) / (started as u128 * SECOND as u128);
    u64::try_from(secs).ok().filter(|&s| s <= MAX_OWN_WAIT_SECS)
}

/// Seconds a search of `budget` nodes, leased `elapsed` ms ago on a slot
/// searching at `nps`, has left.  `None` without a speed or past
/// [`MAX_PROMISE_SECS`]; 0 once the clock says the budget is spent.
pub fn run_left_secs(budget: u64, elapsed: Ms, nps: u64) -> Option<u64> {
    if nps == 0 {
        return None;
    }
    let done = (elapsed.max(0) as u128 * nps as u128) / SECOND as u128;
    let left = (budget as u128).saturating_sub(done) / nps as u128;
    u64::try_from(left).ok().filter(|&s| s <= MAX_PROMISE_SECS)
}

/// The words of an estimate: `~12 min`, `~3 h`, `~4 days`, `under a minute`, and
/// `unknown` when there is none.  Coarse on purpose: it is an estimate.
pub fn eta_text(secs: Option<u64>) -> String {
    match secs {
        None => "unknown".into(),
        Some(s) if s < 60 => "under a minute".into(),
        Some(s) => {
            let minutes = (s + 30) / 60;
            match s {
                _ if minutes < 120 => format!("~{minutes} min"),
                _ if s < 48 * 3600 => format!("~{} h", (s + 1800) / 3600),
                _ => format!("~{} days", (s + 43_200) / 86_400),
            }
        }
    }
}

/// The worker `queue_ahead` merges for: no account, so every USER row comes
/// before AUTO/FILL and nothing is served own-first.
fn neutral_ctx() -> crate::lease::ServeCtx {
    crate::lease::ServeCtx {
        user: String::new(),
        serve_order: ServeOrder::Queue,
        mine_before_shared: false,
        serve_first: Vec::new(),
        personal: false,
        personal_for: Vec::new(),
        campaign: None,
        house: false,
        house_first: false,
    }
}

impl QueueState {
    /// Visitor (USER) requests leased in `(now - window, now]`: a range read
    /// of the `served` index (rows stay there at least an hour, Q-2.19).
    pub fn user_starts_since(&self, now: Ms, window: Ms) -> usize {
        self.idx
            .served
            .range((now - window + 1, 0)..)
            .take_while(|(at, _)| *at <= now)
            .filter(|(_, id)| self.tasks.get(id).is_some_and(|t| t.source == Source::User))
            .count()
    }

    /// The requests of each account the workers started in the last
    /// [`OWN_RATE_WINDOW`] (the `served` index, as `user_starts_since`).
    pub fn starts_by_account(&self, now: Ms) -> HashMap<&str, usize> {
        let mut out: HashMap<&str, usize> = HashMap::new();
        for (_, id) in self.idx.served.range((now - OWN_RATE_WINDOW + 1, 0)..).take_while(|(at, _)| *at <= now) {
            if let Some(t) = self.tasks.get(id).filter(|t| t.source == Source::User) {
                *out.entry(t.effective_account()).or_default() += 1;
            }
        }
        out
    }

    /// PENDING USER rows (one counter per account, no scan).  Rows on
    /// positions closed since they queued are counted too: the queue page's
    /// "behind all of them" estimate errs long, never short.
    pub fn user_pending_count(&self) -> usize {
        self.idx.user_pending_by_eff.values().sum()
    }

    /// [`wait_secs`] at the current pace.
    pub fn wait_estimate(&self, ahead: usize, now: Ms) -> Option<u64> {
        wait_secs(ahead, self.user_starts_since(now, WAIT_RATE_WINDOW), WAIT_RATE_WINDOW)
    }

    /// [`run_left_secs`] of a LEASED task, from the freshest ping of its slot.
    pub fn run_estimate(&self, t: &Task, now: Ms) -> Option<u64> {
        if t.state != TState::Leased || t.machine.is_empty() {
            return None;
        }
        let leased_at = t.leased_at?;
        let ping = self
            .pings
            .range((t.machine.clone(), String::new())..)
            .take_while(|((m, _), _)| m == &t.machine)
            .map(|(_, p)| p)
            .max_by_key(|p| p.last_seen)?;
        let fresh = ping.nps_updated.is_some_and(|u| u >= now - NPS_FRESH);
        if !fresh {
            return None;
        }
        run_left_secs(t.budget, now - leased_at, ping.last_nps)
    }

    /// [`QueueState::queue_ahead`] of EVERY waiting visitor row the workers
    /// serve, in one merge of the whole USER band: what [`PlacesCache`]
    /// keeps.  Its cost is the merge (see `tests/eta.rs`,
    /// `merge_timing_on_a_large_queue`).
    pub fn queue_places(&self, now: Ms, env: &dyn QueueEnv) -> HashMap<u64, (usize, usize)> {
        let mut out = HashMap::new();
        let ctx = neutral_ctx();
        let mut order = self.merge(&ctx, now, env);
        let mut ahead = 0;
        let mut same: HashMap<&str, usize> = HashMap::new();
        while let Some(rid) = order.pop() {
            let r = &self.tasks[&rid];
            if r.source != Source::User {
                break;
            }
            let mine = r.effective_account();
            if r.state == TState::Pending && env.serves_task(r) {
                out.insert(rid, (ahead, same.get(mine).copied().unwrap_or(0)));
            }
            ahead += 1;
            *same.entry(mine).or_default() += 1;
        }
        out
    }

    /// [`QueueState::queue_ahead`] for many tasks in one pass over the
    /// service order (v1 `queue_ahead_map`): the my-queue API pages up to
    /// 5000 rows and must not sort the band once per row.  Ids that are not
    /// PENDING USER rows the workers serve are absent.
    pub fn queue_ahead_map(&self, ids: &[u64], now: Ms, env: &dyn QueueEnv) -> HashMap<u64, (usize, usize)> {
        let wanted: HashMap<u64, &str> = ids
            .iter()
            .filter_map(|id| self.tasks.get(id))
            .filter(|t| t.state == TState::Pending && t.source == Source::User && env.serves_task(t))
            .map(|t| (t.id, t.effective_account()))
            .collect();
        let mut out = HashMap::with_capacity(wanted.len());
        if wanted.is_empty() {
            return out;
        }
        let ctx = neutral_ctx();
        let mut order = self.merge(&ctx, now, env);
        let mut ahead = 0;
        let mut same: HashMap<&str, usize> = HashMap::new();
        while out.len() < wanted.len() {
            let Some(rid) = order.pop() else { break };
            let r = &self.tasks[&rid];
            if r.source != Source::User {
                break;
            }
            if let Some(mine) = wanted.get(&rid) {
                out.insert(rid, (ahead, same.get(mine).copied().unwrap_or(0)));
            }
            ahead += 1;
            *same.entry(r.effective_account()).or_default() += 1;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(id: u64, ahead: usize) -> HashMap<u64, (usize, usize)> {
        HashMap::from([(id, (ahead, 0))])
    }

    #[test]
    fn the_cache_merges_at_most_once_per_ttl() {
        let c = PlacesCache::new(20 * SECOND);
        let mut merges = 0;
        let mut get = |now: Ms, ahead: usize| {
            c.get(now, || {
                merges += 1;
                one(1, ahead)
            })
            .unwrap()
            .map[&1]
                .0
        };
        assert_eq!(get(1_000, 7), 7);
        assert_eq!(get(1_000 + 19_999, 3), 7, "inside the ttl: the cached merge");
        assert_eq!(get(1_000 + 20_000, 3), 3, "at the ttl: merged again");
        assert_eq!(get(500, 9), 9, "a clock that went back does not read a merge from the future");
        assert_eq!(merges, 3);
    }

    #[test]
    fn a_caller_does_not_merge_while_another_one_is() {
        let c = PlacesCache::new(20 * SECOND);
        assert!(c.get(0, || one(1, 4)).is_some());
        c.busy.store(true, Ordering::SeqCst);
        let stale = c.get(60 * SECOND, || panic!("a second merge at once")).unwrap();
        assert_eq!((stale.at, stale.map[&1].0), (0, 4), "the previous merge, not a second one");
        c.busy.store(false, Ordering::SeqCst);
        // A first merge in progress elsewhere: nothing yet.
        let empty = PlacesCache::new(20 * SECOND);
        empty.busy.store(true, Ordering::SeqCst);
        assert!(empty.get(0, || panic!("merging")).is_none());
    }

    #[test]
    fn a_merge_that_panics_frees_the_cache() {
        let c = PlacesCache::new(20 * SECOND);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| c.get(0, || panic!("boom"))));
        assert!(r.is_err());
        assert_eq!(c.get(0, || one(1, 2)).unwrap().map[&1].0, 2);
    }

    #[test]
    fn a_place_advances_with_the_starts_since_the_merge() {
        let p = Places { at: 0, map: one(1, 10) };
        assert_eq!(p.ahead(1, 0), Some(10));
        assert_eq!(p.ahead(1, 4), Some(6));
        assert_eq!(p.ahead(1, 40), Some(0));
        assert_eq!(p.ahead(2, 0), None, "not waiting at the merge");
    }

    #[test]
    fn wait_needs_a_sample() {
        assert_eq!(wait_secs(10, 0, WAIT_RATE_WINDOW), None);
        assert_eq!(wait_secs(10, WAIT_RATE_MIN_SAMPLE - 1, WAIT_RATE_WINDOW), None);
        assert_eq!(wait_secs(10, 20, 0), None);
    }

    #[test]
    fn wait_is_ahead_over_the_pace() {
        // 60 starts in 10 minutes: one every 10 s.
        assert_eq!(wait_secs(0, 60, WAIT_RATE_WINDOW), Some(0));
        assert_eq!(wait_secs(1, 60, WAIT_RATE_WINDOW), Some(10));
        assert_eq!(wait_secs(72, 60, WAIT_RATE_WINDOW), Some(720));
        // v1's example: #201 at ~14 min.
        assert_eq!(wait_secs(201, 144, WAIT_RATE_WINDOW).map(|s| (s + 30) / 60), Some(14));
    }

    #[test]
    fn wait_past_the_ceiling_is_silent() {
        // 20 starts in 10 minutes: one every 30 s; 720 ahead = 6 h exactly.
        assert_eq!(wait_secs(720, 20, WAIT_RATE_WINDOW), Some(MAX_PROMISE_SECS));
        assert_eq!(wait_secs(721, 20, WAIT_RATE_WINDOW), None);
        assert_eq!(wait_secs(usize::MAX, 20, WAIT_RATE_WINDOW), None);
    }

    #[test]
    fn run_left_counts_down_with_the_clock() {
        assert_eq!(run_left_secs(128_000_000, 0, 0), None, "no speed, no estimate");
        assert_eq!(run_left_secs(128_000_000, 0, 1_000_000), Some(128));
        assert_eq!(run_left_secs(128_000_000, 28 * SECOND, 1_000_000), Some(100));
        assert_eq!(run_left_secs(128_000_000, 500 * SECOND, 1_000_000), Some(0), "overdue reads 0");
        assert_eq!(run_left_secs(10_000_000_000, 0, 100), None, "a broken speed reading");
        assert_eq!(run_left_secs(1_000, -5 * SECOND, 1_000), Some(1), "a clock skew is no head start");
    }

    #[test]
    fn words_are_coarse() {
        assert_eq!(eta_text(None), "unknown");
        assert_eq!(eta_text(Some(0)), "under a minute");
        assert_eq!(eta_text(Some(59)), "under a minute");
        assert_eq!(eta_text(Some(60)), "~1 min");
        assert_eq!(eta_text(Some(12 * 60 + 20)), "~12 min");
        assert_eq!(eta_text(Some(119 * 60)), "~119 min");
        assert_eq!(eta_text(Some(2 * 3600)), "~2 h");
        assert_eq!(eta_text(Some(3 * 3600 - 600)), "~3 h");
        assert_eq!(eta_text(Some(MAX_PROMISE_SECS)), "~6 h");
        assert_eq!(eta_text(Some(47 * 3600)), "~47 h");
        assert_eq!(eta_text(Some(7 * 86_400)), "~7 days");
    }
}
