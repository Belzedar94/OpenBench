//! Autosolve (SOL-4.1 .. SOL-4.8): `test_autosolve.py`.
//!
//! A v1 landing is simulated as in `tests/repair.rs`: the showcase the
//! ingest leaves, then `Input::LandingArms` (the idle repair runs first and
//! buys nothing here).  The children a landing's lines go through exist as
//! edges (the ingest expands the landed position).

mod common;

use av2_model::Status;
use av2_queue::arm_state::WalkArm;
use av2_queue::autosolve::*;
use av2_queue::consts::*;
use av2_queue::history_walk::WalkStep;
use av2_queue::*;
use common::*;
use serde_json::{Value, json};

const FLOOR: u64 = 128_000_000;

/// `_mate(move, moves)`: positive when White mates.
fn mate(mv: &str, moves: i64) -> Value {
    let sign = if moves > 0 { 1 } else { -1 };
    json!({"move": mv, "eval_cp": (10_000 - moves.abs()) * sign, "mate": moves, "pv": [mv]})
}

fn cp(mv: &str, score: i64) -> Value {
    json!({"move": mv, "eval_cp": score, "mate": null, "pv": [mv]})
}

/// `_showcase(*lines)`: the pass's nodes on line 1.
fn showcase(lines: &[Value]) -> Value {
    let mut stored: Vec<Value> = lines.to_vec();
    if let Some(first) = stored.first_mut() {
        first["_budget"] = json!(FLOOR);
    }
    Value::Array(stored)
}

fn line(l: &Value) -> serde_json::Map<String, Value> {
    l.as_object().unwrap().clone()
}

fn passes(h: &H) -> Vec<SolveTask> {
    h.q.solves().filter(|s| s.arm == ARM_AUTOSOLVE95).cloned().collect()
}

fn passes_of(h: &H, pos: u64) -> Vec<SolveTask> {
    passes(h).into_iter().filter(|s| s.pos == pos).collect()
}

/// `autosolve.queue_from_landing(pos)` on the position as it is.
fn from_landing(h: &mut H, pos: u64) -> (usize, Vec<Event>) {
    let a = h.apply(Input::LandingArms { now: h.now, pos, parents: vec![], interior: None });
    let Output::LandingArms { autosolved, .. } = a.output else { panic!() };
    (autosolved, a.events)
}

fn q(h: &mut H, pos: u64) -> usize {
    from_landing(h, pos).0
}

/// A position with `n` children through moves `m0..`.
fn expanded(h: &mut H, n: usize) -> (u64, Vec<u64>) {
    let p = h.pos();
    let kids = (0..n)
        .map(|i| {
            let c = h.pos();
            h.env.edge(p, &format!("m{i}"), c);
            c
        })
        .collect();
    (p, kids)
}

/// `_land(pos, *specs)`: the N-th line through the N-th move.
fn land(h: &mut H, pos: u64, specs: &[(&str, i64)]) -> (usize, Vec<Event>) {
    let lines: Vec<Value> = specs
        .iter()
        .enumerate()
        .map(|(i, (kind, v))| if *kind == "mate" { mate(&format!("m{i}"), *v) } else { cp(&format!("m{i}"), *v) })
        .collect();
    h.env.info(pos).visits += 1;
    h.env.analysis.insert(pos, showcase(&lines));
    from_landing(h, pos)
}

/// `_searched(name, *lines, stm='b')`: a position searched before, with its
/// showcase and its COMPLETED search.
fn searched(h: &mut H, lines: &[Value]) -> u64 {
    let id = h.row(FLOOR, |t| {
        t.state = TState::Completed;
        t.nodes_searched = FLOOR;
    });
    let pos = h.t(id).pos;
    h.env.info(pos).visits = 1;
    h.env.info(pos).white_to_move = false;
    h.env.analysis.insert(pos, showcase(lines));
    pos
}

fn child(h: &mut H, parent: u64, mv: &str) -> u64 {
    let c = h.pos();
    h.env.edge(parent, mv, c);
    c
}

