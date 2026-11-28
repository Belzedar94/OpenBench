//! Numbers for the PR: `cargo run --release -p av2-shadow --example bench`.
//!
//! - building a store from the api-golden fixture;
//! - comparing stored rows and edges (v1 in memory, v2 the store), per
//!   position;
//! - comparing served answers (v2 computes `api/query`), per answer;
//! - building a day's report from a large synthetic day of attempts.

use std::collections::HashSet;
use std::time::Instant;

use av2_shadow::classify::Expectations;
use av2_shadow::fixture::{self, Golden};
use av2_shadow::obs::{Attempt, Evidence, FieldDiff, Source};
use av2_shadow::pass::{self, Inputs, PassSummary};
use av2_shadow::report::{self, Thresholds};

fn main() {
    let g = Golden::load(&fixture::golden_dir()).unwrap();
    let dir = std::env::temp_dir().join(format!("av2-shadow-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let t = Instant::now();
    let store = fixture::build_store(&dir, &g).unwrap();
    println!(
        "store from the fixture: {} positions, {} edges in {:.1} ms",
        g.rows.len(),
        g.edge_list.len(),
        t.elapsed().as_secs_f64() * 1e3
    );
    let v2 = fixture::FixtureV2 { reader: store.reader(), searched: g.searched.clone() };
    let rules = av2_shadow::compare::BodyRules::default_rules().unwrap();
    let keys: Vec<(String, Source)> = g.keys().into_iter().map(|k| (k, Source::Fixture)).collect();
    let with_body: HashSet<String> = g.bodies.keys().map(|f| av2_model::key::Key::of_canonical_fen(f).to_hex()).collect();
    for (label, bodies) in [("rows and edges", HashSet::new()), ("rows, edges and answers", with_body)] {
        let mut best = f64::MAX;
        let mut n = 0;
        for _ in 0..5 {
            let mut v1 = g.v1();
            let mut b = g.v1();
            let mut no_ids = || -> Option<av2_shadow::obs::Ids> { None };
            let mut inp = Inputs {
                v1_rows: &mut v1,
                v1_bodies: Some(&mut b),
                v2: &v2,
                v2_ids: &mut no_ids,
                touched: Vec::new(),
                body_rules: Some(&rules),
            };
            let mut errors = Vec::new();
            let t = Instant::now();
            let (a, _, _) = pass::compare_keys(&keys, &bodies, &mut inp, "b", 0, &mut errors);
            best = best.min(t.elapsed().as_secs_f64());
            n = a.iter().filter(|x| x.body).count();
            assert!(a.iter().all(|x| !x.differs()));
        }
        println!(
            "compare {label}: {} positions ({n} answers) in {:.1} ms = {:.1} us per position",
            keys.len(),
            best * 1e3,
            best * 1e6 / keys.len() as f64
        );
    }
    drop(v2);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);

    // A day of 400,000 attempts (96 passes of ~4,200), 1 % differing.
    let exp = Expectations::load(&Expectations::default_path()).unwrap();
    let mut attempts = Vec::new();
    for i in 0..400_000u64 {
        let key = format!("{:064x}", i % 150_000);
        let differs = i % 100 == 0;
        attempts.push(Attempt {
            key,
            source: Source::Random,
            pass: String::new(),
            at_unix: 1_796_040_000 + (i / 4200) * 900,
            v1_ids: None,
            v2_ids: None,
            v1_hash: 1,
            v2_hash: if differs { 2 } else { 1 },
            body: false,
            diffs: if differs { vec![FieldDiff::new("row", "eval_cp", 1.into(), 2.into())] } else { vec![] },
            evidence: Evidence::default(),
        });
    }
    let passes: Vec<PassSummary> = Vec::new();
    let t = Instant::now();
    let r = report::day_report("2026-11-30", &attempts, &passes, &exp, &Thresholds::default(), 0);
    println!(
        "report of {} attempts / {} positions: {:.0} ms (settled {}, unexplained {})",
        attempts.len(),
        r.positions,
        t.elapsed().as_secs_f64() * 1e3,
        r.outcomes.get("settled").copied().unwrap_or(0),
        r.unexplained
    );
    let line = serde_json::to_string(&attempts[1]).unwrap();
    println!("an equal attempt is {} bytes of JSON (a day of 400,000: about {} MB)", line.len(), line.len() * 400_000 / 1_000_000);
}
