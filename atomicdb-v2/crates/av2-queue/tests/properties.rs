//! Property tests: random workloads, deterministic seeds (`av2_model::Rng`).
//!
//! After every input (through `H::apply`): the invariants hold and the deltas
//! rebuild the state.  On top of that, per input:
//! - **no double lease**: a grant is either a replay of the same token, or a
//!   row that was PENDING just before; a superseded token can never submit;
//! - **expiry**: after any lease call no LEASED row is silent for more than
//!   `LEASE_MINUTES`, and no slot holds two live leases;
//! - **replay**: rebuilding from a snapshot plus the logged facts gives the
//!   same digest as the live state.
//!
//! And two fairness bounds on random queues.

mod common;
use av2_model::{Rng, Status};
use av2_queue::consts::*;
use av2_queue::*;
use common::*;
use std::collections::{BTreeMap, BTreeSet};

const ACCOUNTS: [&str; 5] = ["", "alice", "bob", "carol", "dave"];
const MACHINES: [&str; 6] = ["m1#0", "m1#1", "m2", "m3#0", "m3#1", "m4"];

/// Returns how many leases gave several searches.
fn workload(seed: u64, steps: usize) -> usize {
    let mut batches = 0;
    let mut rng = Rng::new(seed);
    let mut h = H::new();
    let positions: Vec<u64> = (0..40).map(|_| h.pos()).collect();
    for &p in &positions {
        if rng.chance(0.1) {
            h.env.info(p).tb_applicable = true;
        }
    }
    // Small requests for the leases that give several (no rng draw: the
    // sequence of inputs stays the one it was).
    for i in 0..if seed % 2 == 0 { 200 } else { 0 } {
        h.row(LEASE_BATCH_NODES, |t| {
            t.source = Source::User;
            t.requested_by = ACCOUNTS[1 + i % 4].to_string();
        });
    }
    let mut sessions: BTreeMap<&str, String> = BTreeMap::new();
    let mut superseded: Vec<(u64, String, String)> = Vec::new(); // (task, machine, old token)
    let mut snapshot = h.q.snapshot();
    let mut log: Vec<av2_facts::Fact> = Vec::new();
    for step in 0..steps {
        h.advance(rng.below(90) as Ms * SECOND);
        let pick = rng.below(100);
        let input = if pick < 30 {
            let m = MACHINES[rng.below(MACHINES.len() as u64) as usize];
            let account = ACCOUNTS[1 + rng.below(4) as usize];
            let mut r = h.lease_req(account, m);
            if rng.chance(0.7)
                && let Some(s) = sessions.get(m)
            {
                r.session = s.clone();
            }
            sessions.insert(m, r.session.clone());
            if rng.chance(0.2) {
                r.max_budget = Some([B128, B512][rng.below(2) as usize]);
            }
            r.tb = rng.chance(0.5);
            // No rng draw: the sequence of inputs stays the one it was.
            r.batch = (h.now / SECOND % 6) as usize;
            r.telemetry.threads = [0, 4, 8, 32][rng.below(4) as usize];
            Input::Lease(r)
        } else if pick < 50 {
            let p = positions[rng.below(positions.len() as u64) as usize];
            let account = ACCOUNTS[rng.below(5) as usize];
            let mut r =
                RequestReq { now: h.now, account: account.into(), pos: p, ip: format!("10.0.0.{}", rng.below(3)), ..Default::default() };
            r.background = rng.chance(0.3);
            if rng.chance(0.2) {
                r.budget_floor = Some(REQUEST_BUDGET_LADDER[rng.below(3) as usize]);
            }
            r.only_if_missing = rng.chance(0.1);
            Input::Request(r)
        } else if pick < 62 {
            // Submit or heartbeat a leased task, sometimes with a stale token.
            let leased: Vec<u64> = h.q.tasks().filter(|t| t.state == TState::Leased).map(|t| t.id).collect();
            if leased.is_empty() {
                Input::Tick { now: h.now }
            } else {
                let id = leased[rng.below(leased.len() as u64) as usize];
                let t = h.t(id).clone();
                let token = if rng.chance(0.8) { t.token.clone() } else { "forged".into() };
                if rng.chance(0.5) {
                    let mut r = h.submit_req(id);
                    r.token = token;
                    r.gate_rejects = rng.chance(0.05);
                    Input::Submit(r)
                } else {
                    Input::Heartbeat(HeartbeatReq {
                        now: h.now,
                        account: "w".into(),
                        machine: t.machine.clone(),
                        task: Some(id),
                        token,
                        ..Default::default()
                    })
                }
            }
        } else if pick < 66 {
            let leased: Vec<(u64, String, String)> =
                h.q.tasks().filter(|t| t.state == TState::Leased).map(|t| (t.id, t.machine.clone(), t.token.clone())).collect();
            let entries = leased
                .iter()
                .filter(|_| rng.chance(0.5))
                .map(|(id, m, tok)| ReleaseEntry { kind: LeaseKind::Analysis, task: *id, token: tok.clone(), owner: m.clone() })
                .collect::<Vec<_>>();
            let caller = entries.first().map(|e| e.owner.clone()).unwrap_or_else(|| "m1#0".into());
            Input::Release(ReleaseReq { now: h.now, account: "w".into(), machine: caller, entries })
        } else if pick < 74 {
            let ids: Vec<u64> = h.q.tasks().filter(|t| t.source == Source::User).map(|t| t.id).collect();
            if ids.is_empty() {
                Input::Tick { now: h.now }
            } else {
                let id = ids[rng.below(ids.len() as u64) as usize];
                let author = h.t(id).requested_by.clone();
                match rng.below(3) {
                    0 => Input::Withdraw { now: h.now, account: author, task: id },
                    1 => Input::Undo { now: h.now, account: author, task: id },
                    _ => Input::Bump { now: h.now, account: author, task: id, lift: id.is_multiple_of(2) },
                }
            }
        } else if pick < 79 {
            // A landing: the position's visit count moves on and covered requests are absorbed.
            let done: Vec<u64> = h.q.tasks().filter(|t| t.state == TState::Completed && !t.machine.is_empty()).map(|t| t.id).collect();
            if done.is_empty() {
                Input::Tick { now: h.now }
            } else {
                let id = done[rng.below(done.len() as u64) as usize];
                let (p, generation, budget) = (h.t(id).pos, h.t(id).generation, h.t(id).budget);
                if h.env.info(p).visits <= generation {
                    h.env.info(p).visits = generation + 1;
                }
                Input::Landed { now: h.now, pos: p, task: Some(id), arbiter: budget, trusted: false }
            }
        } else if pick < 82 {
            let p = positions[rng.below(positions.len() as u64) as usize];
            if rng.chance(0.5) {
                h.env.close(p, Status::WhiteWin);
                Input::PositionClosed { now: h.now, pos: p }
            } else {
                h.env.close(p, Status::Unknown);
                Input::Tick { now: h.now }
            }
        } else if pick < 90 {
            let p = positions[rng.below(positions.len() as u64) as usize];
            let arm = ["", ARM_REPAIR, ARM_SWEEP16, ARM_COVERAGE][rng.below(4) as usize];
            let source = if arm == ARM_SWEEP16 || arm == ARM_COVERAGE { Source::Fill } else { Source::Auto };
            let plan =
                MintPlan { tasks: vec![MintTask { pos: p, budget: B128, multipv: 5, source, arm: arm.into() }], ..Default::default() };
            Input::Mint { now: h.now, plan }
        } else if pick < 93 {
            Input::Tick { now: h.now }
        } else if pick < 96 {
            let account = ACCOUNTS[1 + rng.below(4) as usize];
            // Half of them one request at a time (no rng draw: the
            // sequence of inputs stays the one it was).
            Input::ClearQueue { now: h.now, account: account.into(), max: (h.now % 2 == 0).then_some(1) }
        } else {
            let account = ACCOUNTS[1 + rng.below(4) as usize];
            let pref = Pref {
                lifo_queue: rng.chance(0.5),
                serve_order: [ServeOrder::Own, ServeOrder::Queue, ServeOrder::Others][rng.below(3) as usize],
                mine_before_shared: h.now % 2 == 0,
                serve_for: if rng.chance(0.5) { vec!["Alice".into(), "anonymous".into()] } else { vec![] },
                serve_campaign: None,
            };
            Input::SetPref { now: h.now, account: account.into(), pref }
        };

        let before = h.q.clone();
        let applied = h.apply(input.clone());
        log.push(av2_queue::fact::record(&input, &applied));

        // No double lease.
        let grants: &[LeaseGrant] = match &applied.output {
            Output::Lease(LeaseOut::Task { grant }) => std::slice::from_ref(grant),
            Output::Lease(LeaseOut::Batch { grants }) => {
                batches += 1;
                assert!(grants.iter().all(|g| g.budget <= LEASE_BATCH_NODES && g.token == grants[0].token), "seed {seed} step {step}");
                let ids: BTreeSet<u64> = grants.iter().map(|g| g.id).collect();
                assert!(ids.len() == grants.len() && ids.len() <= LEASE_BATCH_MAX, "seed {seed} step {step}: {grants:?}");
                grants
            }
            _ => &[],
        };
        for grant in grants {
            let was = before.task(grant.id).unwrap();
            if grant.replayed {
                assert_eq!((was.state, &was.token), (TState::Leased, &grant.token), "seed {seed} step {step}");
            } else {
                // Either PENDING, or a lease that was dead (silent past the
                // window) or relieved (same slot, silent past the restart window).
                if was.state == TState::Leased {
                    let Input::Lease(r) = &input else { unreachable!() };
                    let beat = was.heartbeat_at.or(was.leased_at).unwrap();
                    let dead = beat < h.now - LEASE_MINUTES;
                    let relieved = was.machine == r.machine && beat < h.now - RESTART_RECYCLE_MINUTES;
                    assert!(dead || relieved, "seed {seed} step {step}: granted a live lease of {}", was.machine);
                } else {
                    assert_eq!(was.state, TState::Pending, "seed {seed} step {step}: granted a non-PENDING row");
                }
                if !was.machine.is_empty() || was.leased_at.is_some() {
                    superseded.push((grant.id, String::new(), String::new()));
                }
            }
        }
        for t in before.tasks() {
            if t.state == TState::Leased {
                let now = h.q.task(t.id);
                if let Some(n) = now
                    && n.state == TState::Leased
                    && n.token != t.token
                {
                    superseded.push((t.id, t.machine.clone(), t.token.clone()));
                }
            }
        }
        // Expiry after a lease call; one live lease per slot.
        if matches!(input, Input::Lease(_)) {
            if let Output::Lease(LeaseOut::UpgradeRequired) = applied.output {
            } else {
                for t in h.q.tasks().filter(|t| t.state == TState::Leased) {
                    let beat = t.heartbeat_at.unwrap_or(0).max(t.leased_at.unwrap_or(0));
                    assert!(beat >= h.now - LEASE_MINUTES, "seed {seed} step {step}: task {} silent since {}", t.id, h.now - beat);
                }
            }
        }
        let mut live_by_slot: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for t in h.q.tasks().filter(|t| t.state == TState::Leased) {
            let beat = t.heartbeat_at.or(t.leased_at).unwrap();
            if beat >= h.now - LEASE_MINUTES {
                live_by_slot.entry(t.machine.as_str()).or_default().insert(t.token.as_str());
            }
        }
        assert!(live_by_slot.values().all(|n| n.len() <= 1), "seed {seed} step {step}: {live_by_slot:?}");
        // Superseded tokens are fenced.
        for (id, machine, token) in &superseded {
            if machine.is_empty() {
                continue;
            }
            let mut probe = h.q.clone();
            let r = SubmitReq {
                now: h.now,
                account: "w".into(),
                machine: machine.clone(),
                task: *id,
                token: token.clone(),
                ..Default::default()
            };
            let out = probe.apply(&Input::Submit(r), &h.env, &mut NoRefill).output;
            assert!(
                !matches!(out, Output::Submit(SubmitOut::Accepted { .. })),
                "seed {seed} step {step}: a superseded token submitted task {id}"
            );
        }
        // Snapshot + log replay = live state (every 50 inputs a new snapshot).
        if step % 50 == 49 {
            let mut rebuilt = QueueState::restore(&snapshot).unwrap();
            av2_queue::fact::replay(&mut rebuilt, &log).unwrap();
            assert_eq!(rebuilt.digest(), h.q.digest(), "seed {seed} step {step}: replay differs");
            snapshot = h.q.snapshot();
            log.clear();
        }
    }
    batches
}

