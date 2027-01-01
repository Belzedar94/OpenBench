//! The projector against the facts the writer logs: task history and the
//! per-account totals, notifications, closures and claims, the people ops,
//! idempotence, determinism across batch sizes, and tailing a real store
//! across `log/` and `archive/`.

use av2_facts::meta::{Meta, MetaOp};
use av2_facts::{Clock, Closure, Fact, Opaque, RawJson};
use av2_projection::query::MetaReader;
use av2_projection::{FnResolver, LogTail, NoResolver, Projector};
use av2_queue::backlog::{BacklogItem, ItemState};
use av2_queue::model::{Ping, Pref, Task};
use av2_queue::{Delta, Source, TState};
use rusqlite::Connection;
use std::path::Path;

const T0: i64 = 1_795_856_400_000; // 2026-11-28 09:00 UTC

fn key(i: u64) -> String {
    format!("{i:064x}")
}

fn resolver() -> Box<FnResolver<impl Fn(u64) -> Option<String> + Send>> {
    Box::new(FnResolver(|id| Some(key(id))))
}

fn queue(now: i64, op: &str, deltas: Vec<Delta>) -> Fact {
    queue_ev(now, op, deltas, serde_json::json!([]))
}

fn queue_ev(now: i64, op: &str, deltas: Vec<Delta>, events: serde_json::Value) -> Fact {
    let rec = serde_json::json!({"input": {"op": op, "now": now}, "deltas": deltas, "events": events});
    Fact::Queue(RawJson(rec.to_string()))
}

fn landed(now: i64, pos: u64, task: u64) -> Fact {
    let rec =
        serde_json::json!({"input": {"op": "landed", "now": now, "pos": pos, "task": task, "arbiter": 1}, "deltas": [], "events": []});
    Fact::Queue(RawJson(rec.to_string()))
}

fn task_delta(t: &Task) -> Delta {
    Delta::Task { task: Box::new(t.clone()) }
}

fn meta(at: i64, op: MetaOp) -> Fact {
    Meta::new(at, op).to_fact()
}

/// A USER request, leased, delivered by `owner` on `machine`.
fn lifecycle(id: u64, pos: u64, requester: &str, machine: &str, owner: &str, nodes: u64, done_at: i64) -> Vec<Vec<Fact>> {
    let mut t = Task::new(id, pos, 0, nodes, done_at - 120_000);
    t.source = Source::User;
    t.requested_by = requester.to_string();
    let f1 = vec![queue(done_at - 120_000, "request", vec![task_delta(&t)])];
    t.state = TState::Leased;
    t.machine = machine.to_string();
    t.leased_at = Some(done_at - 60_000);
    let ping = Ping { threads: 8, last_seen: done_at - 60_000, current_task: Some(id), ..Default::default() };
    let f2 =
        vec![queue(done_at - 60_000, "lease", vec![task_delta(&t), Delta::Ping { machine: machine.into(), user: owner.into(), ping }])];
    t.state = TState::Completed;
    t.nodes_searched = nodes;
    t.elapsed = 50.0;
    t.delivered_by = owner.to_string();
    t.completed = Some(done_at);
    let f3 = vec![queue(done_at, "submit", vec![task_delta(&t)]), landed(done_at, pos, id)];
    vec![f1, f2, f3]
}

fn apply_all(p: &mut Projector, frames: &[Vec<Fact>]) {
    for f in frames {
        let seq = p.applied_seq() + 1;
        p.apply_frame(seq, f).unwrap();
    }
    p.commit().unwrap();
}

fn dump(c: &Connection) -> Vec<String> {
    let mut out = Vec::new();
    let tables: Vec<String> = c
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for t in tables {
        let mut st = c.prepare(&format!("SELECT * FROM \"{t}\" ORDER BY 1, 2")).unwrap();
        let n = st.column_count();
        let rows = st
            .query_map([], |r| {
                let mut s = format!("{t}:");
                for i in 0..n {
                    let v: rusqlite::types::Value = r.get(i)?;
                    s.push_str(&format!("{v:?}|"));
                }
                Ok(s)
            })
            .unwrap();
        for r in rows {
            out.push(r.unwrap());
        }
    }
    out
}

#[test]
fn totals_follow_the_completed_rows_including_revival() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let mut frames = lifecycle(1, 10, "alice", "box#1", "bob", 1_000, T0);
    frames.extend(lifecycle(2, 11, "alice", "box#1", "bob", 500, T0 + 1000));
    // An absorbed AUTO row: COMPLETED without machine or nodes...
    let mut t = Task::new(3, 12, 0, 8_000_000, T0);
    t.state = TState::Completed;
    t.completed = Some(T0 + 2000);
    frames.push(vec![queue(T0 + 2000, "position_closed", vec![task_delta(&t)])]);
    apply_all(&mut p, &frames);
    let c = p.conn();
    let tot: (i64, i64) = c
        .query_row("SELECT nodes, tasks FROM contrib_total WHERE machine = 'box#1' AND delivered_by = 'bob'", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(tot, (1_500, 2));
    let absorbed: i64 = c.query_row("SELECT tasks FROM contrib_total WHERE machine = '' AND delivered_by = ''", [], |r| r.get(0)).unwrap();
    assert_eq!(absorbed, 1);
    // ...revived to PENDING: its contribution goes away.
    t.state = TState::Pending;
    t.completed = None;
    apply_all(&mut p, &[vec![queue(T0 + 3000, "request", vec![task_delta(&t)])]]);
    let c = p.conn();
    let absorbed: i64 = c.query_row("SELECT tasks FROM contrib_total WHERE machine = '' AND delivered_by = ''", [], |r| r.get(0)).unwrap();
    assert_eq!(absorbed, 0);
    // The maintained totals equal the GROUP BY of the rows.
    let group: Vec<(String, String, i64, i64)> = c
        .prepare(
            "SELECT machine, delivered_by, SUM(nodes_searched), COUNT(*) FROM task WHERE state = 'COMPLETED' GROUP BY 1, 2 ORDER BY 1, 2",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let kept: Vec<(String, String, i64, i64)> = c
        .prepare("SELECT machine, delivered_by, nodes, tasks FROM contrib_total WHERE tasks != 0 ORDER BY 1, 2")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(group, kept);
    // Keys come from the resolver; the task history keeps every row.
    let k: String = c.query_row("SELECT key FROM task WHERE id = 2", [], |r| r.get(0)).unwrap();
    assert_eq!(k, key(11));
}

/// Max, 27-Dec-2026: the account's queue by batch.
/// math_god, 29-Dec-2026: a script asks which of its requests ended since
/// the last time, and misses none.
#[test]
fn an_account_asks_what_ended_since() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("meta.sqlite");
    let mut p = Projector::open(&path, resolver()).unwrap();
    // Alice's 1, 2 and 3 (the last two in the same millisecond), bob's 4, and
    // carol's 5, which alice shares.
    let mut frames = Vec::new();
    for (id, who, at) in [(1, "alice", T0), (2, "alice", T0 + 1_000), (3, "alice", T0 + 1_000), (4, "bob", T0 + 2_000)] {
        frames.extend(lifecycle(id, 10 + id, who, "m", "w", 64_000_000, at));
    }
    let mut shared = Task::new(5, 15, 0, 64_000_000, T0);
    (shared.source, shared.requested_by, shared.also) = (Source::User, "carol".into(), vec!["alice".into()]);
    (shared.state, shared.completed) = (TState::Completed, Some(T0 + 3_000));
    frames.push(vec![queue(T0 + 3_000, "submit", vec![task_delta(&shared)])]);
    apply_all(&mut p, &frames);
    let r = av2_projection::MetaReader::open(&path).unwrap();
    let all = r.applied_seq().unwrap();
    let ask = |who: &str, from: i64, after: u64, upto: u64, limit: usize| {
        let (rows, end) = r.finished_of(who, from, after, upto, limit).unwrap();
        (rows.iter().map(|t| t.id).collect::<Vec<_>>(), end)
    };
    assert_eq!(ask("alice", T0, 0, all, 10), (vec![1, 2, 3, 5], all));
    assert_eq!(ask("alice", T0 + 1, 0, all, 10), (vec![2, 3, 5], all), "from a time");
    // One at a time, also the two of the same millisecond; the last covered
    // frame is where the next answer starts.
    let mut seen = Vec::new();
    let mut after = 0;
    while after < all {
        let (ids, end) = ask("alice", T0, after, all, 1);
        assert!(ids.len() == 1 && end > after, "{ids:?} {after} {end}");
        seen.extend(ids);
        after = end;
    }
    assert_eq!(seen, [1, 2, 3, 5]);
    // What the log has later waits, whatever its time says.
    assert_eq!(ask("alice", T0, 0, all - 1, 10), (vec![1, 2, 3], all - 1));
    assert_eq!(ask("alice", T0, all - 1, all, 10), (vec![5], all));
    // Requests that end in one frame come together, also past the limit.
    let one = |id| {
        let mut t = Task::new(id, 20 + id, 0, 64_000_000, T0);
        (t.source, t.requested_by, t.state, t.completed) = (Source::User, "dan".into(), TState::Completed, Some(T0 + 500));
        task_delta(&t)
    };
    p.apply_frame(all + 1, &[queue(T0 + 4_000, "land", vec![one(6), one(7), one(8)])]).unwrap();
    p.commit().unwrap();
    assert_eq!(ask("dan", T0, all, all + 1, 2), (vec![6, 7, 8], all + 1));
    assert_eq!(ask("bob", T0, 0, all, 10), (vec![4], all));
    assert_eq!(ask("nobody", T0, 0, all, 10), (vec![], all));
}

