//! Keys from the graph instead of `pos_key`, and `compact`, which rewrites an
//! existing file without that table's rows.

use av2_facts::{Clock, Closure, Fact, PositionCreated, RawJson};
use av2_projection::compact::compact;
use av2_projection::{FnResolver, NoResolver, Projector};
use av2_queue::Delta;
use av2_queue::model::Task;
use rusqlite::Connection;
use std::path::Path;

const T0: i64 = 1_795_856_400_000;

fn key(i: u64) -> String {
    format!("{i:064x}")
}

/// Frame `i`: a new position, a request on it and an event about it.
fn frame(i: u64) -> Vec<Fact> {
    let now = T0 + i as i64;
    let mut t = Task::new(i, i, 0, 128_000_000, now);
    t.requested_by = "alice".into();
    let deltas = vec![Delta::Task { task: Box::new(t) }];
    let rec = serde_json::json!({"input": {"op": "request", "now": now}, "deltas": deltas, "events": []});
    vec![
        Fact::Clock(Clock { ms: now }),
        Fact::PositionCreated(PositionCreated { id: i, key: key(i), fen: None }),
        Fact::Queue(RawJson(rec.to_string())),
        Fact::Closure(Closure {
            key: key(i),
            source: "USER".into(),
            status: "WHITE_WIN".into(),
            closure: "MATE_PV".into(),
            ..Default::default()
        }),
    ]
}

fn apply(p: &mut Projector, ids: std::ops::Range<u64>) {
    for i in ids {
        p.apply_frame(i, &frame(i)).unwrap();
    }
    p.commit().unwrap();
}

fn count(c: &Connection, t: &str) -> i64 {
    c.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0)).unwrap()
}

/// Every row of every table but `pos_key`, and the names of the indexes.
fn dump(db: &Path) -> Vec<String> {
    let c = Connection::open(db).unwrap();
    let names = |kind: &str| -> Vec<String> {
        c.prepare("SELECT name FROM sqlite_master WHERE type = ?1 ORDER BY name")
            .unwrap()
            .query_map([kind], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let mut out = names("index");
    for t in names("table").into_iter().filter(|t| t != "pos_key") {
        let mut st = c.prepare(&format!("SELECT * FROM \"{t}\" ORDER BY 1, 2")).unwrap();
        let n = st.column_count();
        let rows = st.query_map([], |r| (0..n).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect::<Result<Vec<_>, _>>()).unwrap();
        out.extend(rows.map(|r| format!("{t}: {:?}", r.unwrap())));
    }
    out
}

#[test]
fn a_resolver_that_answers_all_leaves_pos_key_empty_and_changes_nothing_else() {
    let d = tempfile::tempdir().unwrap();
    let (old, new) = (d.path().join("old.sqlite"), d.path().join("new.sqlite"));
    let mut a = Projector::open(&old, Box::new(NoResolver)).unwrap();
    let mut b = Projector::open(&new, Box::new(FnResolver(|id| Some(key(id))))).unwrap();
    apply(&mut a, 1..40);
    apply(&mut b, 1..40);
    assert_eq!(count(a.conn(), "pos_key"), 39);
    assert_eq!(count(b.conn(), "pos_key"), 0);
    assert_eq!(count(b.conn(), "task"), 39);
    drop((a, b));
    assert_eq!(dump(&old), dump(&new));
}

#[test]
fn a_row_of_pos_key_still_answers_for_an_id_the_resolver_does_not_know() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("meta.sqlite");
    let mut p = Projector::open(&db, Box::new(NoResolver)).unwrap();
    apply(&mut p, 1..3);
    drop(p);
    let mut p = Projector::open(&db, Box::new(FnResolver(|_| None))).unwrap();
    assert_eq!(p.key_of(2).unwrap(), Some(key(2)));
    assert_eq!(p.key_of(9).unwrap(), None);
}

#[test]
fn compact_keeps_every_other_row_and_the_projector_carries_on_from_it() {
    let d = tempfile::tempdir().unwrap();
    // A name that needs escaping in the URI.
    let (db, out) = (d.path().join("meta #1.sqlite"), d.path().join("compact.sqlite"));
    let mut live = Projector::open(&db, Box::new(NoResolver)).unwrap();
    apply(&mut live, 1..200);
    // `live` keeps its connection open, as the service does.
    let rep = compact(&db, &out, &|id| Some(key(id)), 50, |_, _| {}).unwrap();
    assert_eq!((rep.applied_seq, rep.sampled), (199, 50));
    assert_eq!(count(&Connection::open(&out).unwrap(), "pos_key"), 0);
    assert_eq!(dump(&db), dump(&out));
    assert!(compact(&db, &out, &|id| Some(key(id)), 50, |_, _| {}).is_err(), "never over an existing file");
    // Both go on from their applied_seq to the same rows.
    apply(&mut live, 200..260);
    drop(live);
    let mut p = Projector::open(&out, Box::new(FnResolver(|id| Some(key(id))))).unwrap();
    assert_eq!(p.applied_seq(), 199);
    apply(&mut p, 200..260);
    drop(p);
    assert_eq!(dump(&db), dump(&out));
}

#[test]
fn compact_refuses_when_the_graph_gives_another_key() {
    let d = tempfile::tempdir().unwrap();
    let (db, out) = (d.path().join("meta.sqlite"), d.path().join("compact.sqlite"));
    let mut p = Projector::open(&db, Box::new(NoResolver)).unwrap();
    apply(&mut p, 1..20);
    drop(p);
    let wrong = |id: u64| Some(if id == 19 { key(7) } else { key(id) });
    let e = compact(&db, &out, &wrong, 1000, |_, _| {}).unwrap_err().to_string();
    assert!(e.contains("position 19"), "{e}");
    let e = compact(&db, &d.path().join("b.sqlite"), &|_| None, 1000, |_, _| {}).unwrap_err().to_string();
    assert!(e.contains("position 1:"), "{e}");
}