fn waiting(h: &mut H, n: usize, status: Status) {
    for _ in 0..n {
        let p = h.pos();
        h.env.close(p, status);
        let id = h.q.solves().map(|s| s.id).max().unwrap_or(0) + 1;
        h.q.import_solve(SolveTask::new(id, p, WHITE_WIN, "F0", AUTOSOLVE_NODES, ARM_AUTOSOLVE95, h.now));
    }
}

fn solve(h: &mut H, pos: u64, f: impl FnOnce(&mut SolveTask)) {
    let id = h.q.solves().map(|s| s.id).max().unwrap_or(0) + 1;
    let mut s = SolveTask::new(id, pos, WHITE_WIN, "F0", AUTOSOLVE_NODES, ARM_AUTOSOLVE95, h.now);
    f(&mut s);
    h.q.import_solve(s);
}

// ------------------------------------------------------------ the rule

/// test_autosolve.py::MateRuleTests (all seven)
#[test]
fn mate_rule_and_claims() {
    // ::test_a_mate_score_names_the_side_that_mates
    assert_eq!(mate_goal(&line(&mate("a", 5))), Some(WHITE_WIN));
    assert_eq!(mate_goal(&line(&mate("a", -3))), Some(BLACK_WIN));
    assert_eq!(mate_goal(&line(&cp("a", -9501))), Some(BLACK_WIN));
    // ::test_the_clamp_is_not_a_mate
    for s in [9500, -9500, 9499, -9000, 0] {
        assert_eq!(mate_goal(&line(&cp("a", s))), None);
    }
    assert_eq!(AUTOSOLVE95_THRESHOLD, TB_CLAMP_CEILING);
    // ::test_a_line_that_contradicts_itself_claims_nothing
    let mut l = cp("a", 9995);
    l["mate"] = json!(-5);
    assert_eq!(mate_goal(&line(&l)), None);
    // ::test_nothing_else_is_a_claim
    for v in [
        json!(null),
        json!({}),
        json!("e2e4"),
        json!({"eval_cp": null}),
        json!({"eval_cp": "9995"}),
        json!({"eval_cp": true}),
        cp("a", 10_000),
        cp("a", -10_000),
    ] {
        assert_eq!(mate_goal_of(&v), None, "{v}");
    }
    // ::test_only_the_current_pass_claims_and_shortest_mates_come_first
    let mut prior = mate("d", 1);
    prior["prior_pass"] = json!(true);
    let mut stored = showcase(&[mate("a", 9), cp("b", 40), mate("c", 3), mate("a", 2)]);
    stored.as_array_mut().unwrap().push(prior.clone());
    let (own, moves) = claims(Some(&stored));
    assert_eq!(own, Some(WHITE_WIN));
    assert_eq!(moves, vec![("c".to_string(), WHITE_WIN), ("a".to_string(), WHITE_WIN)]);
    // ::test_a_showcase_whose_first_line_is_no_mate_claims_its_children
    let (own, moves) = claims(Some(&showcase(&[cp("a", 120), mate("b", -2)])));
    assert_eq!((own, moves), (None, vec![("b".to_string(), BLACK_WIN)]));
    // ::test_an_empty_showcase_claims_nothing
    assert_eq!(claims(None), (None, vec![]));
    assert_eq!(claims(Some(&json!([]))), (None, vec![]));
    assert_eq!(claims(Some(&json!([prior]))), (None, vec![]));
}

// ------------------------------------------------------------ at a landing

