//! REV-2.1 through the production lander: `Lander::with_people` answers
//! trust from the writer's people tables, read at every preparation.
//!
//! The search is v1's `test_closure_trust.py` cooperative mate from the
//! start position (`g1f3 a7a6 f3g5 a6a5 g5f7`: a mate only if Black helps),
//! submitted through the queue and prepared with the real prover and the D1
//! budget, which cannot prove it.  A trusted account closes on it (MATE_PV,
//! engine proof); an untrusted one leaves a pending claim and closes
//! nothing.  Trust is granted or removed AFTER the lander was built, so the
//! test also shows the lander sees changes without being rebuilt.

use av2_facts::meta::MetaOp;
use av2_model::{GraphRead, PosId, Status};
use av2_queue::{Input, LeaseOut, LeaseReq, Output, QueueConfig, QueueState, RequestReq, SubmitOut, SubmitReq};
use av2_server::landing::{Door, Lander};
use av2_server::pipeline::{PipelineInput, PipelineOutput, PipelineRules};
use av2_server::restart::{RestartState, key_lookup};
use av2_server::{Service, ServiceConfig};
use av2_store::{Config, Store};

type Svc = Service<PipelineInput, PipelineOutput>;

const LINE: &str = r#"[{"move":"g1f3","eval_cp":9995,"mate":3,"pv":["g1f3","a7a6","f3g5","a6a5","g5f7"]}]"#;

fn cfg() -> Config {
    Config { durable: false, background_checkpoint: false, prealloc: false, initial_positions: 4096, shard_bits: 2, ..Config::default() }
}

fn queue(svc: &Svc, input: Input) -> Output {
    match svc.submit_wait(PipelineInput::Queue(Box::new(input))).unwrap().output {
        PipelineOutput::Queue(o) => o,
        other => panic!("{other:?}"),
    }
}

fn people(svc: &Svc, op: MetaOp) {
    let i = PipelineInput::People(Box::new(av2_server::people::PeopleInput::Meta { now: 1, op }));
    svc.submit_wait(i).unwrap();
}

fn lookup(svc: &Svc, fen: &str) -> Option<PosId> {
    let key = av2_expand::NewPosition::from_fen(fen).unwrap().key;
    svc.reader().read(|g| g.lookup(&key.fingerprint()))
}

struct Outcome {
    root: Status,
    child: Status,
    open_claims_on_child: usize,
    trusted_in_log: bool,
    /// The budgets of the PENDING `trusted_only` rows on the root (the
    /// trusted re-search of the claim), as the log rebuilds the queue.
    re_search: Vec<u64>,
    /// The budget of the task that delivered the line.
    delivered_budget: u64,
}