/// Three accounts on one connection get, together, the turns of one account.
#[test]
fn accounts_of_one_connection_share_one_part() {
    let mut h = H::new();
    for a in ["ann", "alt1", "alt2", "alt3"] {
        for _ in 0..60 {
            h.row(B128, |t| {
                t.source = Source::User;
                t.requested_by = a.to_string();
            });
        }
    }
    let first = |h: &H| {
        let (order, _) = h.q.orders_for_test("worker", "box", h.now, &h.env);
        let ann = order[..40].iter().filter(|id| h.t(**id).requested_by == "ann").count();
        (ann, order[..40].iter().filter(|id| h.t(**id).requested_by == "alt1").count())
    };
    assert_eq!(first(&h), (10, 10), "a quarter each");
    let alts = ["alt1", "alt2", "alt3"].map(|a| (a.to_string(), 0));
    h.q.set_connections(std::sync::Arc::new(alts.into()));
    let (ann, alt) = first(&h);
    assert!((18..=21).contains(&ann) && (6..=8).contains(&alt), "ann {ann}, alt1 {alt}");
    // Served one at a time, or by eight workers: the connection still gets
    // half, and its three accounts take turns.
    for workers in [1, 8] {
        let mut h = H { q: h.q.clone(), env: h.env.clone(), ..H::new() };
        let mut got: BTreeMap<String, u32> = BTreeMap::new();
        let mut at_work: std::collections::VecDeque<u64> = Default::default();
        for turn in 0..60 {
            h.advance(SECOND);
            if at_work.len() == workers {
                let done = h.submit_req(at_work.pop_front().unwrap());
                h.apply(Input::Submit(done));
            }
            let lease = h.lease_req("worker", &format!("box{}", turn % workers));
            let Output::Lease(LeaseOut::Task { grant }) = h.apply(Input::Lease(lease)).output else { panic!("no search") };
            *got.entry(h.t(grant.id).requested_by.clone()).or_default() += 1;
            at_work.push_back(grant.id);
        }
        assert!((28..=32).contains(&got["ann"]), "{workers} workers: {got:?}");
        assert!(["alt1", "alt2", "alt3"].iter().all(|a| (9..=11).contains(&got[*a])), "{workers} workers: {got:?}");
    }
    // Alone in the queue, it is an account like any other.
    h.q.set_connections(std::sync::Arc::new([("ann".to_string(), 0), ("gone".to_string(), 0)].into()));
    assert_eq!(first(&h), (10, 10));
}