#[test]
fn a_batch_counts_what_waits_runs_and_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("meta.sqlite");
    let mut p = Projector::open(&db, resolver()).unwrap();
    let t = |id: u64, state: TState, at: i64| {
        let mut t = Task::new(id, 10 + id, 0, 1_000, if id == 5 { at } else { T0 });
        t.source = Source::User;
        t.requested_by = "alice".into();
        t.route = format!("g1f3,{}", ["f7f6", "e7e5"][id as usize % 2]);
        t.state = state;
        t.completed = (state == TState::Completed).then_some(at);
        t.leased_at = (state == TState::Leased).then_some(at);
        vec![queue(at, "request", vec![task_delta(&t)])]
    };
    let mut frames: Vec<Vec<Fact>> = (1..=4).map(|id| t(id, TState::Pending, T0)).collect();
    // Alone, hours later: no batch to show.
    frames.push(t(5, TState::Pending, T0 + 6 * 3_600_000));
    frames.extend([t(1, TState::Leased, T0 + 1), t(1, TState::Completed, T0 + 2), t(2, TState::Leased, T0 + 3)]);
    apply_all(&mut p, &frames);
    let m = MetaReader::open(&db).unwrap();
    let all = m.batches("alice", 20).unwrap();
    assert_eq!(all.len(), 1, "{all:?}");
    let b = &all[0];
    assert_eq!((b.done, b.running, b.waiting, b.route.as_str()), (1, 1, 2, "g1f3"));
    assert_eq!(m.batch_waiting("alice", b.id).unwrap(), [3, 4]);
    assert_eq!(m.batch_waiting("bob", b.id).unwrap(), [0u64; 0]);
    let of = m.batch_of(&[1, 3, 4, 5]).unwrap();
    assert_eq!((of.get(&1), of.get(&3), of.get(&5) == Some(&b.id)), (None, Some(&b.id), false));
}

/// Max, 28-Dec-2026: one notice for all the computers that stopped, none for
/// a restart of the site or for an account that does not want it, nor for
/// fewer jobs on a computer that works on (celierra, 29-Dec-2026).
#[test]
fn the_bell_tells_that_workers_stopped() {
    const MIN: i64 = 60_000;
    let mut p = Projector::in_memory(resolver()).unwrap();
    let beat = |at: i64, who: &[(&str, &str)]| -> Vec<Fact> {
        let ping = Ping { threads: 1, last_seen: T0 + at * MIN, ..Default::default() };
        let one = |(m, u): &(&str, &str)| Delta::Ping { machine: m.to_string(), user: u.to_string(), ping: ping.clone() };
        vec![queue(T0 + at * MIN, "heartbeat", who.iter().map(one).collect())]
    };
    let rows = |p: &Projector| -> Vec<(String, String, i64, i64)> {
        let mut st = p.conn().prepare("SELECT username, status, count, seen FROM news WHERE kind = 'workers' ORDER BY id").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().collect::<Result<_, _>>().unwrap()
    };
    let run = |p: &mut Projector, from: i64, to: i64, who: &[(&str, &str)]| {
        apply_all(p, &(from..to).map(|m| beat(m, who)).collect::<Vec<_>>());
    };
    let off = MetaOp::NoticePref {
        account: "dan".into(),
        mate: true,
        eval: true,
        eval_cp: 100,
        batch: true,
        single: false,
        workers: false,
        mate_min: 0,
    };
    apply_all(&mut p, &[vec![meta(T0, off)]]);
    let all = [("a", "alice"), ("b#0", "alice"), ("b#1", "alice"), ("c", "alice"), ("d", "dan"), ("e", "eve")];
    run(&mut p, 0, 40, &all);
    // A closed page of the site is no computer that stopped.
    apply_all(&mut p, &[beat(39, &[("browser-1f2e", "eve")])]);
    assert_eq!(rows(&p), [], "all alive");
    // One of alice's stops, and dan's; another one runs one job less.
    run(&mut p, 40, 69, &[all[0], all[1], all[5]]);
    assert_eq!(rows(&p), [], "not half an hour yet");
    run(&mut p, 69, 80, &[all[0], all[1], all[5]]);
    assert_eq!(rows(&p), [("alice".into(), "c".into(), 1, 0)], "b still runs");
    // The other two: the same notice.
    run(&mut p, 80, 120, &[all[5]]);
    assert_eq!(rows(&p), [("alice".into(), "".into(), 3, 0)]);
    // Back, and the site is down for an hour: nobody stopped.
    apply_all(&mut p, &[vec![meta(T0 + 120 * MIN, MetaOp::NoticesSeen { username: "alice".into(), key: None, up_to: None })]]);
    run(&mut p, 120, 125, &all);
    run(&mut p, 185, 186, &[all[5]]);
    run(&mut p, 186, 240, &all);
    assert_eq!(rows(&p), [("alice".into(), "".into(), 3, 1)]);
    // One that did not come back after it is told, half an hour later, once
    // for its two jobs.
    run(&mut p, 300, 301, &[all[5]]);
    run(&mut p, 301, 335, &[all[0], all[3], all[5]]);
    assert_eq!(rows(&p)[1..], [("alice".into(), "b".into(), 1, 0)]);
}

/// rhaxier, 1-Jan-2027: one computer that stops three times is one, and one
/// that is back is none.
#[test]
fn a_computer_that_stops_again_is_still_one() {
    const MIN: i64 = 60_000;
    let mut p = Projector::in_memory(resolver()).unwrap();
    let run = |p: &mut Projector, from: i64, to: i64, who: &[(&str, &str)]| {
        for at in from..to {
            let ping = Ping { threads: 1, last_seen: T0 + at * MIN, ..Default::default() };
            let one = |(m, u): &(&str, &str)| Delta::Ping { machine: m.to_string(), user: u.to_string(), ping: ping.clone() };
            apply_all(p, &[vec![queue(T0 + at * MIN, "heartbeat", who.iter().map(one).collect())]]);
        }
    };
    let told = |p: &Projector| -> Vec<(String, String, i64)> {
        let mut st = p.conn().prepare("SELECT username, status, count FROM news WHERE kind = 'workers' ORDER BY id").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().collect::<Result<_, _>>().unwrap()
    };
    let (a, b, c, other) = (("a#0", "alice"), ("b", "alice"), ("c", "alice"), ("z", "zoe"));
    run(&mut p, 0, 40, &[a, b, c, other]);
    for round in 0..3 {
        let t = 40 + round * 60;
        run(&mut p, t, t + 40, &[b, c, other]);
        assert_eq!(told(&p), [("alice".into(), "a".into(), 1)], "round {round}");
        run(&mut p, t + 40, t + 60, &[a, b, c, other]);
    }
    // Two others stop while it runs: the notice is about them.
    run(&mut p, 220, 260, &[a, other]);
    assert_eq!(told(&p), [("alice".into(), "".into(), 2)]);
    // And it once more.
    run(&mut p, 260, 300, &[other]);
    assert_eq!(told(&p), [("alice".into(), "".into(), 3)]);
}

/// math_god, 31-Dec-2026: a worker with an old net gets no search, and the
/// notice says what to do; not when another of them only stopped.  A Mac
/// has no newer engine (Max).
#[test]
fn the_bell_tells_that_a_worker_is_too_old() {
    const MIN: i64 = 60_000;
    let mut p = Projector::in_memory(resolver()).unwrap();
    let mut beat = |at: i64, who: &[(&str, &str, i64)]| {
        let one = |(m, u, build): &(&str, &str, i64)| {
            let os = if m.starts_with("mac") { "Darwin 27.0.0" } else { "Linux 6.8" }.into();
            let ping = Ping { threads: 1, last_seen: T0 + at * MIN, worker_build: Some(*build), os, ..Default::default() };
            Delta::Ping { machine: m.to_string(), user: u.to_string(), ping }
        };
        apply_all(&mut p, &[vec![queue(T0 + at * MIN, "heartbeat", who.iter().map(one).collect())]]);
    };
    let (old, new) = (2026112501, 2027010201);
    let run = |beat: &mut dyn FnMut(i64, &[(&str, &str, i64)]), from: i64, to: i64, who: &[(&str, &str, i64)]| {
        (from..to).for_each(|at| beat(at, who));
    };
    run(
        &mut beat,
        0,
        40,
        &[("a", "alice", old), ("b", "bob", new), ("c", "carol", old), ("d", "carol", new), ("e", "eve", new), ("mac", "mia", old)],
    );
    run(&mut beat, 40, 50, &[("d", "carol", new), ("e", "eve", new)]);
    run(&mut beat, 50, 100, &[("e", "eve", new)]);
    let mut st = p.conn().prepare("SELECT username, count, after FROM news WHERE kind = 'workers' ORDER BY username").unwrap();
    let rows: Vec<(String, i64, i64)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect();
    assert_eq!(rows, [("alice".into(), 1, 1), ("bob".into(), 1, 0), ("carol".into(), 2, 0), ("mia".into(), 1, 2)]);
}

