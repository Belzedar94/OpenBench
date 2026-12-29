//! Community backlogs: adoption, verdicts, minting on the slot, subscriptions
//! and the top-up (Q-6.42 .. Q-6.45).  Ports of `test_backlog.py`; each test
//! names the v1 tests it ports.  `patch.object(backlog, 'ADOPT_WAITING_MAX')`
//! and `patch('atomicdb.views.REQUEST_QUEUE_MAX')` are `QueueConfig::limits`.

mod common;
use av2_model::Status;
use av2_queue::backlog::*;
use av2_queue::budget::{multipv_for, rung_matching};
use av2_queue::consts::*;
use av2_queue::*;
use common::*;
use serde_json::{Value, json};

/// The five legal moves of `4k3/8/8/8/8/8/8/4K3 w - - 0 1`.
const MOVES: [&str; 5] = ["e1d1", "e1d2", "e1e2", "e1f2", "e1f1"];
const SEARCHED: u64 = 128_001_500;
const ONCE: u64 = 128_001_500;
const TWICE: u64 = 2 * ONCE;
const QUICK: u64 = 32_000_100;

fn raw(depth: u32, nodes: u64, uci: &str, score: i64) -> String {
    format!("info depth {depth} seldepth {} multipv 1 score cp {score} nodes {nodes} nps 6000000 time 21000 pv {uci}", depth + 9)
}

/// v1 `_lines(count, depth, nodes)`.
fn lines(count: usize, depth: u32, nodes: u64) -> Value {
    let mut v: Vec<Value> = MOVES[..count]
        .iter()
        .enumerate()
        .map(|(i, m)| json!({"move": m, "eval_cp": 30 - i as i64, "mate": null, "pv": [m], "raw": raw(depth, nodes, m, 30 - i as i64)}))
        .collect();
    v[0]["_budget"] = json!(nodes);
    Value::Array(v)
}

struct B {
    h: H,
    active: Vec<String>,
}

impl B {
    fn new() -> B {
        B { h: H::new(), active: vec!["moky".into(), "torom".into()] }
    }
    fn limits(&mut self, f: impl FnOnce(&mut RuleLimits)) {
        self.h.config(|c| f(&mut c.limits));
    }
    /// v1 `_pos(name, lines, visits)`: an open position with the FEN above.
    fn pos(&mut self, lines: Value, visits: i32) -> u64 {
        let p = self.h.pos();
        self.h.env.info(p).visits = visits;
        self.h.env.analysis.insert(p, lines);
        self.h.env.legal_counts.insert(p, 5);
        p
    }
    fn short(&mut self) -> u64 {
        self.pos(lines(2, 24, SEARCHED), 1)
    }
    fn shallow(&mut self) -> u64 {
        self.pos(lines(5, 15, SEARCHED), 1)
    }
    /// v1 `_win`: searched once at 128M, White to move at +35.
    fn win(&mut self, eval: i32) -> u64 {
        let p = self.pos(lines(1, 24, SEARCHED), 1);
        let i = self.h.env.info(p);
        i.nodes_invested = ONCE;
        i.eval_cp = Some(eval);
        p
    }
    /// v1 `_deep`: searched twice, White to move at +30.
    fn deep(&mut self, eval: Option<i32>) -> u64 {
        let p = self.pos(lines(1, 24, SEARCHED), 2);
        let i = self.h.env.info(p);
        i.nodes_invested = TWICE;
        i.eval_cp = eval;
        p
    }
    /// v1 `_quick`: shown search of 32M at depth 12.
    fn quick(&mut self, depth: u32, nodes: u64, visits: i32) -> u64 {
        self.pos(lines(5, depth, nodes), visits)
    }
    fn offer(&mut self, backlog: &str, positions: &[u64]) -> Output {
        self.h.apply(Input::BacklogLoad { now: self.h.now, backlog: backlog.into(), positions: positions.to_vec() }).output
    }
    fn adopt_full(&mut self, user: &str, backlog: &str, size: i64) -> (Adoption, Applied) {
        let a = self.h.apply(Input::BacklogAdopt { now: self.h.now, account: user.into(), backlog: backlog.into(), size });
        match &a.output {
            Output::Adoption(o) => (o.clone(), a),
            o => panic!("{o:?}"),
        }
    }
    fn adopt(&mut self, user: &str, backlog: &str, size: i64) -> Adoption {
        self.adopt_full(user, backlog, size).0
    }
    fn subscribe(&mut self, user: &str, backlog: &str, size: i64) -> String {
        self.h.status(Input::BacklogSubscribe { now: self.h.now, account: user.into(), backlog: backlog.into(), size })
    }
    fn top_up_with(&mut self, max: Option<usize>, steps: Option<usize>) -> (TopUpSummary, Applied) {
        let a = self.h.apply(Input::BacklogTopUp {
            now: self.h.now,
            active_accounts: self.active.clone(),
            max_subscriptions: max,
            step_budget: steps,
        });
        match &a.output {
            Output::TopUp(s) => (s.clone(), a),
            o => panic!("{o:?}"),
        }
    }
    fn top_up(&mut self) -> TopUpSummary {
        self.top_up_with(None, None).0
    }
    fn tasks(&self) -> Vec<Task> {
        self.h.q.tasks().cloned().collect()
    }
    fn of(&self, user: &str, arm: &str) -> Vec<Task> {
        self.h.q.tasks().filter(|t| t.requested_by == user && t.arm == arm && t.source == Source::User).cloned().collect()
    }
    fn task_on(&self, pos: u64) -> Task {
        let v: Vec<&Task> = self.h.q.tasks().filter(|t| t.pos == pos).collect();
        assert_eq!(v.len(), 1, "tasks on {pos}: {v:?}");
        v[0].clone()
    }
    fn items(&self, state: ItemState) -> Vec<BacklogItem> {
        self.h.q.backlog_items().filter(|i| i.state == state).cloned().collect()
    }
    fn reasons(&self) -> std::collections::BTreeMap<u64, String> {
        self.items(ItemState::Dropped).into_iter().map(|i| (i.pos, i.reason)).collect()
    }
    /// A task row on `pos` (v1 `AnalysisTask.objects.create(...)`).
    fn task(&mut self, pos: u64, budget: u64, f: impl FnOnce(&mut Task)) -> u64 {
        self.h.row(budget, |t| {
            t.pos = pos;
            f(t);
        })
    }
    /// v1 `AnalysisTask.objects.filter(...).update(state=COMPLETED)`.
    fn complete_rows(&mut self, ids: &[u64]) {
        for id in ids {
            let mut t = self.h.t(*id).clone();
            t.state = TState::Completed;
            self.h.q.import_task(t);
        }
    }
    fn sub(&self, user: &str, backlog: &str) -> BacklogSub {
        self.h.q.backlog_subscription(user, backlog).cloned().unwrap()
    }
}

fn reasons_of(pairs: &[(u64, &str)]) -> std::collections::BTreeMap<u64, String> {
    pairs.iter().map(|(p, r)| (*p, r.to_string())).collect()
}

// ---------------------------------------------------------------- adopting (Q-6.42, Q-6.44)

/// test_backlog.py::Adopting::test_a_batch_becomes_the_adopters_requests
/// test_backlog.py::CountsAndBox::test_counts_left_adopted_and_adopters
#[test]
fn a_batch_becomes_the_adopters_requests() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..30).map(|i| b.pos(lines(2, 24, SEARCHED), i % 2)).collect();
    b.offer(LOST_LINES, &ps);
    let o = b.adopt("moky", LOST_LINES, 25);
    assert_eq!((o.status.as_str(), o.adopted), ("adopted", 25));
    let tasks = b.tasks();
    assert_eq!(tasks.len(), 25);
    for t in &tasks {
        assert_eq!((t.source, t.state, t.requested_by.as_str(), t.arm.as_str()), (Source::User, TState::Pending, "moky", "relines"));
        assert_eq!((t.budget, t.multipv), (128_640_000, 5));
        assert_eq!(t.generation, b.h.env.info(t.pos).visits);
        assert!(t.requested_at.is_some());
    }
    let adopted = b.items(ItemState::Adopted);
    assert_eq!(adopted.len(), 25);
    assert!(adopted.iter().all(|i| i.adopted_by == "moky"));
    let mut ids: Vec<u64> = adopted.iter().map(|i| i.task.unwrap()).collect();
    ids.sort();
    assert_eq!(ids, tasks.iter().map(|t| t.id).collect::<Vec<_>>());
    b.adopt("torom", LOST_LINES, 25);
    assert_eq!(b.h.q.backlog_counts()[LOST_LINES], (0, 30, 2, 0));
}