/// test_autosolve.py::LandingTests::test_a_reported_mate_buys_the_position_and_the_child
/// ::test_one_ply_and_no_deeper ::test_each_batch_leaves_one_hidden_event
#[test]
fn a_reported_mate_buys_the_position_and_the_child() {
    let mut h = H::new();
    let (root, kids) = expanded(&mut h, 5);
    let (n, _) = land(&mut h, root, &[("mate", 5), ("cp", 40), ("cp", 30)]);
    assert_eq!(n, 2);
    let mut got: Vec<u64> = passes(&h).iter().map(|s| s.pos).collect();
    got.sort();
    assert_eq!(got, vec![root, kids[0]]);
    for s in passes(&h) {
        assert_eq!((s.goal.as_str(), s.stage.as_str(), s.budget, s.state), (WHITE_WIN, "F0", AUTOSOLVE_NODES, SolveState::Pending));
    }

    let mut h = H::new();
    let (root, kids) = expanded(&mut h, 5);
    let (n, ev) = land(&mut h, root, &[("mate", 5), ("mate", 7)]);
    assert_eq!(n, 3);
    let e = ev.iter().find(|e| e.kind == AUTOSOLVE_EVENT).unwrap();
    assert_eq!(e.payload["via"], "landing");
    assert_eq!(e.payload["key"], root);
    assert_eq!((e.payload["queued"].clone(), e.payload["own"].clone(), e.payload["child"].clone()), (json!(3), json!(1), json!(2)));
    assert_eq!(e.payload["keys"], json!([root, kids[0], kids[1]]));
    assert_eq!(e.payload["cap"], AUTOSOLVE_QUEUE_CAP);
}

/// test_autosolve.py::LandingTests::test_the_goal_is_the_side_that_mates_not_the_side_to_move
/// ::test_the_position_first_then_the_shortest_mates
#[test]
fn the_goal_is_the_side_that_mates() {
    let mut h = H::new();
    let (root, rk) = expanded(&mut h, 3);
    land(&mut h, root, &[("mate", -6), ("mate", -4)]);
    let (b, bk) = expanded(&mut h, 3);
    h.env.info(b).white_to_move = false;
    land(&mut h, b, &[("mate", 6), ("mate", 3)]);
    assert_eq!(passes(&h).len(), 6);
    for (p, kids, goal) in [(root, &rk, BLACK_WIN), (b, &bk, WHITE_WIN)] {
        for k in [p, kids[0], kids[1]] {
            assert_eq!(passes_of(&h, k)[0].goal, goal);
        }
    }

    let mut h = H::new();
    let (b, bk) = expanded(&mut h, 3);
    h.env.info(b).white_to_move = false;
    waiting(&mut h, AUTOSOLVE_QUEUE_CAP - 2, Status::Unknown);
    let (_, ev) = land(&mut h, b, &[("mate", 9), ("mate", 3), ("mate", 5)]);
    let e = ev.iter().find(|e| e.kind == AUTOSOLVE_EVENT).unwrap();
    assert_eq!(e.payload["keys"], json!([b, bk[1]]));
}

/// test_autosolve.py::LandingTests::test_the_clamp_and_lines_short_of_a_mate_buy_nothing
/// ::test_a_landing_with_no_mate_costs_no_query (no row, no event) ::test_a_mate_on_a_lower_line_buys_its_child_only
#[test]
fn what_a_landing_does_not_buy() {
    let mut h = H::new();
    let (root, kids) = expanded(&mut h, 3);
    let (n, ev) = land(&mut h, root, &[("cp", 9500), ("cp", 9400), ("cp", -9500)]);
    assert_eq!(n, 0);
    assert!(ev.is_empty());
    let (n, a) = land(&mut h, root, &[("cp", 40), ("cp", 30)]);
    assert_eq!((n, a.len()), (0, 0));
    assert!(passes(&h).is_empty());
    land(&mut h, root, &[("cp", 60), ("cp", 20), ("mate", -2)]);
    let p = passes(&h);
    assert_eq!(p.len(), 1);
    assert_eq!((p[0].pos, p[0].goal.as_str()), (kids[2], BLACK_WIN));
}

