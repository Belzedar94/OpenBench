//! Timings of the Q-7 walks and the backlog adoption (no harness checks):
//! `cargo test --release -p av2-queue --test frontier_timing -- --ignored --nocapture`.

use av2_queue::backlog::*;
use av2_queue::*;
use serde_json::json;
use std::time::Instant;

const B128: u64 = 128_000_000;
const T0: i64 = 1_800_000_000_000;

fn completed(q: &mut QueueState, pos: u64, generation: i32, budget: u64, searched: bool) {
    let id = q.max_task_id() + 1;
    let mut t = Task::new(id, pos, generation, budget, T0);
    t.state = TState::Completed;
    t.source = Source::User;
    if searched {
        t.nodes_searched = budget;
        t.machine = "box".into();
    }
    q.import_task(t);
}

/// A root (White better) whose 3 best replies were searched, each with
/// `width` replies of its own: one subtree click buys 78 searches.
fn subtree_tree(width: usize) -> (QueueState, MemEnv, u64) {
    let mut env = MemEnv::new();
    let mut q = QueueState::new(QueueConfig::default());
    let mut next = 1u64;
    let mut node = |env: &mut MemEnv, white: bool| {
        let p = next;
        next += 1;
        let i = env.add(p);
        i.white_to_move = white;
        i.expanded = true;
        p
    };
    let root = node(&mut env, true);
    env.info(root).eval_cp = Some(40);
    completed(&mut q, root, 0, 2_000_000_000, true);
    env.info(root).visits = 1;
    let mut lines = Vec::new();
    for i in 0..3 {
        let l = node(&mut env, false);
        env.edge(root, &format!("u{i}"), l);
        lines.push(json!({"move": format!("u{i}")}));
        completed(&mut q, l, 0, B128, true);
        env.info(l).visits = 1;
        for j in 0..width {
            let c = node(&mut env, true);
            env.edge(l, &format!("v{j}"), c);
        }
    }
    env.analysis.insert(root, serde_json::Value::Array(lines));
    (q, env, root)
}

#[test]
#[ignore]
fn time_subtree_click() {
    for width in [30, 64] {
        let (q0, env, root) = subtree_tree(width);
        let reps = 200;
        let mut total = 0u128;
        let mut bought = 0;
        for k in 0..reps {
            let mut q = q0.clone();
            let r = RequestReq { now: T0 + k, account: "w".into(), pos: root, ip: "x".into(), ..Default::default() };
            let t = Instant::now();
            let a = q.apply(&Input::Request(r), &env, &mut NoRefill);
            total += t.elapsed().as_nanos();
            if let Output::Request(o) = a.output {
                bought = o.detail["searches_queued"].as_u64().unwrap();
            }
        }
        println!(
            "subtree click, 3 searched lines x {width} replies: {bought} searches bought, {:.1} us per click",
            total as f64 / reps as f64 / 1000.0
        );
    }
}

#[test]
#[ignore]
fn time_breadth_swap_click() {
    let mut env = MemEnv::new();
    let mut q = QueueState::new(QueueConfig { breadth_swap: true, ..QueueConfig::default() });
    let root = 1;
    env.add(root).expanded = true;
    completed(&mut q, root, 0, 2_000_000_000, false);
    for j in 0..20u64 {
        let c = 2 + j;
        env.edge(root, &format!("m{j}"), c);
        env.info(c).white_to_move = false;
    }
    let reps = 500;
    let t = Instant::now();
    let mut status = String::new();
    for k in 0..reps {
        let mut qq = q.clone();
        let r = RequestReq { now: T0 + k, account: "w".into(), pos: root, ip: "x".into(), ..Default::default() };
        if let Output::Request(o) = qq.apply(&Input::Request(r), &env, &mut NoRefill).output {
            status = o.status;
        }
    }
    println!(
        "breadth swap click (20 children, blind width 8): {status}, {:.1} us per click incl. state clone",
        t.elapsed().as_nanos() as f64 / reps as f64 / 1000.0
    );
}

#[test]
#[ignore]
fn time_adoption() {
    for (backlog, n, size) in [(LOST_LINES, 2_000usize, 100i64), (CLEAR_WINS, 2_000, 100)] {
        let mut env = MemEnv::new();
        let mut q = QueueState::new(QueueConfig::default());
        let mut ps = Vec::new();
        for p in 1..=n as u64 {
            let i = env.add(p);
            i.visits = 1;
            i.nodes_invested = 128_001_500;
            i.eval_cp = Some(6000);
            let budget = 128_001_500u64;
            env.analysis.insert(p, json!([{"move": "a", "eval_cp": 30, "_budget": budget, "raw": "info depth 24"}, {"move": "b"}]));
            env.legal_counts.insert(p, 5);
            ps.push(p);
        }
        q.apply(&Input::BacklogLoad { now: T0, backlog: backlog.into(), positions: ps }, &env, &mut NoRefill);
        let t = Instant::now();
        let a = q.apply(&Input::BacklogAdopt { now: T0, account: "moky".into(), backlog: backlog.into(), size }, &env, &mut NoRefill);
        let el = t.elapsed();
        let Output::Adoption(o) = a.output else { panic!() };
        println!("adopt {backlog} size {size}: {} adopted, {} deltas, {:.2} ms", o.adopted, a.deltas.len(), el.as_secs_f64() * 1000.0);
    }
}