/// The lazy lease order (plain partitions merged by their heads) equals the
/// full sorted order, for random queues and every kind of worker.
#[test]
fn lazy_order_equals_full_order() {
    for seed in 1..=60 {
        let mut rng = Rng::new(seed);
        let mut h = H::new();
        let accounts = ["", "alice", "bob", "Carol", "carol", "dave", "eve"];
        if seed % 2 == 0 {
            let shared = [("alice", 0), ("dave", 0), ("eve", 0), ("bob", 1), ("nobody", 1)];
            h.q.set_connections(std::sync::Arc::new(shared.map(|(a, c)| (a.to_string(), c)).into()));
        }
        for _ in 0..(20 + rng.below(200)) {
            let a = accounts[rng.below(accounts.len() as u64) as usize].to_string();
            let budget = [B128, B512, B2, B10][rng.below(4) as usize];
            let created_back = rng.below(60) as Ms * HOUR;
            let mut also = Vec::new();
            if rng.chance(0.1) {
                let b = accounts[1 + rng.below(6) as usize].to_string();
                if b != a {
                    also.push(b);
                }
            }
            let lane = if rng.chance(0.1) { accounts[1 + rng.below(6) as usize].to_string() } else { String::new() };
            let source = [Source::User, Source::User, Source::User, Source::Fill, Source::Auto][rng.below(5) as usize];
            let state = if rng.chance(0.15) { TState::Leased } else { TState::Pending };
            let bg = rng.chance(0.2);
            let seq = if rng.chance(0.2) { -(rng.below(5) as i64) } else { 0 };
            let id = h.row(budget, |t| {
                t.source = source;
                t.requested_by = a.clone();
                t.also = also;
                t.lane_account = if lane == a { String::new() } else { lane };
                t.state = state;
                t.background = bg;
                t.queue_seq = seq;
                t.created = T0 - created_back;
                if state == TState::Leased {
                    t.machine = "x".into();
                    t.leased_at = Some(T0 - rng.below(90) as Ms * MINUTE);
                    t.heartbeat_at = t.leased_at;
                    t.token = "t".into();
                    t.attempts = 1;
                }
            });
            if rng.chance(0.05) {
                let p = h.t(id).pos;
                h.env.close(p, Status::Draw);
            }
            let p = h.t(id).pos;
            h.env.priority.insert(p, rng.below(100) as f64 - 50.0);
            // Some positions in campaign 3 (no draw from `rng`: the queues
            // stay those of the plain check).
            if id.is_multiple_of(4) {
                h.env.info(p).campaign = 3;
            }
        }
        for (i, worker) in ["alice", "bob", "carol", "zed", "codex_local_worker"].iter().enumerate() {
            let pref = Pref {
                serve_order: [ServeOrder::Own, ServeOrder::Queue, ServeOrder::Others][(seed as usize + i) % 3],
                mine_before_shared: seed % 2 == 0,
                serve_for: match (i % 2, seed % 3) {
                    (0, 0) => vec!["CAROL".into(), "House".into()],
                    (0, _) => vec!["CAROL".into(), "anonymous".into()],
                    _ => vec![],
                },
                ..Default::default()
            };
            h.q.import_pref(worker, pref);
            let (full, lazy) = h.q.orders_for_test(worker, "m", h.now, &h.env);
            assert_eq!(full, lazy, "seed {seed} worker {worker}");
            // A House machine: lazy == full, and the order is the Server
            // machine's order with every AUTO/FILL row moved ahead (each
            // group keeping its relative order).
            for campaign in [None, Some(3)] {
                h.q.import_serving(worker, "srv", Serving { mode: WorkerMode::Server, campaign, serve_for: None });
                h.q.import_serving(worker, "house", Serving { mode: WorkerMode::House, campaign, serve_for: None });
                let (server, server_lazy) = h.q.orders_for_test(worker, "srv", h.now, &h.env);
                assert_eq!(server, server_lazy, "seed {seed} worker {worker} campaign {campaign:?}: server");
                let (full, lazy) = h.q.orders_for_test(worker, "house", h.now, &h.env);
                assert_eq!(full, lazy, "seed {seed} worker {worker} campaign {campaign:?}: house");
                let (mut expect, users): (Vec<u64>, Vec<u64>) = server.iter().partition(|&&id| h.t(id).source != Source::User);
                expect.extend(users);
                assert_eq!(full, expect, "seed {seed} worker {worker} campaign {campaign:?}: house is server with AUTO/FILL first");
            }
        }
    }
}

