//! Rollback export and restore verification on a small store.

use av2_facts::{Fact, RawJson, RequestQueued, SearchLanded};
use av2_ops::{inject, rollback, verify};
use std::io::Write;

const ROOT: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq -";
const E4: &str = "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq -";

fn key(fen: &str) -> String {
    av2_model::Key::of_canonical_fen(fen).to_hex()
}

fn line(f: &Fact) -> String {
    f.to_json_line()
}

fn search(task: u64, fen: &str, nodes: u64) -> Fact {
    Fact::SearchLanded(SearchLanded {
        task,
        position: key(fen),
        budget_nodes: 8_000_000,
        multipv: 5,
        nodes,
        account: "alice".into(),
        machine: "alice-box".into(),
        received_unix_ms: 1_795_867_200_000,
        payload: RawJson(format!(
            "{{\"task_id\":\"{task}\",\"lines\":\"[{{\\\"move\\\":\\\"e2e4\\\",\\\"eval_cp\\\":30,\\\"pv\\\":[\\\"e2e4\\\"]}}]\",\"nodes\":\"{nodes}\",\"elapsed\":\"1.5\",\"machine\":\"alice-box\"}}"
        )),
        ..Default::default()
    })
}

#[test]
fn export_after_the_cutover_seq_in_commit_order() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("db");
    let s = av2_store::Store::create(&db, av2_store::Config { shard_bits: 4, initial_positions: 1024, ..Default::default() }).unwrap();
    s.close().unwrap();
    let input = d.path().join("in.jsonl");
    {
        let mut f = std::fs::File::create(&input).unwrap();
        writeln!(f, "{{\"position\":\"{ROOT}\"}}").unwrap(); // seq 1
        writeln!(f, "{}", line(&search(10, ROOT, 100))).unwrap(); // seq 2: before the cut-over
        // seq 3: a task v2 queued (its request travels with the search)
        writeln!(
            f,
            "{}",
            line(&Fact::RequestQueued(RequestQueued {
                task: 500,
                position: key(E4),
                budget_nodes: 8_000_000,
                source: "AUTO".into(),
                ..Default::default()
            }))
        )
        .unwrap();
        writeln!(f, "{{\"position\":\"{E4}\"}}").unwrap(); // seq 4
        writeln!(f, "{}", line(&search(11, ROOT, 200))).unwrap(); // seq 5
        writeln!(f, "{}", line(&search(500, E4, 300))).unwrap(); // seq 6
    }
    let r = inject::inject(&db, &input).unwrap();
    assert_eq!((r.batches, r.positions_created, r.last_seq), (6, 2, 6));

    let out = d.path().join("export.jsonl");
    let others = d.path().join("others.jsonl");
    let opts = rollback::Options {
        store: db.clone(),
        after_seq: 3,
        until_seq: u64::MAX,
        out: out.clone(),
        others: Some(others.clone()),
        no_graph: false,
    };
    let s = rollback::export(&opts).unwrap();
    assert_eq!(s.searches, 2);
    assert_eq!(s.searches_with_request, 1);
    assert_eq!(s.searches_without_fen, 0);
    assert_eq!(s.other_facts.get("position_created"), Some(&1));
    assert_eq!((s.first_seq, s.last_seq), (Some(4), Some(6)));
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines[0]["av2_rollback_export"], 1);
    assert_eq!(lines[0]["after_seq"], 3);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[1]["task"], 11);
    assert_eq!(lines[1]["v2_seq"], 5);
    assert_eq!(lines[1]["fen"], ROOT);
    assert_eq!(lines[1]["payload"]["nodes"], "200");
    assert!(lines[1]["request"].is_null());
    assert_eq!(lines[2]["task"], 500);
    assert_eq!(lines[2]["fen"], E4);
    assert_eq!(lines[2]["request"]["source"], "AUTO");
    assert_eq!(std::fs::read_to_string(&others).unwrap().lines().count(), 1);

    // An until bound, and no graph.
    let s2 = rollback::export(&rollback::Options { until_seq: 5, no_graph: true, others: None, ..opts }).unwrap();
    assert_eq!(s2.searches, 1);
    assert_eq!(s2.searches_without_fen, 1);
}

#[test]
fn verify_a_backup_copy() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("db");
    let mut s = av2_store::Store::create(&db, av2_store::Config { shard_bits: 4, initial_positions: 1024, ..Default::default() }).unwrap();
    let mut rng = av2_model::Rng::new(7);
    for _ in 0..20 {
        let mut b = s.batch();
        av2_store::testkit::random_batch(&mut b, &mut rng, 30).unwrap();
        s.commit(b, &[]).unwrap();
    }
    let copy = d.path().join("copy");
    let rep = s.backup(&copy).unwrap();
    let last = s.last_seq();
    s.close().unwrap();
    let v = verify::verify(&copy, &verify::Options { expect_seq: Some(rep.checkpoint_seq), digest: true, structure: true }).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert!(v["last_seq"].as_u64().unwrap() >= rep.checkpoint_seq);
    let orig = verify::verify(&db, &verify::Options { digest: true, ..Default::default() }).unwrap();
    assert_eq!(orig["last_seq"].as_u64().unwrap(), last);
    // The copy was taken after the last commit: same content.
    assert_eq!(v["digest"], orig["digest"]);
    let bad = verify::verify(&copy, &verify::Options { expect_seq: Some(last + 5), ..Default::default() }).unwrap();
    assert_eq!(bad["ok"], false);
}