/// test_backlog.py::Adopting::test_the_price_beats_the_search_it_redoes
/// test_backlog.py::DeepWins::test_the_bid_stays_on_the_512m_rung (constants)
/// test_backlog.py::BestLine::test_the_new_search_replaces_the_shown_one
#[test]
fn the_price_beats_the_search_it_redoes() {
    const { assert!(ADOPT_BUDGET > SEARCHED) };
    assert_eq!(ADOPT_BUDGET, 128_640_000);
    assert_eq!(rung_matching(ADOPT_BUDGET), 128_000_000);
    assert_eq!(DEEP_BUDGET, 514_560_000);
    const { assert!(ADOPT_BUDGET >= REPAIR_MIN_NODES) };
    assert!(!off_rung(BEST_LINE, Some(&lines(5, 12, QUICK)), None));
}

/// test_backlog.py::Adopting::test_shallow_positions_get_the_house_width_of_a_revisit
#[test]
fn shallow_positions_get_the_house_width_of_a_revisit() {
    let mut b = B::new();
    let first = b.pos(lines(5, 15, SEARCHED), 1);
    let later = b.pos(lines(5, 15, SEARCHED), 4);
    b.offer(SHALLOW, &[first, later]);
    assert_eq!(b.adopt("moky", SHALLOW, 25).adopted, 2);
    assert_eq!(b.task_on(first).multipv, multipv_for(1, Some(ADOPT_BUDGET), false, None));
    assert_eq!(b.task_on(later).multipv, multipv_for(4, Some(ADOPT_BUDGET), false, None));
    assert_eq!(b.task_on(first).arm, "shallow");
    // A USER task of its own arm: the repair arm's narrow-slot rule does not apply.
    assert_ne!(b.task_on(first).arm, ARM_REPAIR);
}

/// test_backlog.py::Adopting::test_an_empty_backlog_says_so
/// test_backlog.py::Caps::test_only_the_offered_sizes
/// test_backlog.py::CountsAndBox::test_anonymous_visitors_cannot_adopt (the rule part)
#[test]
fn refusals_and_an_empty_backlog() {
    let mut b = B::new();
    let o = b.adopt("moky", LOST_LINES, 25);
    assert_eq!((o.status.as_str(), o.adopted), ("empty", 0));
    let p = b.short();
    b.offer(LOST_LINES, &[p]);
    assert_eq!(b.adopt("moky", LOST_LINES, 1000).status, "bad-request");
    assert_eq!(b.adopt("moky", "nope", 25).status, "bad-request");
    assert_eq!(b.adopt("", LOST_LINES, 25).status, "sign-in");
    assert!(b.tasks().is_empty());
}

// ---------------------------------------------------------------- recheck at adoption (Q-6.43)

/// test_backlog.py::RecheckAtAdoption::test_closed_done_queued_and_deep_positions_leave_the_list
#[test]
fn closed_done_queued_and_deep_positions_leave_the_list() {
    let mut b = B::new();
    let closed = b.short();
    b.h.env.close(closed, Status::WhiteWin);
    let dead = b.short();
    b.h.q.import_dead(dead);
    let done = b.pos(lines(5, 24, SEARCHED), 1);
    let deep = b.pos(lines(2, 24, 512_004_000), 1);
    let queued = b.short();
    let theirs = b.task(queued, B128, |t| {
        t.generation = 1;
        t.source = Source::User;
        t.requested_by = "torom".into();
    });
    let running = b.short();
    b.task(running, 8_000_000, |t| {
        t.generation = 1;
        t.state = TState::Leased;
        t.machine = "box".into();
        t.leased_at = Some(T0);
        t.attempts = 1;
    });
    let good = b.short();
    b.offer(LOST_LINES, &[closed, dead, done, deep, queued, running, good]);
    let o = b.adopt("moky", LOST_LINES, 25);
    assert_eq!((o.adopted, o.dropped), (1, 6));
    assert_eq!(
        b.reasons(),
        reasons_of(&[(closed, "closed"), (dead, "closed"), (done, "done"), (deep, "deep"), (queued, "queued"), (running, "queued")])
    );
    assert_eq!(b.h.t(theirs).requested_by, "torom");
    assert_eq!(b.of("moky", "relines").iter().map(|t| t.pos).collect::<Vec<_>>(), vec![good]);
}

/// test_backlog.py::RecheckAtAdoption::test_a_short_search_at_the_adoption_budget_is_still_offered
#[test]
fn a_short_search_at_the_adoption_budget_is_still_offered() {
    let mut b = B::new();
    let shown = ADOPT_BUDGET + 68;
    let again = b.pos(lines(2, 24, shown), 1);
    b.offer(LOST_LINES, &[again]);
    let o = b.adopt("moky", LOST_LINES, 25);
    assert_eq!((o.adopted, o.dropped), (1, 0));
    let t = b.task_on(again);
    assert!(t.budget > shown);
    assert_eq!(rung_matching(t.budget), 128_000_000);
    assert_eq!(t.multipv, LOST_LINES_MULTIPV);
}

/// test_backlog.py::RecheckAtAdoption::test_a_restricted_search_is_not_short
#[test]
fn a_restricted_search_is_not_short() {
    let mut b = B::new();
    let narrow = b.pos(lines(1, 24, SEARCHED), 1);
    b.h.env.passes.insert(narrow, json!([{"showcase": true, "restricted": true, "lines": 1}]));
    b.offer(LOST_LINES, &[narrow]);
    let o = b.adopt("moky", LOST_LINES, 25);
    assert_eq!((o.adopted, o.dropped), (0, 1));
    assert_eq!(b.items(ItemState::Dropped)[0].reason, "done");
}

/// The four promotions with one capture lead to one position, and the engine
/// gives them one line: two lines are all there is.
#[test]
fn moves_to_one_position_are_one_line() {
    let mut b = B::new();
    let all = b.short();
    b.h.env.legal_counts.remove(&all);
    let (taken, other) = (b.shallow(), b.shallow());
    b.h.env.edges.insert(all, vec![("a7b8q".into(), taken), ("a7b8r".into(), taken), ("a7b8n".into(), taken), ("e1e2".into(), other)]);
    b.offer(LOST_LINES, &[all]);
    let o = b.adopt("moky", LOST_LINES, 25);
    assert_eq!((o.adopted, o.dropped), (0, 1));
    assert_eq!(b.items(ItemState::Dropped)[0].reason, "done");
}

/// test_backlog.py::RecheckAtAdoption::test_a_shallow_adoption_keeps_the_fixed_price
#[test]
fn a_shallow_adoption_keeps_the_fixed_price() {
    assert_eq!(adopt_budget(SHALLOW, Some(&lines(2, 24, SEARCHED)), None), ADOPT_BUDGET);
    assert_eq!(adopt_budget(LOST_LINES, Some(&lines(2, 24, SEARCHED)), None), ADOPT_BUDGET);
}

/// test_backlog.py::RecheckAtAdoption::test_a_batch_takes_the_next_rows_past_the_dropped_ones
#[test]
fn a_batch_takes_the_next_rows_past_the_dropped_ones() {
    let mut b = B::new();
    let mut rows: Vec<u64> = (0..10)
        .map(|_| {
            let p = b.short();
            b.h.env.close(p, Status::WhiteWin);
            p
        })
        .collect();
    rows.extend((0..30).map(|_| b.short()));
    b.offer(LOST_LINES, &rows);
    let o = b.adopt("moky", LOST_LINES, 25);
    assert_eq!((o.adopted, o.dropped), (25, 10));
    assert_eq!(b.items(ItemState::Open).len(), 5);
}

