//! `AV2_SMALL_FIRST=2-12`: the first search of a position with 12 pieces or
//! fewer is 8M nodes.  A binary of its own, because the switch is
//! process-wide and the other tests run with it off.

mod common;

use av2_queue::budget::{first_search, parse_small_first, request_sizes, set_small_first, small_first};
use av2_queue::consts::FIRST_SEARCH_NODES;
use av2_queue::*;
use common::*;

const B8: u64 = 8_000_000;

fn ask(h: &mut H, pos: u64, f: impl FnOnce(&mut RequestReq)) -> RequestOut {
    let mut r = RequestReq { now: h.now, account: "ana".into(), pos, ..Default::default() };
    f(&mut r);
    match h.apply(Input::Request(r)).output {
        Output::Request(o) => o,
        other => panic!("{other:?}"),
    }
}

fn budget(h: &H, pos: u64) -> u64 {
    h.q.live_tasks_of(pos)[0].budget
}

#[test]
fn the_first_search_of_an_endgame_is_small() {
    assert_eq!((small_first(), first_search(|| Some(5))), (None, FIRST_SEARCH_NODES), "off by default");
    for (raw, want) in [("", None), ("0", None), ("all", Some((2, 32))), (" 2-12 ", Some((2, 12)))] {
        assert_eq!(parse_small_first(raw), Ok(want), "{raw}");
    }
    for raw in ["12", "12-2", "1-40", "x-3"] {
        assert!(parse_small_first(raw).is_err(), "{raw}");
    }
    set_small_first(Some((2, 12)));
    assert_eq!([12, 13].map(|n| first_search(|| Some(n))), [B8, B64]);
    assert_eq!((first_search(|| None), request_sizes()[0]), (B64, B8));

    let mut h = H::new();
    let (few, many, asked, line) = (h.pos(), h.pos(), h.pos(), h.pos());
    for (pos, n) in [(few, 7), (many, 20), (asked, 7), (line, 7)] {
        h.env.men.insert(pos, n);
    }
    ask(&mut h, few, |_| {});
    ask(&mut h, many, |_| {});
    // A size somebody chose stays as it is.
    ask(&mut h, asked, |r| r.budget_floor = Some(B64));
    assert_eq!([few, many, asked].map(|p| budget(&h, p)), [B8, B64, B64]);
    // 8M can be picked on every position, but not after a longer search.
    let (picked, deeper) = (h.pos(), h.pos());
    h.env.men.insert(picked, 20);
    h.env.men.insert(deeper, 20);
    h.env.info(deeper).visits = 1;
    h.env.ladders.insert(deeper, Ladder { bought: Some(B64), searched: Some(B64) });
    ask(&mut h, picked, |r| r.budget_floor = Some(B8));
    ask(&mut h, deeper, |r| r.budget_floor = Some(B8));
    assert_eq!([picked, deeper].map(|p| budget(&h, p)), [B8, B128]);
    // "Verify PV" buys the same first search.
    let now = h.now;
    let bought = h.apply(Input::VerifyBuy { now, account: "ana".into(), pos: line, route: String::new() }).output;
    assert_eq!(bought, Output::VerifyBuy { state: VerifyState::Queued, budget: B8 });

    // Searched at 8M: enough for who asks for what is missing, and the next
    // request goes to 64M.
    let done = h.pos();
    h.env.men.insert(done, 7);
    h.env.info(done).visits = 1;
    h.env.ladders.insert(done, Ladder { bought: Some(B8), searched: Some(B8) });
    assert_eq!(ask(&mut h, done, |r| r.only_if_missing = true).status, "already-analyzed");
    ask(&mut h, done, |_| {});
    assert_eq!(budget(&h, done), B64);
}
