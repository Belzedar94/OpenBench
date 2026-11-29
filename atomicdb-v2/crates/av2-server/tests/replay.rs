//! v1's recorded answers replayed over HTTP against v2 loaded from the
//! api-golden fixture (`tests/golden/v1-20261128/`): the HTTP layer
//! (routing, CSRF, headers, JSON bytes) on top of av2-view and a real store.
//!
//! - **snapshot** (`--strict-order --bytes`): every recorded `api/query`
//!   about a consistent fixture position (without `opening=1`, the fixture
//!   has no catalog), every refusal of the read endpoints, the CSRF pages
//!   and the session doors' refusals must be identical; principal-variations
//!   and backed-source inside the fixture are reported.
//! - **shape**: every record, reported (positions outside the fixture
//!   answer 404 here, so most of the golden file cannot match).
//!
//! `AV2_REPLAY_REPORT=1` prints the first differences.

#![cfg(feature = "api")]

use av2_compat::diff::Mode;
use av2_compat::golden::{Record, read_records};
use av2_compat::http::{HttpTransport, Transport};
use av2_compat::replay::{Judge, judge, request_of};
use av2_compat::rules::Rules;
use av2_server::api::{self, ApiState};
use av2_server::pipeline::PipelineRules;
use av2_server::{Service, ServiceConfig};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn golden() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden")
}

/// The fixture position a record asks about.
fn subject(r: &Record) -> Option<String> {
    let fen = &r.query.iter().rev().find(|(k, _)| k == "fen")?.1;
    let canonical = av2_view::fen::parse_public_fen(fen).ok()?;
    Some(av2_model::key::Key::of_canonical_fen(&canonical).to_hex())
}

#[test]
fn golden_replay_on_the_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = av2_store::Store::create(
        &dir.path().join("db"),
        av2_store::Config { seg_bytes: 1 << 20, prealloc: false, ..av2_store::Config::default() },
    )
    .unwrap();
    let loaded = api::fixture::load_store(&mut store, &golden().join("v1-20261128")).unwrap();
    let consistent: HashMap<String, bool> = loaded.fixture_keys.iter().cloned().collect();
    let mut rules = PipelineRules::with_defaults(av2_model::PosId(0));
    api::fixture::import_searched(&mut rules.queue, &loaded.searched);
    let (queue, _stale) = api::install_publisher(&mut rules);
    let svc: Arc<api::Svc> =
        Service::start(store, rules, ServiceConfig { max_batch: 64, metrics_addr: None, ..ServiceConfig::default() }).unwrap();
    let mut st = ApiState::new(svc.clone(), queue);
    // The committed opening catalogue (no community layer in the fixture).
    let catalogue = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../atomicdb/data/atomic_openings_v1.json");
    if let Ok(o) = api::openings::Openings::load(&catalogue, None) {
        st.openings = Some(Arc::new(o));
    }
    // Stopped when the test ends, before `dir` goes (nothing may map the store).
    let running = api::start_stoppable(Arc::new(st), "127.0.0.1:0", 2).unwrap();
    let addr = running.addr;
    let mut transport = HttpTransport::new(&format!("http://{addr}"), 0.0, Duration::from_secs(30));
    let normalize = Rules::load(&golden().join("normalize.json")).unwrap();
    let records = read_records(&golden().join("v1-20261128/responses.jsonl.gz")).unwrap();
    let snapshot = Judge { mode: Mode::Snapshot, strict_order: true, bytes: true, through_nginx: false };
    let shape = Judge { mode: Mode::Shape, strict_order: false, bytes: false, through_nginx: false };
    let show = std::env::var("AV2_REPLAY_REPORT").is_ok();
    // class -> (compared, identical, must pass)
    let mut tally: BTreeMap<String, (usize, usize, bool)> = BTreeMap::new();
    let mut shape_tally: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut latencies: Vec<f64> = Vec::new();
    for r in &records {
        let t0 = Instant::now();
        let actual = transport.send(&request_of(r)).unwrap();
        latencies.push(t0.elapsed().as_secs_f64());
        let s = judge(&normalize, shape, r, &actual).unwrap();
        let e = shape_tally.entry(r.endpoint.clone()).or_default();
        e.0 += 1;
        if s.worst().is_none_or(|w| w != av2_compat::diff::Severity::Failure) {
            e.1 += 1;
        }
        let read = matches!(r.endpoint.as_str(), "query" | "principal-variations" | "backed-source");
        let class = if r.method != "GET" && r.headers.get("content-type").is_some_and(|c| c.starts_with("text/html")) {
            Some((format!("{} csrf page", r.endpoint), true))
        } else if matches!(r.endpoint.as_str(), "my-queue" | "my-workers") && r.status >= 400 {
            Some((format!("{} refusals", r.endpoint), true))
        } else if read && (r.status == 400 || r.status == 404) && subject(r).is_none_or(|k| !consistent.contains_key(&k)) {
            Some((format!("{} refusals", r.endpoint), r.status == 400))
        } else if read && r.method == "GET" {
            match subject(r).and_then(|k| consistent.get(&k).copied()) {
                Some(true) if r.endpoint == "query" && !r.query.iter().any(|(k, _)| k == "opening") => {
                    Some(("query (consistent fixture position, plain)".into(), true))
                }
                Some(true) => Some((format!("{} (consistent fixture position)", r.endpoint), false)),
                _ => None,
            }
        } else {
            None
        };
        let Some((class, must)) = class else { continue };
        let o = judge(&normalize, snapshot, r, &actual).unwrap();
        let ok = o.differences.iter().all(|d| d.severity != av2_compat::diff::Severity::Failure);
        let e = tally.entry(class.clone()).or_insert((0, 0, must));
        e.0 += 1;
        if ok {
            e.1 += 1;
        } else if show {
            eprintln!("{class}: record {} {}: {:?}", r.id, o.target, o.differences.iter().take(3).collect::<Vec<_>>());
        }
    }
    latencies.sort_by(f64::total_cmp);
    let q = |p: f64| latencies[((latencies.len() as f64 - 1.0) * p) as usize] * 1e3;
    eprintln!("replayed {} records: p50 {:.2} ms, p99 {:.2} ms, max {:.2} ms", latencies.len(), q(0.5), q(0.99), q(1.0));
    for (class, (n, ok, must)) in &tally {
        eprintln!("snapshot {class}: {ok}/{n}{}", if *must { "" } else { " (reported)" });
    }
    for (endpoint, (n, ok)) in &shape_tally {
        eprintln!("shape {endpoint}: {ok}/{n}");
    }
    for (class, (n, ok, must)) in &tally {
        if *must {
            assert_eq!(ok, n, "{class}");
        }
    }
    assert!(tally.get("query (consistent fixture position, plain)").is_some_and(|t| t.0 >= 200));
}