#[test]
fn random_workloads_keep_every_invariant() {
    let batches: usize = (1..=12).map(|seed| workload(seed, 400)).sum();
    assert!(batches > 50, "{batches} leases with several searches");
}

/// Fairness, deficit round robin by cost: with running work kept (leases
/// not submitted), the nodes served to two accounts that both still have
/// queue never differ by more than the largest budget.
#[test]
fn fair_share_bound_by_cost() {
    for seed in 1..=20 {
        let mut rng = Rng::new(seed);
        let mut h = H::new();
        let n_accounts = 2 + rng.below(4) as usize;
        let accounts: Vec<String> = (0..n_accounts).map(|i| format!("acct{i}")).collect();
        for _ in 0..200 {
            let a = &accounts[rng.below(n_accounts as u64) as usize];
            let b = [B128, B512, B2][rng.below(3) as usize];
            h.user(a, b);
        }
        let mut served: BTreeMap<String, u64> = BTreeMap::new();
        for _ in 0..80 {
            let Some(id) = h.serve("w", 1).first().copied() else { break };
            let t = h.t(id);
            *served.entry(t.requested_by.clone()).or_default() += t.budget;
            let waiting: Vec<&String> =
                accounts.iter().filter(|a| h.q.tasks().any(|t| &t.requested_by == *a && t.state == TState::Pending)).collect();
            for a in &waiting {
                for b in &waiting {
                    let (x, y) = (served.get(*a).copied().unwrap_or(0), served.get(*b).copied().unwrap_or(0));
                    assert!(x.abs_diff(y) <= B2, "seed {seed}: {a} {x} vs {b} {y}");
                }
            }
        }
    }
}

/// Fairness with one worker submitting each search (no running debt): the
/// least-recently-served key makes it a round robin by count.
#[test]
fn single_worker_round_robin() {
    for seed in 1..=10 {
        let mut rng = Rng::new(seed);
        let mut h = H::new();
        let n_accounts = 2 + rng.below(4) as usize;
        for i in 0..n_accounts {
            for _ in 0..(10 + rng.below(10)) {
                h.user(&format!("acct{i}"), [B128, B2][rng.below(2) as usize]);
            }
        }
        let mut count: BTreeMap<String, i64> = BTreeMap::new();
        for _ in 0..40 {
            let Some(id) = h.drain("w", 1).first().copied() else { break };
            *count.entry(h.t(id).requested_by.clone()).or_default() += 1;
            let waiting: Vec<String> = (0..n_accounts)
                .map(|i| format!("acct{i}"))
                .filter(|a| h.q.tasks().any(|t| &t.requested_by == a && t.state == TState::Pending))
                .collect();
            for a in &waiting {
                for b in &waiting {
                    let d = count.get(a).copied().unwrap_or(0) - count.get(b).copied().unwrap_or(0);
                    assert!(d.abs() <= 1, "seed {seed}: {count:?}");
                }
            }
        }
    }
}
