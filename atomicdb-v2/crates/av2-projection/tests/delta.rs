//! The cut-over import: the bulk export of the live v1 (before the pause),
//! then the delta taken with v1 quiescent (`sql/projection_bulk.sql`,
//! `sql/projection_delta.sql`, docs/projection.md 7.1).

use av2_projection::import::{DeltaOptions, ImportError, import_delta, import_dir, verify_counts};
use av2_projection::query::MetaReader;
use std::path::Path;

const TASK_HEADER: &str = "id,position_id,generation,state,source,arm,budget_nodes,multipv,route,then_verify,requested_by,also_requested_by,backers,lane_account,queue_seq,background,machine,leased_at,lease_heartbeat_at,attempts,nodes_searched,elapsed_seconds,delivered_by,engine_sha,net_sha,created,requested_at,completed";

fn write(dir: &Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), body).unwrap();
}

/// One AnalysisTask row as Postgres COPY CSV writes it.
#[allow(clippy::too_many_arguments)]
fn task(
    id: u64,
    key: &str,
    state: &str,
    requested_by: &str,
    machine: &str,
    delivered_by: &str,
    nodes: u64,
    queue_seq: u64,
    completed: &str,
) -> String {
    let source = if requested_by.is_empty() { "AUTO" } else { "USER" };
    format!(
        "{id},{key},0,{state},{source},,{nodes},5,,f,{requested_by},[],0,,{queue_seq},f,{machine},,,1,{nodes},10.0,{delivered_by},,,2026-11-28 08:00:00+00,,{completed}\n"
    )
}

fn notif(id: u64, user: &str, key: &str, task: u64, seen: bool) -> String {
    format!("{id},{user},{key},{task},,2026-11-28 08:00:01+00,{}\n", if seen { "t" } else { "f" })
}

fn event(id: u64, kind: &str, key: &str, source: &str) -> String {
    format!("{id},2026-11-28 08:00:0{}+00,{kind},\"{{\"\"key\"\": \"\"{key}\"\", \"\"source\"\": \"\"{source}\"\"}}\"\n", id % 10)
}

const PROV_HEADER: &str = "key,closed_at,status,closure,proof,source,task_id,account,engine_sha\n";
const NOTIF_HEADER: &str = "id,username,position_id,task_id,route,created,seen\n";
const PING_HEADER: &str =
    "id,machine,user,threads,hash_mb,os,tasks_done,current_task_id,last_nps,nps_updated,last_seen,last_result_at,worker_build\n";

struct Fixture {
    _dir: tempfile::TempDir,
    bulk: std::path::PathBuf,
    delta: std::path::PathBuf,
    db: std::path::PathBuf,
    k1: String,
    k2: String,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let bulk = dir.path().join("bulk");
    let delta = dir.path().join("delta");
    std::fs::create_dir_all(&bulk).unwrap();
    std::fs::create_dir_all(&delta).unwrap();
    let k1 = "a".repeat(64);
    let k2 = "b".repeat(64);
    let k3 = "c".repeat(64);

    // ---- bulk: the live v1, one snapshot.
    write(
        &bulk,
        "analysistask.csv",
        &format!(
            "{TASK_HEADER}\n{}{}{}{}",
            task(1, &k1, "COMPLETED", "alice", "box#1", "bob", 1000, 0, "2026-11-28 08:10:00+00"),
            task(2, &k2, "PENDING", "alice", "", "", 0, 1, ""),
            task(3, &k3, "PENDING", "carol", "", "", 0, 2, ""),
            task(4, &k2, "LEASED", "", "box#1", "", 0, 0, ""),
        ),
    );
    write(
        &bulk,
        "dbevent.csv",
        &format!("id,ts,kind,payload\n{}{}", event(1, "NODE_CLOSED", &k1, "USER"), event(2, "DEBT_ENQUEUED", &k1, "AUTO")),
    );
    write(&bulk, "closureprovenance.csv", &format!("{PROV_HEADER}{k1},2026-11-28 08:10:00+00,WHITE_WIN,MINIMAX,,USER,1,bob,\n"));
    write(
        &bulk,
        "requestnotification.csv",
        &format!("{NOTIF_HEADER}{}{}", notif(7, "alice", &k1, 1, false), notif(8, "alice", &k2, 2, false)),
    );
    write(&bulk, "requestfirst.csv", &format!("key,first\n{k1},2026-11-28 07:00:00+00\n"));
    write(
        &bulk,
        "campaign.csv",
        &format!(
            "id,name,root_id,line_san,active,state,votes,proposed_by,proposed_token,proposed_ip,activated_at,created\n4,Line,{k2},1.e4,t,ACTIVE,2,alice,tok,,,2026-11-02 00:00:00+00\n"
        ),
    );
    write(&bulk, "campaignvote.csv", "id,campaign_id,token,name,created\n1,4,a,,2026-11-02 00:00:00+00\n2,4,b,,2026-11-02 00:00:00+00\n");
    write(&bulk, "workerping.csv", &format!("{PING_HEADER}1,box#1,bob,16,4096,linux,10,,0,,2026-11-28 08:59:00+00,,\n"));