/// test_backlog.py::RecheckAtAdoption::test_a_shallow_position_already_repaired_or_deep_now_is_dropped
#[test]
fn a_shallow_position_already_repaired_or_deep_now_is_dropped() {
    let mut b = B::new();
    let repaired = b.shallow();
    b.task(repaired, 128_640_000, |t| {
        t.arm = ARM_REPAIR.into();
        t.state = TState::Completed;
        t.nodes_searched = 128_641_000;
    });
    let deepened = b.pos(lines(5, 22, SEARCHED), 1);
    let good = b.shallow();
    b.offer(SHALLOW, &[repaired, deepened, good]);
    let o = b.adopt("moky", SHALLOW, 25);
    assert_eq!((o.adopted, o.dropped), (1, 2));
}

/// The repair that ran is remembered after retention folds its row out of
/// memory (`state::REMEMBERED_ARMS`): v1 reads `AnalysisTask` rows forever.
#[test]
fn a_repair_folded_out_of_memory_still_counts() {
    let mut b = B::new();
    let repaired = b.shallow();
    let id = b.task(repaired, 128_640_000, |t| {
        t.arm = ARM_REPAIR.into();
        t.state = TState::Completed;
        t.nodes_searched = 128_641_000;
        t.machine = "box".into();
        t.completed = Some(T0);
    });
    b.h.advance(2 * HOUR);
    let a = b.h.apply(Input::Tick { now: b.h.now });
    assert!(b.h.q.task(id).is_none());
    assert!(a.deltas.contains(&Delta::ArmSearched { pos: repaired, arm: ARM_REPAIR.into() }));
    b.offer(SHALLOW, &[repaired]);
    let o = b.adopt("moky", SHALLOW, 25);
    assert_eq!((o.adopted, o.dropped), (0, 1));
    assert_eq!(b.items(ItemState::Dropped)[0].reason, "done");
}

/// test_backlog.py::RecheckAtAdoption::test_a_server_search_waiting_on_the_slot_becomes_the_request
#[test]
fn a_server_search_waiting_on_the_slot_becomes_the_request() {
    let mut b = B::new();
    let p = b.short();
    let drip = b.task(p, B128, |t| {
        t.generation = 1;
        t.source = Source::Fill;
        t.arm = "relines".into();
    });
    b.offer(LOST_LINES, &[p]);
    assert_eq!(b.adopt("moky", LOST_LINES, 25).adopted, 1);
    let t = b.h.t(drip);
    assert_eq!((t.source, t.requested_by.as_str(), t.arm.as_str(), t.budget), (Source::User, "moky", "relines", 128_640_000));
    assert!(t.requested_at.is_some());
    assert_eq!(b.tasks().len(), 1);
}

/// test_backlog.py::RecheckAtAdoption::test_a_withdrawn_row_on_the_slot_comes_back_as_the_request
#[test]
fn a_withdrawn_row_on_the_slot_comes_back_as_the_request() {
    let mut b = B::new();
    let p = b.short();
    let old = b.task(p, B512, |t| {
        t.generation = 1;
        t.source = Source::User;
        t.requested_by = "torom".into();
        t.state = TState::Cancelled;
    });
    b.offer(LOST_LINES, &[p]);
    assert_eq!(b.adopt("moky", LOST_LINES, 25).adopted, 1);
    let t = b.h.t(old);
    assert_eq!((t.state, t.requested_by.as_str(), t.budget, t.arm.as_str()), (TState::Pending, "moky", 128_640_000, "relines"));
}

// ---------------------------------------------------------------- caps (Q-6.42)

fn three_of_mine(b: &mut B) {
    for _ in 0..3 {
        let p = b.pos(lines(5, 24, SEARCHED), 1);
        b.task(p, B128, |t| {
            t.generation = 1;
            t.source = Source::User;
            t.requested_by = "moky".into();
        });
    }
}

/// test_backlog.py::Caps::test_a_full_queue_refuses_the_batch_with_the_usual_receipt
#[test]
fn a_full_queue_refuses_the_batch_with_the_usual_receipt() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..5).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    three_of_mine(&mut b);
    b.limits(|l| l.backlog_queue_max = 3);
    let (o, a) = b.adopt_full("moky", LOST_LINES, 25);
    assert_eq!(o.status, "queue-full");
    assert!(b.of("moky", "relines").is_empty());
    assert!(a.events.iter().any(|e| e.kind == "LANE_CAP_HIT" && e.payload["account"] == "moky"));
}

/// test_backlog.py::Caps::test_a_batch_stops_at_the_room_left_in_the_queue
#[test]
fn a_batch_stops_at_the_room_left_in_the_queue() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..30).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    b.limits(|l| l.backlog_queue_max = 10);
    assert_eq!(b.adopt("moky", LOST_LINES, 25).adopted, 10);
}

/// test_backlog.py::Caps::test_the_ceiling_of_adopted_positions_waiting
#[test]
fn the_ceiling_of_adopted_positions_waiting() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..60).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    b.limits(|l| l.adopt_waiting_max = 30.0);
    let first = b.adopt("moky", LOST_LINES, 25);
    let second = b.adopt("moky", LOST_LINES, 25);
    let third = b.adopt("moky", LOST_LINES, 25);
    let other = b.adopt("torom", LOST_LINES, 25);
    assert_eq!((first.adopted, second.adopted), (25, 5));
    assert_eq!(third.status, "adopted-full");
    assert_eq!(other.adopted, 25);
}

/// test_backlog.py::Caps::test_served_adoptions_free_the_ceiling
#[test]
fn served_adoptions_free_the_ceiling() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..40).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    b.limits(|l| l.adopt_waiting_max = 25.0);
    b.adopt("moky", LOST_LINES, 25);
    let ids: Vec<u64> = b.of("moky", "relines").iter().map(|t| t.id).collect();
    b.complete_rows(&ids);
    assert_eq!(b.adopt("moky", LOST_LINES, 25).adopted, 15);
}

// ---------------------------------------------------------------- loading

/// test_backlog.py::Loading::test_an_adopted_row_is_not_reopened_by_a_reload
/// test_backlog.py::Loading::test_the_loader_is_idempotent (the rule part)
#[test]
fn the_loader_is_idempotent() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..5).map(|_| b.short()).collect();
    assert_eq!(b.offer(LOST_LINES, &ps[2..]), Output::Loaded { added: 3, known: 0 });
    assert_eq!(b.offer(LOST_LINES, &ps), Output::Loaded { added: 2, known: 3 });
    assert_eq!(b.h.q.backlog_items().count(), 5);
    let mut b = B::new();
    let p = b.short();
    b.offer(LOST_LINES, &[p]);
    b.adopt("moky", LOST_LINES, 25);
    assert_eq!(b.offer(LOST_LINES, &[p]), Output::Loaded { added: 0, known: 1 });
    assert_eq!(b.items(ItemState::Adopted).len(), 1);
    assert_eq!(b.offer("nope", &[p]), Output::Status { status: "bad-request".into() });
}

// ---------------------------------------------------------------- clear wins

/// test_backlog.py::ClearWins::test_a_batch_buys_what_the_sweep_buys
#[test]
fn a_batch_buys_what_the_sweep_buys() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..3).map(|_| b.win(3500)).collect();
    b.offer(CLEAR_WINS, &ps);
    let o = b.adopt("moky", CLEAR_WINS, 25);
    assert_eq!((o.adopted, o.dropped), (3, 0));
    for t in b.tasks() {
        assert_eq!((t.source, t.requested_by.as_str(), t.arm.as_str()), (Source::User, "moky", "sweep16"));
        assert_eq!((t.budget, t.multipv, t.generation), (128_640_000, 1, 1));
    }
}

