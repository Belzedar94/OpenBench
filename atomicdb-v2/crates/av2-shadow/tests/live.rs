//! The shadow thread as the follower runs it: a real store reader, the
//! follower's feed, a pass on its own thread, then stop.  v1 is the golden
//! fixture in memory instead of the ssh session.

use std::time::{Duration, Instant};

use av2_shadow::fixture::{self, Golden};
use av2_shadow::live::{Feed, LiveConfig, spawn_with};
use av2_shadow::obs::Ids;
use av2_shadow::pass::{self, PassSummary};
use av2_shadow::v1::{V1Bodies, V1Rows};

#[test]
fn a_pass_runs_on_its_own_thread() {
    let g = Golden::load(&fixture::golden_dir()).unwrap();
    let d = tempfile::tempdir().unwrap();
    let store = fixture::build_store(&d.path().join("store"), &g).unwrap();
    let out = d.path().join("shadow");
    let feed = Feed::new();
    // The follower applied a poll touching two fixture positions.
    feed.applied([g.positions[0].as_str(), g.positions[1].as_str()], Ids { edge: 9, job: 9, event: 9, at_unix: 1 });
    let cfg = LiveConfig {
        pass: pass::Config {
            out: out.clone(),
            fixed: Vec::new(),
            random: 300,
            touched: 2000,
            parents: 50,
            roots: vec![g.positions[0].clone()],
            main_line_plies: 10,
            bodies: 50,
            seed: 3,
            settle_secs: 600,
            max_attempts: 4,
        },
        every: Duration::from_secs(3600),
        first_after: Duration::ZERO,
        v1_host: String::new(),
        ssh_key: String::new(),
        v1_api: None,
        api_rate: 2.0,
        backup_window: false,
        keep_days: 14,
    };
    let v1 = g.v1();
    let v2 = fixture::FixtureV2 { reader: store.reader(), searched: g.searched.clone() };
    let h = spawn_with(cfg, v2, feed.clone(), move || {
        (Box::new(v1.clone()) as Box<dyn V1Rows>, Some(Box::new(v1.clone()) as Box<dyn V1Bodies>))
    })
    .unwrap();
    let passes = out.join("passes.jsonl");
    let t0 = Instant::now();
    while !std::fs::metadata(&passes).is_ok_and(|m| m.len() > 0) && t0.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(Duration::from_millis(100));
    }
    feed.stop();
    h.join().unwrap();
    let text = std::fs::read_to_string(&passes).expect("a pass was written");
    let s: PassSummary = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    assert_eq!(s.differing, 0, "{s:?}");
    assert_eq!(s.by_source.get("touched"), Some(&2), "{s:?}");
    assert!(s.compared >= 200, "{s:?}");
    assert!(s.bodies > 0, "{s:?}");
    assert_eq!(s.v2_ids.as_ref().map(|i| i.job), Some(9), "the follower's cursor");
    assert!(!out.join("pass.lock").exists(), "the lock is released");
    // Every comparison was clean: counted, nothing written to obs/.
    assert_eq!(s.clean.values().sum::<usize>(), s.compared, "{s:?}");
    let obs_bytes: u64 = std::fs::read_dir(out.join("obs")).unwrap().flatten().map(|e| e.metadata().unwrap().len()).sum();
    assert_eq!(obs_bytes, 0);
}
