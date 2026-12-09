//! v1's recorded answers against av2-view, on the api-golden fixture of
//! 28-Nov-2026 (`tests/golden/v1-20261128/`, `docs/api-contract.md` 6).
//!
//! The fixture holds, for 200 positions, the position row, its edges, its
//! children's rows and their deepest COMPLETED budgets, read on production
//! right after the recording; 196 of them still answered `api/query` exactly
//! as recorded (`consistent`).  This loads those rows into a graph, answers
//! every recorded request whose position is one of them (and every refusal)
//! and compares the body text byte for byte.  It runs twice: on the shim's
//! in-memory graph, and on a real av2-store the fixture is copied into (one
//! commit; the views read the store's lock-free reader).
//!
//! `AV2_VIEW_ACTUAL=<path>` also writes the store's answers as a recording,
//! for `av2-compat compare --expected <path>.expected.jsonl --actual <path>
//! --mode snapshot --strict-order --bytes`.

mod common;

use av2_model::GraphRead;
use common::{Record, Source, class_of, load_fixture, records, to_store};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;

#[derive(Default, Debug)]
struct Tally {
    compared: usize,
    identical: usize,
    differing: Vec<String>,
}

struct Outcome {
    tallies: BTreeMap<String, Tally>,
    identical_query_keys: HashSet<String>,
    actual: Vec<String>,
    expected: Vec<String>,
}

/// v1's body with each `"budget_nodes": null` v2 now fills in (lines stored
/// before the budget tag read the deepest COMPLETED budget, 9-Dec-2026, at
/// jean's request) replaced by v2's number, then compared byte for byte.
fn same_but_legacy_budget(v2: &str, v1: &str) -> bool {
    const TAG: &str = "\"budget_nodes\": ";
    let mut v1 = v1.to_string();
    loop {
        if v2 == v1 {
            return true;
        }
        let at = v2.bytes().zip(v1.bytes()).position(|(x, y)| x != y).unwrap_or(v2.len().min(v1.len()));
        if !v1[..at].ends_with(TAG) || !v1[at..].starts_with("null") {
            return false;
        }
        let digits = v2[at..].bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return false;
        }
        v1.replace_range(at..at + 4, &v2[at..at + digits]);
    }
}

fn replay(src: &Source<'_>, g: &dyn GraphRead, positions: &BTreeMap<String, bool>, all: &[Record]) -> Outcome {
    let mut out = Outcome { tallies: BTreeMap::new(), identical_query_keys: HashSet::new(), actual: vec![], expected: vec![] };
    for r in all {
        let Some((class, key)) = class_of(g, positions, r) else { continue };
        let Some(answer) = av2_view::api::get(src, &r.path, &r.query) else { continue };
        let opening = r.query.iter().any(|(k, _)| k == "opening");
        let t = out.tallies.entry(class).or_default();
        t.compared += 1;
        if answer.status == r.status && same_but_legacy_budget(&answer.body, &r.body) {
            t.identical += 1;
            if let Some(k) = &key
                && r.endpoint == "query"
                && !opening
            {
                out.identical_query_keys.insert(k.clone());
            }
        } else if t.differing.len() < 3 {
            t.differing.push(format!("record {}: status {} vs {}", r.raw["id"], answer.status, r.status));
            if std::env::var("AV2_VIEW_SHOW").is_ok() {
                let (a, b) = (&answer.body, &r.body);
                let at = a.bytes().zip(b.bytes()).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
                let from = at.saturating_sub(120);
                eprintln!("--- record {} ({}) first difference at byte {at}", r.raw["id"], r.endpoint);
                eprintln!("  v2: {}", &a[from..(at + 160).min(a.len())]);
                eprintln!("  v1: {}", &b[from..(at + 160).min(b.len())]);
            }
        }
        let mut rec = r.raw.clone();
        out.expected.push(rec.to_string());
        rec["status"] = Value::from(answer.status);
        rec["body"] = Value::from(answer.body.clone());
        out.actual.push(rec.to_string());
    }
    out
}

fn check(name: &str, o: &Outcome, positions: &BTreeMap<String, bool>) {
    let consistent: Vec<&String> = positions.iter().filter(|(_, c)| **c).map(|(k, _)| k).collect();
    let answered = consistent.iter().filter(|k| o.identical_query_keys.contains(**k)).count();
    for (class, t) in &o.tallies {
        eprintln!("[{name}] {class}: {}/{} identical {:?}", t.identical, t.compared, t.differing);
    }
    eprintln!("[{name}] consistent fixture positions whose plain api/query is byte-identical: {answered}/{}", consistent.len());
    for (class, t) in &o.tallies {
        if class.contains("plain") || class.contains("inside the fixture") || class.contains("refusals") {
            assert_eq!(t.identical, t.compared, "[{name}] {class}: {:?}", t.differing);
        }
    }
    assert_eq!(answered, consistent.len(), "[{name}] every consistent fixture position answers api/query as v1");
}

#[test]
fn v1_answers_on_the_fixture() {
    let fx = load_fixture();
    let all = records();
    let shim = replay(&fx.source(), &fx.g, &fx.positions, &all);
    check("shim graph", &shim, &fx.positions);

    let dir = std::env::temp_dir().join(format!("av2-view-golden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (store, searched) = to_store(&fx, &dir);
    let reader = store.reader();
    let stored = reader.read(|v| {
        let src = Source { g: v, searched: &searched };
        replay(&src, v, &fx.positions, &all)
    });
    check("av2-store", &stored, &fx.positions);
    // The two graphs answer every recorded request the same.
    assert_eq!(shim.actual, stored.actual, "the shim graph and the store disagree");
    if let Ok(path) = std::env::var("AV2_VIEW_ACTUAL") {
        std::fs::File::create(&path).unwrap().write_all((stored.actual.join("\n") + "\n").as_bytes()).unwrap();
        std::fs::File::create(format!("{path}.expected.jsonl")).unwrap().write_all((stored.expected.join("\n") + "\n").as_bytes()).unwrap();
    }
    drop(reader);
    store.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
