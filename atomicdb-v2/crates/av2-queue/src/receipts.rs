//! The queue's memory of what it already said or did ([`Receipts`]):
//! `lane_cap:<account>`, `arm_rate:<arm>` and `req:<ip>:<position>` with the
//! time of the last one.
//!
//! The first two kinds are a handful of rows.  The third one is v1's
//! `RequestLog(ip, position)` (Q-6.25), read for ONE hour and written for
//! every request: kept for ever it had 12.9 million rows on 26-Dec-2026, and
//! the copies of the queue that the pages read (`QueueCopy`) cloned them all
//! on the writer thread, which held every click and every search meanwhile.
//! Rows older than [`REQUEST_KEPT`] are therefore dropped, and the addresses
//! with them.

use crate::consts::{HOUR, Ms};
use std::collections::{BTreeMap, BTreeSet};

/// Prefix of the request rows, the only ones that expire.
const REQUEST: &str = "req:";

/// How long a request row stays, counted back from the newest one.  Its only
/// reader looks one hour back from its own clock; the second hour is margin
/// for inputs whose clocks are not in order.
pub const REQUEST_KEPT: Ms = 2 * HOUR;

/// Key -> time of the last receipt.  What it holds depends only on the
/// receipts put into it and their order (never on a clock), so a replay of
/// the log leaves the same rows as the live queue.
#[derive(Clone, Debug, Default)]
pub struct Receipts {
    rows: BTreeMap<String, Ms>,
    /// The request rows by time, oldest first.
    requests: BTreeSet<(Ms, String)>,
}

impl Receipts {
    pub fn get(&self, key: &str) -> Option<Ms> {
        self.rows.get(key).copied()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// In key order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Ms)> {
        self.rows.iter()
    }

    /// Write a receipt (create or overwrite) and drop the requests that are
    /// too old next to the newest one.
    pub fn put(&mut self, key: String, at: Ms) {
        let old = self.rows.insert(key.clone(), at);
        if !key.starts_with(REQUEST) {
            return;
        }
        if let Some(old) = old {
            self.requests.remove(&(old, key.clone()));
        }
        self.requests.insert((at, key));
        let Some(cutoff) = self.requests.last().map(|(newest, _)| newest - REQUEST_KEPT) else { return };
        while self.requests.first().is_some_and(|(at, _)| *at < cutoff) {
            if let Some((_, key)) = self.requests.pop_first() {
                self.rows.remove(&key);
            }
        }
    }
}

/// A snapshot's rows.  The newest request is found first, so the old rows of
/// a snapshot written before they expired are never inserted.
impl FromIterator<(String, Ms)> for Receipts {
    fn from_iter<I: IntoIterator<Item = (String, Ms)>>(rows: I) -> Receipts {
        let rows: Vec<(String, Ms)> = rows.into_iter().collect();
        let newest = rows.iter().filter(|(k, _)| k.starts_with(REQUEST)).map(|(_, at)| *at).max();
        let mut out = Receipts::default();
        for (key, at) in rows {
            if key.starts_with(REQUEST) && newest.is_some_and(|n| at < n - REQUEST_KEPT) {
                continue;
            }
            out.put(key, at);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(r: &Receipts) -> Vec<&str> {
        r.iter().map(|(k, _)| k.as_str()).collect()
    }

    #[test]
    fn old_requests_go_and_everything_else_stays() {
        let mut r = Receipts::default();
        r.put("lane_cap:amy".into(), 0);
        r.put("req:a:1".into(), 0);
        r.put("req:b:2".into(), HOUR);
        r.put("req:c:3".into(), REQUEST_KEPT);
        assert_eq!(keys(&r), ["lane_cap:amy", "req:a:1", "req:b:2", "req:c:3"], "two hours old still counts");
        r.put("req:d:4".into(), REQUEST_KEPT + 1);
        assert_eq!(keys(&r), ["lane_cap:amy", "req:b:2", "req:c:3", "req:d:4"]);
        // Asking again keeps the row alive.
        r.put("req:b:2".into(), REQUEST_KEPT + 1);
        r.put("req:e:5".into(), 2 * REQUEST_KEPT + 1);
        assert_eq!(keys(&r), ["lane_cap:amy", "req:b:2", "req:d:4", "req:e:5"]);
        assert_eq!(r.get("req:b:2"), Some(REQUEST_KEPT + 1));
        // A receipt of another kind moves no clock.
        r.put("arm_rate:quality".into(), 100 * REQUEST_KEPT);
        assert_eq!(r.len(), 5);
    }

    #[test]
    fn a_request_out_of_order_changes_nothing_else() {
        let mut r = Receipts::default();
        r.put("req:a:1".into(), 10 * HOUR);
        r.put("req:b:2".into(), 9 * HOUR);
        r.put("req:c:3".into(), HOUR);
        assert_eq!(keys(&r), ["req:a:1", "req:b:2"]);
    }

    #[test]
    fn a_snapshot_with_old_rows_shrinks_to_what_the_live_queue_holds() {
        let mut live = Receipts::default();
        let mut every = BTreeMap::new();
        for i in 0..500i64 {
            let (key, at) = (format!("req:10.0.0.{}:{}", i % 7, i % 90), i * HOUR / 20);
            live.put(key.clone(), at);
            every.insert(key, at);
        }
        live.put("arm_rate:x".into(), 1);
        every.insert("arm_rate:x".to_string(), 1);
        let back: Receipts = every.into_iter().collect();
        assert_eq!(back.iter().collect::<Vec<_>>(), live.iter().collect::<Vec<_>>());
        assert_eq!(back.requests, live.requests);
        assert!(live.len() < 60);
    }
}
