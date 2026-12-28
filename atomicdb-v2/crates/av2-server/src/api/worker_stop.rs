//! "Stop after this search" (Max, 28-Dec-2026): the owner of a worker stops it
//! from the workers page.  The search under way is finished and sent.
//!
//! The server gives a stopped worker no new task, which works with every
//! worker; one of build 2026122802 or later also reads `stop` in the answer to
//! its heartbeat and ends by itself.  Kept in memory only: after a restart of
//! the server a worker that has not ended goes on.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

type Ms = i64;

/// A worker that does not say its age and is heard again after this long is
/// taken for one that was started again.
const GONE: Ms = 5 * 60 * 1000;
/// Stops kept for one account.
const MAX: usize = 2_000;

#[derive(Clone, Copy, Debug)]
struct Stop {
    asked: Ms,
    heard: Ms,
}

/// By account, then by worker name.
type ByAccount = HashMap<String, HashMap<String, Stop>>;

#[derive(Default)]
pub struct Stops(Mutex<ByAccount>);

impl Stops {
    fn map(&self) -> MutexGuard<'_, ByAccount> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `false`: too many already.
    pub fn ask(&self, account: &str, machine: &str, now: Ms) -> bool {
        let mut all = self.map();
        let mine = all.entry(account.to_string()).or_default();
        mine.retain(|_, s| now - s.heard <= GONE);
        if mine.len() >= MAX && !mine.contains_key(machine) {
            return false;
        }
        mine.entry(machine.to_string()).or_insert(Stop { asked: now, heard: now });
        true
    }

    pub fn undo(&self, account: &str, machine: &str) {
        let mut all = self.map();
        if let Some(mine) = all.get_mut(account) {
            mine.remove(machine);
            if mine.is_empty() {
                all.remove(account);
            }
        }
    }

    /// The worker is calling; `age`: how long its process has run, when it
    /// says so.  Whether it was told to stop.
    pub fn told(&self, account: &str, machine: &str, age: Option<Ms>, now: Ms) -> bool {
        let mut all = self.map();
        let Some(s) = all.get_mut(account).and_then(|m| m.get_mut(machine)) else { return false };
        let another = match age {
            Some(age) => now - age > s.asked,
            None => now - s.heard > GONE,
        };
        if !another {
            s.heard = now;
            return true;
        }
        drop(all);
        self.undo(account, machine);
        false
    }

    /// The account's workers told to stop and heard since, by name.
    pub fn of(&self, account: &str, now: Ms) -> Vec<String> {
        let all = self.map();
        let mut v: Vec<String> =
            all.get(account).map(|m| m.iter().filter(|(_, s)| now - s.heard <= GONE).map(|(k, _)| k.clone()).collect()).unwrap_or_default();
        v.sort();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const MIN: Ms = 60_000;

    #[test]
    fn a_stop_is_for_the_process_that_was_running() {
        let s = Stops::default();
        assert!(!s.told("ana", "pc", None, 0));
        assert!(s.ask("ana", "pc", 10 * MIN));
        assert!(s.told("ana", "pc", Some(3 * MIN), 11 * MIN), "it ran before the click");
        assert!(!s.told("bob", "pc", None, 11 * MIN) && !s.told("ana", "pc2", None, 11 * MIN));
        assert_eq!(s.of("ana", 11 * MIN), ["pc"]);
        // Started again half a minute ago: it works.
        assert!(!s.told("ana", "pc", Some(MIN / 2), 12 * MIN));
        assert!(s.of("ana", 12 * MIN).is_empty() && !s.told("ana", "pc", None, 12 * MIN));
    }

    #[test]
    fn an_older_worker_is_paused_while_it_is_heard() {
        let s = Stops::default();
        assert!(s.ask("ana", "pc", 0));
        for m in 1..30 {
            assert!(s.told("ana", "pc", None, m * MIN), "minute {m}");
        }
        s.undo("ana", "pc");
        assert!(!s.told("ana", "pc", None, 30 * MIN));
        assert!(s.ask("ana", "pc", 30 * MIN));
        assert!(s.of("ana", 36 * MIN).is_empty(), "gone");
        assert!(!s.told("ana", "pc", None, 36 * MIN), "back after a silence: started again");
    }

    #[test]
    fn an_account_keeps_a_limited_number() {
        let s = Stops::default();
        for i in 0..MAX {
            assert!(s.ask("ana", &format!("pc{i}"), 0));
        }
        assert!(!s.ask("ana", "one more", 0) && s.ask("ana", "pc1", 0) && s.ask("bob", "pc", 0));
        assert!(s.ask("ana", "one more", GONE + 1), "the ones that went away are dropped");
    }
}