    // ---- delta: v1 quiescent.  Task 3 was withdrawn (deleted), 4 completed,
    // 5 is new; 2 moved in the queue.  Notification 7 seen, 9 new; event 3 and
    // its provenance new; the small tables whole.
    write(
        &delta,
        "analysistask.csv",
        &format!(
            "{TASK_HEADER}\n{}{}{}",
            task(2, &k2, "PENDING", "alice", "", "", 0, 9, ""),
            task(4, &k2, "COMPLETED", "", "box#1", "bob", 500, 0, "2026-11-28 09:00:00+00"),
            task(5, &k3, "COMPLETED", "", "box#2", "dora", 250, 0, "2026-11-28 09:01:00+00"),
        ),
    );
    // Event 2 again: the delta overlaps the bulk by a margin (upsert).
    write(
        &delta,
        "dbevent.csv",
        &format!("id,ts,kind,payload\n{}{}", event(2, "DEBT_ENQUEUED", &k1, "AUTO"), event(3, "NODE_CLOSED", &k2, "AUTO")),
    );
    write(&delta, "closureprovenance.csv", &format!("{PROV_HEADER}{k2},2026-11-28 09:00:00+00,BLACK_WIN,MINIMAX,,AUTO,4,bob,\n"));
    write(&delta, "requestnotification.csv", &format!("{NOTIF_HEADER}{}", notif(9, "carol", &k3, 5, false)));
    // Below the notification watermark (9): alice's block [0, 9) lost an
    // unseen row (7 was seen); 8 is still unseen.
    write(&delta, "notification_changed.csv", "username,lo,hi\nalice,0,9\n");
    write(&delta, "notification_unseen.csv", "id\n8\n");
    // k1 requested again (later: the first request stays), k2 new.
    write(&delta, "requestfirst.csv", &format!("key,first\n{k1},2026-11-28 09:30:00+00\n{k2},2026-11-28 09:31:00+00\n"));
    write(
        &delta,
        "campaign.csv",
        &format!(
            "id,name,root_id,line_san,active,state,votes,proposed_by,proposed_token,proposed_ip,activated_at,created\n4,Line,{k2},1.e4,t,ACTIVE,3,alice,tok,,,2026-11-02 00:00:00+00\n"
        ),
    );
    write(
        &delta,
        "campaignvote.csv",
        "id,campaign_id,token,name,created\n1,4,a,,2026-11-02 00:00:00+00\n2,4,b,,2026-11-02 00:00:00+00\n3,4,c,,2026-11-28 09:00:00+00\n",
    );
    write(
        &delta,
        "workerping.csv",
        &format!(
            "{PING_HEADER}1,box#1,bob,16,4096,linux,12,,0,,2026-11-28 09:05:00+00,,\n2,box#2,dora,8,1024,linux,1,,0,,2026-11-28 09:05:00+00,,\n"
        ),
    );
    write(&delta, "counts.csv", "table,rows\nanalysistask,4\nrequestnotification,3\ncampaign,1\ncampaignvote,3\nworkerping,2\n");

