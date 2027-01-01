//! The House worker mode (jean_heibig, 8-Dec-2026): a machine set to House
//! takes the server's own tasks (AUTO/FILL) first, in their usual order, and
//! only when none of those is serveable the normal queue exactly as a
//! `Server` machine sees it.  It never idles while other work exists.

mod common;
use av2_model::Status;
use av2_queue::*;
use common::*;

fn set_mode(h: &mut H, account: &str, machine: &str, mode: WorkerMode, campaign: Option<i64>) {
    let serving = Serving { mode, campaign, serve_for: None };
    h.apply(Input::SetServing { now: h.now, account: account.into(), machine: machine.into(), serving });
}

fn drain_as(h: &mut H, account: &str, machine: &str, n: usize) -> Vec<u64> {
    let mut out = Vec::new();
    for _ in 0..n {
        match h.lease(account, machine) {
            Some(id) => {
                h.complete(id);
                h.advance(1);
                out.push(id);
            }
            None => break,
        }
    }
    out
}

fn peek(h: &mut H, account: &str, machine: &str) -> Option<u64> {
    let r = h.lease_req(account, machine);
    h.q.peek_lease(&r, &h.env)
}

#[test]
fn house_takes_the_servers_tasks_before_any_request() {
    let mut h = H::new();
    let stranger = h.user("stranger", B128);
    let own = h.user("me", B128);
    let auto_low = h.auto(B128);
    let auto_high = h.auto(B128);
    let fill = h.row(B128, |t| t.source = Source::Fill);
    let (pl, ph) = (h.t(auto_low).pos, h.t(auto_high).pos);
    h.env.priority.insert(pl, -5.0);
    h.env.priority.insert(ph, 40.0);
    set_mode(&mut h, "me", "house#3", WorkerMode::House, None);
    // The machine's other slots share the row; the account's other machines do not.
    assert_eq!(peek(&mut h, "me", "home"), Some(own), "an Account machine still serves its own request first");
    assert_eq!(peek(&mut h, "me", "house#0"), Some(fill));
    // AUTO/FILL in their usual relative order (FILL, then AUTO by priority),
    // then the requests in queue order (no preference for its own).
    assert_eq!(drain_as(&mut h, "me", "house#0", 6), vec![fill, auto_high, auto_low, stranger, own]);
}

#[test]
fn house_falls_back_to_the_server_order_when_no_server_task_is_pending() {
    let mut h = H::new();
    let stranger = h.user("stranger", B128);
    let own = h.user("me", B128);
    // A leased AUTO row is not pending; an AUTO row on a closed position is
    // not serveable: neither holds the House machine back.
    let leased = h.row(B128, |t| {
        t.state = TState::Leased;
        t.machine = "x".into();
        t.leased_at = Some(T0);
        t.heartbeat_at = Some(T0);
        t.token = "t".into();
        t.attempts = 1;
    });
    let closed = h.auto(B128);
    let pc = h.t(closed).pos;
    h.env.close(pc, Status::Draw);
    set_mode(&mut h, "me", "house", WorkerMode::House, None);
    set_mode(&mut h, "me", "srv", WorkerMode::Server, None);
    // The House machine gets exactly what the Server machine would get: the
    // older request, not its own (an Account machine would take its own).
    assert_eq!(peek(&mut h, "me", "srv"), Some(stranger));
    assert_eq!(peek(&mut h, "me", "house"), Some(stranger));
    assert_eq!(peek(&mut h, "me", "home"), Some(own));
    assert_eq!(drain_as(&mut h, "me", "house", 4), vec![stranger, own]);
    assert_eq!(h.t(leased).state, TState::Leased);
    assert_ne!(h.t(closed).state, TState::Leased);
}

#[test]
fn house_respects_the_row_filter_and_the_lease_gates() {
    // A house account (`config.house_accounts`) in House mode still never
    // takes a foreign request (Q-2.15): with no AUTO/FILL left it idles on
    // them, as the house account always did.
    let mut h = H::new();
    let foreign = h.user("someone", B128);
    let auto = h.auto(B128);
    set_mode(&mut h, "codex_local_worker", "hm", WorkerMode::House, None);
    assert_eq!(h.lease("codex_local_worker", "hm"), Some(auto));
    h.complete(auto);
    let own = h.user("codex_local_worker", B128);
    assert_eq!(h.lease("codex_local_worker", "hm"), Some(own));
    h.complete(own);
    assert_eq!(h.lease("codex_local_worker", "hm"), None);
    assert_eq!(h.t(foreign).state, TState::Pending);

    // The worker's budget cap skips a big AUTO row and the House machine
    // serves the request instead of sitting idle.
    let mut h = H::new();
    let big = h.auto(B10);
    let req = h.user("stranger", B128);
    set_mode(&mut h, "me", "hm", WorkerMode::House, None);
    assert_eq!(h.lease_with("me", "hm", |r| r.max_budget = Some(B512)), Some(req));
    h.complete(req);
    assert_eq!(h.lease("me", "hm"), Some(big));
}