/// Max, 27-Dec-2026: a followed line has one unread notice, which follows
/// the value; a read one is left alone; own news are not told twice.
#[test]
fn the_bell_tells_what_happens_to_a_followed_line() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let follow = |who: &str, on: bool| MetaOp::Follow {
        account: who.into(),
        key: key(7),
        route: "g1f3".into(),
        value: Some(100),
        status: "UNKNOWN".into(),
        on,
    };
    let now = |value: Option<i32>, status: &str| MetaOp::FollowNews { key: key(7), value, status: status.into() };
    let prefs = MetaOp::NoticePref {
        account: "dan".into(),
        mate: true,
        eval: true,
        eval_cp: 300,
        batch: false,
        single: false,
        workers: true,
        mate_min: 0,
    };
    let rows = |p: &Projector| -> Vec<(String, String, Option<i32>, Option<i32>)> {
        let mut st = p.conn().prepare("SELECT username, kind, before, after FROM news ORDER BY id").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().collect::<Result<_, _>>().unwrap()
    };
    let row = |who: &str, kind: &str, before: i32, after: Option<i32>| (who.to_string(), kind.to_string(), Some(before), after);
    let one = |p: &mut Projector, at: i64, op: MetaOp| apply_all(p, &[vec![meta(T0 + at, op)]]);
    for op in [prefs, follow("alice", true), follow("dan", true), follow("eve", true), follow("eve", false)] {
        one(&mut p, 0, op);
    }
    one(&mut p, 1, now(Some(150), "UNKNOWN"));
    assert_eq!(rows(&p), []);
    one(&mut p, 2, now(Some(220), "UNKNOWN"));
    assert_eq!(rows(&p), [row("alice", "eval", 100, Some(220))]);
    // Again: the same notice, from the first value.
    one(&mut p, 3, now(Some(450), "UNKNOWN"));
    assert_eq!(rows(&p), [row("alice", "eval", 100, Some(450)), row("dan", "eval", 100, Some(450))]);
    // Back where it was: nothing to tell any more.
    one(&mut p, 4, now(Some(110), "UNKNOWN"));
    assert_eq!(rows(&p), []);
    one(&mut p, 5, now(Some(500), "UNKNOWN"));
    one(&mut p, 6, MetaOp::NoticesSeen { username: "alice".into(), key: None, up_to: None });
    // Solved: a new notice for the account that read the last one.
    one(&mut p, 7, now(None, "WHITE_WIN"));
    assert_eq!(rows(&p), [row("alice", "eval", 110, Some(500)), row("dan", "mate", 110, None), row("alice", "mate", 500, None)]);
    // Following twice keeps the first row, and the same news is told once.
    one(&mut p, 8, follow("alice", true));
    one(&mut p, 9, now(None, "WHITE_WIN"));
    assert_eq!(rows(&p).len(), 3);
}

/// Max, 28-Dec-2026: the bell says when a sweep ended.  One that goes on and
/// ends again keeps its unread notice.
#[test]
fn the_bell_tells_that_a_sweep_ended() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let ended = |who: &str, k: u64, state: &str, searches: u32, solved: u32| MetaOp::SweepEnded {
        account: who.into(),
        key: key(k),
        route: "g1f3".into(),
        state: state.into(),
        searches,
        solved,
    };
    let off = MetaOp::NoticePref {
        account: "dan".into(),
        mate: true,
        eval: true,
        eval_cp: 100,
        batch: false,
        single: false,
        workers: true,
        mate_min: 0,
    };
    type Row = (String, String, String, i64, i64);
    let rows = |p: &Projector| -> Vec<Row> {
        let mut st = p.conn().prepare("SELECT username, key, status, count, after FROM news WHERE kind = 'sweep' ORDER BY id").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().collect::<Result<_, _>>().unwrap()
    };
    let row = |k: u64, state: &str, n: i64, solved: i64| ("alice".to_string(), key(k), state.to_string(), n, solved);
    let one = |p: &mut Projector, at: i64, op: MetaOp| apply_all(p, &[vec![meta(T0 + at, op)]]);
    for (at, op) in [off, ended("alice", 7, "cap", 500, 14), ended("dan", 7, "cap", 500, 14)].into_iter().enumerate() {
        one(&mut p, at as i64, op);
    }
    assert_eq!(rows(&p), [row(7, "cap", 500, 14)], "not for dan, who wants no batches");
    one(&mut p, 5, ended("alice", 7, "finished", 620, 20));
    one(&mut p, 6, ended("alice", 8, "solved", 3, 1));
    assert_eq!(rows(&p), [row(7, "finished", 620, 20), row(8, "solved", 3, 1)]);
    one(&mut p, 7, MetaOp::NoticesSeen { username: "alice".into(), key: None, up_to: None });
    one(&mut p, 8, ended("alice", 7, "finished", 700, 21));
    assert_eq!(rows(&p).len(), 3, "a read one stays as it was");
}

/// The rows of `news`: who, kind, key, count.
fn news(p: &Projector) -> Vec<(String, String, String, i64)> {
    let mut st = p.conn().prepare("SELECT username, kind, key, count FROM news ORDER BY id").unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().collect::<Result<_, _>>().unwrap()
}

fn analysed(at: i64, task: u64, before: Option<i32>, after: Option<i32>, status: &str) -> Fact {
    meta(at, MetaOp::AnalysisNews { task, before, after, status: status.into(), mate: None })
}

/// Max, 27-Dec-2026: a mate, an eval that moved, and nothing for the rest
/// unless the account asks for it.
#[test]
fn the_bell_tells_mates_and_eval_moves() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    // carol had muted the old notices and chose nothing since: nothing.
    // dan wants every analysis, and evals only from 3 pawns.
    let prefs = MetaOp::NoticePref {
        account: "dan".into(),
        mate: true,
        eval: true,
        eval_cp: 300,
        batch: false,
        single: true,
        workers: true,
        mate_min: 0,
    };
    apply_all(&mut p, &[vec![meta(T0, MetaOp::NotifyPref { account: "carol".into(), notify_ready: false }), meta(T0, prefs)]]);
    let mut frames = Vec::new();
    for id in 1..=5 {
        let mut t = Task::new(id, 10 + id, 0, 1_000, T0);
        t.source = Source::User;
        t.requested_by = "alice".into();
        // Backers; alice twice is one notice.
        t.also = vec!["dan".into(), "carol".into(), "alice".into()];
        // The last one is a low-priority request of the API: only its backers.
        if id == 5 {
            t.background = true;
            t.also.pop();
        }
        frames.push(vec![queue(T0, "request", vec![task_delta(&t)])]);
    }
    frames.push(vec![analysed(T0 + 1, 1, Some(120), None, "WHITE_WIN")]);
    frames.push(vec![analysed(T0 + 2, 2, Some(120), Some(20), "UNKNOWN")]);
    frames.push(vec![analysed(T0 + 3, 3, Some(120), Some(21), "UNKNOWN")]);
    // A first value is not a move.
    frames.push(vec![analysed(T0 + 4, 4, None, Some(900), "UNKNOWN")]);
    frames.push(vec![analysed(T0 + 5, 5, Some(0), Some(500), "UNKNOWN")]);
    // A task this projection does not know.
    frames.push(vec![analysed(T0 + 6, 99, Some(0), Some(500), "UNKNOWN")]);
    apply_all(&mut p, &frames);
    let row = |who: &str, kind: &str, id: u64| (who.to_string(), kind.to_string(), key(10 + id), 1);
    assert_eq!(
        news(&p),
        vec![
            row("alice", "mate", 1),
            row("dan", "mate", 1),
            row("alice", "eval", 2),
            ("dan".to_string(), "single".to_string(), String::new(), 3),
            row("dan", "eval", 5),
        ]
    );
    // Seen: a visit to the position marks only that position's notices.
    let unseen = |p: &Projector| -> i64 { p.conn().query_row("SELECT COUNT(*) FROM news WHERE seen = 0", [], |r| r.get(0)).unwrap() };
    let visit = |k: String| vec![meta(T0 + 9, MetaOp::NoticesSeen { username: "dan".into(), key: Some(k), up_to: None })];
    apply_all(&mut p, &[visit(key(99))]);
    assert_eq!(unseen(&p), 5);
    apply_all(&mut p, &[visit(key(11))]);
    assert_eq!(unseen(&p), 4);
    let created: i64 = p.conn().query_row("SELECT MIN(created) FROM news WHERE username = 'alice'", [], |r| r.get(0)).unwrap();
    assert_eq!(created, T0 + 1);
}

/// 28-Dec-2026: a list of 60 mates is one notice that counts them, not 60;
/// the ones an older release left unread go into it too.
#[test]
fn many_mates_are_one_notice() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let ask = |id: u64, route: &str| {
        let mut t = Task::new(id, 10 + id, 0, 1_000, T0);
        t.source = Source::User;
        t.requested_by = "alice".into();
        t.route = route.into();
        vec![queue(T0, "request", vec![task_delta(&t)])]
    };
    let mate = |id: u64| vec![analysed(T0 + id as i64, id, Some(120), Some(10_000), "WHITE_WIN")];
    apply_all(&mut p, &[ask(1, "g1f3,f7f6,e2e3"), ask(2, "g1f3,f7f6,e2e4"), ask(3, "g1f3,e7e5"), ask(4, "g1f3,f7f6,d2d4")]);
    apply_all(&mut p, &[mate(1), mate(1)]);
    let one = |k: String, n: i64| ("alice".to_string(), "mate".to_string(), k, n);
    assert_eq!(news(&p), vec![one(key(11), 1)], "the same position twice is one");
    apply_all(&mut p, &[mate(2)]);
    let line = |p: &Projector| -> (String, String) {
        p.conn().query_row("SELECT route, first FROM news WHERE seen = 0", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    };
    assert_eq!((news(&p), line(&p)), (vec![one(String::new(), 2)], ("g1f3,f7f6".into(), key(11))));
    p.conn()
        .execute("INSERT INTO news(username, kind, key, route, created) VALUES ('alice', 'mate', 'old', 'g1f3,f7f6,e2e3,d7d5', 1)", [])
        .unwrap();
    apply_all(&mut p, &[mate(4)]);
    assert_eq!((news(&p), line(&p)), (vec![one(String::new(), 4)], ("g1f3,f7f6".into(), key(11))));
    // The notice of a followed line is not counted in.
    p.conn()
        .execute_batch(
            "INSERT INTO news(id, username, kind, key, created) VALUES (900, 'alice', 'mate', 'followed', 2);
             INSERT INTO follow(account, key, route, notice, since) VALUES ('alice', 'followed', '', 900, 2);",
        )
        .unwrap();
    apply_all(&mut p, &[mate(4)]);
    assert_eq!(news(&p), vec![one(String::new(), 5), one("followed".into(), 1)]);
    p.conn().execute("DELETE FROM news WHERE id = 900", []).unwrap();
    // Read: the next one is a notice of its own again.
    let read = MetaOp::NoticesSeen { username: "alice".into(), key: None, up_to: None };
    apply_all(&mut p, &[vec![meta(T0 + 9, read)], mate(3)]);
    assert_eq!(news(&p)[1], one(key(13), 1));
}

