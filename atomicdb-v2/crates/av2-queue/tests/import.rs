//! The cut-over import (`QueueState::import_deltas`, `fact::import_facts`):
//! v1's queue replaces whatever the follower's queue holds, through log
//! facts of bounded size, and recovery (snapshot + replay) rebuilds it.

mod common;
use av2_queue::arm_state::WalkArm;
use av2_queue::sweep::{SweepPlan, WalkStats};
use av2_queue::*;

const T0: Ms = common::T0;

/// A v1-shaped queue: every kind of row and memory the import carries.
fn v1_queue(tasks: u64) -> QueueState {
    let mut q = QueueState::new(QueueConfig::default());
    for id in 1..=tasks {
        let pos = 1000 + id;
        let mut t = Task::new(7_000_000 + id, pos, (id % 3) as i32, 128_000_000, T0 - id as i64);
        match id % 5 {
            0 => {
                t.state = TState::Leased;
                t.source = Source::User;
                t.requested_by = format!("user{}", id % 7);
                t.machine = "box#1".into();
                t.token = format!("tok{id}");
                t.leased_at = Some(T0 - 1000);
                t.heartbeat_at = Some(T0 - 500);
                t.attempts = 1;
            }
            1 => {
                t.source = Source::User;
                t.requested_by = format!("user{}", id % 7);
                t.also = vec!["bob".into()];
                t.queue_seq = id as i64;
            }
            2 => {
                t.state = TState::Cancelled;
                t.source = Source::User;
                t.requested_by = "carol".into();
            }
            3 => {
                t.state = TState::Completed;
                t.completed = Some(T0 - 60_000);
                t.nodes_searched = 128_000_000;
                t.machine = "box#2".into();
                t.leased_at = Some(T0 - 120_000);
            }
            _ => {
                t.source = Source::Fill;
                t.arm = "cascade".into();
            }
        }
        q.import_task(t);
    }
    let mut s = SolveTask::new(900, 1001, "WHITE_WIN", "F0", 10_000_000, "autosolve95", T0 - 5);
    s.state = SolveState::Failed;
    q.import_solve(s);
    q.import_solve(SolveTask::new(901, 1002, "WHITE_WIN", "F1", 40_000_000, "", T0 - 4));
    q.import_pref("alice", Pref { lifo_queue: true, ..Pref::default() });
    q.import_serving("alice", "box", Serving { mode: WorkerMode::Personal, campaign: Some(3), serve_for: None });
    q.import_ping("box#1", "alice", Ping { threads: 8, hash_mb: 256, last_seen: T0 - 10, ..Ping::default() });
    q.import_dead(55);
    q.import_dead(56);
    q.import_revived(56);
    q.import_revived(57);
    q.import_arm_searched(1003, "repair");
    q.import_arm_created("cascade", T0 - 30_000);
    q.import_arm_created("cascade", T0 - 20_000);
    q.import_walk_cursor(WalkArm::Repair, Some(77));
    let plan = SweepPlan {
        build_id: "b1".into(),
        built_at: T0 - 86_400_000,
        tree_count: 2,
        rest_count: 1,
        tree_stats: WalkStats::default(),
        scanned: 3,
        keys: vec![1001, 1002, 1003],
    };
    q.import_sweep(plan, Some(1));
    q.import_backlog_item(BacklogItem {
        id: 5,
        backlog: "shallow".into(),
        pos: 1004,
        state: ItemState::Open,
        reason: String::new(),
        adopted_by: String::new(),
        adopted_at: None,
        task: None,
        added: T0 - 99,
        rank: 0,
    });
    q.import_backlog_sub(BacklogSub {
        id: 2,
        username: "alice".into(),
        backlog: "shallow".into(),
        batch_size: 10,
        active: true,
        created: T0 - 98,
        checked_at: None,
        last_status: String::new(),
        adopted_total: 0,
    });
    q
}

/// What the follower's queue may hold at the switch: its own minted rows
/// (ids from 1), a solve, revivals of its own, another configuration.
fn follower_queue() -> QueueState {
    let mut q = QueueState::new(QueueConfig { pool_target: 17, ..QueueConfig::default() });
    for id in 1..=50u64 {
        q.import_task(Task::new(id, 1000 + id, 9, 2_000_000_000, T0 - 7));
    }
    q.import_solve(SolveTask::new(3, 1005, "BLACK_WIN", "F0", 10_000_000, "autosolve95", T0));
    q.import_revived(999);
    q.import_arm_created("dn_repair", T0 - 1);
    q
}

fn replay(mut q: QueueState, facts: &[av2_facts::Fact]) -> QueueState {
    assert_eq!(fact::replay(&mut q, facts).unwrap(), facts.len());
    q
}

#[test]
fn the_import_replaces_the_followers_queue_exactly() {
    let v1 = v1_queue(500);
    let facts = fact::import_facts(&v1, T0, "test", 16 << 20).unwrap();
    assert_eq!(facts.len(), 1, "a small queue is one frame");
    let follower = follower_queue();
    let pool_target = follower.config().pool_target;
    let mut got = replay(follower, &facts);
    // Reset keeps the receiver's configuration; with it equal, the states are equal.
    assert_eq!(got.config().pool_target, pool_target);
    let mut cfg = got.config().clone();
    cfg.pool_target = v1.config().pool_target;
    got.apply_deltas(&[Delta::Config { config: Box::new(cfg) }]);
    assert_eq!(got.digest(), v1.digest());
    got.check_invariants().unwrap();
    assert_eq!(got.tasks().count(), 500);
    assert!(got.task(1).is_none(), "the follower's own rows are gone");
    assert!(got.solve(3).is_none());
    assert!(got.is_dead(55) && !got.is_dead(56) && got.is_revived(56) && got.is_revived(57) && !got.is_revived(999));
    assert_eq!(got.max_task_id(), v1.max_task_id());
    assert_eq!(got.arm_state().walk_cursor(WalkArm::Repair), Some(77));
}

