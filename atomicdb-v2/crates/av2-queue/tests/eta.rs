//! Estimated time of a request (v1 `live_request._wait_text` /
//! `_seconds_left`, restored in v2): the pace read from the `served` index,
//! the one-pass place map, and the countdown of a running search.

mod common;
use av2_queue::consts::*;
use av2_queue::eta::*;
use av2_queue::*;
use common::*;

/// The map gives every row the place `queue_ahead` gives it alone, in one
/// pass; rows that are not waiting USER rows are absent.
#[test]
fn the_place_map_agrees_with_queue_ahead() {
    let mut h = H::new();
    let mut ids = Vec::new();
    for (acct, b) in [("a", B128), ("b", B2), ("a", B2), ("c", B128), ("b", B128), ("c", B2), ("a", B128), ("", B128)] {
        ids.push(h.user(acct, b));
    }
    let auto = h.auto(B128);
    let running = h.user("d", B128);
    // Lease the first served row so a LEASED one is in the band too.
    let first = h.lease("w", "m#1").unwrap();
    let mut asked = ids.clone();
    asked.extend([auto, running, 999_999]);
    let map = h.q.queue_ahead_map(&asked, h.now, &h.env);
    for id in &asked {
        assert_eq!(map.get(id).copied(), h.q.queue_ahead(*id, h.now, &h.env), "task {id}");
    }
    assert!(!map.contains_key(&auto) && !map.contains_key(&first) && !map.contains_key(&999_999));
    assert!(h.q.queue_ahead_map(&[], h.now, &h.env).is_empty());
}

/// The whole-band merge the cache keeps gives every waiting row the place
/// `queue_ahead` gives it, and nothing else; a place read later moves up by
/// the requests served since the merge.
#[test]
fn the_cached_places_agree_with_queue_ahead() {
    let mut h = H::new();
    let mut ids = Vec::new();
    for (acct, b) in [("a", B128), ("b", B2), ("a", B2), ("c", B128), ("b", B128), ("c", B2), ("a", B128), ("", B128)] {
        ids.push(h.user(acct, b));
    }
    let auto = h.auto(B128);
    let first = h.lease("w", "m#1").unwrap();
    let places = h.q.queue_places(h.now, &h.env);
    for id in ids.iter().chain([&auto]) {
        assert_eq!(places.get(id).copied(), h.q.queue_ahead(*id, h.now, &h.env), "task {id}");
    }
    assert!(!places.contains_key(&first) && !places.contains_key(&auto));
    assert_eq!(places.len(), ids.len() - 1);
    // Cached at `at`; two more served since: every place moves up by two.
    let cached = Places { at: h.now, map: places };
    let last = *ids.iter().max_by_key(|id| cached.map.get(id).map(|p| p.0)).unwrap();
    let before = cached.ahead(last, cached.served_since(&h.q, h.now)).unwrap();
    h.advance(SECOND);
    h.serve("w", 2);
    let since = cached.served_since(&h.q, h.now);
    assert_eq!(since, 2);
    assert_eq!(cached.ahead(last, since), Some(before - 2));
    assert_eq!(h.q.queue_ahead(last, h.now, &h.env).map(|p| p.0), Some(before - 2), "and the fresh merge agrees");
}

/// The cost of the merge the cache pays once per ttl, on a 20,000-row
/// waiting queue (50 accounts, mixed budgets).  Ignored by default (it
/// times, it does not check):
/// `cargo test -p av2-queue --test eta -- --ignored --nocapture merge_timing`.
#[test]
#[ignore]
fn merge_timing_on_a_large_queue() {
    let mut h = H::new();
    let budgets = [B128, B128, B128, B2, B10];
    for i in 0..20_000usize {
        let acct = format!("acct{}", i % 50);
        h.user(&acct, budgets[i % budgets.len()]);
    }
    for _ in 0..200 {
        h.auto(B128);
    }
    let _warm = h.q.queue_places(h.now, &h.env);
    let mut ms = Vec::new();
    for _ in 0..10 {
        let t = std::time::Instant::now();
        let p = h.q.queue_places(h.now, &h.env);
        ms.push(t.elapsed().as_secs_f64() * 1e3);
        assert_eq!(p.len(), 20_000);
    }
    ms.sort_by(|a, b| a.total_cmp(b));
    let one = {
        let last = h.q.max_task_id() - 200;
        let t = std::time::Instant::now();
        h.q.queue_ahead(last, h.now, &h.env);
        t.elapsed().as_secs_f64() * 1e3
    };
    let starts = {
        let t = std::time::Instant::now();
        let n = h.q.user_starts_since(h.now, WAIT_RATE_WINDOW);
        (n, t.elapsed().as_secs_f64() * 1e6)
    };
    eprintln!(
        "{{\"stage\":\"queue_places\",\"pending_user\":20000,\"min_ms\":{:.2},\"median_ms\":{:.2},\"max_ms\":{:.2},\"queue_ahead_one_ms\":{one:.2},\"user_starts_since_us\":{:.1}}}",
        ms[0],
        ms[ms.len() / 2],
        ms[ms.len() - 1],
        starts.1
    );
}

