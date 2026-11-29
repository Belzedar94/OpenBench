//! The website's moderation and campaign doors through the writer
//! (`web_people.rs`): the clicks that make a declared line's positions
//! (v1 `opening_routes.set_route` through `_materialise_child`), only when
//! the line is declared, and the campaign label.  The decisions themselves
//! are `tests/v1_moderation.rs`.
#![cfg(feature = "web")]

use av2_model::{Edge, GraphRead, Key, PosId};
use av2_server::landing::Door;
use av2_server::people::SharedPeople;
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::web_people::{self, Svc};
use av2_server::{Service, ServiceConfig};
use av2_view::openings::Catalog;
use av2_web::write::PeopleWrite;
use std::sync::Arc;

const NOW: i64 = 1_800_000_000_000;

fn key_of(ucis: &[&str]) -> String {
    if ucis.is_empty() {
        return av2_chess::root_key().to_hex();
    }
    let u: Vec<String> = ucis.iter().map(|s| s.to_string()).collect();
    av2_view::routes::validate(&u, None).unwrap().1.last().cloned().unwrap()
}

/// An empty store; the catalogue names 1. Nf3.
fn service() -> (Arc<Svc>, SharedPeople, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = av2_store::Config { durable: false, shard_bits: 2, initial_positions: 1024, ..av2_store::Config::default() };
    let store = av2_store::Store::create(&dir.path().join("store"), cfg).unwrap();
    let rules = PipelineRules::with_defaults(PosId(0));
    let mut cat = Catalog::default();
    cat.names.insert(key_of(&["g1f3"]), "King Knight Opening".into());
    rules.people.write().unwrap().names.catalog = Arc::new(cat);
    let people = rules.people.clone();
    let svc = Service::start(store, rules, ServiceConfig { max_batch: 16, metrics_addr: None, ..ServiceConfig::default() }).unwrap();
    (svc, people, dir)
}

fn id_of(svc: &Svc, key: &str) -> Option<PosId> {
    let k = Key::from_hex(key).unwrap();
    svc.reader().read(|g| g.lookup(&k.fingerprint()))
}

fn has_edge(svc: &Svc, parent: &str, uci: &str) -> bool {
    let Some(p) = id_of(svc, parent) else { return false };
    svc.reader().read(|g| {
        let mut es: Vec<Edge> = Vec::new();
        g.children(p, &mut es);
        es.iter().any(|e| e.mv.to_uci() == uci)
    })
}

fn declare(svc: &Svc, people: &SharedPeople, position: &str, line: &str) -> String {
    let w = PeopleWrite::DeclareLine { approver: "boss".into(), position: position.into(), line: line.into(), clear: false };
    web_people::people(svc, Some(people), w, NOW).unwrap().status
}

/// `test_opening_routes.test_an_approver_sets_a_line_from_san_and_it_is_materialised`,
/// `test_the_position_given_has_to_be_where_the_line_ends`,
/// `test_an_unnamed_or_unreadable_line_is_refused`, `test_clear_and_unchanged`.
#[test]
fn a_declared_line_is_materialised_and_only_then() {
    let (svc, people, _dir) = service();
    let start = key_of(&[]);
    let nf3 = key_of(&["g1f3"]);
    let e4 = key_of(&["e2e4"]);
    // Refusals click nothing: the tree stays empty.
    assert_eq!(declare(&svc, &people, "", "1. e4"), "unnamed");
    assert_eq!(declare(&svc, &people, &nf3, "1. e4"), "elsewhere");
    assert_eq!(declare(&svc, &people, "", "1. Ke2"), "invalid");
    assert_eq!(declare(&svc, &people, "", ""), "invalid");
    assert_eq!(svc.reader().read(|g| g.len()), 0, "nothing was made");
    // Set from SAN: the start position and 1. Nf3 are made, with the edge.
    assert_eq!(declare(&svc, &people, &format!("https://x/atomicdb/explore/{nf3}/"), "1. Nf3"), "set");
    assert!(id_of(&svc, &start).is_some() && id_of(&svc, &nf3).is_some());
    assert!(has_edge(&svc, &start, "g1f3"));
    assert!(id_of(&svc, &e4).is_none());
    assert_eq!(people.read().unwrap().names.routes.get(&nf3).map(String::as_str), Some("g1f3"));
    assert_eq!(declare(&svc, &people, "", "g1f3"), "unchanged");
    let clear = PeopleWrite::DeclareLine { approver: "boss".into(), position: nf3.clone(), line: String::new(), clear: true };
    assert_eq!(web_people::people(&svc, Some(&people), clear.clone(), NOW).unwrap().status, "cleared");
    assert_eq!(web_people::people(&svc, Some(&people), clear, NOW).unwrap().status, "missing");
}