#[test]
fn house_keeps_the_campaign_band_among_the_servers_tasks() {
    let mut h = H::new();
    let req = h.user("stranger", B128);
    let camp = h.auto(B128);
    let pc = h.t(camp).pos;
    h.env.info(pc).campaign = 7;
    h.env.priority.insert(pc, -73.0);
    let high = h.auto(B128);
    let ph = h.t(high).pos;
    h.env.priority.insert(ph, 50.0);
    set_mode(&mut h, "me", "hc", WorkerMode::House, Some(7));
    assert_eq!(drain_as(&mut h, "me", "hc", 4), vec![camp, high, req]);
}

/// jean_heibig, 1-Jan-2027: "house" among the accounts to share with is the
/// server's own work.
#[test]
fn house_in_the_share_list() {
    let order = |order: ServeOrder, mine_before_shared: bool, names: &str, mode: WorkerMode| {
        let mut h = H::new();
        let ids = [
            ("stranger", h.user("stranger", B128)),
            ("friend", h.user("friend", B128)),
            ("own", h.user("me", B128)),
            ("auto", h.auto(B128)),
            ("fill", h.row(B128, |t| t.source = Source::Fill)),
        ];
        let pref = Pref { serve_order: order, mine_before_shared, serve_for: parse_serve_for(names), ..Default::default() };
        h.q.import_pref("me", pref);
        set_mode(&mut h, "me", "pc", mode, None);
        let got = drain_as(&mut h, "me", "pc#0", 6);
        got.iter().map(|id| ids.iter().find(|x| x.1 == *id).unwrap().0).collect::<Vec<_>>().join(" ")
    };
    use ServeOrder::{Others, Own, Queue};
    let account = WorkerMode::Account;
    assert_eq!(order(Own, true, "", account), "own stranger friend fill auto");
    assert_eq!(order(Own, true, "house", account), "own fill auto stranger friend");
    assert_eq!(order(Own, true, "friend, House", account), "own friend fill auto stranger");
    assert_eq!(order(Own, false, "house", account), "own fill auto stranger friend");
    assert_eq!(order(Others, false, "house", account), "fill auto stranger friend own");
    // Queue order has no share list, and a machine with a mode of its own
    // goes by that.
    assert_eq!(order(Queue, false, "house", account), "stranger friend own fill auto");
    assert_eq!(order(Own, true, "house", WorkerMode::Server), "stranger friend own fill auto");
    assert_eq!(order(Own, true, "friend", WorkerMode::House), "fill auto stranger friend own");
    // Mine only: the House too, and nothing of the others.
    assert_eq!(order(Own, true, "", WorkerMode::Personal), "own");
    assert_eq!(order(Own, true, "house", WorkerMode::Personal), "own fill auto");
}

#[test]
fn house_mode_words_and_serde() {
    for m in [WorkerMode::Account, WorkerMode::Server, WorkerMode::Personal, WorkerMode::House] {
        assert_eq!(WorkerMode::from_form(m.as_form()), m);
    }
    assert_eq!(WorkerMode::from_form("house"), WorkerMode::House);
    assert_eq!(WorkerMode::from_form("HOUSE"), WorkerMode::Account, "unknown words follow the account, as in v1");
    let s = Serving { mode: WorkerMode::House, campaign: None, serve_for: None };
    let json = serde_json::to_string(&s).unwrap();
    assert_eq!(json, r#"{"mode":"house","campaign":null}"#);
    assert_eq!(serde_json::from_str::<Serving>(&json).unwrap(), s);
    // Old rows still read.
    let old: Serving = serde_json::from_str(r#"{"mode":"server","campaign":2}"#).unwrap();
    assert_eq!(old.mode, WorkerMode::Server);
}

#[test]
fn house_serving_survives_import_snapshot_and_replay() {
    let mut q = QueueState::new(QueueConfig::default());
    q.import_serving("alice", "box", Serving { mode: WorkerMode::House, campaign: Some(4), serve_for: None });
    let back = QueueState::restore(&q.snapshot()).unwrap();
    assert_eq!(back.digest(), q.digest());
    let got: Vec<_> = back.servings().map(|(k, s)| (k.clone(), s.clone())).collect();
    assert_eq!(
        got,
        vec![(("alice".to_string(), "box".to_string()), Serving { mode: WorkerMode::House, campaign: Some(4), serve_for: None })]
    );

    // Through the writer: H::apply checks the deltas and the fact round trip.
    let mut h = H::new();
    set_mode(&mut h, "alice", "box", WorkerMode::House, None);
    let back = QueueState::restore(&h.q.snapshot()).unwrap();
    assert_eq!(back.servings().next().map(|(_, s)| s.mode), Some(WorkerMode::House));
}
