//! `av2-queue-import` end to end on a real store: v1's export (CSV, the
//! columns of `deploy/scripts/v1-queue-export.sql`) replaces the follower's
//! queue, and the writer's restart path (`RestartState::load`) ends with it.

use av2_model::{Core, GraphWrite, Key};
use av2_queue::{QueueConfig, QueueState, Source, TState};
use av2_server::queue_import::{Options, run};
use av2_server::restart::{RestartState, key_lookup};
use av2_store::{Config, Store};
use std::fmt::Write as _;

const T0: i64 = 1_800_000_000_000;

fn key(i: u64) -> String {
    format!("{:016x}{:048x}", (i + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15), i)
}

fn cfg() -> Config {
    Config { durable: false, background_checkpoint: false, prealloc: false, shard_bits: 2, initial_positions: 1 << 16, ..Config::default() }
}

/// A store with `n` positions (ids 0..n, keys `key(i)`), and the follower's
/// queue logged on it (its own minted rows, a revival of a tombstone).
fn store_with(dir: &std::path::Path, n: u64) {
    let mut store = Store::create(dir, cfg()).unwrap();
    for chunk in (0..n).collect::<Vec<_>>().chunks(50_000) {
        let mut b = store.batch();
        for &i in chunk {
            let id = b.create(Key::from_hex(&key(i)).unwrap().fingerprint(), None, Core::default()).unwrap();
            assert_eq!(id.0, i);
        }
        store.commit(b, &[]).unwrap();
    }
    let mut follower = QueueState::new(QueueConfig::default());
    for id in 1..=40u64 {
        follower.import_task(av2_queue::Task::new(id, id, 3, 2_000_000_000, T0));
    }
    follower.import_revived(7); // a tombstone of the archive, revived by an expansion
    follower.import_revived(9); // not a tombstone
    for f in av2_queue::fact::import_facts(&follower, T0, "follower", 8 << 20).unwrap() {
        let b = store.batch();
        store.commit(b, &av2_facts::encode_all(&[f])).unwrap();
    }
    drop(store);
    // The archive's priorities: 5, 6 and 7 are tombstones, 8 has a value.
    let mut w = av2_tools::v1prio::Writer::create(dir, n).unwrap();
    for p in [5, 6, 7] {
        w.set(p, -1e9);
    }
    w.set(8, -13.0);
    w.finish().unwrap();
}