/// `test_opening_routes.SuggestionLineTests.test_approving_it_declares_the_line`
/// and `test_rejecting_it_does_not`: the approval clicks the line first.
#[test]
fn approving_a_suggestion_with_a_line_materialises_it() {
    let (svc, people, _dir) = service();
    let start = key_of(&[]);
    let nf3 = key_of(&["g1f3"]);
    let target = key_of(&["g1f3", "f7f6"]);
    // The named position exists on its own (no line to it yet).
    let new = av2_expand::NewPosition::from_fen(
        &av2_chess::apply_move(&av2_chess::apply_move(&av2_chess::start_fen(), "g1f3").unwrap(), "f7f6").unwrap(),
    )
    .unwrap();
    assert_eq!(new.key.to_hex(), target);
    let ack = svc.submit_wait(PipelineInput::Door(Box::new(Door::Create { now: NOW, new, campaign: None, moves: Vec::new() }))).unwrap();
    assert!(matches!(ack.output, PipelineOutput::Door(_)));
    let suggest = |name: &str, ip: &str| PeopleWrite::Suggest {
        key: target.clone(),
        name: name.into(),
        comment: String::new(),
        line: "1. Nf3 f6".into(),
        account: String::new(),
        ip: ip.into(),
    };
    assert_eq!(web_people::people(&svc, Some(&people), suggest("Test Name", "10.0.0.1"), NOW).unwrap().status, "ok");
    assert_eq!(web_people::people(&svc, Some(&people), suggest("Other Name", "10.0.0.2"), NOW).unwrap().status, "ok");
    let ids: Vec<u64> = people.read().unwrap().names.suggestions.keys().copied().collect();
    // Rejecting clicks nothing.
    let reject = PeopleWrite::Moderate { approver: "boss".into(), suggestion: Some(ids[1]), action: "reject".into() };
    assert_eq!(web_people::people(&svc, Some(&people), reject, NOW).unwrap().status, "REJECTED");
    assert!(id_of(&svc, &start).is_none());
    let approve = PeopleWrite::Moderate { approver: "boss".into(), suggestion: Some(ids[0]), action: "approve".into() };
    assert_eq!(web_people::people(&svc, Some(&people), approve, NOW).unwrap().status, "APPROVED");
    assert!(has_edge(&svc, &start, "g1f3") && has_edge(&svc, &nf3, "f7f6"), "the line reaches the named position");
    assert_eq!(people.read().unwrap().names.routes.get(&target).map(String::as_str), Some("g1f3,f7f6"));
}

/// v1 `_campaign_line_san`: the root's canonical line, `start position`
/// where there is none; the proposal carries it.
#[test]
fn a_campaign_is_labelled_by_its_line() {
    let (svc, people, _dir) = service();
    let nf3 = key_of(&["g1f3"]);
    assert_eq!(declare(&svc, &people, "", "1. Nf3"), "set");
    assert_eq!(web_people::campaign_line_san(&svc, &key_of(&[])), "start position");
    assert_eq!(web_people::campaign_line_san(&svc, &"0".repeat(64)), "start position");
    let label = web_people::campaign_line_san(&svc, &format!(" {nf3} "));
    assert!(label.contains("Nf3"), "{label}");
    let w = PeopleWrite::ProposeCampaign {
        key: nf3.clone(),
        title: String::new(),
        proposed_by: "someone".into(),
        token: "t".repeat(32),
        minted: false,
        ip: "10.0.0.1".into(),
    };
    let a = web_people::people(&svc, Some(&people), w, NOW).unwrap();
    assert_eq!(a.status, "ok");
    let id = a.data.unwrap()["id"].as_u64().unwrap();
    assert_eq!(people.read().unwrap().campaigns[&id].name, label, "no title: the name is the line");
}

/// The clicks and the route are one writer step (v1's transaction): one
/// input per declaration, and a line whose decision no longer holds inside
/// the step makes nothing.
#[test]
fn a_declared_line_is_one_writer_step() {
    use av2_server::people::{PeopleInput, PreparedLine};
    let (svc, people, _dir) = service();
    let before = svc.writer_metrics().inputs.get();
    assert_eq!(declare(&svc, &people, "", "1. Nf3 f6"), "unnamed", "1. Nf3 f6 has no name");
    assert_eq!(declare(&svc, &people, "", "1. Nf3"), "set");
    assert_eq!(svc.writer_metrics().inputs.get() - before, 2, "one input each, clicks included");
    assert!(has_edge(&svc, &key_of(&[]), "g1f3"));
    // A prepared line sent with a decision that will not declare it (the
    // position is unnamed): the writer re-checks and clicks nothing.
    let ucis = vec!["e2e4".to_string()];
    let then = PeopleInput::DeclareLine { now: NOW, approver: "boss".into(), position: String::new(), line: "e2e4".into(), clear: false };
    let input = PeopleInput::WithLine { line: Box::new(PreparedLine::prepare(&ucis).unwrap()), then: Box::new(then) };
    let ack = svc.submit_wait(PipelineInput::People(Box::new(input))).unwrap();
    assert!(matches!(&ack.output, PipelineOutput::People(o) if o.status == "unnamed"));
    assert!(id_of(&svc, &key_of(&["e2e4"])).is_none());
}