/// test_backlog.py::ClearWins::test_closed_done_deep_and_queued_positions_leave_the_list
#[test]
fn clear_wins_closed_done_deep_and_queued_leave_the_list() {
    let mut b = B::new();
    let closed = b.win(3500);
    b.h.env.close(closed, Status::WhiteWin);
    let dead = b.win(3500);
    b.h.q.import_dead(dead);
    let again = b.win(3500);
    b.h.env.info(again).visits = 2;
    let small = b.win(1500);
    let mated = b.win(9500);
    let deep = b.win(3500);
    b.h.env.analysis.insert(deep, lines(1, 24, 512_004_000));
    let cut_off = b.win(3500);
    let proven = b.pos(lines(5, 24, SEARCHED), 1);
    b.h.env.close(proven, Status::WhiteWin);
    b.h.env.edge(proven, "e1e2", cut_off);
    let running = b.win(3500);
    b.task(running, 128_640_000, |t| {
        t.generation = 1;
        t.source = Source::Fill;
        t.arm = "sweep16".into();
        t.state = TState::Leased;
        t.machine = "box".into();
        t.leased_at = Some(T0);
        t.attempts = 1;
    });
    let good = b.win(3500);
    b.offer(CLEAR_WINS, &[closed, dead, again, small, mated, deep, cut_off, running, good]);
    let o = b.adopt("moky", CLEAR_WINS, 25);
    assert_eq!((o.adopted, o.dropped), (1, 8));
    assert_eq!(
        b.reasons(),
        reasons_of(&[
            (closed, "closed"),
            (dead, "closed"),
            (cut_off, "closed"),
            (again, "done"),
            (small, "done"),
            (mated, "done"),
            (deep, "deep"),
            (running, "queued")
        ])
    );
    assert_eq!(b.of("moky", "sweep16")[0].pos, good);
}

/// test_backlog.py::ClearWins::test_it_bids_over_a_search_already_at_the_adoption_budget
#[test]
fn clear_wins_bid_over_a_search_already_at_the_adoption_budget() {
    let mut b = B::new();
    let shown = ADOPT_BUDGET + 68;
    let p = b.win(3500);
    b.h.env.analysis.insert(p, lines(1, 24, shown));
    b.offer(CLEAR_WINS, &[p]);
    assert_eq!(b.adopt("moky", CLEAR_WINS, 25).adopted, 1);
    let t = b.task_on(p);
    assert!(t.budget > shown);
    assert_eq!(rung_matching(t.budget), 128_000_000);
    assert_eq!(adopt_budget(CLEAR_WINS, Some(&lines(1, 24, SEARCHED)), None), 128_640_000);
}

/// test_backlog.py::ClearWins::test_a_sweep_task_waiting_on_the_slot_becomes_the_request (the adoption half;
/// the drip is Q-10)
#[test]
fn a_sweep_task_waiting_on_the_slot_becomes_the_request() {
    let mut b = B::new();
    let p = b.win(3500);
    let drip = b.task(p, 128_640_000, |t| {
        t.generation = 1;
        t.source = Source::Fill;
        t.arm = "sweep16".into();
        t.multipv = 1;
    });
    b.offer(CLEAR_WINS, &[p]);
    assert_eq!(b.adopt("moky", CLEAR_WINS, 25).adopted, 1);
    let t = b.h.t(drip);
    assert_eq!((t.source, t.requested_by.as_str(), t.arm.as_str(), t.budget, t.multipv), (Source::User, "moky", "sweep16", 128_640_000, 1));
    assert_eq!(b.tasks().len(), 1);
}

/// test_backlog.py::ClearWinsTiers::test_the_value_of_the_side_to_move_picks_the_search
#[test]
fn the_value_of_the_side_to_move_picks_the_search() {
    let mut b = B::new();
    let cheap = b.win(6000);
    let edge8 = b.win(5200);
    let mid = b.win(4500);
    let edge32 = b.win(3900);
    let dear = b.win(3500);
    let edge128 = b.win(3300);
    let black = b.win(-6000);
    b.h.env.info(black).white_to_move = false;
    let backed = b.win(3500);
    b.h.env.info(backed).backed_eval = Some(6000);
    let low = b.win(3299);
    b.offer(CLEAR_WINS, &[cheap, edge8, mid, edge32, dear, edge128, black, backed, low]);
    let o = b.adopt("moky", CLEAR_WINS, 25);
    assert_eq!((o.adopted, o.dropped, o.held), (8, 0, 1));
    for p in [cheap, edge8, black, backed] {
        assert_eq!(b.task_on(p).budget, 8_000_000);
    }
    for p in [mid, edge32] {
        assert_eq!(b.task_on(p).budget, 32_000_000);
    }
    for p in [dear, edge128] {
        assert_eq!(b.task_on(p).budget, 128_640_000);
    }
    assert!(b.tasks().iter().all(|t| (t.multipv, t.arm.as_str(), t.source) == (1, "sweep16", Source::User)));
    let held = b.items(ItemState::Held);
    assert_eq!((held.len(), held[0].pos, held[0].reason.as_str()), (1, low, ""));
    assert!(b.h.q.tasks().all(|t| t.pos != low));
    assert_eq!(o.places, 4.0 / 16.0 + 2.0 / 4.0 + 2.0);
}

/// test_backlog.py::ClearWinsTiers::test_a_small_search_never_bids_over_the_shown_one
#[test]
fn a_small_search_never_bids_over_the_shown_one() {
    let mut b = B::new();
    let p = b.win(6000);
    b.h.env.analysis.insert(p, lines(1, 24, ADOPT_BUDGET + 68));
    b.offer(CLEAR_WINS, &[p]);
    assert_eq!(b.adopt("moky", CLEAR_WINS, 25).adopted, 1);
    assert_eq!(b.task_on(p).budget, 8_000_000);
}

/// test_backlog.py::ClearWinsTiers::test_a_batch_counts_searches_of_128m
/// test_backlog.py::ClearWinsTiers::test_other_backlogs_count_places_as_before
#[test]
fn a_batch_counts_searches_of_128m() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..50).map(|_| b.win(6000)).collect();
    b.offer(CLEAR_WINS, &ps);
    assert_eq!(b.adopt("moky", CLEAR_WINS, 25).adopted, 50);
    assert_eq!(b.h.q.adopted_waiting("moky", &b.h.env), 3.125);
    assert_eq!(b.h.q.backlog_waiting("moky", CLEAR_WINS, &b.h.env), 3.12);

    let mut b = B::new();
    let ps: Vec<u64> = (0..10).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    b.adopt("moky", LOST_LINES, 25);
    assert_eq!(b.h.q.adopted_waiting("moky", &b.h.env), 10.0);
    assert_eq!(b.h.q.backlog_waiting("moky", LOST_LINES, &b.h.env), 10.0);
}

/// test_backlog.py::ClearWinsTiers::test_a_batch_stops_at_its_places
#[test]
fn a_batch_stops_at_its_places() {
    let mut b = B::new();
    let mut ps: Vec<u64> = (0..20).map(|_| b.win(6000)).collect();
    ps.extend((0..30).map(|_| b.win(3500)));
    b.offer(CLEAR_WINS, &ps);
    let o = b.adopt("moky", CLEAR_WINS, 25);
    assert_eq!((o.adopted, o.places), (44, 25.25));
    assert_eq!(b.items(ItemState::Open).len(), 6);
}

/// test_backlog.py::ClearWinsTiers::test_the_accounts_places_cap_the_batch
#[test]
fn the_accounts_places_cap_the_batch() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..40).map(|_| b.win(6000)).collect();
    b.offer(CLEAR_WINS, &ps);
    b.limits(|l| l.adopt_waiting_max = 2.0);
    let o = b.adopt("moky", CLEAR_WINS, 25);
    assert_eq!((o.status.as_str(), o.adopted), ("adopted", 32));
    assert_eq!(b.adopt("moky", CLEAR_WINS, 25).status, "adopted-full");
    assert_eq!(b.items(ItemState::Open).len(), 8);
}

