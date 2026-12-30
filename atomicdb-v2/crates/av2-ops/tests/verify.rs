//! Restore verification on a small store.

use av2_ops::verify;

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
