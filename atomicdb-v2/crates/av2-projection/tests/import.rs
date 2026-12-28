//! The migration import from Postgres CSV files (formats as `COPY ... CSV
//! HEADER` writes them), then the projector continuing after it.

use av2_facts::Fact;
use av2_projection::query::MetaReader;
use av2_projection::{NoResolver, Projector};
use av2_queue::Delta;
use av2_queue::model::Task;

fn write(dir: &std::path::Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), body).unwrap();
}

#[test]
fn import_then_continue() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("csv");
    std::fs::create_dir_all(&csv).unwrap();
    let k1 = "a".repeat(64);
    let k2 = "b".repeat(64);
    write(
        &csv,
        "analysistask.csv",
        &format!(
            "id,position_id,generation,state,source,arm,budget_nodes,multipv,route,then_verify,requested_by,also_requested_by,backers,lane_account,queue_seq,background,machine,leased_at,lease_heartbeat_at,attempts,nodes_searched,elapsed_seconds,delivered_by,engine_sha,net_sha,created,requested_at,completed\n\
             1,{k1},0,COMPLETED,USER,,128000000,5,\"e2e4,e7e5\",f,alice,\"[\"\"carol\"\"]\",1,,0,f,box#1,2026-11-27 10:00:00+00,,1,128000000,61.5,bob,,,2026-11-27 09:59:00.5+00,,2026-11-28 08:00:00.25+00\n\
             2,{k2},0,PENDING,USER,,8000000,5,,t,alice,[],0,,3,t,,,,0,0,0,,,,2026-11-28 08:30:00+00,2026-11-28 08:31:00+00,\n\
             3,{k2},1,COMPLETED,AUTO,walker,8000000,5,,f,,[],0,,0,f,old-box,,,1,5000,4,,,,2026-10-01 00:00:00+00,,2026-10-01 00:01:00+00\n"
        ),
    );
    write(
        &csv,
        "workerping.csv",
        "id,machine,user,threads,hash_mb,os,tasks_done,current_task_id,last_nps,nps_updated,last_seen,last_result_at,worker_build\n\
         1,box#1,bob,16,4096,linux,10,,0,,2026-11-28 08:59:00+00,2026-11-28 08:00:00+00,2026112801\n\
         2,old-box,dora,4,256,,1,,0,,2026-10-01 00:02:00+00,,\n",
    );
    write(
        &csv,
        "dbevent.csv",
        &format!(
            "id,ts,kind,payload\n\
             1,2026-11-28 08:00:01+00,NODE_CLOSED,\"{{\"\"key\"\": \"\"{k1}\"\", \"\"status\"\": \"\"WHITE_WIN\"\", \"\"source\"\": \"\"USER\"\"}}\"\n\
             2,2026-11-28 08:00:02+00,DEBT_ENQUEUED,\"{{\"\"created\"\": 3}}\"\n"
        ),
    );
    write(
        &csv,
        "requestnotification.csv",
        &format!("id,username,position_id,task_id,route,created,seen\n7,alice,{k1},1,,2026-11-28 08:00:01+00,f\n"),
    );
    write(
        &csv,
        "openingnamesuggestion.csv",
        &format!(
            "id,position_id,proposed_name,kind,previous_name,comment,suggested_by,ip,created,status,resolved_by,resolved_at,line\n\
             1,{k1},King's Pawn,NEW,,,alice,1.2.3.4,2026-11-01 00:00:00+00,APPROVED,mod,2026-11-02 00:00:00+00,\n"
        ),
    );
    write(
        &csv,
        "campaign.csv",
        &format!(
            "id,name,root_id,line_san,active,state,votes,proposed_by,proposed_token,proposed_ip,activated_at,created\n4,Line,{k2},1.e4,t,ACTIVE,2,alice,tok,,2026-11-03 00:00:00+00,2026-11-02 00:00:00+00\n"
        ),
    );
    write(&csv, "campaignvote.csv", "id,campaign_id,token,name,created\n1,4,a,,2026-11-02 00:00:00+00\n2,4,b,,2026-11-02 00:00:00+00\n");
    write(
        &csv,
        "progresssnapshot.csv",
        "id,bucket_start,captured_at,positions_total,positions_closed,positions_expanded,root_pn\n1,2026-11-28 08:00:00+00,2026-11-28 08:05:00+00,1000,10,,5\n",
    );

    let db = dir.path().join("meta.sqlite");
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    let rep = av2_projection::import::import_dir(&mut conn, &csv, 41, |_, _| {}).unwrap();
    assert!(rep.missing.contains(&"alicegame.csv".to_string()));
    assert_eq!(rep.loaded.iter().find(|(f, _)| f == "analysistask.csv").unwrap().1, 3);
    drop(conn);

    let now = 1_795_856_400_000; // 2026-11-28 09:00 UTC
    let r = MetaReader::open(&db).unwrap();
    assert_eq!(r.applied_seq().unwrap(), 41);
    let f = r.fleet(now).unwrap();
    assert_eq!(f.users_all["bob"].nodes, 128_000_000);
    assert_eq!(f.users_all["dora"].nodes, 5_000); // unstamped, sole owner of old-box
    assert_eq!(f.users_24h["bob"].nodes, 128_000_000);
    assert!(!f.users_24h.contains_key("dora"));
    let t = r.task(1).unwrap().unwrap();
    assert_eq!(t.completed, Some(1_795_852_800_250));
    assert_eq!(t.created, 1_795_773_540_500);
    assert_eq!(t.backers, 1);
    assert_eq!(t.route, "e2e4,e7e5");
    let q = r.account_queue("alice", now).unwrap();
    assert_eq!((q.queue.pending.len(), q.queue.done.len()), (1, 1));
    assert!(q.queue.pending[0].background);
    let a = r.attribution(now).unwrap();
    assert_eq!((a.day.total, a.day.stamped), (1, 1));
    assert_eq!(r.milestones(12).unwrap().len(), 1); // DEBT_ENQUEUED is hidden
    assert_eq!(r.community_names().unwrap().names[&k1].name, "King's Pawn");
    assert_eq!(r.campaigns("ACTIVE").unwrap()[0].votes, 2);
    let p = r.progress_latest().unwrap().unwrap();
    assert_eq!(p["positions_total"], 1000);
    assert!(p["positions_expanded"].is_null());
    assert_eq!(r.activity(now).unwrap().analyses, 2);
    drop(r);

    // The projector continues after the import: frame 42 completes task 2.
    let mut proj = Projector::open(&db, Box::new(NoResolver)).unwrap();
    assert_eq!(proj.applied_seq(), 41);
    let mut t2 = Task::new(2, 77, 0, 8_000_000, 1_795_854_600_000);
    t2.source = av2_queue::Source::User;
    t2.requested_by = "alice".into();
    t2.state = av2_queue::TState::Completed;
    t2.machine = "box#1".into();
    t2.delivered_by = "bob".into();
    t2.nodes_searched = 8_000_000;
    t2.engine_sha = "abc".into();
    t2.completed = Some(now - 1000);
    let rec = serde_json::json!({"input": {"op": "submit", "now": now - 1000}, "deltas": [Delta::Task { task: Box::new(t2) }]});
    assert!(!proj.apply_frame(41, &[Fact::Queue(av2_facts::RawJson(rec.to_string()))]).unwrap());
    assert!(proj.apply_frame(42, &[Fact::Queue(av2_facts::RawJson(rec.to_string()))]).unwrap());
    proj.commit().unwrap();
    // The unresolvable id kept the imported key.
    let key: String = proj.conn().query_row("SELECT key FROM task WHERE id = 2", [], |r| r.get(0)).unwrap();
    assert_eq!(key, k2);
    drop(proj);
    let r = MetaReader::open(&db).unwrap();
    assert_eq!(r.fleet(now).unwrap().users_all["bob"].nodes, 136_000_000);
    assert_eq!(r.activity(now).unwrap().analyses, 3);
    // The imported searches of a position count too.
    assert_eq!(r.searches_of(&k2).unwrap(), vec![(5_000, String::new()), (8_000_000, "abc".to_string())]);
    assert_eq!(r.searches_of(&k1).unwrap(), vec![(128_000_000, String::new())]);
    assert!(r.searches_of(&"c".repeat(64)).unwrap().is_empty());
}
