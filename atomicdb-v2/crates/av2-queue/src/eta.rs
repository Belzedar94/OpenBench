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

/// The words of an estimate: `~12 min`, `~3 h`, `under a minute`, and
/// `unknown` when there is none.  Coarse on purpose: it is an estimate.
pub fn eta_text(secs: Option<u64>) -> String {
    match secs {
        None => "unknown".into(),
        Some(s) if s < 60 => "under a minute".into(),
        Some(s) => {
            let minutes = (s + 30) / 60;
            if minutes < 120 { format!("~{minutes} min") } else { format!("~{} h", (s + 1800) / 3600) }
        }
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
        let ctx = crate::lease::ServeCtx {
            user: String::new(),
            serve_order: ServeOrder::Queue,
            serve_first: Vec::new(),
            personal: false,
            personal_for: Vec::new(),
            campaign: None,
            house: false,
        };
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
    }
}
