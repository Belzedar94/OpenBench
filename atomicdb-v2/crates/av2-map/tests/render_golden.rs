//! v1's recorded `api/map/v1` answers against av2-map, byte for byte.
//!
//! `tests/golden/v1-20261128/map-render-fixture.json.gz` holds the snapshot
//! every recorded map answer was rendered from (production artifact
//! `cbbce903...`, 599,966 positions, published 28-Nov-2026 05:39 UTC),
//! cut down to the 1,538 nodes those renders read (their `k` lists keep
//! every child key), plus the hidden opening names in force.  It was cut by
//! `tools/golden/extract_map_fixture.py`, which first re-rendered every
//! recorded query with v1's own `render_map` on the full artifact and
//! checked the bytes.  Here each recorded GET goes through
//! `api::map_api` and must come back with the same status, body bytes,
//! ETag and cache headers.

mod common;

use av2_map::api::map_api;
use av2_map::render::MapCatalog;
use av2_map::snapshot::Snapshot;
use common::{catalog_path, gz_lines, gz_text};
use flate2::read::GzDecoder;
use serde_json::Value;
use std::io::Read;

fn load_fixture() -> (Snapshot, Vec<String>) {
    let v: Value = serde_json::from_str(&gz_text("map-render-fixture.json.gz")).unwrap();
    let artifact = serde_json::json!({
        "schema": v["snapshot_schema"],
        "snapshot": v["snapshot"],
        "nodes": v["nodes"],
    });
    let snap = Snapshot::parse_unchecked(&serde_json::to_vec(&artifact).unwrap()).unwrap();
    let hidden = v["hidden_keys"].as_array().unwrap().iter().map(|k| k.as_str().unwrap().to_string()).collect();
    (snap, hidden)
}

#[test]
fn v1_map_answers_byte_for_byte() {
    let (snap, hidden) = load_fixture();
    assert_eq!(snap.id(), "cbbce903c05133a3190875c1b32acb899ec93a2ed2daaa80a054f1a9916c493b");
    let mut catalog = MapCatalog::load(&catalog_path()).expect("the committed opening catalogue");
    catalog.catalog.hidden.extend(hidden);
    let openings = catalog.openings();

    let (mut compared, mut identical) = (0, 0);
    let mut failures = Vec::new();
    for line in gz_lines("responses.jsonl.gz") {
        let r: Value = serde_json::from_str(&line).unwrap();
        if r["endpoint"] != "map" || r["method"] != "GET" {
            continue;
        }
        let query: Vec<(String, String)> = r["query"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p[0].as_str().unwrap().to_string(), p[1].as_str().unwrap().to_string()))
            .collect();
        let accept = r["request_headers"]["Accept-Encoding"].as_str().or(Some("gzip, deflate"));
        let answer = map_api(Some(&snap), &openings, "GET", &query, None, accept);
        let expected_status = r["status"].as_u64().unwrap() as u16;
        let body = if answer.header("Content-Encoding") == Some("gzip") {
            let mut s = Vec::new();
            GzDecoder::new(&answer.body[..]).read_to_end(&mut s).unwrap();
            s
        } else {
            answer.body.clone()
        };
        compared += 1;
        let headers = &r["headers"];
        let mut ok = answer.status == expected_status && body == r["body"].as_str().unwrap().as_bytes();
        ok &= answer.header("Content-Type") == headers["content-type"].as_str();
        if expected_status == 200 {
            ok &= answer.header("ETag") == headers["etag"].as_str();
            ok &= answer.header("Cache-Control") == headers["cache-control"].as_str();
            ok &= answer.header("Content-Encoding") == headers["content-encoding"].as_str();
        }
        if ok {
            identical += 1;
        } else {
            let (a, b) = (String::from_utf8_lossy(&body), r["body"].as_str().unwrap().to_string());
            let at = a.bytes().zip(b.bytes()).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
            let from = at.saturating_sub(100);
            failures.push(format!(
                "record {} {:?}: status {} vs {}, first difference at byte {at}\n  v2: {}\n  v1: {}",
                r["id"],
                query,
                answer.status,
                expected_status,
                &a[from..(at + 160).min(a.len())],
                &b[from..(at + 160).min(b.len())]
            ));
        }
    }
    eprintln!("api/map/v1: {identical}/{compared} recorded GET answers byte-identical");
    assert_eq!(compared, 19, "the recording holds 19 GET map answers");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn the_fixture_keeps_v1_identity_and_refuses_validation() {
    // A cut-down artifact is not a valid one: the reader must say so.
    let (snap, _) = load_fixture();
    assert!(snap.validate().is_err());
}
