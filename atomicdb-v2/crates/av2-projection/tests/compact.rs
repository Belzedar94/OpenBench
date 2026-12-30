//! Keys from the graph instead of `pos_key`, and `compact`, which rewrites an
//! existing file without that table's rows.

use av2_facts::{Clock, Closure, Fact, PositionCreated, RawJson};
use av2_projection::compact::compact;
use av2_projection::query::MetaReader;
use av2_projection::{FnResolver, NoResolver, Projector};
use av2_queue::Delta;
use av2_queue::model::Task;
use rusqlite::Connection;
use std::path::Path;

const T0: i64 = 1_795_856_400_000;

/// Spread like the hashes they stand for.
fn key(i: u64) -> String {
    format!("{:016x}{i:048x}", i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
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
    let rep = compact(&db, &out, &|id| Some(key(id)), 50, 0, |_, _| {}).unwrap();
    assert_eq!((rep.applied_seq, rep.sampled), (199, 50));
    assert_eq!(count(&Connection::open(&out).unwrap(), "pos_key"), 0);
    assert_eq!(dump(&db), dump(&out));
    assert!(compact(&db, &out, &|id| Some(key(id)), 50, 0, |_, _| {}).is_err(), "never over an existing file");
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
    let e = compact(&db, &out, &wrong, 1000, 0, |_, _| {}).unwrap_err().to_string();
    assert!(e.contains("position 19"), "{e}");
    let e = compact(&db, &d.path().join("b.sqlite"), &|_| None, 1000, 0, |_, _| {}).unwrap_err().to_string();
    assert!(e.contains("position 1:"), "{e}");
}

/// Everything the site and the hourly capture ask about closings.
fn answers(db: &Path, now: i64) -> Vec<String> {
    let r = MetaReader::open(db).unwrap();
    let mut out: Vec<String> = (1..20)
        .chain(900..905)
        .map(|i| format!("{i}: {:?} {:?}", r.events_of(&key(i), 50).unwrap(), r.provenance(&key(i)).unwrap()))
        .collect();
    out.push(format!("{:?} {:?}", r.events_of("k", 50).unwrap(), r.provenance("k").unwrap()));
    out.push(format!("{:?}", r.milestones(8).unwrap()));
    out.push(format!("{:?} {:?}", r.attribution(now).unwrap(), r.activity(now).unwrap()));
    let mut by: Vec<_> = r.closures_by_source(i64::MIN, i64::MAX).unwrap().into_iter().collect();
    by.sort();
    out.push(format!("{by:?} {} {:?}", r.event_count("NODE_CLOSED").unwrap(), r.human_close_latency(now).unwrap()));
    out
}

#[test]
fn compact_packs_the_closings_written_as_text_and_every_answer_stays() {
    let d = tempfile::tempdir().unwrap();
    let (db, out) = (d.path().join("meta.sqlite"), d.path().join("compact.sqlite"));
    // The text rows are older than the projector's.
    let t0 = T0 - 1_000_000;
    let mut live = Projector::open(&db, Box::new(NoResolver)).unwrap();
    let c = live.conn();
    let event = |id: i64, ts: i64, payload: serde_json::Value| {
        c.execute(
            "INSERT INTO db_event(id, ts, kind, key, source, payload) VALUES (?1, ?2, 'NODE_CLOSED', ?3, ?4, ?5)",
            (id, ts, payload["key"].as_str(), payload["source"].as_str(), payload.to_string()),
        )
        .unwrap();
    };
    let provenance = |key: String, at: i64, closure: &str, source: &str, task: Option<i64>, account: &str| {
        c.execute(
            "INSERT INTO closure_provenance VALUES (?1, ?2, 'WHITE_WIN', ?3, 'ENGINE', ?4, ?5, ?6, 'abc')",
            (key, at, closure, source, task, account),
        )
        .unwrap();
    };
    let closed = |i: u64, closure: &str, source: &str| serde_json::json!({"key": key(i), "status": "WHITE_WIN", "closure": closure, "source": source});
    let with = |mut p: serde_json::Value, more: serde_json::Value| {
        p.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        p
    };
    // v1's: the provenance a millisecond later.
    event(1, t0, closed(1, "MATE_PV", "USER"));
    provenance(key(1), t0 + 1, "MATE_PV", "USER", Some(7), "ann");
    // With a length, and the tablebases' own fields.
    event(2, t0 + 10, with(closed(2, "MATE_PV", "USER"), serde_json::json!({"mate_in": 21})));
    provenance(key(2), t0 + 10, "MATE_PV", "USER", Some(8), "bob");
    let tb = serde_json::json!({"mate_in": null, "dtz": -6, "dtz_verified": false, "clock_slack": 93});
    event(3, t0 + 20, with(closed(3, "TB", "FILL"), tb));
    provenance(key(3), t0 + 20, "TB", "FILL", None, "");
    // Closed, reopened and closed again: one provenance, the last one's.
    event(4, t0 + 30, closed(4, "MINIMAX", "AUTO"));
    event(5, t0 + 90_000, closed(4, "MATE_PV", "USER"));
    provenance(key(4), t0 + 90_000, "MATE_PV", "USER", Some(9), "cat");
    // An event of another kind between them, and a closing of another shape.
    c.execute("INSERT INTO db_event(id, ts, kind, key, payload) VALUES (6, ?1, 'SEEDED', ?2, '{}')", (t0 + 90_001, key(4))).unwrap();
    event(7, t0 + 90_002, serde_json::json!({"key": "k", "status": "WHITE_WIN", "closure": "TB", "source": "USER"}));
    // A provenance long after its event, and one without any.
    event(8, t0 + 90_003, closed(902, "MATE_PV", "USER"));
    provenance(key(902), t0 + 190_003, "MATE_PV", "USER", Some(10), "dan");
    provenance(key(900), t0 + 5, "MATE_PV", "USER", Some(11), "eve");
    // Two that do not fit: they stay as they are.
    provenance("K".repeat(64), t0, "MATE_PV", "USER", Some(1), "eve");
    provenance(key(901), t0, "MATE_PV", "USER", Some(1 << 40), "eve");
    // The projector goes on, position 4 closes once more.  Position 2 too,
    // by an uploaded proof whose check began before its first closing.
    apply(&mut live, 4..12);
    let proof = Closure {
        key: key(2),
        source: "SOLVE".into(),
        status: "WHITE_WIN".into(),
        closure: "SOLVE".into(),
        proof: "PROVARI".into(),
        account: "fay".into(),
        ..Default::default()
    };
    live.apply_frame(12, &[Fact::Clock(Clock { ms: t0 - 5 }), Fact::Closure(proof)]).unwrap();
    live.commit().unwrap();
    // And an event of another kind after all of them.
    let last: i64 = live.conn().query_row("SELECT MAX(id) FROM closing", [], |r| r.get(0)).unwrap();
    let after = (last + 1, t0 + 95_000, key(2));
    live.conn().execute("INSERT INTO db_event(id, ts, kind, key, payload) VALUES (?1, ?2, 'SEEDED', ?3, '{}')", after).unwrap();

    let now = T0 + 200_000;
    let before = answers(&db, now);
    let rep = compact(&db, &out, &|id| Some(key(id)), 50, 1_000_000_000, |_, _| {}).unwrap();
    assert_eq!((rep.packed, rep.with_provenance, rep.compared), (6, 4, 7));
    let c = Connection::open(&out).unwrap();
    assert_eq!((count(&c, "db_event"), count(&c, "closure_provenance"), count(&c, "closing")), (3, 4, 6 + 9));
    // v1's provenance takes the time of its event, a millisecond before.
    let (late, on_time) = (format!("closed_at: {}", t0 + 1), format!("closed_at: {t0}"));
    let same = |was: &[String], is: Vec<String>| {
        for (was, is) in was.iter().zip(is) {
            assert_eq!(was.replace(&late, &on_time), is);
        }
    };
    same(&before, answers(&out, now));
    assert!(before[0].contains("ann") && before[1].contains("fay") && before[21].contains("dan"), "{before:?}");
    assert_eq!(before[3].matches("NODE_CLOSED").count(), 3);

    // What each account closed: the text rows are counted while they are
    // packed, those of the projector are not counted again.
    let solved = |db: &Path| {
        let (by, first) = MetaReader::open(db).unwrap().solved(0).unwrap();
        let mut by: Vec<_> = by.into_iter().map(|(who, s)| (who, s.n, s.longest)).collect();
        by.sort();
        (by, first)
    };
    let hour = Some(t0.div_euclid(3_600_000) * 3_600_000);
    let row = |who: &str, longest| (who.to_string(), 1, longest);
    assert_eq!(solved(&db), (vec![row("fay", vec![])], hour));
    let all = vec![row("ann", vec![]), row("bob", vec![(21, key(2))]), row("cat", vec![]), row("fay", vec![])];
    assert_eq!(solved(&out), (all.clone(), hour));
    // Nor are those of a build that packed without counting left out.
    live.conn().execute("DELETE FROM solved_hour", []).unwrap();
    let again = d.path().join("again.sqlite");
    compact(&db, &again, &|id| Some(key(id)), 50, 0, |_, _| {}).unwrap();
    assert_eq!(solved(&again), (all.clone(), hour));
    // Nor when the file is older than the packed form.
    let (old, new) = (d.path().join("old.sqlite"), d.path().join("new.sqlite"));
    live.conn().execute("VACUUM INTO ?1", [old.to_str().unwrap()]).unwrap();
    let c = Connection::open(&old).unwrap();
    c.execute_batch("DROP TABLE closing; DROP TABLE closing_kind; DROP TABLE solved_hour").unwrap();
    drop(c);
    compact(&old, &new, &|id| Some(key(id)), 50, 0, |_, _| {}).unwrap();
    let text: Vec<_> = all.iter().filter(|r| r.0 != "fay").cloned().collect();
    assert_eq!(solved(&new), (text, hour));

    // Compacting twice changes nothing, and both go on alike.
    let twice = d.path().join("twice.sqlite");
    let rep = compact(&out, &twice, &|id| Some(key(id)), 50, 0, |_, _| {}).unwrap();
    assert_eq!((rep.packed, count(&Connection::open(&twice).unwrap(), "closing")), (0, 15));
    assert_eq!(solved(&twice).0, all);
    let mut p = Projector::open(&twice, Box::new(FnResolver(|id| Some(key(id))))).unwrap();
    apply(&mut live, 13..20);
    apply(&mut p, 13..20);
    same(&answers(&db, now), answers(&twice, now));
}