/// test_autosolve.py::DirectLandingTests (all five)
#[test]
fn direct_landings() {
    // ::test_a_closed_position_and_its_children_are_left_alone
    let mut h = H::new();
    let pos = searched(&mut h, &[mate("e8e7", 4), mate("e8d8", 6)]);
    h.env.close(pos, Status::WhiteWin);
    child(&mut h, pos, "e8e7");
    child(&mut h, pos, "e8d8");
    assert_eq!(q(&mut h, pos), 0);
    assert!(passes(&h).is_empty());
    // ::test_a_closed_child_is_not_bought
    let mut h = H::new();
    let pos = searched(&mut h, &[mate("e8e7", 4), mate("e8d8", 6)]);
    let closed = child(&mut h, pos, "e8e7");
    h.env.close(closed, Status::WhiteWin);
    let open = child(&mut h, pos, "e8d8");
    assert_eq!(q(&mut h, pos), 2);
    let mut got: Vec<u64> = passes(&h).iter().map(|s| s.pos).collect();
    got.sort();
    assert_eq!(got, vec![pos, open]);
    // ::test_a_dead_branch_is_not_bought
    let mut h = H::new();
    let pos = searched(&mut h, &[mate("e8e7", 4)]);
    let dead = child(&mut h, pos, "e8e7");
    h.q.import_dead(dead);
    assert_eq!(q(&mut h, pos), 1);
    assert_eq!(passes(&h)[0].pos, pos);
    // ::test_a_move_the_tree_does_not_know_buys_nothing
    let mut h = H::new();
    let pos = searched(&mut h, &[cp("e8e7", 30), mate("e8f8", -3)]);
    assert_eq!(q(&mut h, pos), 0);
    // ::test_two_moves_that_reach_one_position_buy_it_once
    let mut h = H::new();
    let pos = searched(&mut h, &[cp("e8e7", -30), mate("d8d1", 3), mate("h4d1", 5)]);
    let shared = child(&mut h, pos, "d8d1");
    h.env.edge(pos, "h4d1", shared);
    assert_eq!(q(&mut h, pos), 1);
    assert_eq!(passes(&h)[0].pos, shared);
}

// ------------------------------------------------------------ never twice

/// test_autosolve.py::NeverAgainTests (all seven)
#[test]
fn never_ask_twice() {
    let setup = || {
        let mut h = H::new();
        let pos = searched(&mut h, &[mate("e8e7", 5)]);
        (h, pos)
    };
    // ::test_a_second_landing_does_not_buy_again
    let (mut h, pos) = setup();
    assert_eq!(q(&mut h, pos), 1);
    assert_eq!(q(&mut h, pos), 0);
    assert_eq!(passes(&h).len(), 1);
    // ::test_a_failed_pass_is_never_bought_again (and the history walk neither)
    let (mut h, pos) = setup();
    solve(&mut h, pos, |s| {
        s.state = SolveState::Failed;
        s.outcome = "PROVED".into();
        s.reject_reason = "PROVED without a certificate".into();
    });
    assert_eq!(q(&mut h, pos), 0);
    assert_eq!(walk(&mut h, AUTOSOLVE_BACKLOG_TARGET, 200, 2_000), 0);
    assert_eq!(passes(&h).len(), 1);
    // ::test_a_pass_that_proved_nothing_is_never_bought_again
    let (mut h, pos) = setup();
    solve(&mut h, pos, |s| {
        s.state = SolveState::Completed;
        s.outcome = "UNKNOWN".into();
    });
    assert_eq!(q(&mut h, pos), 0);
    assert_eq!(walk(&mut h, AUTOSOLVE_BACKLOG_TARGET, 200, 2_000), 0);
    // ::test_a_pass_still_running_is_not_doubled
    let (mut h, pos) = setup();
    solve(&mut h, pos, |s| {
        s.state = SolveState::Leased;
        s.machine = "box".into();
    });
    assert_eq!(q(&mut h, pos), 0);
    // ::test_another_arms_pass_on_its_way_is_the_same_question
    let (mut h, pos) = setup();
    solve(&mut h, pos, |s| {
        s.arm = ARM_FRAGILE.into();
        s.budget = 2_000_000;
    });
    assert_eq!(q(&mut h, pos), 0);
    // ::test_a_bigger_completed_pass_answered_the_same_goal
    let (mut h, pos) = setup();
    solve(&mut h, pos, |s| {
        s.arm = "mate_band".into();
        s.stage = "F4".into();
        s.budget = 100_000_000;
        s.state = SolveState::Completed;
        s.outcome = "UNKNOWN".into();
    });
    assert_eq!(q(&mut h, pos), 0);
    // ::test_but_not_the_other_goal_nor_a_smaller_pass
    let (mut h, pos) = setup();
    solve(&mut h, pos, |s| {
        s.arm = "mate_band".into();
        s.goal = BLACK_WIN.into();
        s.budget = 100_000_000;
        s.state = SolveState::Completed;
        s.outcome = "DISPROVED".into();
    });
    solve(&mut h, pos, |s| {
        s.arm = ARM_FRAGILE.into();
        s.budget = 2_000_000;
        s.state = SolveState::Completed;
        s.outcome = "UNKNOWN".into();
    });
    assert_eq!(q(&mut h, pos), 1);
}