/// A batch is one notice when its last request is done, and an unread one
/// takes in the batches that end after it.
#[test]
fn a_batch_is_one_notice() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let min = 60_000;
    let ask = |id: u64, at: i64| {
        let mut t = Task::new(id, 10 + id, 0, 1_000, at);
        t.source = Source::User;
        t.requested_by = "alice".into();
        t.route = ["", "g1f3,f7f6,e2e3", "g1f3,f7f6,e2e4", "g1f3,f7f6,e2e3,d7d5"].get(id as usize).unwrap_or(&"g1f3,f7f6").to_string();
        t
    };
    let made = |t: &Task| vec![queue(t.created, "request", vec![task_delta(t)])];
    let ends = |t: &Task, state: TState, at: i64| {
        let mut t = t.clone();
        t.state = state;
        t.completed = Some(at);
        vec![queue(at, "submit", vec![task_delta(&t)])]
    };
    // Three within minutes of one another, one of them later cancelled.
    let (a, b, c) = (ask(1, T0), ask(2, T0 + 9 * min), ask(3, T0 + 18 * min));
    apply_all(&mut p, &[made(&a), made(&b), made(&c), ends(&a, TState::Completed, T0 + 19 * min)]);
    // A lease that starts or expires changes nothing.
    let mut leased = b.clone();
    leased.state = TState::Leased;
    apply_all(&mut p, &[vec![queue(T0 + 20 * min, "lease", vec![task_delta(&leased)])], made(&b)]);
    apply_all(&mut p, &[vec![queue(T0 + 21 * min, "cancel", vec![Delta::DropTask { id: 3 }])]]);
    assert_eq!(news(&p), vec![]);
    apply_all(&mut p, &[ends(&b, TState::Completed, T0 + 22 * min)]);
    let batch = |n: i64| ("alice".to_string(), "batch".to_string(), String::new(), n);
    assert_eq!(news(&p), vec![batch(2)]);
    // The moves its requests share, and the position of the first one.
    let line = |p: &Projector| -> (String, bool) {
        p.conn().query_row("SELECT route, first != '' FROM news ORDER BY id DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    };
    assert_eq!(line(&p), ("g1f3,f7f6".to_string(), true));
    // One request alone is no batch.
    let d = ask(4, T0 + 60 * min);
    apply_all(&mut p, &[made(&d), ends(&d, TState::Completed, T0 + 61 * min)]);
    assert_eq!(news(&p), vec![batch(2)]);
    // The next batch joins the unread notice; after reading, a new one.
    let two = |p: &mut Projector, id: u64, at: i64| {
        let (x, y) = (ask(id, at), ask(id + 1, at));
        apply_all(p, &[made(&x), made(&y), ends(&x, TState::Completed, at + min), ends(&y, TState::Completed, at + min)]);
    };
    two(&mut p, 5, T0 + 120 * min);
    assert_eq!(news(&p), vec![batch(4)]);
    apply_all(
        &mut p,
        &[vec![meta(T0 + 130 * min, MetaOp::NoticesSeen { username: "alice".into(), key: Some(String::new()), up_to: None })]],
    );
    two(&mut p, 7, T0 + 180 * min);
    assert_eq!(news(&p), vec![batch(4), batch(2)]);
    // Nothing is left behind.
    let left: i64 =
        p.conn().query_row("SELECT (SELECT COUNT(*) FROM batch) + (SELECT COUNT(*) FROM batch_task)", [], |r| r.get(0)).unwrap();
    assert_eq!(left, 0);
    // Turned off: no notice.
    let off = MetaOp::NoticePref {
        account: "alice".into(),
        mate: true,
        eval: true,
        eval_cp: 100,
        batch: false,
        single: false,
        workers: true,
        mate_min: 0,
    };
    apply_all(&mut p, &[vec![meta(T0 + 200 * min, off)]]);
    two(&mut p, 9, T0 + 240 * min);
    assert_eq!(news(&p).len(), 2);
}

/// An account with very many unseen notices: the count stops, and a visit
/// looks at the newest ones only.
#[test]
fn many_unseen_notices() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    p.conn()
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
             INSERT INTO news(username, kind, key, created) SELECT 'jean', 'single', 'k' || i, i FROM n;
             INSERT INTO news(username, kind, key, created) VALUES ('jean', 'mate', 'k2990', 3001), ('dan', 'mate', 'k2990', 5);",
        )
        .unwrap();
    let read = |p: &Projector| {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("m.sqlite");
        p.conn().execute("VACUUM INTO ?1", [db.to_str().unwrap()]).unwrap();
        (MetaReader::open(&db).unwrap(), dir)
    };
    let (r, _d) = read(&p);
    let n = r.notices("jean", 10).unwrap();
    assert_eq!((n.unseen, n.rows.len(), n.rows[0].key.as_str()), (av2_projection::query::UNSEEN_CAP, 10, "k2990"));
    assert_eq!(r.notices("dan", 10).unwrap().unseen, 1);
    assert!(r.unseen_at("jean", "k2990", 50).unwrap() && r.unseen_at("jean", "k2952", 50).unwrap());
    assert!(
        !r.unseen_at("jean", "k2951", 50).unwrap()
            && !r.unseen_at("jean", "nope", 50).unwrap()
            && !r.unseen_at("nobody", "k1", 50).unwrap()
    );
    // A visit marks both notices of the position, and nobody else's.
    let seen = |p: &Projector| -> Vec<(String, String)> {
        let mut st = p.conn().prepare("SELECT username, key FROM news WHERE seen = 1 ORDER BY id").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap()
    };
    let visit = |key: Option<&str>| meta(T0, MetaOp::NoticesSeen { username: "jean".into(), key: key.map(str::to_string), up_to: None });
    apply_all(&mut p, &[vec![visit(Some("k2990"))]]);
    assert_eq!(seen(&p), vec![("jean".to_string(), "k2990".to_string()); 2]);
    let (r, _d) = read(&p);
    assert!(!r.unseen_at("jean", "k2990", 50).unwrap());
    // "Mark all read" still marks every one.
    apply_all(&mut p, &[vec![visit(None)]]);
    let left: Vec<String> = {
        let mut st = p.conn().prepare("SELECT username FROM news WHERE seen = 0").unwrap();
        st.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    };
    assert_eq!(left, ["dan"]);
}