/// test_backlog.py::ClearWinsTiers::test_a_dear_position_that_does_not_fit_stays_open
#[test]
fn a_dear_position_that_does_not_fit_stays_open() {
    let mut b = B::new();
    let p = b.win(3500);
    b.offer(CLEAR_WINS, &[p]);
    b.limits(|l| l.adopt_waiting_max = 0.5);
    let o = b.adopt("moky", CLEAR_WINS, 25);
    assert_eq!((o.status.as_str(), o.adopted), ("adopted-full", 0));
    assert_eq!(b.items(ItemState::Open).len(), 1);
    assert!(b.tasks().is_empty());
}

/// test_backlog.py::ClearWinsTiers::test_the_top_up_fills_two_batches_of_places
#[test]
fn the_top_up_fills_two_batches_of_places() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..900).map(|_| b.win(6000)).collect();
    b.offer(CLEAR_WINS, &ps);
    b.subscribe("moky", CLEAR_WINS, 25);
    assert_eq!(b.top_up().adopted, 800);
    assert_eq!(b.h.q.backlog_waiting("moky", CLEAR_WINS, &b.h.env), 50.0);
    assert_eq!(b.top_up().adopted, 0);
}

// ---------------------------------------------------------------- deep wins

/// test_backlog.py::DeepWins::test_a_batch_buys_one_line_at_512m
#[test]
fn a_batch_buys_one_line_at_512m() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..3).map(|_| b.deep(Some(3000))).collect();
    b.offer(DEEP_WINS, &ps);
    let o = b.adopt("moky", DEEP_WINS, 5);
    assert_eq!((o.adopted, o.dropped), (3, 0));
    for t in b.tasks() {
        assert_eq!((t.source, t.requested_by.as_str(), t.arm.as_str()), (Source::User, "moky", "deep25"));
        assert_eq!((t.budget, rung_matching(t.budget), t.multipv, t.generation), (514_560_000, 512_000_000, 1, 2));
    }
}

/// test_backlog.py::DeepWins::test_the_rule_reads_the_value_as_the_sweep_does (the Python form)
#[test]
fn the_deep_rule_reads_the_value_as_the_sweep_does() {
    let p = |white: bool, visits: i32, eval: Option<i32>, backed: Option<i32>| PosInfo {
        exists: true,
        white_to_move: white,
        visits,
        eval_cp: eval,
        backed_eval: backed,
        ..Default::default()
    };
    let cases = [
        (p(true, 2, Some(2500), None), true),
        (p(true, 2, Some(2499), None), false),
        (p(false, 2, Some(-2500), None), true),
        (p(false, 2, Some(3000), None), false),
        (p(true, 2, Some(3000), Some(1000)), false),
        (p(true, 2, Some(0), Some(2600)), true),
        (p(true, 2, Some(9500), None), true),
        (p(true, 2, None, None), false),
        (p(true, 1, Some(3000), None), false),
        (p(true, 3, Some(3000), None), false),
    ];
    for (i, (pos, want)) in cases.iter().enumerate() {
        assert_eq!(deep_win_now(pos), *want, "case {i}");
    }
}

/// test_backlog.py::DeepWins::test_closed_done_deep_and_queued_positions_leave_the_list
#[test]
fn deep_wins_closed_done_deep_and_queued_leave_the_list() {
    let mut b = B::new();
    let closed = b.deep(Some(3000));
    b.h.env.close(closed, Status::WhiteWin);
    let dead = b.deep(Some(3000));
    b.h.q.import_dead(dead);
    let once = b.deep(Some(3000));
    b.h.env.info(once).visits = 1;
    let again = b.deep(Some(3000));
    b.h.env.info(again).visits = 3;
    let small = b.deep(Some(2000));
    let searched = b.deep(Some(3000));
    b.task(searched, 514_560_000, |t| {
        t.generation = 1;
        t.arm = "deep25".into();
        t.state = TState::Completed;
        t.nodes_searched = 514_561_000;
    });
    let deep = b.deep(Some(3000));
    b.h.env.analysis.insert(deep, lines(1, 24, 2_000_100_000));
    let cut_off = b.deep(Some(3000));
    let proven = b.pos(lines(5, 24, SEARCHED), 1);
    b.h.env.close(proven, Status::WhiteWin);
    b.h.env.edge(proven, "e1e2", cut_off);
    let running = b.deep(Some(3000));
    b.task(running, 8_000_000, |t| {
        t.generation = 2;
        t.state = TState::Leased;
        t.machine = "box".into();
        t.leased_at = Some(T0);
        t.attempts = 1;
    });
    let good = b.deep(Some(3000));
    b.offer(DEEP_WINS, &[closed, dead, once, again, small, searched, deep, cut_off, running, good]);
    let o = b.adopt("moky", DEEP_WINS, 20);
    assert_eq!((o.adopted, o.dropped), (1, 9));
    assert_eq!(
        b.reasons(),
        reasons_of(&[
            (closed, "closed"),
            (dead, "closed"),
            (cut_off, "closed"),
            (once, "done"),
            (again, "done"),
            (small, "done"),
            (searched, "done"),
            (deep, "deep"),
            (running, "queued")
        ])
    );
    assert_eq!(b.of("moky", "deep25")[0].pos, good);
}

/// test_backlog.py::DeepWins::test_the_bid_stays_on_the_512m_rung
#[test]
fn the_bid_stays_on_the_512m_rung() {
    let bid = |shown: u64| adopt_budget(DEEP_WINS, Some(&lines(1, 24, shown)), None);
    let off = |shown: u64| off_rung(DEEP_WINS, Some(&lines(1, 24, shown)), None);
    assert_eq!(bid(SEARCHED), DEEP_BUDGET);
    assert!(!off(SEARCHED));
    for shown in [512_000_099, DEEP_BUDGET + 68, 516_000_000] {
        assert!(bid(shown) > shown);
        assert_eq!(rung_matching(bid(shown)), 512_000_000);
        assert!(!off(shown));
    }
    assert!(off(517_000_000));
    assert!(off(2_000_100_000));
    let mut b = B::new();
    let p = b.deep(Some(3000));
    b.h.env.analysis.insert(p, lines(1, 24, DEEP_BUDGET + 68));
    b.offer(DEEP_WINS, &[p]);
    b.adopt("moky", DEEP_WINS, 5);
    assert!(b.task_on(p).budget > DEEP_BUDGET + 68);
}

/// test_backlog.py::DeepWins::test_a_server_search_waiting_on_the_slot_becomes_the_request
#[test]
fn a_server_search_on_a_deep_slot_becomes_the_request() {
    let mut b = B::new();
    let p = b.deep(Some(3000));
    let server = b.task(p, B128, |t| {
        t.generation = 2;
        t.multipv = 2;
        t.source = Source::Fill;
        t.arm = "coverage".into();
    });
    b.offer(DEEP_WINS, &[p]);
    assert_eq!(b.adopt("moky", DEEP_WINS, 5).adopted, 1);
    let t = b.h.t(server);
    assert_eq!((t.source, t.requested_by.as_str(), t.budget, t.arm.as_str()), (Source::User, "moky", 514_560_000, "coverage"));
}

/// test_backlog.py::DeepWins::test_only_its_own_sizes
#[test]
fn deep_wins_only_its_own_sizes() {
    let mut b = B::new();
    let d = b.deep(Some(3000));
    let l = b.short();
    b.offer(DEEP_WINS, &[d]);
    b.offer(LOST_LINES, &[l]);
    for size in [0, -5, 101] {
        assert_eq!(b.adopt("moky", DEEP_WINS, size).status, "bad-request");
        assert_eq!(b.adopt("moky", LOST_LINES, size).status, "bad-request");
    }
    let o = b.adopt("moky", DEEP_WINS, 20);
    assert_eq!((o.status.as_str(), o.adopted, o.dropped), ("adopted", 1, 0));
}