// ------------------------------------------------------------ cap and rate

/// test_autosolve.py::CapAndRateTests (all but the environment lever, v1 parsing: config.rs)
#[test]
fn its_own_cap_and_hourly_ceiling() {
    let setup = || {
        let mut h = H::new();
        let pos = searched(&mut h, &[mate("e8e7", 5)]);
        (h, pos)
    };
    // ::test_a_full_queue_buys_nothing
    let (mut h, pos) = setup();
    waiting(&mut h, AUTOSOLVE_QUEUE_CAP, Status::Unknown);
    assert_eq!(q(&mut h, pos), 0);
    // ::test_passes_left_on_closed_positions_still_hold_their_place
    let (mut h, pos) = setup();
    waiting(&mut h, AUTOSOLVE_QUEUE_CAP, Status::WhiteWin);
    assert_eq!(q(&mut h, pos), 0);
    // ::test_what_other_arms_queue_is_not_counted
    let (mut h, pos) = setup();
    for _ in 0..AUTOSOLVE_QUEUE_CAP {
        let p = h.pos();
        solve(&mut h, p, |s| {
            s.arm = ARM_DEBT.into();
            s.budget = DEBT_STAGE_NODES;
        });
    }
    assert_eq!(q(&mut h, pos), 1);
    // ::test_the_room_left_is_all_a_landing_takes
    let (mut h, pos) = setup();
    child(&mut h, pos, "e8e7");
    waiting(&mut h, AUTOSOLVE_QUEUE_CAP - 1, Status::Unknown);
    assert_eq!(q(&mut h, pos), 1);
    assert_eq!(passes_of(&h, pos).len(), 1);
    let tight = |h: &mut H| {
        h.config(|c| {
            c.arm_rates.insert(ARM_AUTOSOLVE95.into(), 4);
        })
    };
    // ::test_an_arm_at_its_hourly_count_buys_nothing
    let (mut h, pos) = setup();
    tight(&mut h);
    for _ in 0..4 {
        h.q.import_arm_created(ARM_AUTOSOLVE95, h.now);
    }
    let (n, ev) = from_landing(&mut h, pos);
    assert_eq!(n, 0);
    assert!(ev.iter().any(|e| e.kind == "ARM_RATE_BUDGET" && e.payload["arm"] == ARM_AUTOSOLVE95));
    // ::test_the_hour_rolls
    let (mut h, pos) = setup();
    tight(&mut h);
    for _ in 0..4 {
        h.q.import_arm_created(ARM_AUTOSOLVE95, h.now - 61 * MINUTE);
    }
    assert_eq!(q(&mut h, pos), 1);
    // ::test_the_ceiling_counts_this_arms_passes_only (fragile passes made this hour)
    let (mut h, pos) = setup();
    tight(&mut h);
    for _ in 0..4 {
        h.q.import_arm_created(ARM_FRAGILE, h.now);
    }
    assert_eq!(q(&mut h, pos), 1);
    // ::test_the_default_ceiling ::test_zero_turns_the_arm_off
    assert_eq!(QueueConfig::default().arm_rate(ARM_AUTOSOLVE95), Some(60));
    let (mut h, pos) = setup();
    h.config(|c| {
        c.arm_rates.insert(ARM_AUTOSOLVE95.into(), 0);
    });
    let (n, ev) = from_landing(&mut h, pos);
    assert_eq!((n, ev.len()), (0, 0));
    assert_eq!(walk(&mut h, AUTOSOLVE_BACKLOG_TARGET, 200, 2_000), 0);
    assert!(passes(&h).is_empty());
}

