//! The shadow inside the follower's process: a thread that runs a pass
//! every `every` seconds over the follower's store reader.
//!
//! The follower owns the store (one writer, no read-only open), so the pass
//! has to read through its [`av2_store::Reader`].  The follower tells the
//! thread what it applies through a [`Feed`]: the keys v1 touched (landed
//! positions and positions created) and its cursor after each poll.  The
//! thread reads v1 on its own ssh session (one per pass) and never writes
//! to the store.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::obs::{Ids, now_unix};
use crate::pass;
use crate::v1::{V1Bodies, V1Rows};

/// The most touched keys kept between two passes (newest first).
pub const TOUCHED_CAP: usize = 20_000;

/// What the follower hands the shadow thread.
#[derive(Default)]
pub struct Feed {
    touched: Mutex<VecDeque<String>>,
    cursor: Mutex<Option<Ids>>,
    stop: AtomicBool,
}

impl Feed {
    pub fn new() -> Arc<Feed> {
        Arc::new(Feed::default())
    }

    /// After a poll is applied: the keys it touched and the cursor (the
    /// follower's last ids per table, as applied, and the time).
    pub fn applied<'a>(&self, keys: impl IntoIterator<Item = &'a str>, cursor: Ids) {
        let mut t = self.touched.lock().unwrap();
        for k in keys {
            if crate::v1::is_key(k) {
                t.push_front(k.to_string());
            }
        }
        t.truncate(TOUCHED_CAP);
        *self.cursor.lock().unwrap() = Some(cursor);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    fn take_touched(&self) -> Vec<String> {
        let mut t = self.touched.lock().unwrap();
        let mut seen = std::collections::HashSet::new();
        t.drain(..).filter(|k| seen.insert(k.clone())).collect()
    }

    fn cursor(&self) -> Option<Ids> {
        self.cursor.lock().unwrap().clone()
    }
}

/// How the thread runs.
#[derive(Clone, Debug)]
pub struct LiveConfig {
    pub pass: pass::Config,
    pub every: Duration,
    /// First pass this long after start (let the follower catch up first).
    pub first_after: Duration,
    pub v1_host: String,
    pub ssh_key: String,
    /// v1's public API for served answers (`None`: rows and edges only).
    pub v1_api: Option<String>,
    pub api_rate: f64,
    /// Skip passes in production's backup window (04:30-07:15 UTC).
    pub backup_window: bool,
    /// Days of raw attempts kept (`files::compact`).
    pub keep_days: u64,
}

/// Start the thread.  It stops after the pass in progress once
/// [`Feed::stop`] is called.  Each pass prints one JSON line on stderr
/// (`{"stage":"shadow",...}`) and appends to `<out>/passes.jsonl`.
pub fn spawn(cfg: LiveConfig, reader: av2_store::Reader, feed: Arc<Feed>) -> std::io::Result<std::thread::JoinHandle<()>> {
    let (host, key, api, rate) = (cfg.v1_host.clone(), cfg.ssh_key.clone(), cfg.v1_api.clone(), cfg.api_rate);
    spawn_with(cfg, reader, feed, move || {
        let rows: Box<dyn V1Rows> = Box::new(crate::v1::SshPsql::new(&host, &key, Duration::from_secs(60)));
        let bodies = api.as_deref().map(|b| Box::new(crate::v1::PublicApi::new(b, rate)) as Box<dyn V1Bodies>);
        (rows, bodies)
    })
}

/// [`spawn`] with any v2 reader and any v1 sources (`make_v1` is called once
/// per pass: one ssh session per pass in production).
pub fn spawn_with<R, F>(cfg: LiveConfig, reader: R, feed: Arc<Feed>, make_v1: F) -> std::io::Result<std::thread::JoinHandle<()>>
where
    R: pass::V2Read + Send + 'static,
    F: Fn() -> (Box<dyn V1Rows>, Option<Box<dyn V1Bodies>>) + Send + 'static,
{
    std::thread::Builder::new().name("av2-shadow".into()).spawn(move || {
        let rules = match crate::compare::BodyRules::default_rules() {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("{{\"stage\":\"shadow\",\"error\":{}}}", serde_json::json!(format!("normalize.json: {e}")));
                None
            }
        };
        let mut next = std::time::Instant::now() + cfg.first_after;
        loop {
            while std::time::Instant::now() < next {
                if feed.stop.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            next = std::time::Instant::now() + cfg.every;
            let now = now_unix();
            if cfg.backup_window && pass::in_backup_window(now) {
                continue;
            }
            let lock = match pass::Lock::take(&cfg.pass.out, now, 3 * 3600) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{{\"stage\":\"shadow\",\"skipped\":{}}}", serde_json::json!(e));
                    continue;
                }
            };
            let (mut rows, mut api) = make_v1();
            let cursor_feed = feed.clone();
            let mut v2_ids = move || cursor_feed.cursor();
            let mut pcfg = cfg.pass.clone();
            if api.is_none() {
                pcfg.bodies = 0;
            }
            let mut inp = pass::Inputs {
                v1_rows: rows.as_mut(),
                // A coercion per element: `as_deref_mut` would keep the
                // boxes' 'static object lifetime and pin every borrow to it.
                v1_bodies: api.as_mut().map(|b| b.as_mut() as &mut dyn V1Bodies),
                v2: &reader,
                v2_ids: &mut v2_ids,
                touched: feed.take_touched(),
                body_rules: rules.as_ref(),
            };
            match pass::run(&pcfg, &mut inp, now) {
                Ok(s) => {
                    let mut v = serde_json::to_value(&s).unwrap_or_default();
                    v["stage"] = serde_json::json!("shadow");
                    eprintln!("{v}");
                }
                Err(e) => eprintln!("{{\"stage\":\"shadow\",\"error\":{}}}", serde_json::json!(e)),
            }
            // Closed days compressed, old detail dropped (cheap when there is nothing to do).
            match crate::files::compact(&cfg.pass.out, &crate::obs::day_of(now), cfg.keep_days) {
                Ok(c) if !c.compressed.is_empty() || !c.deleted.is_empty() => eprintln!(
                    "{{\"stage\":\"shadow\",\"compacted\":{},\"bytes\":[{},{}],\"deleted\":{}}}",
                    serde_json::json!(c.compressed),
                    c.bytes_before,
                    c.bytes_after,
                    serde_json::json!(c.deleted)
                ),
                Ok(_) => {}
                Err(e) => eprintln!("{{\"stage\":\"shadow\",\"error\":{}}}", serde_json::json!(e)),
            }
            drop(lock);
        }
    })
}

/// The output directory's default under a store: `<store>/../shadow`.
pub fn default_out(store: &std::path::Path) -> PathBuf {
    store.parent().map(|p| p.join("shadow")).unwrap_or_else(|| PathBuf::from("shadow"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feed_keeps_the_newest_keys_once() {
        let f = Feed::new();
        let k = |c: char| std::iter::repeat_n(c, 64).collect::<String>();
        let (a, b) = (k('a'), k('b'));
        f.applied([a.as_str(), b.as_str(), "not-a-key"], Ids { edge: 1, job: 2, event: 3, at_unix: 4 });
        f.applied([a.as_str()], Ids { edge: 5, job: 6, event: 7, at_unix: 8 });
        assert_eq!(f.take_touched(), vec![a.clone(), b.clone()]);
        assert!(f.take_touched().is_empty());
        assert_eq!(f.cursor().map(|c| c.job), Some(6));
    }
}