/// test_backlog.py::DeepWins::test_each_waiting_position_takes_four_places
#[test]
fn each_waiting_position_takes_four_places() {
    let mut b = B::new();
    let ds: Vec<u64> = (0..20).map(|_| b.deep(Some(3000))).collect();
    let ls: Vec<u64> = (0..10).map(|_| b.short()).collect();
    b.offer(DEEP_WINS, &ds);
    b.offer(LOST_LINES, &ls);
    b.limits(|l| l.adopt_waiting_max = 30.0);
    assert_eq!(b.adopt("moky", DEEP_WINS, 20).adopted, 7);
    assert_eq!(b.h.q.adopted_waiting("moky", &b.h.env), 28.0);
    assert_eq!(b.adopt("moky", DEEP_WINS, 5).status, "adopted-full");
    assert_eq!(b.adopt("moky", LOST_LINES, 25).adopted, 2);
    assert_eq!(b.h.q.adopted_waiting("moky", &b.h.env), 30.0);
}

/// test_backlog.py::DeepWinsSubscriptions::test_the_default_batch_is_ten_and_only_its_sizes
#[test]
fn deep_wins_subscriptions_take_their_sizes() {
    let mut b = B::new();
    let ds: Vec<u64> = (0..50).map(|_| b.deep(Some(3000))).collect();
    b.offer(DEEP_WINS, &ds);
    assert_eq!(default_size_of(DEEP_WINS), 10);
    assert_eq!(b.subscribe("moky", DEEP_WINS, 50), "bad-request");
    assert_eq!(b.subscribe("moky", LOST_LINES, 10), "bad-request");
    assert_eq!(b.subscribe("moky", DEEP_WINS, 20), "subscribed");
    assert_eq!(b.top_up().adopted, 40);
    assert_eq!(b.of("moky", "deep25").len(), 40);
    assert_eq!(b.top_up().adopted, 0);
}

/// test_backlog.py::DeepWinsSubscriptions::test_a_stored_size_of_another_list_is_refused_by_the_top_up
#[test]
fn a_stored_size_of_another_list_is_refused_by_the_top_up() {
    let mut b = B::new();
    let d = b.deep(Some(3000));
    b.offer(DEEP_WINS, &[d]);
    b.h.q.import_backlog_sub(BacklogSub {
        id: 1,
        username: "moky".into(),
        backlog: DEEP_WINS.into(),
        batch_size: 50,
        active: true,
        created: T0,
        checked_at: None,
        last_status: String::new(),
        adopted_total: 0,
    });
    b.top_up();
    let s = b.sub("moky", DEEP_WINS);
    assert_eq!((s.active, s.last_status.as_str()), (false, "bad-request"));
    assert!(b.tasks().is_empty());
}

// ---------------------------------------------------------------- white's best line

/// test_backlog.py::BestLine::test_a_batch_buys_128m_at_the_house_width
#[test]
fn best_line_buys_128m_at_the_house_width() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..4).map(|i| b.quick(12, QUICK, 1 + i % 2)).collect();
    b.offer(BEST_LINE, &ps);
    let o = b.adopt("moky", BEST_LINE, 25);
    assert_eq!((o.adopted, o.dropped), (4, 0));
    for t in b.tasks() {
        let v = b.h.env.info(t.pos).visits;
        assert_eq!((t.source, t.requested_by.as_str(), t.arm.as_str(), t.budget), (Source::User, "moky", "bestline", ADOPT_BUDGET));
        assert_eq!((t.generation, t.multipv), (v, multipv_for(v, Some(ADOPT_BUDGET), false, None)));
    }
}

/// test_backlog.py::BestLine::test_the_rule
#[test]
fn the_best_line_rule() {
    let base = || lines(5, 10, QUICK);
    let mut mate = base();
    mate[0]["mate"] = json!(7);
    let mut band = base();
    band[0]["eval_cp"] = json!(9500);
    let mut no_depth = base();
    no_depth[0]["raw"] = json!("");
    let mut no_budget = base();
    no_budget[0].as_object_mut().unwrap().remove("_budget");
    let mut old = lines(1, 30, SEARCHED)[0].clone();
    old["prior_pass"] = json!(true);
    let mut behind_old = vec![old];
    behind_old.extend(lines(5, 10, 8_000_050).as_array().unwrap().iter().cloned());
    let cases = [
        ("32M depth 12", lines(5, 12, QUICK), true),
        ("8M depth 13", lines(5, 13, 8_000_050), true),
        ("32M depth 14", lines(5, 14, QUICK), false),
        ("128M depth 10", lines(5, 10, SEARCHED), false),
        ("mate", mate, false),
        ("mate band", band, false),
        ("no depth", no_depth, false),
        ("no nodes", no_budget, false),
        ("never searched", json!([]), false),
        ("old pass behind the shown one", Value::Array(behind_old), true),
    ];
    for (label, l, want) in cases {
        assert_eq!(best_line_shallow(Some(&l)).is_some(), want, "{label}");
    }
    // `info_fields` reads the whole word: `seldepth` is not `depth`.
    assert_eq!(av2_queue::showcase::info_field(Some(&json!("info seldepth 9 nodes 5")), "depth"), None);
    assert_eq!(av2_queue::showcase::info_field(Some(&json!("info depth 12x depth 7")), "depth"), Some(7));
    assert_eq!(av2_queue::showcase::info_field(Some(&json!("depth 3 depth 11")), "depth"), Some(11));
}

/// test_backlog.py::BestLine::test_closed_done_and_queued_positions_leave_the_list
#[test]
fn best_line_closed_done_and_queued_leave_the_list() {
    let mut b = B::new();
    let closed = b.quick(12, QUICK, 1);
    b.h.env.close(closed, Status::WhiteWin);
    let dead = b.quick(12, QUICK, 1);
    b.h.q.import_dead(dead);
    let again = b.quick(12, SEARCHED, 1);
    let deeper = b.quick(20, QUICK, 1);
    let cut_off = b.quick(12, QUICK, 1);
    let proven = b.pos(lines(5, 24, SEARCHED), 1);
    b.h.env.close(proven, Status::WhiteWin);
    b.h.env.edge(proven, "e1e2", cut_off);
    let running = b.quick(12, QUICK, 1);
    b.task(running, 8_000_000, |t| {
        t.generation = 1;
        t.state = TState::Leased;
        t.machine = "box".into();
        t.leased_at = Some(T0);
        t.attempts = 1;
    });
    let good = b.quick(12, QUICK, 1);
    b.offer(BEST_LINE, &[closed, dead, again, deeper, cut_off, running, good]);
    let o = b.adopt("moky", BEST_LINE, 25);
    assert_eq!((o.adopted, o.dropped), (1, 6));
    assert_eq!(
        b.reasons(),
        reasons_of(&[(closed, "closed"), (dead, "closed"), (cut_off, "closed"), (again, "done"), (deeper, "done"), (running, "queued")])
    );
    assert_eq!(b.of("moky", "bestline")[0].pos, good);
}

/// test_backlog.py::BestLine::test_subscribing_takes_the_usual_sizes
#[test]
fn best_line_subscriptions_take_the_usual_sizes() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..60).map(|_| b.quick(12, QUICK, 1)).collect();
    b.offer(BEST_LINE, &ps);
    assert_eq!(default_size_of(BEST_LINE), 50);
    b.subscribe("moky", BEST_LINE, 50);
    assert_eq!(b.top_up().adopted, 60);
    assert_eq!(b.of("moky", "bestline").len(), 60);
}

// ---------------------------------------------------------------- subscriptions (Q-6.45)