/// test_autosolve.py::ServingTests::test_the_solver_leases_it_with_its_goal_and_stage
/// ::test_it_goes_before_the_debt
#[test]
fn the_solver_leases_it() {
    let mut h = H::new();
    let debt = h.pos();
    h.env.close(debt, Status::WhiteWin);
    solve(&mut h, debt, |s| {
        s.arm = ARM_DEBT.into();
        s.budget = DEBT_STAGE_NODES;
    });
    let pos = searched(&mut h, &[mate("a1g7", 1)]);
    h.env.info(pos).white_to_move = true;
    q(&mut h, pos);
    let token = h.token();
    let r =
        SolveAcquireReq { now: h.now, account: "solver".into(), machine: "m1".into(), session: "s1".into(), token, ..Default::default() };
    let Output::SolveAcquire { task: Some(g) } = h.apply(Input::SolveAcquire(r)).output else { panic!() };
    assert_eq!((g.pos, g.goal.as_str(), g.stage.as_str(), g.budget), (pos, WHITE_WIN, "F0", AUTOSOLVE_NODES));
}

// ------------------------------------------------------------ the history walk

fn walk_out(h: &mut H, target: usize, scan: usize, window: u64) -> (usize, Vec<Event>) {
    let mut step = WalkStep::new(&h.q, WalkArm::Autosolve, vec![]);
    step.target = target;
    step.scan = scan;
    step.window = window;
    let a = h.apply(Input::HistoryWalk { now: h.now, step });
    let Output::Made { count } = a.output else { panic!() };
    (count, a.events)
}

fn walk(h: &mut H, target: usize, scan: usize, window: u64) -> usize {
    walk_out(h, target, scan, window).0
}

fn drip(h: &mut H) -> usize {
    walk(h, AUTOSOLVE_BACKLOG_TARGET, 200, 2_000)
}

/// test_autosolve.py::BacklogTests::test_the_walk_buys_the_reported_mates_of_the_past
/// ::test_the_children_of_a_closed_parent_wait ::test_nothing_scans_the_tree
#[test]
fn walk_buys_the_reported_mates_of_the_past() {
    let mut h = H::new();
    let old = searched(&mut h, &[mate("e8d8", 9), mate("e8e7", 7)]);
    let kid = child(&mut h, old, "e8e7");
    let closed = child(&mut h, old, "e8d8");
    h.env.close(closed, Status::WhiteWin);
    let blunder = searched(&mut h, &[cp("e1e2", 80), mate("e1f1", -2)]);
    h.env.info(blunder).white_to_move = true;
    let walked_in = child(&mut h, blunder, "e1f1");
    searched(&mut h, &[cp("e8e7", 9500)]);
    searched(&mut h, &[cp("e8e7", -40)]);
    let (n, ev) = walk_out(&mut h, AUTOSOLVE_BACKLOG_TARGET, 200, 2_000);
    assert_eq!(n, 3);
    let mut got: Vec<(u64, String)> = passes(&h).iter().map(|s| (s.pos, s.goal.clone())).collect();
    got.sort();
    let mut want = vec![(old, WHITE_WIN.to_string()), (kid, WHITE_WIN.to_string()), (walked_in, BLACK_WIN.to_string())];
    want.sort();
    assert_eq!(got, want);
    let e = ev.iter().find(|e| e.kind == AUTOSOLVE_EVENT).unwrap();
    assert_eq!((e.payload["via"].clone(), e.payload["queued"].clone()), (json!("backlog"), json!(3)));

    let mut h = H::new();
    let closed = searched(&mut h, &[mate("e8e7", 7)]);
    h.env.close(closed, Status::WhiteWin);
    child(&mut h, closed, "e8e7");
    assert_eq!(drip(&mut h), 0);

    // A position at the band that no search reached is not found.
    let mut h = H::new();
    let never = h.pos();
    h.env.info(never).eval_cp = Some(9990);
    let backed = h.pos();
    h.env.info(backed).backed_eval = Some(-9990);
    assert_eq!(drip(&mut h), 0);
    assert!(h.q.solves().next().is_none());
}