    let db = dir.path().join("meta.sqlite");
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    let rep = import_dir(&mut conn, &bulk, 0, |_, _| {}).unwrap();
    assert!(rep.row_diffs.is_empty(), "{:?}", rep.row_diffs);
    // What projection-import.sh hands the delta as meta_unseen.csv.
    assert_eq!(av2_projection::import::meta_unseen_blocks(&conn, 9).unwrap(), vec![("alice".to_string(), 0, 2)]);
    assert!(av2_projection::import::meta_unseen_blocks(&conn, 8).unwrap()[0].2 == 1);
    Fixture { _dir: dir, bulk, delta, db, k1, k2 }
}

fn opts(fx: &Fixture, seq: u64) -> DeltaOptions {
    DeltaOptions { seq, counts: Some(fx.delta.join("counts.csv")), dry_run: false }
}

fn count(conn: &rusqlite::Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn bulk_then_delta() {
    let fx = fixture();
    let mut conn = rusqlite::Connection::open(&fx.db).unwrap();
    let rep = import_delta(&mut conn, &fx.delta, &opts(&fx, 99), |_, _| {}).unwrap();
    assert!(rep.committed);
    assert_eq!(rep.deleted_tasks, 1);
    assert_eq!(rep.seen_marked, 1);
    assert_eq!(rep.checks.len(), 5);
    assert!(rep.checks.iter().all(|c| c.ok()));
    // Small tables not in the delta keep the bulk's rows (here: none).
    assert!(rep.missing.contains(&"alicegame.csv".to_string()));

    // Tasks: 3 deleted, 4 completed, 5 new, 2 updated in place.
    let ids: Vec<i64> =
        conn.prepare("SELECT id FROM task ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(ids, vec![1, 2, 4, 5]);
    assert_eq!(count(&conn, "SELECT queue_seq FROM task WHERE id = 2"), 9);
    // The totals are recomputed: bob 1000 + 500, dora 250.
    assert_eq!(count(&conn, "SELECT nodes FROM contrib_total WHERE delivered_by = 'bob'"), 1500);
    assert_eq!(count(&conn, "SELECT nodes FROM contrib_total WHERE delivered_by = 'dora'"), 250);
    // Notifications: 7 seen since the bulk, 8 and 9 unseen.
    assert_eq!(count(&conn, "SELECT seen FROM notification WHERE id = 7"), 1);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM notification WHERE seen = 0"), 2);
    // Events: the overlap is one row; the new event has its key and source.
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM db_event"), 3);
    let (key, source): (String, String) =
        conn.query_row("SELECT key, source FROM db_event WHERE id = 3", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((key.as_str(), source.as_str()), (fx.k2.as_str(), "AUTO"));
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM closure_provenance"), 2);
    // The first request of k1 is the bulk's.
    assert_eq!(count(&conn, &format!("SELECT first FROM request_first WHERE key = '{}'", fx.k1)), 1_795_849_200_000);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM request_first"), 2);
    // Small tables reloaded whole.
    assert_eq!(count(&conn, "SELECT votes FROM campaign WHERE id = 4"), 3);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM worker_ping"), 2);
    // Hand-over: applied_seq.
    let get = |n: &str| av2_projection::schema::get(&conn, n).unwrap();
    assert_eq!(get("applied_seq").as_deref(), Some("99"));
    assert_eq!(get("import_deltas").as_deref(), Some("1"));
    drop(conn);

    // The pages read it, and the projector continues after 99.
    let r = MetaReader::open(&fx.db).unwrap();
    assert_eq!(r.applied_seq().unwrap(), 99);
    assert_eq!(r.notices("alice", 10).unwrap().unseen, 1);
    drop(r);
    let p = av2_projection::Projector::open(&fx.db, Box::new(av2_projection::NoResolver)).unwrap();
    assert_eq!(p.applied_seq(), 99);
    drop(p);

    // After the switch: v1's frozen counts; events up to v1's last id, the
    // other two may only have grown.
    write(&fx.delta, "counts_after.csv", "table,rows,max_id\ndbevent,2,2\n");
    let c = rusqlite::Connection::open(&fx.db).unwrap();
    assert!(verify_counts(&c, &fx.delta.join("counts_after.csv"), false).unwrap().iter().all(|c| c.ok()));
    write(&fx.delta, "counts_ge.csv", "table,rows\nclosureprovenance,1\nrequestfirst,2\n");
    assert!(verify_counts(&c, &fx.delta.join("counts_ge.csv"), true).unwrap().iter().all(|c| c.ok()));
    write(&fx.delta, "counts_bad.csv", "table,rows\nclosureprovenance,3\n");
    assert!(!verify_counts(&c, &fx.delta.join("counts_bad.csv"), true).unwrap()[0].ok());
    assert!(!verify_counts(&c, &fx.delta.join("counts_ge.csv"), false).unwrap()[0].ok());
}

#[test]
fn delta_is_idempotent() {
    let fx = fixture();
    let mut conn = rusqlite::Connection::open(&fx.db).unwrap();
    import_delta(&mut conn, &fx.delta, &opts(&fx, 99), |_, _| {}).unwrap();
    let dump = |c: &rusqlite::Connection| -> Vec<String> {
        let mut out = Vec::new();
        for t in [
            "task",
            "notification",
            "db_event",
            "closure_provenance",
            "request_first",
            "campaign",
            "campaign_vote",
            "worker_ping",
            "contrib_total",
        ] {
            let mut st = c.prepare(&format!("SELECT * FROM {t} ORDER BY 1, 2")).unwrap();
            let n = st.column_count();
            let rows =
                st.query_map([], |r| Ok((0..n).map(|i| format!("{:?}", r.get_ref(i).unwrap())).collect::<Vec<_>>().join("|"))).unwrap();
            out.extend(rows.map(|r| format!("{t}:{}", r.unwrap())));
        }
        out
    };
    let once = dump(&conn);
    // A cut-over attempted again: the same delta (or a later one) on top.
    let rep = import_delta(&mut conn, &fx.delta, &opts(&fx, 99), |_, _| {}).unwrap();
    assert_eq!(rep.deleted_tasks, 0);
    assert_eq!(rep.seen_marked, 0);
    assert_eq!(dump(&conn), once);
    assert_eq!(av2_projection::schema::get(&conn, "import_deltas").unwrap().as_deref(), Some("2"));
}

#[test]
fn delta_rolls_back_on_dry_run_and_on_count_mismatch() {
    let fx = fixture();
    let mut conn = rusqlite::Connection::open(&fx.db).unwrap();
    let before = count(&conn, "SELECT COUNT(*) FROM task");
    let mut o = opts(&fx, 99);
    o.dry_run = true;
    let rep = import_delta(&mut conn, &fx.delta, &o, |_, _| {}).unwrap();
    assert!(!rep.committed);
    assert_eq!(rep.deleted_tasks, 1);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM task"), before);
    assert_eq!(av2_projection::schema::get(&conn, "applied_seq").unwrap().as_deref(), Some("0"));

    // v1 says 5 tasks, the projection would have 4: nothing is written.
    write(&fx.delta, "counts.csv", "table,rows\nanalysistask,5\n");
    let err = import_delta(&mut conn, &fx.delta, &opts(&fx, 99), |_, _| {}).unwrap_err();
    assert!(matches!(err, ImportError::Check(ref m) if m.contains("task v1 5 meta 4")), "{err}");
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM task"), before);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM notification WHERE seen = 0"), 2);
}

#[test]
fn delta_refuses_without_bulk_missing_files_or_a_rewind() {
    let fx = fixture();
    // A missing required file.
    std::fs::remove_file(fx.delta.join("notification_unseen.csv")).unwrap();
    let mut conn = rusqlite::Connection::open(&fx.db).unwrap();
    let err = import_delta(&mut conn, &fx.delta, &opts(&fx, 99), |_, _| {}).unwrap_err();
    assert!(err.to_string().contains("notification_unseen.csv"), "{err}");
    write(&fx.delta, "notification_unseen.csv", "id\n8\n");
    // A seq below what the file already applied.
    import_delta(&mut conn, &fx.delta, &opts(&fx, 99), |_, _| {}).unwrap();
    let err = import_delta(&mut conn, &fx.delta, &opts(&fx, 50), |_, _| {}).unwrap_err();
    assert!(err.to_string().contains("below"), "{err}");
    drop(conn);
    // A file that never had a bulk import.
    let empty = fx.bulk.join("empty.sqlite");
    let mut c = rusqlite::Connection::open(&empty).unwrap();
    let err = import_delta(&mut c, &fx.delta, &opts(&fx, 1), |_, _| {}).unwrap_err();
    assert!(err.to_string().contains("no bulk import"), "{err}");
}