/// test_backlog.py::Subscribing::test_subscribe_and_unsubscribe_from_the_box (the rule part)
/// test_backlog.py::Subscribing::test_the_default_batch_is_fifty_and_resubscribing_resizes
/// test_backlog.py::Subscribing::test_signed_in_only / ::test_only_the_offered_sizes_and_backlogs (the rule part)
#[test]
fn subscribe_and_unsubscribe() {
    let mut b = B::new();
    let p = b.short();
    b.offer(LOST_LINES, &[p]);
    assert_eq!(b.subscribe("moky", LOST_LINES, 100), "subscribed");
    let s = b.sub("moky", LOST_LINES);
    assert_eq!((s.username.as_str(), s.backlog.as_str(), s.batch_size, s.active), ("moky", LOST_LINES, 100, true));
    assert!(b.tasks().is_empty());
    let st = b.h.status(Input::BacklogUnsubscribe { now: b.h.now, account: "moky".into(), backlog: LOST_LINES.into() });
    assert_eq!(st, "unsubscribed");
    let s = b.sub("moky", LOST_LINES);
    assert_eq!((s.active, s.last_status.as_str()), (false, SUB_STOPPED));
    assert_eq!(default_size_of(SHALLOW), 50);
    b.subscribe("moky", SHALLOW, 50);
    b.subscribe("moky", SHALLOW, 25);
    let s = b.sub("moky", SHALLOW);
    assert_eq!((s.batch_size, s.active), (25, true));
    assert_eq!(b.h.q.backlog_subs().count(), 2);
    assert_eq!(b.subscribe("", LOST_LINES, 50), "sign-in");
    assert_eq!(b.subscribe("moky", "nope", 50), "bad-request");
    assert_eq!(b.subscribe("moky", LOST_LINES, 7), "bad-request");
}

/// test_backlog.py::TopUp::test_below_one_batch_it_fills_up_to_two_and_not_otherwise
#[test]
fn below_one_batch_it_fills_up_to_two_and_not_otherwise() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..120).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    b.subscribe("moky", LOST_LINES, 25);
    let s = b.top_up();
    assert_eq!((s.topped_up, s.adopted), (1, 50));
    let mine = b.of("moky", "relines");
    assert_eq!(mine.len(), 50);
    assert!(mine.iter().all(|t| (t.budget, t.multipv, t.state) == (128_640_000, 5, TState::Pending)));
    assert_eq!(b.top_up().adopted, 0);
    let served: Vec<u64> = mine.iter().take(25).map(|t| t.id).collect();
    b.complete_rows(&served);
    assert_eq!(b.top_up().adopted, 0);
    assert_eq!(b.sub("moky", LOST_LINES).last_status, SUB_ENOUGH);
    let one = b.of("moky", "relines").iter().find(|t| t.state == TState::Pending).unwrap().id;
    b.complete_rows(&[one]);
    assert_eq!(b.top_up().adopted, 50);
    let s = b.sub("moky", LOST_LINES);
    assert_eq!((s.adopted_total, s.last_status.as_str(), s.active), (100, SUB_ADOPTED, true));
    assert_eq!(s.checked_at, Some(b.h.now));
    assert_eq!(b.items(ItemState::Adopted).iter().filter(|i| i.adopted_by == "moky").count(), 100);
}

/// test_backlog.py::TopUp::test_a_refusal_after_a_batch_keeps_the_adopted_status
#[test]
fn a_refusal_after_a_batch_keeps_the_adopted_status() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..60).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    b.subscribe("moky", LOST_LINES, 25);
    b.limits(|l| l.adopt_waiting_max = 30.0);
    assert_eq!(b.top_up().adopted, 30);
    assert_eq!(b.sub("moky", LOST_LINES).last_status, SUB_ADOPTED);
}

/// test_backlog.py::TopUp::test_only_that_backlogs_waiting_positions_count
#[test]
fn only_that_backlogs_waiting_positions_count() {
    let mut b = B::new();
    let ls: Vec<u64> = (0..30).map(|_| b.short()).collect();
    let ss: Vec<u64> = (0..60).map(|_| b.shallow()).collect();
    b.offer(LOST_LINES, &ls);
    b.offer(SHALLOW, &ss);
    b.adopt("moky", LOST_LINES, 25);
    b.subscribe("moky", SHALLOW, 25);
    assert_eq!(b.top_up().adopted, 50);
    assert_eq!(b.of("moky", "shallow").len(), 50);
}

/// test_backlog.py::TopUp::test_it_respects_the_adopted_ceiling
#[test]
fn the_top_up_respects_the_adopted_ceiling() {
    let mut b = B::new();
    let ls: Vec<u64> = (0..60).map(|_| b.short()).collect();
    let ss: Vec<u64> = (0..10).map(|_| b.shallow()).collect();
    b.offer(LOST_LINES, &ls);
    b.offer(SHALLOW, &ss);
    b.limits(|l| l.adopt_waiting_max = 30.0);
    b.adopt("moky", LOST_LINES, 25);
    b.subscribe("moky", SHALLOW, 25);
    assert_eq!(b.top_up().adopted, 5);
    b.subscribe("moky", LOST_LINES, 100);
    b.top_up();
    let s = b.sub("moky", LOST_LINES);
    assert_eq!((s.last_status.as_str(), s.active), ("adopted-full", true));
    assert_eq!(b.h.q.adopted_waiting("moky", &b.h.env), 30.0);
}

/// test_backlog.py::TopUp::test_it_respects_the_queue_allowance_and_leaves_the_receipt
#[test]
fn the_top_up_respects_the_queue_allowance_and_leaves_the_receipt() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..30).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    three_of_mine(&mut b);
    b.subscribe("moky", LOST_LINES, 25);
    b.limits(|l| l.backlog_queue_max = 3);
    let (s, a) = b.top_up_with(None, None);
    assert_eq!(s.adopted, 0);
    let sub = b.sub("moky", LOST_LINES);
    assert_eq!((sub.last_status.as_str(), sub.active), ("queue-full", true));
    assert!(a.events.iter().any(|e| e.kind == "LANE_CAP_HIT" && e.payload["account"] == "moky"));
    b.limits(|l| l.backlog_queue_max = 10);
    assert_eq!(b.top_up().adopted, 7);
}

/// test_backlog.py::TopUp::test_it_stops_when_the_backlog_is_empty (the rule part)
#[test]
fn the_top_up_waits_when_the_backlog_is_empty() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..30).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    b.subscribe("moky", LOST_LINES, 25);
    assert_eq!(b.top_up().adopted, 30);
    let ids: Vec<u64> = b.tasks().iter().map(|t| t.id).collect();
    b.complete_rows(&ids);
    let s = b.top_up();
    assert_eq!((s.adopted, s.ended), (0, 0));
    let sub = b.sub("moky", LOST_LINES);
    assert_eq!((sub.active, sub.last_status.as_str()), (true, SUB_EMPTY));
    // Unlike v1 it stays on, and goes on when the list fills again
    // (celierra, 28-Dec-2026).
    let more: Vec<u64> = (0..5).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &more);
    assert_eq!(b.top_up().adopted, 5);
}

/// test_backlog.py::TopUp::test_a_list_whose_rows_all_left_on_the_way_ends_it_too
#[test]
fn a_list_whose_rows_all_left_on_the_way_is_empty_too() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..5)
        .map(|_| {
            let p = b.short();
            b.h.env.close(p, Status::WhiteWin);
            p
        })
        .collect();
    b.offer(LOST_LINES, &ps);
    b.subscribe("moky", LOST_LINES, 25);
    b.top_up();
    let sub = b.sub("moky", LOST_LINES);
    assert_eq!((sub.active, sub.last_status.as_str()), (true, SUB_EMPTY));
    assert_eq!(b.items(ItemState::Dropped).len(), 5);
}

/// test_backlog.py::TopUp::test_a_disabled_account_is_turned_off
#[test]
fn a_disabled_account_is_turned_off() {
    let mut b = B::new();
    let p = b.short();
    b.offer(LOST_LINES, &[p]);
    b.subscribe("moky", LOST_LINES, 25);
    b.active.clear();
    b.top_up();
    let sub = b.sub("moky", LOST_LINES);
    assert_eq!((sub.active, sub.last_status.as_str()), (false, SUB_ACCOUNT));
    assert!(b.tasks().is_empty());
}

