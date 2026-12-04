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