/// test_autosolve.py::BacklogTests::test_newest_first ::test_it_stops_at_half_the_cap
/// ::test_the_target_never_passes_half_the_cap ::test_the_room_left_is_where_the_next_step_starts
#[test]
fn walk_order_cap_and_resume() {
    let mut h = H::new();
    let first = searched(&mut h, &[mate("e8e7", 5)]);
    let second = searched(&mut h, &[mate("e8e7", 5)]);
    assert_eq!(walk(&mut h, 16, 1, 2_000), 1);
    assert_eq!(passes(&h)[0].pos, second);
    assert_eq!(walk(&mut h, 16, 1, 2_000), 1);
    assert_eq!(passes_of(&h, first).len(), 1);

    let mut h = H::new();
    for _ in 0..AUTOSOLVE_BACKLOG_TARGET + 4 {
        searched(&mut h, &[mate("e8e7", 5)]);
    }
    assert_eq!(drip(&mut h), AUTOSOLVE_BACKLOG_TARGET);
    assert_eq!(drip(&mut h), 0);

    let mut h = H::new();
    for _ in 0..AUTOSOLVE_BACKLOG_TARGET + 4 {
        searched(&mut h, &[mate("e8e7", 5)]);
    }
    assert_eq!(walk(&mut h, AUTOSOLVE_QUEUE_CAP, 200, 2_000), AUTOSOLVE_BACKLOG_TARGET);

    let mut h = H::new();
    for _ in 0..AUTOSOLVE_BACKLOG_TARGET + 4 {
        searched(&mut h, &[mate("e8e7", 5)]);
    }
    drip(&mut h);
    for s in passes(&h) {
        let mut s = s;
        s.state = SolveState::Completed;
        s.outcome = "UNKNOWN".into();
        h.q.import_solve(s);
    }
    assert_eq!(drip(&mut h), 4);
    assert_eq!(passes(&h).len(), AUTOSOLVE_BACKLOG_TARGET + 4);
}

/// test_autosolve.py::BacklogTests::test_a_step_that_fills_its_room_mid_search_reads_it_again
/// ::test_a_position_searched_twice_is_read_once
#[test]
fn walk_mid_search_and_twice_searched() {
    let mut h = H::new();
    let parent = searched(&mut h, &[mate("e8f8", 9), mate("e8e7", 5), mate("e8d8", 7)]);
    let mut family = vec![parent];
    for mv in ["e8e7", "e8d8", "e8f8"] {
        family.push(child(&mut h, parent, mv));
    }
    waiting(&mut h, AUTOSOLVE_BACKLOG_TARGET - 2, Status::Unknown);
    let waiting_ids: Vec<u64> = passes(&h).iter().map(|s| s.id).collect();
    assert_eq!(drip(&mut h), 2);
    for s in passes(&h) {
        if !waiting_ids.contains(&s.id) {
            let mut s = s;
            s.state = SolveState::Completed;
            s.outcome = "UNKNOWN".into();
            h.q.import_solve(s);
        }
    }
    assert_eq!(drip(&mut h), 2);
    assert_eq!(passes(&h).iter().filter(|s| family.contains(&s.pos)).count(), 4);

    let mut h = H::new();
    let pos = searched(&mut h, &[mate("e8e7", 5)]);
    h.row(FLOOR, |t| {
        t.pos = pos;
        t.generation = 1;
        t.state = TState::Completed;
        t.nodes_searched = FLOOR;
    });
    assert_eq!(drip(&mut h), 1);
    assert_eq!(passes(&h).len(), 1);
}