/// An account's own wait: its requests before this one, at the pace the
/// workers started that account's requests, whatever the others get.
#[test]
fn an_account_waits_at_its_own_pace() {
    let mut h = H::new();
    for _ in 0..30 {
        h.user("busy", B128);
    }
    h.drain("w", 30);
    for _ in 0..4 {
        h.user("quiet", B128);
    }
    h.drain("w", 4);
    let starts = h.q.starts_by_account(h.now);
    assert_eq!((starts.get("busy"), starts.get("quiet"), starts.get("none")), (Some(&30), Some(&4), None));
    let ids: Vec<u64> = (0..8).map(|_| h.user("quiet", B128)).collect();
    let places = Places { at: h.now, map: h.q.queue_places(h.now, &h.env) };
    let mut own: Vec<usize> = ids.iter().map(|&id| places.own_ahead(id).unwrap()).collect();
    own.sort();
    assert_eq!(own, (0..8).collect::<Vec<_>>());
    assert_eq!(own_wait_secs(8, 4), Some(2 * 3600), "eight at four an hour");
    assert_eq!(own_wait_secs(8, 30), Some(960));
    assert_eq!(own_wait_secs(8, 2), None, "two starts are not a pace");
    h.advance(OWN_RATE_WINDOW + 1);
    assert!(h.q.starts_by_account(h.now).is_empty(), "an hour later nothing counts");
}

/// The pace counts USER leases in the window only: AUTO rows, and leases
/// older than the window, do not count.
#[test]
fn the_pace_counts_user_starts_in_the_window() {
    let mut h = H::new();
    for _ in 0..5 {
        h.user("a", B128);
    }
    // Completed, so the silent-lease recycle cannot serve them again later.
    h.drain("w", 5);
    assert_eq!(h.q.user_starts_since(h.now, WAIT_RATE_WINDOW), 5);
    h.advance(WAIT_RATE_WINDOW);
    for _ in 0..3 {
        h.user("a", B128);
    }
    h.auto(B128);
    h.serve("w", 4);
    assert_eq!(h.q.user_starts_since(h.now, WAIT_RATE_WINDOW), 3, "old starts and AUTO rows are not the pace");
    // Below the sample there is no estimate at all.
    assert_eq!(h.q.wait_estimate(10, h.now), None);
}

/// With a measured pace the wait is `ahead / rate`; completed rows still
/// count as started (they stay in the index for the served window).
#[test]
fn the_wait_follows_the_measured_pace() {
    let mut h = H::new();
    for _ in 0..30 {
        h.user("a", B128);
    }
    // 30 starts, then all completed, inside ten minutes.
    let served = h.drain("w", 30);
    assert_eq!(served.len(), 30);
    assert_eq!(h.q.user_starts_since(h.now, WAIT_RATE_WINDOW), 30);
    // 30 per 600 s: one every 20 s.
    assert_eq!(h.q.wait_estimate(0, h.now), Some(0));
    assert_eq!(h.q.wait_estimate(9, h.now), Some(180));
    assert_eq!(eta_text(h.q.wait_estimate(9, h.now)), "~3 min");
}

/// A running search counts down from its slot's live speed, and says
/// nothing once that speed is stale.
#[test]
fn a_running_search_counts_down_from_the_live_speed() {
    let mut h = H::new();
    let id = h.user("a", B128);
    assert_eq!(h.q.run_estimate(h.t(id), h.now), None, "not running yet");
    let got = h.lease("w", "m#1").unwrap();
    assert_eq!(got, id);
    assert_eq!(h.q.run_estimate(h.t(id), h.now), None, "no speed reported yet");
    h.advance(28 * SECOND);
    let token = h.t(id).token.clone();
    h.apply(Input::Heartbeat(HeartbeatReq {
        now: h.now,
        account: "w".into(),
        machine: "m#1".into(),
        task: Some(id),
        token,
        nps: 1_000_000,
        ..Default::default()
    }));
    assert_eq!(h.q.run_estimate(h.t(id), h.now), Some(100));
    h.advance(NPS_FRESH + SECOND);
    assert_eq!(h.q.run_estimate(h.t(id), h.now), None, "a stale speed promises nothing");
}
