//! End to end on the api-golden fixture: v1 = the fixture's rows and
//! recorded answers, v2 = a real store built from the same rows, then
//! perturbed in the shapes of the classes.  Two passes 700 s apart, the
//! day's report, the counter.

use av2_shadow::classify::{self, Expectations};
use av2_shadow::fixture::{self, Golden};
use av2_shadow::pass::{self, Inputs};
use av2_shadow::report;

const T0: u64 = 1_796_040_000; // 2026-11-30 12:00 UTC

#[test]
fn an_untouched_store_answers_as_v1() {
    let g = Golden::load(&fixture::golden_dir()).unwrap();
    assert_eq!(g.positions.len(), 200);
    assert!(g.bodies.len() >= 190, "{} recorded answers", g.bodies.len());
    let d = tempfile::tempdir().unwrap();
    let store = fixture::build_store(&d.path().join("store"), &g).unwrap();
    let v2 = fixture::FixtureV2 { reader: store.reader(), searched: g.searched.clone() };
    let mut v1 = g.v1();
    let mut bodies = g.v1();
    let rules = av2_shadow::compare::BodyRules::default_rules().unwrap();
    let mut no_ids = || -> Option<av2_shadow::obs::Ids> { None };
    let mut inp = Inputs {
        v1_rows: &mut v1,
        v1_bodies: Some(&mut bodies),
        v2: &v2,
        v2_ids: &mut no_ids,
        touched: Vec::new(),
        body_rules: Some(&rules),
    };
    let keys: Vec<(String, av2_shadow::obs::Source)> = g.keys().into_iter().map(|k| (k, av2_shadow::obs::Source::Fixture)).collect();
    let all: std::collections::HashSet<String> = g.keys().into_iter().collect();
    let mut errors = Vec::new();
    let (attempts, _, _) = pass::compare_keys(&keys, &all, &mut inp, "t", T0, &mut errors);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(attempts.len(), g.rows.len());
    let bodies = attempts.iter().filter(|a| a.body).count();
    assert_eq!(bodies, g.bodies.len(), "every recorded answer is compared");
    // An owner decision in normalize.json (`info decision ...`) is recorded,
    // not a difference.
    let decided = |d: &av2_shadow::obs::FieldDiff| av2_shadow::compare::body_severity(d) == Some(av2_compat::diff::Severity::Info);
    let differing: Vec<String> = attempts
        .iter()
        .filter(|a| a.diffs.iter().any(|d| !decided(d)))
        .map(|a| format!("{} {:?}", a.key, a.diffs))
        .collect();
    assert!(differing.is_empty(), "{} differ, first: {:?}", differing.len(), differing.first());
}

#[test]
fn a_perturbed_store_is_classified() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("shadow");
    let exp = Expectations::load(&Expectations::default_path()).unwrap();
    let demo = fixture::demo(&out, &d.path().join("store"), T0, &exp).unwrap();
    let r = &demo.report;
    eprintln!("{}", report::markdown(r, &demo.gate));
    // Every shape was found in the fixture.
    for c in [classify::D1_MATE_PROOF, classify::D3_TIE_ORDER, classify::DEV_DTM_1, classify::D4_CLAIM, classify::UNEXPLAINED] {
        assert!(demo.perturbed.by_class.contains_key(c), "no position for {c}");
    }
    // Each perturbed position settled in its class.
    let explained: std::collections::HashMap<&str, &Vec<String>> =
        r.examples.values().flatten().map(|c| (c.key.as_str(), &c.classes)).collect();
    for (class, key) in &demo.perturbed.by_class {
        if *class == classify::UNEXPLAINED {
            assert!(r.unexplained_cases.iter().any(|c| &c.key == key), "{key} should be unexplained");
        } else {
            assert_eq!(explained.get(key.as_str()).map(|v| v.as_slice()), Some(&[class.to_string()][..]), "{class} {key}");
        }
    }
    assert_eq!(r.outcomes.get("caught_up"), Some(&1), "{:?}", r.outcomes);
    assert_eq!(r.outcomes.get("moving"), Some(&1), "{:?}", r.outcomes);
    assert!(r.moving_keys.contains(&demo.moving));
    // The only unexplained positions are the perturbed one and its parents,
    // whose move rows show its new value.  The parents of the D4 claim show
    // it too and take its class.
    let g = Golden::load(&fixture::golden_dir()).unwrap();
    let parents_of =
        |child: &str| -> Vec<String> { g.edges.iter().filter(|(_, es)| es.values().any(|c| c == child)).map(|(p, _)| p.clone()).collect() };
    let bad = &demo.perturbed.by_class[classify::UNEXPLAINED];
    let bad_parents = parents_of(bad);
    for c in &r.unexplained_cases {
        assert!(&c.key == bad || bad_parents.contains(&c.key), "{c:?}");
    }
    let claim = &demo.perturbed.by_class[classify::D4_CLAIM];
    let claim_parents: Vec<String> = parents_of(claim).into_iter().filter(|p| g.consistent.contains(p)).collect();
    assert!(!claim_parents.is_empty());
    let d4_examples: Vec<&str> = r.examples.get(classify::D4_CLAIM).into_iter().flatten().map(|c| c.key.as_str()).collect();
    assert!(
        claim_parents.iter().any(|p| d4_examples.contains(&p.as_str())) || r.by_class.get(classify::D4_CLAIM).is_some_and(|n| *n >= 2),
        "a parent of the claim should be explained by D4: {:?} {:?}",
        r.by_class,
        d4_examples
    );
    assert_eq!(r.status, "dirty");
    assert_eq!(demo.gate.days_clean, 0);
    // The Discord summary fits.
    let text = std::fs::read_to_string(out.join("reports").join(format!("discord-{}.txt", r.day))).unwrap();
    assert!(text.chars().count() < 2000 && text.contains("unexplained"), "{text}");
    // Listing the unexplained one and rebuilding the day makes it clean.
    let mut listed = exp.clone();
    for c in &r.unexplained_cases {
        listed.listed.push(classify::Listed { id: "test".into(), why: "test".into(), key: Some(c.key.clone()), ..Default::default() });
    }
    let th = report::Thresholds { min_positions: 100, min_passes: 2, settle_secs: 600 };
    let again = report::build(&out, &r.day, &listed, &th, T0 + 900);
    assert_eq!((again.status.as_str(), again.unexplained), ("clean", 0));
    let g = report::write(&out, &again, None).unwrap();
    assert_eq!(g.days_clean, 1);
}