/// v1's live export: `users` waiting USER rows over three requesters, FILL,
/// AUTO, LEASED, CANCELLED and recent COMPLETED rows, solves, people, a key
/// v2 does not have.
fn export(dir: &std::path::Path, users: u64) {
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let mut s = String::from(
        "id,position_id,generation,state,source,arm,budget_nodes,multipv,route,then_verify,requested_by,also_requested_by,backers,lane_account,queue_seq,background,machine,leased_at,lease_heartbeat_at,lease_token,lease_session,attempts,nodes_searched,elapsed_seconds,delivered_by,engine_sha,net_sha,created,requested_at,completed\n",
    );
    let mut id = 7_000_000u64;
    let mut row = |s: &mut String, pos: u64, state: &str, source: &str, who: &str, extra: &str| {
        id += 1;
        let (machine, leased, hb, tok, att, nodes, done) = match state {
            "LEASED" => ("box#1", "2026-11-30 08:00:00+00", "2026-11-30 08:01:00.5+00", "tokX", 1, 0, ""),
            "COMPLETED" => ("box#2", "2026-11-30 07:50:00+00", "", "", 1, 128_000_000, "2026-11-30 08:10:00+00"),
            _ => ("", "", "", "", 0, 0, ""),
        };
        writeln!(
            s,
            "{id},{},0,{state},{source},{extra},128000000,5,,f,{who},\"[]\",0,,{},f,{machine},{leased},{hb},{tok},,{att},{nodes},0,,,,2026-11-30 08:17:00.123456+00,,{done}",
            key(pos),
            id
        )
        .unwrap();
    };
    for i in 0..users {
        let who = match i % 100 {
            0..=97 => "jeanHeibig",
            98 => "soothdest",
            _ => "gannet",
        };
        row(&mut s, 100 + i, "PENDING", "USER", who, "");
    }
    for i in 0..262 {
        row(&mut s, 100 + users + i, "PENDING", "FILL", "", "cascade");
    }
    for i in 0..80 {
        row(&mut s, 400 + users + i, "PENDING", "AUTO", "", "");
    }
    for i in 0..281 {
        row(&mut s, 500 + users + i, "LEASED", "USER", "soothdest", "");
    }
    for i in 0..500 {
        row(&mut s, 800 + users + i, "CANCELLED", "USER", "carol", "");
    }
    for i in 0..300 {
        row(&mut s, 1300 + users + i, "COMPLETED", "AUTO", "", "");
    }
    // A position v2 does not have (a live row: counted as lost).
    writeln!(s, "9999999,{},0,PENDING,USER,,1,5,,f,gannet,[],0,,0,f,,,,,,0,0,0,,,,2026-11-30 08:17:00+00,,", "ff".repeat(32)).unwrap();
    std::fs::write(dir.join("analysistask_queue.csv"), s).unwrap();
    std::fs::write(
        dir.join("solvetask.csv"),
        format!(
            "id,position_id,campaign_id,goal,budget_stage,budget_nodes,state,machine,leased_at,lease_heartbeat_at,lease_token,lease_session,attempts,outcome,certificate,certificate_bytes,certificate_nodes,certificate_format,survival_tau,survival_states,verified,reject_reason,advisory_pn,advisory_dn,searched_nodes,elapsed_seconds,solver_build,telemetry,arm,created,completed\n\
             1,{},,WHITE_WIN,F0,10000000,PENDING,,,,,,0,,,0,0,,,0,f,,,,0,0,,,autosolve95,2026-11-30 08:00:00+00,\n\
             2,{},,WHITE_WIN,F1,40000000,FAILED,box#3,2026-11-30 07:00:00+00,,,,1,UNKNOWN,,0,0,,,0,f,,,,5,1.5,b1,,,2026-11-30 06:00:00+00,2026-11-30 07:30:00+00\n",
            key(11),
            key(12)
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("workerping.csv"),
        "id,machine,user,threads,hash_mb,os,tasks_done,current_task_id,last_nps,nps_updated,last_seen,last_result_at,worker_build\n1,box#1,soothdest,16,256,linux,9,7000001,1000,,2026-11-30 08:15:00+00,,1201\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("contributorpref.csv"),
        "id,account,lifo_queue,notify_ready,serve_others_first,serve_order,serve_for,serve_campaign\n1,jeanHeibig,t,t,f,own,\"bob, carol\",\n",
    )
    .unwrap();
    std::fs::write(dir.join("arm_created.csv"), "tbl,arm,created_ms\ntask,cascade,1800000000000\n").unwrap();
    std::fs::write(dir.join("state").join("idle_repair.json"), r#"{"cursor": 7000123}"#).unwrap();
}

fn opts(csv: &std::path::Path, store: Option<&std::path::Path>, dry: bool) -> Options {
    Options {
        csv: csv.to_path_buf(),
        state_dir: None,
        store: store.map(|p| p.to_path_buf()),
        dry_run: dry,
        now: T0,
        frame_bytes: 1 << 20,
        allow_lost: 1,
        note: "test".into(),
    }
}

#[test]
fn the_import_replaces_the_followers_queue_and_survives_a_restart() {
    let d = tempfile::tempdir().unwrap();
    let (db, csv) = (d.path().join("db"), d.path().join("export"));
    let users = 12_000;
    store_with(&db, users + 2_000);
    export(&csv, users);

    // Count only (no store): what v1 has.
    let c = run(&opts(&csv, None, false)).unwrap();
    assert_eq!(c["report"]["v1_tasks"]["PENDING/USER"], users + 1);
    assert_eq!(c["report"]["v1_tasks"]["LEASED/USER"], 281);

    // Dry run on the store: nothing written.
    let seq0 = { Store::open(&db, cfg()).unwrap().last_seq() };
    let dry = run(&opts(&csv, Some(&db), true)).unwrap();
    assert_eq!(dry["report"]["lost_live"], 1, "{dry}");
    assert_eq!(Store::open(&db, cfg()).unwrap().last_seq(), seq0);
    // More lost rows than allowed: refused.
    let mut strict = opts(&csv, Some(&db), false);
    strict.allow_lost = 0;
    assert!(run(&strict).is_err());
    assert_eq!(Store::open(&db, cfg()).unwrap().last_seq(), seq0);

    let t = std::time::Instant::now();
    let out = run(&opts(&csv, Some(&db), false)).unwrap();
    eprintln!("import of {} rows: {:.2} s: {out}", users + 1_423, t.elapsed().as_secs_f64());
    assert_eq!(out["verified"], true);
    assert_eq!(out["queue"]["tasks"]["PENDING/USER"], users);
    assert_eq!(out["queue"]["tasks"]["LEASED/USER"], 281);
    assert_eq!(out["queue"]["tasks"]["PENDING/FILL"], 262);
    assert_eq!(out["queue"]["tasks"]["PENDING/AUTO"], 80);
    assert_eq!(out["queue"]["tasks"]["CANCELLED/USER"], 500);
    assert_eq!(out["queue"]["tasks"]["COMPLETED/AUTO"], 300);
    assert_eq!(out["v1prio"]["tombstones"], 2);
    assert_eq!(out["v1prio"]["revived_kept"], 1);
    assert!(out["frames"].as_u64().unwrap() > 1);

    // The writer's restart: the queue is v1's, row for row.
    let store = Store::open(&db, cfg()).unwrap();
    let reader = store.reader();
    let lookup = key_lookup(&reader);
    let st = RestartState::load(&db, || QueueState::new(QueueConfig::default()), &lookup).unwrap();
    let q = st.queue.unwrap();
    assert!(q.task(1).is_none(), "the follower's rows are gone");
    let leased = q.tasks().find(|t| t.state == TState::Leased).unwrap();
    assert_eq!((leased.token.as_str(), leased.machine.as_str(), leased.requested_by.as_str()), ("tokX", "box#1", "soothdest"));
    assert_eq!(leased.heartbeat_at, Some(1_796_025_660_500));
    let jean = q.tasks().filter(|t| t.source == Source::User && t.requested_by == "jeanHeibig").count();
    assert_eq!(jean, 11_760);
    assert!(q.is_dead(5) && q.is_dead(6) && !q.is_dead(7) && q.is_revived(7) && !q.is_revived(9));
    assert_eq!(q.pref("jeanHeibig").serve_for, vec!["bob".to_string(), "carol".to_string()]);
    assert_eq!(q.solves().count(), 2);
    assert_eq!(q.arm_state().walk_cursor(av2_queue::arm_state::WalkArm::Repair), Some(7_000_123));
    assert_eq!(q.max_task_id(), 7_000_000 + users + 1_423);
    drop(lookup);
    drop(reader);
    drop(store);

    // Again (a retried cut-over): the same queue.
    let again = run(&opts(&csv, Some(&db), false)).unwrap();
    assert_eq!(again["verified"], true);
    assert_eq!(again["digest"], out["digest"]);
}

/// Production size of 30-Nov (`cargo test -p av2-server --test queue_import
/// -- --ignored --nocapture`): 5,000 PENDING USER (one account 98%), 262
/// FILL, 80 AUTO, 281 LEASED, 67,000 CANCELLED, 16,000 completed in the
/// hour, 454,000 backlog items, on a store of 600,000 positions.
#[test]
#[ignore]
fn production_size() {
    let d = tempfile::tempdir().unwrap();
    let (db, csv) = (d.path().join("db"), d.path().join("export"));
    let n = 600_000u64;
    store_with(&db, n);
    export(&csv, 5_000);
    // Grow the export to production size: cancelled and completed rows,
    // backlog items.
    let mut s = std::fs::read_to_string(csv.join("analysistask_queue.csv")).unwrap();
    let mut id = 8_000_000u64;
    for i in 0..83_000u64 {
        id += 1;
        let pos = 10_000 + i;
        if i < 67_000 {
            writeln!(s, "{id},{},0,CANCELLED,USER,,128000000,5,,f,carol,[],0,,{id},f,,,,,,0,0,0,,,,2026-11-30 08:00:00+00,,", key(pos))
                .unwrap();
        } else {
            writeln!(s, "{id},{},0,COMPLETED,AUTO,cascade,128000000,5,,f,,[],0,,0,f,box#2,2026-11-30 07:50:00+00,,,,1,128000000,30.5,w,abc,def,2026-11-30 07:40:00+00,,2026-11-30 08:10:00+00", key(pos)).unwrap();
        }
    }
    std::fs::write(csv.join("analysistask_queue.csv"), s).unwrap();
    let mut b = String::from("id,backlog,position_key,state,reason,adopted_by,adopted_at,task_id,added\n");
    for i in 0..454_000u64 {
        writeln!(b, "{},shallow,{},OPEN,,,,,2026-11-20 08:00:00+00", i + 1, key(100_000 + i % 490_000)).unwrap();
    }
    std::fs::write(csv.join("backlogitem.csv"), b).unwrap();
    let t = std::time::Instant::now();
    let out = run(&opts(&csv, Some(&db), false)).unwrap();
    eprintln!("production size: {:.2} s wall: {out}", t.elapsed().as_secs_f64());
    assert_eq!(out["verified"], true);
}