#[test]
fn closures_events_provenance_and_claims() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let claim = |id: u64, winner: &str| {
        meta(
            T0,
            MetaOp::ClaimStored {
                id: Some(id),
                position_key: key(5),
                parent_key: key(4),
                task: Some(9),
                account: "x".into(),
                engine_sha: String::new(),
                kind: "MATE".into(),
                winner: winner.into(),
                pv: "e2e4 e7e5".into(),
            },
        )
    };
    let frames = vec![
        vec![Fact::Clock(Clock { ms: T0 }), claim(1, "WHITE"), claim(2, "BLACK"), claim(3, "WHITE")],
        vec![
            Fact::Clock(Clock { ms: T0 + 10 }),
            meta(0, MetaOp::ClaimRefuted { position_key: key(5), pv: "e2e4 e7e5".into(), parent_key: Some(key(4)) }),
        ],
        vec![
            Fact::Clock(Clock { ms: T0 + 20 }),
            claim(4, "WHITE"),
            claim(5, "BLACK"),
            Fact::Closure(Closure {
                key: key(5),
                status: "WHITE_WIN".into(),
                closure: "TB".into(),
                proof: String::new(),
                source: "USER".into(),
                task: Some(9),
                account: "x".into(),
                engine_sha: "abc".into(),
                extra: vec![("dtz".into(), serde_json::json!(12))],
            }),
            Fact::Opaque(Opaque { kind: "CLOSURE_REVOKED".into(), data: RawJson(r#"{"key":"k","reason":"x"}"#.into()) }),
            Fact::Opaque(Opaque { kind: "lowercase-not-an-event".into(), data: RawJson("{}".into()) }),
            queue_ev(T0 + 20, "cascade", vec![], serde_json::json!([{"kind": "VALUE_CASCADE", "payload": {"pos": 7, "queued": 2}}])),
        ],
    ];
    apply_all(&mut p, &frames);
    let c = p.conn();
    let res: Vec<(i64, String)> = c
        .prepare("SELECT id, resolution FROM pending_claim ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let want: Vec<(i64, String)> = vec![(1, "REFUTED"), (2, "REFUTED"), (3, "REFUTED"), (4, "CONFIRMED"), (5, "CONTRADICTED")]
        .into_iter()
        .map(|(i, s)| (i, s.to_string()))
        .collect();
    assert_eq!(res, want);
    // One row for the closing and who made it, its number in db_event's count.
    let ev = av2_projection::closing::of_key(c, &key(5), 9).unwrap();
    assert_eq!((ev.len(), ev[0].id, ev[0].ts, ev[0].key.clone()), (1, 1, T0 + 20, Some(key(5))));
    assert_eq!(ev[0].payload, serde_json::json!({"key": key(5), "status": "WHITE_WIN", "closure": "TB", "source": "USER", "dtz": 12}));
    let p = av2_projection::closing::provenance(c, &key(5)).unwrap().unwrap();
    assert_eq!((p.engine_sha.as_str(), p.account.as_str(), p.task_id, p.closure.as_str()), ("abc", "x", Some(9), "TB"));
    // The queue's event named the position by id: the projection names it by key.
    let vc: String = c.query_row("SELECT payload FROM db_event WHERE kind = 'VALUE_CASCADE'", [], |r| r.get(0)).unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&vc).unwrap(), serde_json::json!({"key": key(7), "queued": 2}));
    let skipped: i64 = c.query_row("SELECT count FROM skipped WHERE name = 'opaque:lowercase-not-an-event'", [], |r| r.get(0)).unwrap();
    assert_eq!(skipped, 1);
    let ids: (i64, i64) = c.query_row("SELECT COUNT(*), MAX(id) FROM db_event", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(ids, (2, 3));
}

/// Max, 30-Dec-2026: how many positions the searches of an account closed,
/// by hour, and the longest mate among them.
#[test]
fn solved_positions_by_account() {
    const HOUR: i64 = 3_600_000;
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("meta.sqlite");
    let mut p = Projector::open(&db, resolver()).unwrap();
    let t0 = T0.div_euclid(HOUR) * HOUR;
    let closed = |i: u64, account: &str, mate: Option<i64>| {
        Fact::Closure(Closure {
            key: key(i),
            status: "WHITE_WIN".into(),
            closure: "MATE_PV".into(),
            source: "USER".into(),
            account: account.into(),
            extra: mate.map(|m| ("mate_in".to_string(), serde_json::json!(m))).into_iter().collect(),
            ..Default::default()
        })
    };
    apply_all(
        &mut p,
        &[
            vec![Fact::Clock(Clock { ms: t0 + 5 }), closed(1, "ann", None), closed(2, "ann", Some(9)), closed(3, "", Some(99))],
            vec![Fact::Clock(Clock { ms: t0 + 9 }), closed(4, "ann", Some(9)), closed(5, "bob", Some(3))],
            vec![Fact::Clock(Clock { ms: t0 + HOUR }), closed(6, "ann", Some(21)), closed(7, "ann", Some(20))],
        ],
    );
    drop(p);
    let r = av2_projection::query::MetaReader::open(&db).unwrap();
    let of = |from: i64| {
        let (by, first) = r.solved(from).unwrap();
        assert_eq!(first, Some(t0));
        let mut by: Vec<_> = by.into_iter().map(|(who, s)| (who, s.n, s.longest)).collect();
        by.sort();
        by
    };
    assert_eq!(of(0), [("ann".to_string(), 5, vec![(21, key(6)), (9, key(2))]), ("bob".to_string(), 1, vec![(3, key(5))])]);
    // Whole hours: none before the time asked for.
    assert_eq!(of(t0 + 1), [("ann".to_string(), 2, vec![(21, key(6))])]);
    assert!(of(t0 + HOUR + 1).is_empty());
}

fn backlog(items: &[(u64, u64, ItemState, &str)]) -> Fact {
    let deltas = items
        .iter()
        .map(|&(id, pos, state, by)| Delta::BacklogItem {
            item: Box::new(BacklogItem {
                id,
                backlog: "lost".into(),
                pos,
                state,
                reason: String::new(),
                adopted_by: by.into(),
                adopted_at: (state == ItemState::Adopted).then_some(T0),
                task: None,
                added: T0,
                rank: 0,
            }),
        })
        .collect();
    queue(T0, "backlog", deltas)
}

#[test]
fn people_ops() {
    let mut p = Projector::in_memory(Box::new(NoResolver)).unwrap();
    let sug = |id: u64, key_n: u64, name: &str, kind: &str| MetaOp::NameSuggest {
        id: Some(id),
        key: key(key_n),
        proposed_name: name.into(),
        kind: kind.into(),
        previous_name: String::new(),
        comment: String::new(),
        suggested_by: "eve".into(),
        ip: "1.2.3.4".into(),
        line: String::new(),
    };
    let resolve = |id: u64, at: i64| meta(at, MetaOp::NameResolve { id, status: "APPROVED".into(), resolved_by: "mod".into(), kind: None });
    let frames = vec![
        vec![meta(
            T0,
            MetaOp::CampaignPropose {
                id: 7,
                name: "Nf3 line".into(),
                root: key(1),
                line_san: "1.Nf3".into(),
                state: "PROPOSED".into(),
                proposed_by: "eve".into(),
                proposed_token: "tok".into(),
                proposed_ip: String::new(),
            },
        )],
        vec![
            meta(T0 + 1, MetaOp::CampaignVote { campaign: 7, token: "a".into(), name: String::new() }),
            meta(T0 + 2, MetaOp::CampaignVote { campaign: 7, token: "b".into(), name: String::new() }),
            meta(T0 + 3, MetaOp::CampaignVote { campaign: 7, token: "a".into(), name: String::new() }),
        ],
        vec![
            meta(T0 + 4, MetaOp::CampaignUnvote { campaign: 7, token: "b".into() }),
            meta(T0 + 5, MetaOp::CampaignState { id: 7, state: "ACTIVE".into() }),
        ],
        vec![meta(T0, sug(1, 1, "First", "NEW")), meta(T0, sug(2, 2, "Second", "NEW")), meta(T0, sug(3, 1, "First fixed", "EDIT"))],
        vec![resolve(1, T0 + 10), resolve(2, T0 + 11), resolve(3, T0 + 12)],
        vec![meta(T0, sug(4, 2, "", "HIDE")), resolve(4, T0 + 13), meta(T0, sug(5, 1, "", "DEL")), resolve(5, T0 + 14)],
        vec![Fact::Meta(RawJson(r#"{"op":"from_the_future","at":1}"#.into()))],
    ];
    apply_all(&mut p, &frames);
    let c = p.conn();
    let camp: (i64, String, i64, Option<i64>) = c
        .query_row("SELECT votes, state, active, activated_at FROM campaign WHERE id = 7", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap();
    assert_eq!(camp, (1, "ACTIVE".into(), 1, Some(T0 + 5)));
    let skipped: i64 = c.query_row("SELECT count FROM skipped WHERE name = 'meta:unknown-op'", [], |r| r.get(0)).unwrap();
    assert_eq!(skipped, 1);
    drop(frames);
    // The reader over a file: write the same frames to a file projection.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("meta.sqlite");
    let mut q = Projector::open(&db, resolver()).unwrap();
    let rows = dump(p.conn());
    // Re-run on disk to read it through MetaReader.
    let frames2 = vec![
        vec![meta(T0, sug(1, 1, "First", "NEW")), meta(T0, sug(2, 2, "Second", "NEW")), meta(T0, sug(3, 1, "First fixed", "EDIT"))],
        vec![resolve(1, T0 + 10), resolve(2, T0 + 11), resolve(3, T0 + 12)],
        vec![meta(T0, sug(4, 2, "", "HIDE")), resolve(4, T0 + 13)],
        // The backlog is queue state: its rows arrive whole, by position id.
        vec![backlog(&[(1, 1, ItemState::Open, ""), (2, 2, ItemState::Open, ""), (3, 3, ItemState::Open, "")])],
        vec![backlog(&[(2, 2, ItemState::Adopted, "eve")])],
    ];
    apply_all(&mut q, &frames2);
    drop(q);
    let r = MetaReader::open(&db).unwrap();
    let names = r.community_names().unwrap();
    assert_eq!(names.names.get(&key(1)).map(|e| e.name.as_str()), Some("First fixed"));
    assert!(!names.names.contains_key(&key(2)));
    assert!(names.hidden.contains_key(&key(2)));
    let bl = r.backlogs().unwrap();
    assert_eq!((bl[0].open, bl[0].adopted, bl[0].adopters), (2, 1, 1));
    assert!(!rows.is_empty());
}

/// The descriptions of openings: one in force per position, and the pages
/// that show them move when one is decided.
#[test]
fn one_description_is_in_force_per_opening() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("meta.sqlite");
    let mut p = Projector::open(&db, resolver()).unwrap();
    let send = |id: u64, k: u64, text: &str, by: &str, at: i64| {
        let op = MetaOp::DescriptionSuggest {
            id,
            key: key(k),
            text: text.into(),
            link: String::new(),
            suggested_by: by.into(),
            ip: "1.2.3.4".into(),
        };
        meta(at, op)
    };
    let decide =
        |id: u64, status: &str, at: i64| meta(at, MetaOp::DescriptionResolve { id, status: status.into(), resolved_by: "mod".into() });
    apply_all(&mut p, &[vec![send(1, 1, "first", "eve", T0), send(2, 1, "second", "", T0 + 1), send(3, 2, "other", "eve", T0 + 2)]]);
    let r = MetaReader::open(&db).unwrap();
    let shown = |k: u64| r.description(&key(k)).unwrap().map(|d| d.text);
    assert_eq!((shown(1), r.pending_descriptions_count().unwrap()), (None, 3));
    assert_eq!(r.waiting_description(&key(1), "eve").unwrap().unwrap().text, "first");
    assert_eq!(r.waiting_description(&key(1), "bob").unwrap(), None);
    // Sent again by its author: the same row, written whole.
    let before = r.names_epoch().unwrap();
    apply_all(&mut p, &[vec![send(1, 1, "first, again", "eve", T0 + 5)]]);
    assert_eq!(r.names_epoch().unwrap(), before, "what waits shows nowhere");
    apply_all(&mut p, &[vec![decide(1, "APPROVED", T0 + 10), decide(3, "APPROVED", T0 + 11)]]);
    assert_eq!((shown(1).as_deref(), shown(2).as_deref()), (Some("first, again"), Some("other")));
    let first = r.names_epoch().unwrap();
    assert_ne!(first, before);
    apply_all(&mut p, &[vec![decide(2, "APPROVED", T0 + 12)]]);
    assert_eq!((shown(1).as_deref(), shown(2).as_deref()), (Some("second"), Some("other")));
    apply_all(&mut p, &[vec![decide(2, "REMOVED", T0 + 13)]]);
    assert_eq!((shown(1), r.pending_descriptions_count().unwrap()), (None, 0));
    assert_ne!(r.names_epoch().unwrap(), first);
    let all = r.all_descriptions().unwrap();
    assert_eq!(all.iter().map(|(d, _)| d.status.as_str()).collect::<Vec<_>>(), ["REPLACED", "REMOVED", "APPROVED"]);
    assert_eq!((all[0].0.created, all[0].1.as_str()), (T0 + 5, "1.2.3.4"));
}

/// The mate lengths of a `root_extreme` op go to `root_mate`; a row without
/// them (an older release's) leaves them unknown.
#[test]
fn the_records_carry_mate_lengths() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let row = |v: serde_json::Value| MetaOp::RootExtreme { row: v.as_object().unwrap().clone().into_iter().collect() };
    let read = |p: &Projector| -> (i64, Option<i64>, Option<i64>, Option<i64>) {
        p.conn()
            .query_row(
                "SELECT best_value, short_mate, long_mate, last_mate FROM root_extreme e LEFT JOIN root_mate m ON m.key = e.key",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    };
    let old = serde_json::json!({"key": "k", "best_value": 10_000, "best_status": "WHITE_WIN"});
    apply_all(&mut p, &[vec![meta(T0, row(old))]]);
    assert_eq!(read(&p), (10_000, None, None, None));
    let new = serde_json::json!({"key": "k", "best_value": 10_000, "best_status": "WHITE_WIN", "short_mate": 53, "short_at": T0, "long_mate": 61, "long_at": T0, "last_mate": 59});
    apply_all(&mut p, &[vec![meta(T0 + 1, row(new))]]);
    assert_eq!(read(&p), (10_000, Some(53), Some(61), Some(59)));
}

/// Max, 27-Dec-2026: one value per day of the openings' graph, starting with
/// the value from before the table.
#[test]
fn the_values_of_the_openings_are_kept_by_day() {
    const DAY: i64 = 86_400_000;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("meta.sqlite");
    let mut p = Projector::open(&db, resolver()).unwrap();
    let row = |at: i64, v: i64| {
        let row = serde_json::json!({"key": "k", "last_value": v, "last_status": "UNKNOWN", "changed_at": at});
        vec![meta(at, MetaOp::RootExtreme { row: row.as_object().unwrap().clone().into_iter().collect() })]
    };
    apply_all(&mut p, &[row(T0, 100)]);
    p.conn().execute("DELETE FROM root_day", []).unwrap();
    apply_all(&mut p, &[row(T0 + 20 * DAY, 120), row(T0 + 20 * DAY + 1, 130), row(T0 + 22 * DAY, 90)]);
    p.commit().unwrap();
    let m = MetaReader::open(&db).unwrap();
    let d0 = T0 / DAY;
    let days = |since: i64| m.root_days(since).unwrap()["k"].iter().map(|d| (d.0 - d0, d.1)).collect::<Vec<_>>();
    assert_eq!(days(d0 + 5), [(0, 100), (20, 130), (22, 90)]);
    assert_eq!(days(d0 + 21), [(20, 130), (22, 90)]);
}

#[test]
fn idempotent_and_batch_size_independent() {
    let mut frames: Vec<Vec<Fact>> = Vec::new();
    for i in 0..40u64 {
        frames.extend(lifecycle(
            i + 1,
            100 + i % 7,
            &format!("u{}", i % 3),
            &format!("m{}", i % 4),
            &format!("o{}", i % 4),
            1000 + i,
            T0 + i as i64 * 1000,
        ));
        if i % 9 == 0 {
            frames.push(vec![Fact::Closure(Closure {
                key: key(100 + i % 7),
                status: "DRAW".into(),
                closure: "MINIMAX".into(),
                ..Default::default()
            })]);
        }
    }
    // One frame at a time, one commit at the end.
    let mut a = Projector::in_memory(resolver()).unwrap();
    apply_all(&mut a, &frames);
    // Commit after every frame, and every frame offered twice.
    let mut b = Projector::in_memory(resolver()).unwrap();
    for (i, f) in frames.iter().enumerate() {
        let seq = i as u64 + 1;
        assert!(b.apply_frame(seq, f).unwrap());
        assert!(!b.apply_frame(seq, f).unwrap());
        b.commit().unwrap();
    }
    assert_eq!(dump(a.conn()), dump(b.conn()));
    assert_eq!(a.applied_seq(), frames.len() as u64);
}

fn frame_body(seq: u64, facts: &[Fact]) -> Vec<u8> {
    let enc = av2_facts::encode_all(facts);
    let mut body = Vec::new();
    body.extend_from_slice(&seq.to_le_bytes());
    body.extend_from_slice(&(enc.len() as u32).to_le_bytes());
    body.extend_from_slice(&enc);
    body
}

#[test]
fn tail_follows_appends_and_segment_rolls() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    std::fs::create_dir_all(&log).unwrap();
    // Small segments so that the frames span several files.
    let mut w = av2_store::log::LogWriter::create(&log, 1, 4096, None).unwrap();
    let mut frames = Vec::new();
    for i in 0..30u64 {
        frames.extend(lifecycle(i + 1, i, "alice", "m", "bob", 1000, T0 + i as i64 * 1000));
    }
    let mut seq = 0u64;
    let write = |w: &mut av2_store::log::LogWriter, n: usize, seq: &mut u64| {
        for _ in 0..n {
            *seq += 1;
            w.append(*seq, &frame_body(*seq, &frames[*seq as usize - 1]), false).unwrap();
        }
    };
    write(&mut w, 40, &mut seq);
    let db = dir.path().join("meta.sqlite");
    let mut p = Projector::open(&db, resolver()).unwrap();
    let mut tail = LogTail::new(dir.path());
    // Not past `upto`.
    let c = p.catch_up(&mut tail, 25, 7).unwrap();
    assert_eq!((c.frames, c.last_seq), (25, 25));
    let c = p.catch_up(&mut tail, u64::MAX, 7).unwrap();
    assert_eq!(c.last_seq, 40);
    // A half-written frame at the end is "not yet": nothing past 40.
    let mut f = std::fs::OpenOptions::new().append(true).open(av2_store::log::scan(&log).unwrap().last().unwrap().path.clone()).unwrap();
    std::io::Write::write_all(&mut f, &[200, 0, 0, 0, 1, 2, 3, 4, 9, 9]).unwrap();
    drop(f);
    let c = p.catch_up(&mut tail, u64::MAX, 7).unwrap();
    assert_eq!((c.frames, c.last_seq), (0, 40));
    drop(p);
    // A fresh process (no cursor) resumes from the checkpoint in the file.
    let mut p = Projector::open(&db, resolver()).unwrap();
    assert_eq!(p.applied_seq(), 40);
    let c = p.catch_up(&mut LogTail::new(dir.path()), u64::MAX, 100).unwrap();
    assert_eq!(c.frames, 0);
    let n: i64 = p.conn().query_row("SELECT COUNT(*) FROM task WHERE state = 'COMPLETED'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 13); // frames 3, 6, ..., 39
    let _ = &mut w;
}

#[test]
fn tail_reads_the_archive_of_a_real_store() {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("store");
    let cfg = av2_store::Config {
        durable: false,
        seg_bytes: 16 << 10,
        prealloc: false,
        ckpt_bytes: 24 << 10,
        ckpt_interval: std::time::Duration::from_millis(1),
        background_checkpoint: false,
        shard_bits: 2,
        initial_positions: 1024,
        km_compact_min: 4096,
        ..av2_store::Config::default()
    };
    let mut store = av2_store::Store::create(&store_dir, cfg).unwrap();
    let mut frames = Vec::new();
    for i in 0..60u64 {
        frames.extend(lifecycle(i + 1, i, "alice", "m", "bob", 1000, T0 + i as i64 * 1000));
    }
    for f in &frames {
        let b = store.batch();
        store.commit(b, &av2_facts::encode_all(f)).unwrap();
    }
    store.checkpoint().unwrap();
    let last = store.last_seq();
    store.close().unwrap();
    let archived = std::fs::read_dir(store_dir.join("archive")).map(|d| d.count()).unwrap_or(0);
    assert!(archived > 0, "the checkpoint should have archived segments");
    let mut p = Projector::open(&dir.path().join("meta.sqlite"), resolver()).unwrap();
    let c = p.catch_up(&mut LogTail::new(&store_dir), u64::MAX, 50).unwrap();
    assert_eq!(c.last_seq, last);
    let n: i64 = p.conn().query_row("SELECT COUNT(*) FROM task WHERE state = 'COMPLETED'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 60);
}

#[test]
fn queries_port_the_contributor_numbers() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let now = T0 + 10 * 3_600_000;
    let mut frames = Vec::new();
    // bob delivers 3 searches on box#1 (stamped), 2 inside the last 24 h.
    frames.extend(lifecycle(1, 1, "alice", "box#1", "bob", 3_000_000_000, now - 3 * 86_400_000));
    frames.extend(lifecycle(2, 2, "alice", "box#1", "bob", 1_000, now - 3_600_000));
    frames.extend(lifecycle(3, 3, "", "box#1", "bob", 2_000, now - 60_000));
    // An old unstamped row on "shared" (two accounts announce it): nobody's.
    let mut t = Task::new(4, 4, 0, 500, now - 7_200_000);
    t.state = TState::Completed;
    t.machine = "shared".into();
    t.nodes_searched = 500;
    t.completed = Some(now - 7_200_000);
    frames.push(vec![queue(
        now - 7_200_000,
        "submit",
        vec![
            task_delta(&t),
            Delta::Ping { machine: "shared".into(), user: "bob".into(), ping: Ping { last_seen: now - 10_000, ..Default::default() } },
            Delta::Ping { machine: "shared".into(), user: "carl".into(), ping: Ping { last_seen: now - 10_000, ..Default::default() } },
        ],
    )]);
    // An old unstamped row on "solo" (only dora announces it): dora's.
    let mut s = t.clone();
    s.id = 5;
    s.machine = "solo".into();
    s.nodes_searched = 700;
    frames.push(vec![queue(
        now - 7_200_000,
        "submit",
        vec![
            task_delta(&s),
            Delta::Ping { machine: "solo".into(), user: "dora".into(), ping: Ping { last_seen: now, threads: 4, ..Default::default() } },
        ],
    )]);
    frames.push(vec![queue(now, "pref", vec![Delta::Pref { account: "alice".into(), pref: Pref::default() }])]);
    apply_all(&mut p, &frames);
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.sqlite");
    p.conn().execute("VACUUM INTO ?1", [db.to_str().unwrap()]).unwrap();
    let r = MetaReader::open(&db).unwrap();
    let f = r.fleet(now).unwrap();
    assert_eq!(f.users_all["bob"].nodes, 3_000_003_000);
    assert_eq!(f.users_all["dora"].nodes, 700);
    assert!(!f.users_all.contains_key("carl"));
    assert_eq!(f.nodes_all, 3_000_004_200);
    assert_eq!(f.users_24h["bob"].nodes, 3_000);
    assert_eq!(f.nodes_24h, 4_200);
    let boards = r.leaderboard(now, 10, None, true).unwrap();
    assert_eq!(boards.iter().map(|b| b.window).collect::<Vec<_>>(), ["Today (UTC)", "Last 24 hours", "Last 7 days", "All time"]);
    // Everything here is at most three days old.
    for b in &boards[2..] {
        assert_eq!((b.rows[0].name.as_str(), b.fleet_nodes, b.unclaimed), ("bob", 3_000_004_200, 500), "{}", b.window);
    }
    let me = r.contributor("bob", now, false).unwrap();
    assert_eq!(me.nodes_all, 3_000_003_500); // box#1 + shared (its pings)
    // The fleet totals the profile's per-worker shares are taken against.
    assert_eq!((me.fleet_nodes_24h, me.fleet_nodes_all), (4_200, 3_000_004_200));
    let box1 = me.workers.iter().find(|w| w.ping.machine == "box#1").unwrap();
    assert_eq!((box1.nodes_24h, box1.tasks_24h, box1.nodes_all, box1.tasks_all), (3_000, 2, 3_000_003_000, 3));
    assert_eq!(me.badges, vec!["1B club"]);
    // bob made no request: his first contribution is box#1's first completion.
    assert_eq!(me.first_at, Some(now - 3 * 86_400_000));
    // alice has no machine: her first request.
    let alice = r.contributor("alice", now, false).unwrap();
    assert_eq!(alice.first_at, Some(now - 3 * 86_400_000 - 120_000));
    assert_eq!(alice.requests_total, 2);
    assert_eq!(me.rank_all.unwrap().rank, 1);
    assert_eq!(me.workers.len(), 2);
    assert_eq!(me.spark.len(), 14);
    assert_eq!(me.spark.iter().map(|d| d.1).sum::<u64>(), 3_000_003_500);
    let clubs = r.clubs(now).unwrap();
    assert_eq!(clubs.iter().find(|c| c.slug == "1b").unwrap().members[0].2, "bob");
    let q = r.account_queue("alice", now).unwrap();
    assert_eq!(q.queue.done.len(), 2);
    assert_eq!(q.served_hour, 1); // completed exactly an hour ago counts (>=)
    assert!(r.has_activity("alice").unwrap());
    assert!(!r.has_activity("nobody").unwrap());
    let wm = r.worker_metrics(now).unwrap();
    assert_eq!((wm.workers, wm.cores), (4, 12));
    let _ = Path::new("");
}

#[test]
fn opaque_kinds_of_the_pipeline_and_the_follower() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let mut frames = lifecycle(1, 10, "alice", "m", "bob", 1_000, T0);
    // The pipeline's landing record must not become a v1 event.
    let op = |kind: &str, data: serde_json::Value| Fact::Opaque(Opaque { kind: kind.into(), data: RawJson(data.to_string()) });
    frames.push(vec![op("SEARCH_LANDED", serde_json::json!({"position": key(10), "task": 1, "lines": [1, 2, 3]}))]);
    frames.push(vec![
        op(
            "pending_claim.v1",
            serde_json::json!({"position_key": key(5), "parent_key": key(4), "task": 1, "account": "x", "engine_sha": "",
                               "kind": "MATE", "winner": "WHITE", "pv": "e2e4"}),
        ),
        op("pending_claim.v1", serde_json::json!({"position_key": key(6), "parent_key": key(4), "account": "x", "kind": "TB", "winner": "BLACK", "pv": "a2a3"})),
        op("pending_claim_refuted.v1", serde_json::json!({"position_key": key(6), "pv": "a2a3"})),
        op("disputed_reanalysis.v1", serde_json::json!({"position_key": key(6)})),
    ]);
    // The follower's v1 event, twice (a replayed poll): one row, v1's id and time.
    let v1 = serde_json::json!({"id": 777, "ts": "2026-11-28 08:00:00+00", "kind": "NODE_CLOSED",
                                "payload": {"key": key(9), "status": "DRAW", "closure": "MINIMAX", "source": "AUTO"}});
    frames.push(vec![op("v1.dbevent", v1.clone()), op("v1.cursor", serde_json::json!({"edge": 5}))]);
    frames.push(vec![op("v1.dbevent", v1)]);
    apply_all(&mut p, &frames);
    let c = p.conn();
    let events: Vec<(i64, i64, String)> = c
        .prepare("SELECT id, ts, kind FROM db_event ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(events, vec![(777, 1_795_852_800_000, "NODE_CLOSED".to_string())]);
    let claims: Vec<(String, String)> = c
        .prepare("SELECT kind, resolution FROM pending_claim ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(claims, vec![("MATE".to_string(), String::new()), ("TB".to_string(), "REFUTED".to_string())]);
    let skipped: i64 = c.query_row("SELECT COUNT(*) FROM skipped", [], |r| r.get(0)).unwrap();
    assert_eq!(skipped, 0);
}

/// What the hourly capture reads of the projection (`capture_atomicdb_progress`
/// and `metrics`): the task aggregate over the whole history (a PENDING row
/// the queue withdraws is deleted, as v1 deletes it), the event counts, the
/// closures by source, and the visitor close latency from the first request
/// (the queue's `req:` receipts) to the closure.
#[test]
fn the_hourly_capture_reads_v1s_numbers() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let now = T0 + 10 * 86_400_000;
    let mut frames = lifecycle(1, 1, "alice", "m", "bob", 3_000, now - 3_600_000);
    // A PENDING row retried twice, a LEASED one retried once.
    let mut a = Task::new(2, 2, 0, 1_000, now - 600_000);
    a.attempts = 3;
    let mut b = Task::new(3, 3, 0, 1_000, now - 600_000);
    b.state = TState::Leased;
    b.attempts = 2;
    // Two rows the queue drops: a PENDING one (v1 deletes it) and a
    // COMPLETED one out of its window (history: it stays).
    let w = Task::new(4, 4, 0, 1_000, now - 600_000);
    let mut old = Task::new(5, 5, 0, 1_000, now - 9 * 86_400_000);
    old.state = TState::Completed;
    old.nodes_searched = 700;
    old.elapsed = 1.5;
    old.completed = Some(now - 9 * 86_400_000);
    frames.push(vec![queue(now - 600_000, "request", vec![task_delta(&a), task_delta(&b), task_delta(&w), task_delta(&old)])]);
    frames.push(vec![queue(now - 500_000, "sweep", vec![Delta::DropTask { id: 4 }, Delta::DropTask { id: 5 }])]);
    // First requests: position 10 twice (the earlier one counts, an IPv6
    // address too), 11 after its closure, 12 never.
    let receipt = |ip: &str, pos: u64, at: i64| Delta::Receipt { key: format!("req:{ip}:{pos}"), at };
    frames.push(vec![queue(
        now - 400_000,
        "request",
        vec![
            receipt("1.2.3.4", 10, now - 300_000),
            receipt("::1", 10, now - 360_500),
            receipt("1.2.3.4", 11, now - 1_000),
            receipt("1.2.3.4", 13, now - 30_000),
            Delta::Receipt { key: "cap:alice".into(), at: now },
        ],
    )]);
    let closed = |at: i64, k: u64, source: &str| {
        vec![
            Fact::Clock(Clock { ms: at }),
            Fact::Closure(Closure {
                key: key(k),
                status: "WHITE_WIN".into(),
                closure: "MINIMAX".into(),
                proof: String::new(),
                source: source.into(),
                task: None,
                account: String::new(),
                engine_sha: String::new(),
                extra: vec![],
            }),
        ]
    };
    frames.push(closed(now - 60_000, 10, "USER"));
    frames.push(closed(now - 30_000, 11, "AUTO"));
    frames.push(closed(now - 20_000, 12, "USER"));
    frames.push(closed(now - 10_000, 13, "NONE"));
    // A closure older than the window, and a second (re-)closure of 10.
    frames.push(closed(now - 8 * 86_400_000, 14, "USER"));
    frames.push(closed(now - 5_000, 10, "USER"));
    frames.push(vec![Fact::Opaque(Opaque { kind: "TB_REJECTED".into(), data: RawJson(r#"{"key":"k"}"#.into()) })]);
    frames.push(vec![
        meta(
            now,
            MetaOp::Progress {
                row: serde_json::from_value(serde_json::json!({"bucket_start": now - 7_200_000, "positions_expanded": 9})).unwrap(),
            },
        ),
        meta(
            now,
            MetaOp::Progress {
                row: serde_json::from_value(serde_json::json!({"bucket_start": now - 3_600_000, "positions_expanded": null})).unwrap(),
            },
        ),
    ]);
    apply_all(&mut p, &frames);
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m.sqlite");
    p.conn().execute("VACUUM INTO ?1", [db.to_str().unwrap()]).unwrap();
    let r = MetaReader::open(&db).unwrap();
    let t = r.task_totals(i64::MAX).unwrap();
    assert_eq!((t.engine_nodes_total, t.engine_seconds_total, t.analyses_completed), (3_700, 51.5, 2));
    assert_eq!((t.tasks_pending, t.tasks_leased, t.tasks_retried, t.lease_retries_total), (1, 1, 2, 3));
    // Up to a moment, and what came after it: together, the whole.
    let cut = now - 86_400_000;
    let (before, after) = (r.task_totals(cut).unwrap(), r.task_totals_between(cut, i64::MAX).unwrap());
    assert_eq!((before.engine_nodes_total, before.engine_seconds_total, before.analyses_completed), (700, 1.5, 1));
    assert_eq!((after.engine_nodes_total, after.engine_seconds_total, after.analyses_completed), (3_000, 50.0, 1));
    assert_eq!((after.tasks_pending, after.tasks_leased, after.tasks_retried), (1, 1, 0));
    assert_eq!(r.task_totals_between(cut, cut).unwrap().analyses_completed, 0);
    assert_eq!(r.event_count("TB_REJECTED").unwrap(), 1);
    let by = r.closures_by_source(i64::MIN, i64::MAX).unwrap();
    assert_eq!((by[&Some("USER".to_string())], by[&Some("AUTO".to_string())], by[&Some("NONE".to_string())]), (4, 1, 1));
    let user = |from, to| r.closures_by_source(from, to).unwrap().get(&Some("USER".to_string())).copied();
    assert_eq!((user(i64::MIN, cut), user(cut, i64::MAX), user(now, i64::MAX)), (Some(1), Some(3), None));
    // 10: first requested 300.5 s before the closure that counts (its
    // oldest in the window), truncated to 300; 13: 20 s; 11 was requested
    // after it closed, 12 never.
    assert_eq!(r.human_close_latency(now).unwrap(), ((300 + 20) / 2, 2));
    assert_eq!(r.human_close_latency(now + 8 * 86_400_000).unwrap(), (0, 0)); // the window has no closure
    // The breakdown was measured 2 h ago, not 1 h ago.
    assert!(r.progress_breakdown_between(now - 3 * 3_600_000, now).unwrap());
    assert!(!r.progress_breakdown_between(now - 7_200_000, now).unwrap());
    assert!(r.progress_at(now - 3_600_000).unwrap() && !r.progress_at(now).unwrap());
    assert!(!r.main_line_at(now).unwrap());
}

/// seaside_cliff, 9-Dec-2026: the default of "Request N unanalysed", and the
/// names a share field completes to (requesters and worker owners, once each
/// without case).
#[test]
fn the_request_default_and_the_account_names() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("meta.sqlite");
    let mut p = Projector::open(&db, resolver()).unwrap();
    let mut t = Task::new(1, 10, 0, 1_000, T0);
    t.source = Source::User;
    t.requested_by = "Torom".into();
    let mut u = Task::new(2, 11, 0, 1_000, T0);
    u.source = Source::User;
    u.requested_by = "alice".into();
    apply_all(
        &mut p,
        &[
            vec![queue(T0, "request", vec![task_delta(&t), task_delta(&u)])],
            vec![meta(T0, MetaOp::RequestDefault { account: "sea".into(), unanalysed: Some(5) })],
            vec![meta(T0, MetaOp::RequestDefault { account: "bob".into(), unanalysed: Some(3) })],
            vec![meta(T0 + 1, MetaOp::RequestDefault { account: "bob".into(), unanalysed: None })],
        ],
    );
    drop(p);
    let r = MetaReader::open(&db).unwrap();
    assert_eq!(r.request_default("sea").unwrap(), Some(5));
    assert_eq!(r.request_default("bob").unwrap(), None, "cleared: every reply");
    assert_eq!(r.request_default("nobody").unwrap(), None, "no row: every reply");
    assert_eq!(r.account_names().unwrap(), vec!["alice".to_string(), "Torom".to_string()]);
}

/// jean_heibig, 29-Dec-2026: one note per account and position, written again
/// when it changes, gone when it is taken back.
#[test]
fn a_note_is_kept_changed_and_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("meta.sqlite");
    let mut p = Projector::open(&db, resolver()).unwrap();
    let note = |a: &str, k: u64, result: &str, sure: u8, why: &str| {
        let (account, result, tags) = (a.into(), result.into(), vec!["Pawn race".into(), "Zugzwang".into()]);
        meta(T0 + i64::from(sure), MetaOp::Note { account, key: key(k), result, sure, tags, why: why.into() })
    };
    apply_all(
        &mut p,
        &[
            vec![note("jean", 7, "DRAW", 1, "")],
            vec![note("bob", 7, "WHITE_WIN", 2, "one move earlier")],
            vec![note("jean", 7, "WHITE_WIN", 3, "h4 loses too")],
            vec![note("bob", 8, "DRAW", 1, "")],
            vec![meta(T0 + 9, MetaOp::NoteGone { account: "bob".into(), key: key(8) })],
        ],
    );
    drop(p);
    let r = MetaReader::open(&db).unwrap();
    let rows = r.notes(Some(&key(7))).unwrap();
    let short: Vec<_> = rows.iter().map(|n| (n.account.as_str(), n.result.as_str(), n.sure, n.why.as_str())).collect();
    assert_eq!(short, [("jean", "WHITE_WIN", 3, "h4 loses too"), ("bob", "WHITE_WIN", 2, "one move earlier")]);
    assert_eq!(rows[0].tags, ["Pawn race", "Zugzwang"]);
    assert_eq!(r.notes(None).unwrap(), rows);
}

/// "Discreet requests" (jean_heibig, 21-Dec-2026): on, off, on again.
#[test]
fn discreet_accounts_follow_the_setting() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("meta.sqlite");
    let mut p = Projector::open(&db, resolver()).unwrap();
    let on = |a: &str, d: bool| meta(T0, MetaOp::Discreet { account: a.into(), discreet: d });
    apply_all(
        &mut p,
        &[vec![on("jean", true)], vec![on("bob", true)], vec![on("bob", false)], vec![on("jean", true)], vec![on("nobody", false)]],
    );
    drop(p);
    let r = MetaReader::open(&db).unwrap();
    assert!(r.discreet("jean").unwrap());
    assert!(!r.discreet("bob").unwrap(), "turned off again");
    assert!(!r.discreet("nobody").unwrap());
    assert_eq!(r.discreet_accounts().unwrap(), std::collections::HashSet::from(["jean".to_string()]));
}

/// seaside_cliff, 28-Dec-2026: "M10 or more".  A short mate is no news (nor
/// the plain notice of an account that did not ask for it); a draw, or a win
/// whose length is not known, still is.
#[test]
fn the_bell_can_leave_short_mates_out() {
    let mut p = Projector::in_memory(resolver()).unwrap();
    let prefs = MetaOp::NoticePref {
        account: "alice".into(),
        mate: true,
        eval: true,
        eval_cp: 100,
        batch: false,
        single: false,
        workers: true,
        mate_min: 10,
    };
    let mut frames = vec![vec![meta(T0, prefs)]];
    for id in 1..=5 {
        let mut t = Task::new(id, 10 + id, 0, 1_000, T0);
        t.source = Source::User;
        t.requested_by = "alice".into();
        frames.push(vec![queue(T0, "request", vec![task_delta(&t)])]);
    }
    apply_all(&mut p, &frames);
    let mut solved = |task: u64, status: &str, mate: Option<u16>| -> i64 {
        apply_all(&mut p, &[vec![meta(T0 + 1, MetaOp::AnalysisNews { task, before: None, after: None, status: status.into(), mate })]]);
        news(&p).iter().map(|n| n.3).sum()
    };
    assert_eq!(solved(1, "WHITE_WIN", Some(18)), 0, "M9");
    assert_eq!(solved(2, "WHITE_WIN", Some(19)), 1, "M10");
    assert_eq!(solved(3, "BLACK_WIN", Some(40)), 2);
    assert_eq!(solved(4, "DRAW", None), 3);
    assert_eq!(solved(5, "WHITE_WIN", None), 4);
}