/// test_autosolve.py::BacklogTests::test_half_the_hourly_ceiling_is_left_to_landings
/// ::test_a_step_reads_a_bounded_window_and_resumes_below_it ::test_a_step_never_reads_more_than_its_scan
/// ::test_past_the_oldest_search_it_starts_again_from_the_newest ::test_a_full_queue_costs_one_count_and_no_walk
#[test]
fn walk_hour_window_scan_and_wrap() {
    let mut h = H::new();
    h.config(|c| {
        c.arm_rates.insert(ARM_AUTOSOLVE95.into(), 4);
    });
    for _ in 0..5 {
        searched(&mut h, &[mate("e8e7", 5)]);
    }
    assert_eq!(drip(&mut h), 2);
    assert_eq!(drip(&mut h), 0);
    let landed = searched(&mut h, &[mate("e8e7", 5)]);
    assert_eq!(q(&mut h, landed), 1);

    let mut h = H::new();
    let target = searched(&mut h, &[mate("e8e7", 5)]);
    let filler = h.pos();
    for g in 0..5 {
        h.row(FLOOR, |t| {
            t.pos = filler;
            t.generation = g;
            t.state = TState::Completed;
            t.nodes_searched = FLOOR;
        });
    }
    assert_eq!(walk(&mut h, 16, 200, 3), 0);
    assert_eq!(walk(&mut h, 16, 200, 3), 1);
    assert_eq!(passes(&h)[0].pos, target);

    let mut h = H::new();
    for _ in 0..7 {
        searched(&mut h, &[cp("e8e7", 20)]);
    }
    walk(&mut h, 16, 3, 2_000);
    assert_eq!(h.q.arm_state().autosolve_cursor, Some(h.q.max_task_id() - 2));
    assert_eq!(h.q.arm_state().repair_cursor, None, "not the repair walk's cursor");

    let mut h = H::new();
    searched(&mut h, &[mate("e8e7", 5)]);
    assert_eq!(walk(&mut h, 16, 200, 1_000_000_000_000), 1);
    assert_eq!(h.q.arm_state().autosolve_cursor, None);
    let dropped = searched(&mut h, &[mate("e8e7", 5)]);
    assert_eq!(walk(&mut h, 16, 200, 1_000_000_000_000), 1);
    assert_eq!(passes_of(&h, dropped).len(), 1);
    assert_eq!(passes(&h).len(), 2);

    let mut h = H::new();
    for _ in 0..3 {
        searched(&mut h, &[mate("e8e7", 5)]);
    }
    waiting(&mut h, AUTOSOLVE_BACKLOG_TARGET, Status::Unknown);
    assert_eq!(drip(&mut h), 0);
    assert_eq!(h.q.arm_state().autosolve_cursor, None);
}

/// test_autosolve.py::BacklogStateTests::test_a_restart_resumes_the_walk
/// ::test_it_does_not_share_the_repair_walks_file (separate cursors)
#[test]
fn walk_resumes_after_a_restart() {
    let mut h = H::new();
    let older = searched(&mut h, &[mate("e8e7", 5)]);
    let newer = searched(&mut h, &[mate("e8e7", 5)]);
    let newer_task = h.q.max_task_id();
    walk(&mut h, 16, 1, 2_000);
    assert_eq!(h.q.arm_state().autosolve_cursor, Some(newer_task));
    assert_eq!(h.q.arm_state().repair_cursor, None);
    h.q = QueueState::restore(&h.q.snapshot()).unwrap();
    walk(&mut h, 16, 1, 2_000);
    let mut got: Vec<u64> = passes(&h).iter().map(|s| s.pos).collect();
    got.sort();
    assert_eq!(got, vec![older, newer]);
}