/// `ops` are applied to the people tables after the lander is built and
/// before the search lands; `alice` submits it.
fn land_cooperative(ops: Vec<MetaOp>) -> Outcome {
    let d = tempfile::tempdir().unwrap();
    let store = Store::create(d.path(), cfg()).unwrap();
    let rules = PipelineRules::with_defaults(PosId(0));
    let shared = rules.people.clone();
    let svc = Service::start(store, rules, ServiceConfig::default()).unwrap();
    // Built before any trust change: it must see the changes anyway.
    let lander = Lander::new(svc.reader()).with_people(shared);
    for op in ops {
        people(&svc, op);
    }
    let start = av2_chess::start_fen();
    let new = av2_expand::NewPosition::from_fen(&start).unwrap();
    svc.submit_wait(PipelineInput::Door(Box::new(Door::Create { now: 1_000, new, campaign: None, moves: Vec::new() }))).unwrap();
    let root = lookup(&svc, &start).unwrap();
    let r = queue(&svc, Input::Request(RequestReq { now: 2_000, account: "alice".into(), pos: root.0, ..Default::default() }));
    assert!(matches!(r, Output::Request(_)), "{r:?}");
    let lease = LeaseReq {
        now: 3_000,
        account: "alice".into(),
        machine: "box".into(),
        build: av2_queue::consts::LEASE_TOKEN_BUILD,
        token: "tok".into(),
        ..Default::default()
    };
    let Output::Lease(LeaseOut::Task { grant }) = queue(&svc, Input::Lease(lease)) else { panic!("no lease") };
    let sub = SubmitReq {
        now: 4_000,
        account: "alice".into(),
        machine: "box".into(),
        task: grant.id,
        token: "tok".into(),
        nodes: grant.budget,
        elapsed: 3.0,
        lines: LINE.into(),
        ..Default::default()
    };
    let Output::Submit(SubmitOut::Accepted { claim }) = queue(&svc, Input::Submit(sub)) else { panic!("submit refused") };
    lander.land_or_fail(&svc, &claim, 5_000).expect("lands");
    let child = lookup(&svc, &av2_chess::apply_move(&start, "g1f3").unwrap()).expect("the child exists");
    let (root_status, child_status) = svc.reader().read(|g| (g.core(root).status(), g.core(child).status()));
    drop(svc.shutdown());
    // What the log says: the claim book and the landing's trust flag.
    let store = Store::open(d.path(), cfg()).unwrap();
    let reader = store.reader();
    let lk = key_lookup(&reader);
    let st = RestartState::load(d.path(), || QueueState::new(QueueConfig::default()), &lk).unwrap();
    let mut trusted_in_log = false;
    av2_server::recovery::for_each_fact_frame(d.path(), 0, |_, facts| {
        for f in facts {
            if let av2_facts::Fact::Opaque(o) = f
                && o.kind == "SEARCH_LANDED"
            {
                let v: serde_json::Value = serde_json::from_str(&o.data.0).unwrap();
                trusted_in_log = v["trusted"].as_bool().unwrap();
            }
        }
    })
    .unwrap();
    let re_search: Vec<u64> = st
        .queue
        .as_ref()
        .expect("the queue as the log rebuilds it")
        .live_tasks_of(root.0)
        .into_iter()
        .filter(|t| t.trusted_only && t.state == av2_queue::TState::Pending)
        .map(|t| t.budget)
        .collect();
    Outcome {
        root: root_status,
        child: child_status,
        open_claims_on_child: st.claim_book.open_on(child).len(),
        trusted_in_log,
        re_search,
        delivered_budget: grant.budget,
    }
}

fn add(u: &str) -> MetaOp {
    MetaOp::TrustAdd { username: u.into(), note: String::new() }
}

#[test]
fn a_trusted_account_closes_on_an_unproven_mate_line() {
    let o = land_cooperative(vec![add("alice")]);
    assert!(o.trusted_in_log, "prepared as trusted");
    assert_eq!(o.child, Status::WhiteWin, "the child closes on the line");
    assert_eq!(o.root, Status::WhiteWin, "and the climb closes the root");
    assert_eq!(o.open_claims_on_child, 0);
    assert!(o.re_search.is_empty(), "no claim, no re-search");
}

#[test]
fn an_untrusted_account_leaves_a_pending_claim() {
    // bob is trusted, alice (the submitter) is not.
    let o = land_cooperative(vec![add("bob")]);
    assert!(!o.trusted_in_log);
    assert_eq!((o.root, o.child), (Status::Unknown, Status::Unknown), "nothing closes");
    assert_eq!(o.open_claims_on_child, 1, "a pending claim on the child");
    // Eclipsia, 7-Dec-2026: the searched position is back in the queue for
    // a trusted worker only, with the delivering task's budget.
    assert_eq!(o.re_search, vec![o.delivered_budget], "the trusted re-search of the root");
}

#[test]
fn a_removed_account_is_untrusted_at_the_next_landing() {
    let o = land_cooperative(vec![add("alice"), MetaOp::TrustRemove { username: "alice".into() }]);
    assert!(!o.trusted_in_log);
    assert_eq!(o.child, Status::Unknown);
    assert_eq!(o.open_claims_on_child, 1);
}

#[test]
fn with_the_gate_off_everyone_is_trusted() {
    let o = land_cooperative(vec![MetaOp::TrustGate { enabled: false }]);
    assert!(o.trusted_in_log);
    assert_eq!(o.child, Status::WhiteWin);
}