/// test_backlog.py::TopUp::test_a_pass_is_bounded_and_the_rest_wait_their_turn
/// (v1's `seconds` is the step budget here, owner decision D1)
#[test]
fn a_pass_is_bounded_and_the_rest_wait_their_turn() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..200).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    let names: Vec<String> = (0..4).map(|i| format!("acct{i}")).collect();
    b.active = names.clone();
    for n in &names {
        b.subscribe(n, LOST_LINES, 25);
    }
    assert_eq!(b.top_up_with(Some(2), None).0.checked, 2);
    b.h.advance(SECOND);
    assert_eq!(b.top_up_with(Some(2), None).0.checked, 2);
    let served: std::collections::BTreeSet<String> = b.tasks().iter().map(|t| t.requested_by.clone()).collect();
    assert_eq!(served, names.iter().cloned().collect());
    let ids: Vec<u64> = b.tasks().iter().map(|t| t.id).collect();
    b.complete_rows(&ids);
    let late = b.top_up_with(None, Some(0)).0;
    assert_eq!((late.checked, late.deferred), (0, 4));
}

/// The `has_open` memo of a pass is stale on purpose (v1): a second
/// subscription to a list the first one emptied still reads "open" and is
/// told `enough` when enough of its own wait, instead of being ended.
#[test]
fn the_open_memo_of_a_pass_is_stale_as_in_v1() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..30).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    b.adopt("torom", LOST_LINES, 25);
    // moky's subscription is older, so it goes first and empties the list.
    b.subscribe("moky", LOST_LINES, 25);
    b.subscribe("torom", LOST_LINES, 25);
    let s = b.top_up();
    assert_eq!(s.adopted, 5);
    let torom = b.sub("torom", LOST_LINES);
    let moky = b.sub("moky", LOST_LINES);
    assert_eq!((torom.last_status.as_str(), torom.active), (SUB_ENOUGH, true));
    assert_eq!((moky.last_status.as_str(), moky.active), (SUB_ADOPTED, true));
}

// ---------------------------------------------------------------- snapshot

/// Backlog rows, subscriptions and the remembered arms survive a snapshot;
/// a snapshot written before they existed restores with them empty.
#[test]
fn backlog_state_survives_a_snapshot() {
    let mut b = B::new();
    let ps: Vec<u64> = (0..10).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    b.adopt("moky", LOST_LINES, 25);
    b.subscribe("moky", SHALLOW, 25);
    b.h.q.import_arm_searched(ps[0], ARM_REPAIR);
    let snap = b.h.q.snapshot();
    let back = QueueState::restore(&snap).unwrap();
    assert_eq!(back.digest(), b.h.q.digest());
    assert_eq!(back.backlog_items().count(), 10);
    back.check_invariants().unwrap();
    let mut old: Value = serde_json::from_slice(&QueueState::new(QueueConfig::default()).snapshot()).unwrap();
    let o = old.as_object_mut().unwrap();
    o.remove("backlog_items");
    o.remove("backlog_subs");
    o.remove("arm_searched");
    o["config"].as_object_mut().unwrap().remove("limits");
    let restored = QueueState::restore(&serde_json::to_vec(&old).unwrap()).unwrap();
    assert_eq!(restored.config().limits, RuleLimits::default());
    assert_eq!(restored.backlog_items().count(), 0);
}

// ---------------------------------------------------------------- more places for busy workers (27-Dec-2026)

/// `n` places searched by `user` in the last hour.
fn searched(b: &mut B, user: &str, n: usize) {
    for _ in 0..n {
        let (p, now, user) = (b.h.pos(), b.h.now, user.to_string());
        b.task(p, ADOPT_BUDGET, |t| {
            t.state = TState::Completed;
            t.leased_at = Some(now - MINUTE);
            t.completed = Some(now);
            t.nodes_searched = ADOPT_BUDGET;
            t.delivered_by = user;
        });
    }
}

/// A list of `n` positions, room for 10 common places and `moky` adopting `want`.
fn over_the_common_places(n: usize, want: i64) -> B {
    let mut b = B::new();
    b.limits(|l| l.adopt_waiting_max = 10.0);
    let ps: Vec<u64> = (0..n).map(|_| b.short()).collect();
    b.offer(LOST_LINES, &ps);
    searched(&mut b, "moky", 5);
    b.h.ping("moky", "box#0");
    assert_eq!(b.adopt("moky", LOST_LINES, want).adopted, want as usize);
    b
}

fn own(b: &B) -> Vec<u64> {
    b.of("moky", RELINES_ARM).iter().filter(|t| t.own_extra() && t.state == TState::Pending).map(|t| t.id).collect()
}

#[test]
fn the_places_follow_what_the_own_workers_search() {
    let mut b = B::new();
    assert_eq!(b.h.q.adopt_places("moky", b.h.now), ADOPT_WAITING_MAX);
    searched(&mut b, "moky", 100);
    assert_eq!(b.h.q.adopt_places("moky", b.h.now), 600.0);
    assert_eq!(b.h.q.adopt_places("torom", b.h.now), ADOPT_WAITING_MAX);
    b.limits(|l| l.adopt_own_max = 550.0);
    assert_eq!(b.h.q.adopt_places("moky", b.h.now), 550.0);
    b.h.advance(2 * HOUR);
    assert_eq!(b.h.q.adopt_places("moky", b.h.now), ADOPT_WAITING_MAX);
}

#[test]
fn past_the_common_places_only_the_own_workers_search() {
    let mut b = over_the_common_places(40, 25);
    assert_eq!(own(&b).len(), 15);
    // 30 places in all: 6 hours at 5 an hour.
    assert_eq!(b.adopt("moky", LOST_LINES, 25).adopted, 5);
    assert_eq!(b.adopt("moky", LOST_LINES, 25).status, "adopted-full");
    let kept = own(&b);
    // Another account gets the 10 common ones and no more.
    for i in 0..10 {
        let id = b.h.lease("torom", &format!("t{i}")).unwrap();
        assert!(!kept.contains(&id));
    }
    assert!(b.h.lease("torom", "t10").is_none_or(|id| !kept.contains(&id)));
    // The own workers get the rest, before the requests of others.
    b.h.user("torom", 1_000_000);
    for i in 0..20 {
        assert!(kept.contains(&b.h.lease("moky", &format!("m{i}")).unwrap()), "{i}");
    }
    assert!(!kept.contains(&b.h.lease("moky", "m20").unwrap()));
}

#[test]
fn own_requests_come_before_the_kept_ones() {
    let mut b = over_the_common_places(20, 20);
    let common: Vec<u64> = b.of("moky", RELINES_ARM).iter().filter(|t| !t.own_extra()).map(|t| t.id).collect();
    for i in 0..10 {
        assert!(common.contains(&b.h.lease("moky", &format!("m{i}")).unwrap()));
    }
    assert!(own(&b).contains(&b.h.lease("moky", "m10").unwrap()));
}

#[test]
fn a_kept_search_somebody_else_asks_for_is_for_everybody() {
    let mut b = over_the_common_places(20, 20);
    let id = own(&b)[0];
    let pos = b.h.t(id).pos;
    b.h.request("torom", pos, |_| {});
    assert!(b.h.t(id).also.contains(&"torom".to_string()), "{:?}", b.h.t(id));
    assert!(!own(&b).contains(&id));
    assert_eq!(b.h.lease("torom", "t0"), Some(id));
}

#[test]
fn kept_searches_go_back_to_the_list_when_the_workers_stop() {
    let mut b = over_the_common_places(20, 20);
    let kept = own(&b);
    b.h.advance(50 * MINUTE);
    b.top_up();
    assert_eq!(own(&b).len(), 10);
    b.h.advance(20 * MINUTE);
    b.top_up();
    assert!(own(&b).is_empty());
    assert_eq!(b.items(ItemState::Open).len(), 10);
    assert!(kept.iter().all(|id| b.h.t(*id).state == TState::Cancelled));
    // The common ones stay, and somebody else can take the others.
    assert_eq!(b.of("moky", RELINES_ARM).iter().filter(|t| t.state == TState::Pending).count(), 10);
    assert_eq!(b.adopt("torom", LOST_LINES, 25).adopted, 10);
    assert!(b.of("torom", RELINES_ARM).iter().all(|t| !t.own_only));
}

#[test]
fn a_row_without_the_mark_is_written_as_before() {
    let t = Task::new(1, 1, 0, 1, 0);
    assert!(!serde_json::to_string(&t).unwrap().contains("own_only"));
}