#[test]
fn a_large_queue_is_cut_into_frames_and_replays_whole() {
    let v1 = v1_queue(20_000);
    let max = 1 << 20;
    let facts = fact::import_facts(&v1, T0, "v1 live export", max).unwrap();
    assert!(facts.len() > 3, "{} frames", facts.len());
    for (i, f) in facts.iter().enumerate() {
        let av2_facts::Fact::Queue(raw) = f else { panic!("not a queue fact") };
        assert!(raw.0.len() <= max, "frame {i}: {} bytes", raw.0.len());
        assert_eq!(fact::import_part(f), Some((i as u32, facts.len() as u32)));
    }
    let got = replay(QueueState::new(QueueConfig::default()), &facts);
    assert_eq!(got.digest(), v1.digest());
    // Twice is harmless (each import starts with Reset).
    let again = replay(got, &facts);
    assert_eq!(again.digest(), v1.digest());
    // The snapshot of the result restores to the same state.
    assert_eq!(QueueState::restore(&again.snapshot()).unwrap().digest(), v1.digest());
}

#[test]
fn a_delta_larger_than_a_frame_is_refused() {
    let v1 = v1_queue(10);
    assert!(fact::import_facts(&v1, T0, "", 600).is_err());
}

#[test]
fn the_import_input_changes_nothing_by_itself() {
    let mut q = v1_queue(20);
    let before = q.digest();
    let applied = q.apply(&Input::Import { now: T0, part: 0, parts: 1, note: String::new() }, &MemEnv::new(), &mut NoRefill);
    assert!(applied.deltas.is_empty());
    assert_eq!(q.digest(), before);
}

/// The coordinator's size note (30-Nov): ~4,760 waiting USER requests at
/// the switch, almost all of one account, and growing.  12,000 USER rows
/// over three requesters (plus FILL/AUTO and leased rows): after the import
/// every requester keeps their rows, their order and their share, so the
/// next 300 leases are the same ids, in the same order, as on v1's queue.
#[test]
fn twelve_thousand_user_requests_keep_requesters_order_and_fairness() {
    let mut v1 = common::H::new();
    let (jean, sooth, gannet) = ("jeanHeibig", "soothdest", "gannet");
    for i in 0..12_000u64 {
        let who = match i % 100 {
            0..=91 => jean,
            92..=98 => sooth,
            _ => gannet,
        };
        let id = v1.user(who, common::B128);
        let seq = i as i64;
        let t = v1.q.task(id).unwrap().clone();
        let mut t2 = t.clone();
        t2.queue_seq = seq;
        t2.background = i % 37 == 0;
        if i % 501 == 0 {
            t2.also = vec!["alice".into()];
        }
        v1.q.import_task(t2);
        v1.advance(10);
    }
    for _ in 0..80 {
        v1.auto(common::B128);
    }
    for _ in 0..262 {
        let a = v1.q.max_task_id();
        v1.row(common::B128, |t| {
            t.source = Source::Fill;
            t.arm = "cascade".into();
            t.id = a + 1;
        });
    }
    // Some rows already out on workers.
    for i in 0..25 {
        v1.lease("w", &format!("box#{i}"));
    }
    let by_user = |q: &QueueState| {
        let mut m = std::collections::BTreeMap::<String, (u64, i64)>::new();
        for t in q.tasks().filter(|t| t.source == Source::User && t.state == TState::Pending) {
            let e = m.entry(t.requested_by.clone()).or_default();
            e.0 += 1;
            e.1 += t.queue_seq;
        }
        m
    };
    let facts = fact::import_facts(&v1.q, v1.now, "v1", 8 << 20).unwrap();
    let got = replay(follower_queue(), &facts);
    let mut v2 = common::H::new();
    v2.env = v1.env.clone();
    v2.now = v1.now;
    v2.tok = v1.tok;
    v2.q = got;
    let mut cfg = v2.q.config().clone();
    cfg.pool_target = v1.q.config().pool_target;
    v2.q.apply_deltas(&[Delta::Config { config: Box::new(cfg) }]);
    assert_eq!(v2.q.digest(), v1.q.digest());
    assert_eq!(by_user(&v2.q), by_user(&v1.q));
    assert!(by_user(&v1.q)[jean].0 > 10_000);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    for i in 0..300 {
        let acct = ["w", jean, sooth, "gannet"][i % 4];
        let m = format!("m{i}#1");
        a.push(v1.lease(acct, &m));
        b.push(v2.lease(acct, &m));
        v1.advance(1000);
        v2.advance(1000);
    }
    assert_eq!(a, b);
    assert!(a.iter().filter(|x| x.is_some()).count() >= 290);
    let served: std::collections::BTreeSet<&str> = a.iter().flatten().map(|id| v2.q.task(*id).unwrap().requested_by.as_str()).collect();
    assert!(served.contains(sooth) && served.contains(gannet), "fair share reaches the small accounts: {served:?}");
}
