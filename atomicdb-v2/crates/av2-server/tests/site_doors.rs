//! The website's request doors (`api/site.rs`), ported from v1's view tests:
//! `test_public_fen.py`, `test_opening_lookup.py`, `test_explorer_header.py`
//! (the position box), `test_depth_slider.py`, `test_then_verify.py`,
//! `test_frontier.py` (`request/`), `test_explorer_proof_ui.py`
//! (`request-unexplored/`), `test_multi_request.py` (`request-moves/`),
//! `test_pv_verify.py`, `test_explorer_openings.py`, `test_repetition_ui.py`
//! (`goto/`), `test_backed_source.py`, `test_explorer_queue_and_jump.py`
//! (the jumps).  A real store and writer; the handlers are driven without a
//! socket.

#![cfg(feature = "api")]

use av2_queue::line_sweep::Goal;
use av2_server::api::http::{Req, Resp};
use av2_server::api::{self, ApiState, django};
use av2_server::pipeline::PipelineRules;
use av2_server::{Service, ServiceConfig};
use std::sync::Arc;

const CSRF: &str = "abcdefghijklmnopqrstuvwxyzABCDEF";
const START: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";

struct Sessions;
impl django::Sessions for Sessions {
    fn user(&self, key: &str) -> Option<django::Account> {
        match key {
            "ana-session" => Some(django::Account { id: 1, username: "ana".into(), is_staff: false }),
            "boss-session" => Some(django::Account { id: 2, username: "boss".into(), is_staff: true }),
            _ => None,
        }
    }
}

struct T {
    st: ApiState,
    _dir: tempfile::TempDir,
}

fn server() -> T {
    let dir = tempfile::tempdir().unwrap();
    let store = av2_store::Store::create(
        &dir.path().join("db"),
        av2_store::Config { seg_bytes: 1 << 20, prealloc: false, initial_positions: 4096, shard_bits: 4, ..av2_store::Config::default() },
    )
    .unwrap();
    let mut rules = PipelineRules::with_defaults(av2_model::PosId(0));
    rules.connections = Some(av2_server::connections::Connections::open(&dir.path().join("connections.json"), 0));
    let (queue, stale) = api::install_publisher(&mut rules);
    let svc: Arc<api::Svc> =
        Service::start(store, rules, ServiceConfig { max_batch: 64, metrics_addr: None, ..ServiceConfig::default() }).unwrap();
    api::start_flusher(svc.clone(), stale);
    let mut st = ApiState::new(svc, queue);
    st.sessions = Arc::new(Sessions);
    st.origin = "https://atomicdb.test".into();
    st.secret = "test-secret".into();
    T { st, _dir: dir }
}

/// "Prove the next one" (Max, 30-Dec-2026): only for somebody signed in, on a
/// page of the site, and `{}` when nothing waits.
#[test]
fn the_next_win_to_prove() {
    let mut t = server();
    let ask = |t: &T, session| {
        let r = t.send(&post("/atomicdb/api/prove-next", &[], session));
        (r.status, String::from_utf8(r.body).unwrap())
    };
    assert_eq!(ask(&t, Some("ana-session")).0, 404);
    let dir = t._dir.path().join("wins");
    let wins = Arc::new(api::wins::Wins::open(&dir, (60, 20)).unwrap());
    t.st.wins = Some(wins.clone());
    assert_eq!(ask(&t, None).0, 403);
    assert_eq!(ask(&t, Some("ana-session")), (200, "{}".into()));
    t.start();
    std::fs::write(dir.join("list.txt"), format!("{} w-own\n", T::key_of(START))).unwrap();
    assert!(wins.step(&t.st.reader).unwrap());
    let (status, said) = ask(&t, Some("ana-session"));
    assert!(status == 200 && said.contains(&T::key_of(START)) && said.contains("\"white\""), "{said}");
    assert_eq!(wins.place().given, 1);
    // The same one again when the answer got lost, the next one when the
    // browser is done with it.
    assert_eq!(ask(&t, Some("ana-session")).1, said);
    let done = t.send(&post("/atomicdb/api/prove-next", &[("after", &T::key_of(START))], Some("ana-session")));
    assert_eq!((done.status, done.body), (200, b"{}".to_vec()));
    let mut elsewhere = post("/atomicdb/api/prove-next", &[], Some("ana-session"));
    elsewhere.headers.retain(|(k, _)| k != "x-csrftoken");
    assert_eq!(t.send(&elsewhere).status, 403);
}

fn urlencode(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut s = form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish().into_bytes()
}

fn cookies(session: Option<&str>) -> String {
    match session {
        Some(s) => format!("csrftoken={CSRF}; sessionid={s}"),
        None => format!("csrftoken={CSRF}"),
    }
}

/// A POST from a page of the site: the cookie's token in `X-CSRFToken`.
fn post(path: &str, form: &[(&str, &str)], session: Option<&str>) -> Req {
    Req {
        method: "POST".into(),
        path: path.into(),
        query: Vec::new(),
        headers: vec![
            ("content-type".into(), "application/x-www-form-urlencoded".into()),
            ("cookie".into(), cookies(session)),
            ("x-csrftoken".into(), CSRF.into()),
            ("referer".into(), "https://atomicdb.test/atomicdb/".into()),
            ("x-forwarded-for".into(), "203.0.113.9".into()),
        ],
        body: urlencode(form),
        remote: "127.0.0.1".into(),
    }
}

fn get(path: &str, query: &[(&str, &str)]) -> Req {
    Req {
        method: "GET".into(),
        path: path.into(),
        query: query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        headers: Vec::new(),
        body: Vec::new(),
        remote: "127.0.0.1".into(),
    }
}

impl T {
    fn send(&self, r: &Req) -> Resp {
        api::handle(&self.st, r).expect("a site door")
    }
    fn key_of(fen: &str) -> String {
        av2_chess::key_of(fen).to_hex()
    }
    /// The live tasks of a position as the queue copy shows them, once the
    /// copy has caught up (it is published at most every second).
    fn live_tasks(&self, key: &str) -> Vec<av2_queue::Task> {
        let k = av2_model::Key::from_hex(key).unwrap();
        let id = self.st.reader.read(|g| av2_model::GraphRead::lookup(g, &k.fingerprint())).unwrap();
        for _ in 0..40 {
            let tasks: Vec<av2_queue::Task> = self.st.queue.read().unwrap().state.live_tasks_of(id.0).into_iter().cloned().collect();
            if !tasks.is_empty() {
                return tasks;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        Vec::new()
    }
    /// How many live tasks the queue copy shows now, without waiting.
    fn queued_now(&self, key: &str) -> usize {
        let k = av2_model::Key::from_hex(key).unwrap();
        let id = self.st.reader.read(|g| av2_model::GraphRead::lookup(g, &k.fingerprint())).unwrap();
        self.st.queue.read().unwrap().state.live_tasks_of(id.0).len()
    }
    fn id_of(&self, key: &str) -> av2_model::PosId {
        let k = av2_model::Key::from_hex(key).unwrap();
        self.st.reader.read(|g| av2_model::GraphRead::lookup(g, &k.fingerprint())).unwrap()
    }
    fn exists(&self, key: &str) -> bool {
        let k = av2_model::Key::from_hex(key).unwrap();
        self.st.reader.read(|g| av2_model::GraphRead::lookup(g, &k.fingerprint()).is_some())
    }
    fn edge(&self, key: &str, uci: &str) -> Option<String> {
        let k = av2_model::Key::from_hex(key).unwrap();
        self.st.reader.read(|g| {
            let id = av2_model::GraphRead::lookup(g, &k.fingerprint())?;
            let mut es = Vec::new();
            av2_model::GraphRead::children(g, id, &mut es);
            let e = es.into_iter().find(|e| e.mv.to_uci() == uci)?;
            Some(av2_model::Key::of_canonical_fen(&av2_model::GraphRead::fen(g, e.child)?).to_hex())
        })
    }
    /// One search of 128M nodes lands on a position, with a single line.
    fn land(&self, key: &str, mv: &str, eval: i64) {
        self.land_nodes(key, mv, eval, 128_000_000);
    }
    fn land_nodes(&self, key: &str, mv: &str, eval: i64, nodes: u64) {
        self.land_pv(key, &[mv], eval, nodes);
    }
    fn land_pv(&self, key: &str, pv: &[&str], eval: i64, nodes: u64) {
        let k = av2_model::Key::from_hex(key).unwrap();
        let input = self.st.reader.read(|g| {
            let id = av2_model::GraphRead::lookup(g, &k.fingerprint()).unwrap();
            let search = av2_landing::Search {
                lines: vec![serde_json::json!({"move": pv[0], "eval_cp": eval, "pv": pv})],
                nodes,
                elapsed: 1.0,
                ..Default::default()
            };
            let ctx = av2_landing::PrepareCtx {
                tables: None,
                trusted: false,
                submitter_trusted_beyond_tables: false,
                budget: av2_landing::ProofBudget::Recorded(Default::default()),
                recorded_tb: None,
                now: 3_000_000,
            };
            av2_landing::prepare(g, id, &search, &Default::default(), &ctx).unwrap()
        });
        self.st.write(av2_server::pipeline::PipelineInput::Search(Box::new(input))).map_err(|_| "busy").unwrap();
    }
    /// A worker takes the next search of the queue and brings it back, as
    /// `api/lease` and `api/submit` do.  Returns its position and budget.
    fn work(&self, mv: &str) -> (u64, u64) {
        self.work_by(|_| (vec![mv.to_string()], 20))
    }
    /// The same, with the line and the eval that `answer` gives for the
    /// position's FEN.
    fn work_by(&self, answer: impl Fn(&str) -> (Vec<String>, i64)) -> (u64, u64) {
        use av2_queue::{Input, LeaseOut, LeaseReq, Output, SubmitOut, SubmitReq};
        use av2_server::pipeline::{PipelineInput, PipelineOutput};
        let queue = |i: Input| match self.st.write(PipelineInput::Queue(Box::new(i))).map_err(|_| "busy").unwrap().output {
            PipelineOutput::Queue(o) => o,
            other => panic!("{other:?}"),
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        let (account, machine, token) = ("worker".to_string(), "box".to_string(), "tok".to_string());
        let build = av2_queue::consts::LEASE_TOKEN_BUILD;
        let lease = LeaseReq { now, account: account.clone(), machine: machine.clone(), build, token: token.clone(), ..Default::default() };
        let Output::Lease(LeaseOut::Task { grant }) = queue(Input::Lease(lease)) else { panic!("no lease") };
        let fen = self.st.reader.read(|g| av2_model::GraphRead::fen(g, av2_model::PosId(grant.pos))).unwrap();
        let (pv, eval) = answer(&fen);
        let raw = format!(
            "info depth 30 seldepth 40 multipv 1 score cp {eval} nodes {} nps 6000000 time 21000 pv {}",
            grant.budget,
            pv.join(" ")
        );
        let lines = serde_json::json!([{"move": pv[0], "eval_cp": eval, "mate": null, "pv": pv, "raw": raw}]).to_string();
        let submit =
            SubmitReq { now, account, machine, task: grant.id, token, nodes: grant.budget, elapsed: 7.5, lines, ..Default::default() };
        let Output::Submit(SubmitOut::Accepted { claim }) = queue(Input::Submit(submit)) else { panic!("refused") };
        av2_server::landing::Lander::new(self.st.svc.reader()).land_or_fail(&self.st.svc, &claim, now).expect("lands");
        (grant.pos, grant.budget)
    }
    /// Seed the start position through the position box.
    fn start(&self) -> String {
        let r = self.send(&post("/atomicdb/fen/", &[("fen", START)], None));
        assert_eq!(r.status, 302);
        T::key_of(START)
    }
    /// Follow `ucis` from the start position with `goto/`, carrying the route.
    fn walk(&self, ucis: &[&str]) -> String {
        let mut key = self.start();
        let mut played: Vec<&str> = Vec::new();
        for uci in ucis {
            let q = played.join(",");
            let r = self.send(&get(&format!("/atomicdb/goto/{key}/{uci}/"), &[("play", q.as_str())]));
            assert_eq!(r.status, 302, "{}", text(&r));
            played.push(uci);
            key = self.edge(&key, uci).expect("the edge goto made");
        }
        key
    }
}

fn text(r: &Resp) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

fn location(r: &Resp) -> String {
    r.headers.iter().find(|(k, _)| k == "Location").map(|(_, v)| v.clone()).unwrap_or_default()
}

fn header<'a>(r: &'a Resp, name: &str) -> Option<&'a str> {
    r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

fn body(r: &Resp) -> serde_json::Value {
    serde_json::from_slice(&r.body).unwrap_or_else(|e| panic!("{e}: {}", text(r)))
}

// ------------------------------------------------------------ CSRF, methods

/// None of these views is `csrf_exempt` (v1's docstrings): a POST without
/// the page's token is Django's 403 before the view runs; a GET of a POST
/// door is the view's own 405.
#[test]
fn csrf_and_methods() {
    let t = server();
    let key = t.start();
    for door in ["request", "request-unexplored", "request-moves", "pv-verify"] {
        let path = format!("/atomicdb/{door}/{key}/");
        let mut r = post(&path, &[], Some("ana-session"));
        r.headers.retain(|(k, _)| k != "x-csrftoken");
        let a = t.send(&r);
        assert_eq!(a.status, 403, "{door}");
        assert!(a.content_type.starts_with("text/html"));
        // A token from another site's cookie does not pass either.
        let mut r = post(&path, &[], None);
        r.headers.retain(|(k, _)| k != "referer");
        r.headers.push(("origin".into(), "https://evil.example".into()));
        assert_eq!(t.send(&r).status, 403, "{door}: cross-site");
        let a = t.send(&get(&path, &[]));
        assert_eq!((a.status, text(&a)), (405, r#"{"error": "POST only"}"#.to_string()), "{door}");
    }
    // The position box and goto are not exempt either.
    let mut r = post("/atomicdb/fen/", &[("fen", START)], None);
    r.headers.retain(|(k, _)| k != "x-csrftoken");
    assert_eq!(t.send(&r).status, 403);
    // A masked token (what a page's {% csrf_token %} carries) passes.
    let mask = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef";
    let chars = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let pos = |c: u8| chars.iter().position(|&x| x == c).unwrap();
    let cipher: String = CSRF.bytes().zip(mask.bytes()).map(|(s, m)| chars[(pos(s) + pos(m)) % 62] as char).collect();
    let mut r = post("/atomicdb/fen/", &[("fen", START), ("csrfmiddlewaretoken", &format!("{mask}{cipher}"))], None);
    r.headers.retain(|(k, _)| k != "x-csrftoken");
    assert_eq!(t.send(&r).status, 302);
    // Paths that are not doors are not answered here.
    assert!(api::handle(&t.st, &get("/atomicdb/explore/abc/", &[])).is_none());
    assert!(api::handle(&t.st, &get("/atomicdb/request/", &[])).is_none());
}

/// "Search here": a signed-in browser takes the search of the page it shows
/// and brings it back through the workers' doors, with the site's session.
#[test]
fn a_browser_searches_its_position() {
    let t = server();
    let (start, key) = (t.start(), t.walk(&["g1f3"]));
    let boss = Some("boss-session");
    for k in [&start, &key] {
        let asked = body(&t.send(&post(&format!("/atomicdb/request/{k}/"), &[], Some("ana-session"))));
        assert_eq!(asked["status"].as_str(), Some("queued"), "{asked}");
    }
    let lease = |k: &str| {
        let f = [("machine", "browser-1f2e"), ("worker_build", "2026123199"), ("lease_session", "s"), ("only", k)];
        post("/atomicdb/api/lease", &f, boss)
    };
    // Not from another site, not with a GET, not without a session.
    let mut r = lease(&key);
    r.headers.retain(|(k, _)| k != "x-csrftoken");
    assert_eq!(t.send(&r).status, 403);
    let mut r = lease(&key);
    r.method = "GET".into();
    assert_eq!(t.send(&r).status, 403);
    let mut r = lease(&key);
    r.headers.iter_mut().filter(|(k, _)| k == "cookie").for_each(|(_, v)| *v = cookies(None));
    assert_eq!((t.send(&r).status, body(&t.send(&r))["error"].as_str()), (403, Some("bad credentials")));
    assert_eq!(t.send(&lease("abc")).status, 404);
    // The one it asked for, though the other one waits longer.
    let task = body(&t.send(&lease(&key)))["tasks"][0].clone();
    assert_eq!(T::key_of(task["fen"].as_str().unwrap()), key, "{task}");
    let (id, token) = (task["id"].to_string(), task["lease_token"].as_str().unwrap());
    let base = [("machine", "browser-1f2e"), ("task_id", id.as_str()), ("lease_token", token)];
    let beat = body(&t.send(&post("/atomicdb/api/heartbeat", &[&base[..], &[("nps", "2500000")]].concat(), boss)));
    assert_eq!((beat["ok"].as_bool(), beat["current_task_id"].to_string()), (Some(true), id.clone()));
    let lines = r#"[{"move": "f7f6", "eval_cp": 300, "mate": null, "pv": ["f7f6"], "raw": "info depth 20"}]"#;
    let done = [&base[..], &[("lines", lines), ("nodes", "8000000"), ("elapsed", "3.2")]].concat();
    let a = body(&t.send(&post("/atomicdb/api/submit", &done, boss)));
    assert_eq!(a["summary"]["queued"].as_bool(), Some(true), "{a}");
    // Nothing waits there now; the other search is still for the workers.
    let mut again = lease(&key);
    again.body = urlencode(&[("machine", "browser-9a"), ("worker_build", "2026123199"), ("lease_session", "t"), ("only", &key)]);
    assert_eq!(body(&t.send(&again))["tasks"], serde_json::json!([]));
}

// ------------------------------------------------------------ fen/

/// `test_public_fen.py`, `test_opening_lookup.py`, `test_explorer_header.py`:
/// the box takes a FEN, a PGN or a name; refusals say which.
#[test]
fn the_position_box() {
    let t = server();
    // GET goes home; an empty box goes to the start position.
    assert_eq!(location(&t.send(&get("/atomicdb/fen/", &[]))), "/atomicdb/");
    let start = T::key_of(START);
    assert_eq!(location(&t.send(&post("/atomicdb/fen/", &[("fen", "  ")], None))), format!("/atomicdb/explore/{start}/"));
    // A FEN without counters, underscores for spaces: seeded, then the explorer.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR_w_KQkq_-")], None));
    assert_eq!((r.status, location(&r)), (302, format!("/atomicdb/explore/{start}/")));
    assert!(t.exists(&start));
    // Two kings per side is not a position, and the page says why.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "rnbqqbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq -")], None));
    assert_eq!(r.status, 400);
    assert!(
        text(&r).contains("That FEN was not accepted:\n<strong>an atomic position needs exactly one king per side</strong>"),
        "{}",
        text(&r)
    );
    // A word that is no opening, no FEN and no PGN.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "Zzyzx Gambit")], None));
    assert_eq!(r.status, 400);
    assert!(text(&r).contains("No opening is called &quot;Zzyzx Gambit&quot; yet, and it is not a FEN or a PGN either."), "{}", text(&r));
    // A PGN lands on the end of its line, linked into the tree and opened
    // through it.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "1. e4 e5 2. Nf3")], None));
    let after =
        av2_chess::apply_move(&av2_chess::apply_move(&av2_chess::apply_move(START, "e2e4").unwrap(), "e7e5").unwrap(), "g1f3").unwrap();
    let k = T::key_of(&after);
    assert_eq!((r.status, location(&r)), (302, format!("/atomicdb/explore/{k}/?play=e2e4,e7e5,g1f3")));
    assert!(t.exists(&k));
    // An illegal SAN in the line names the move and the side.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "1. e4 e5 2. Ke3")], None));
    assert_eq!(r.status, 400);
    assert!(text(&r).contains("move 2 for White (&quot;Ke3&quot;) is not a legal atomic move at that point of the line"), "{}", text(&r));
    // A FEN header starts the line elsewhere.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", &format!("[FEN \"{START}\"]\n1. d4"))], None));
    let d4 = T::key_of(&av2_chess::apply_move(START, "d2d4").unwrap());
    assert_eq!(location(&r), format!("/atomicdb/explore/{d4}/"));
}

/// The fens of a line of UCI moves from the start position, start first.
fn replay(ucis: &[&str]) -> Vec<String> {
    let mut fens = vec![START.to_string()];
    for u in ucis {
        let next = av2_chess::apply_move(fens.last().unwrap(), u).unwrap();
        fens.push(next);
    }
    fens
}

/// A quiet 70-ply line (no capture, no position twice).
const LONG_SAN: &str = "c4 g6 d3 f5 e3 e6 Qh5 Nf6 Kd2 Ng8 Na3 Bb4+ Kc2 a5 e4 Ke7 e5 Nh6 Nb1 Qf8 Qd1 c6 Ne2 a4 Bd2 Ra5 Be3 Rd5 Bc1 Qg7 f4 Rb5 g4 Qg8 Ng3 Bd6 Be2 c5 Na3 Bc7 b4 g5 Kb2 Qg6 Re1 Kd8 Nh5 Ng8 d4 Qg7 Kc2 Nc6 h4 Na7 Bd3 h6 Qe2 Bb6 Qe4 Nc6 Kc3 Rh7 Rh1 Qf6 Qe2 Nge7 Bd2 Ke8 Bb1 Bc7";
const LONG_UCI: &str = "c2c4 g7g6 d2d3 f7f5 e2e3 e7e6 d1h5 g8f6 e1d2 f6g8 b1a3 f8b4 d2c2 a7a5 e3e4 e8e7 e4e5 g8h6 a3b1 d8f8 h5d1 c7c6 g1e2 a5a4 c1d2 a8a5 d2e3 a5d5 e3c1 f8g7 f2f4 d5b5 g2g4 g7g8 e2g3 b4d6 f1e2 c6c5 b1a3 d6c7 b2b4 g6g5 c2b2 g8g6 h1e1 e7d8 g3h5 h6g8 d3d4 g6g7 b2c2 b8c6 h2h4 c6a7 e2d3 h7h6 d1e2 c7b6 e2e4 a7c6 c2c3 h8h7 e1h1 g7f6 e4e2 g8e7 c1d2 d8e8 d3b1 b6c7";

/// math_god, 21-Dec-2026: a PGN whose last move the tree did not have yet
/// was seeded alone, with no parent, and its page said "move order unknown".
/// The box now makes the missing moves as `goto/` would, reusing a position
/// already seeded alone, and opens the end through the line.
#[test]
fn a_pgn_links_its_line() {
    let t = server();
    let start = t.start();
    let line = ["g1f3", "f7f6", "e2e3"];
    let fens = replay(&line);
    t.walk(&line[..2]);
    // The last position, seeded alone first (what the box used to do).
    let end = T::key_of(&fens[3]);
    assert_eq!(location(&t.send(&post("/atomicdb/fen/", &[("fen", &fens[3])], None))), format!("/atomicdb/explore/{end}/"));
    assert_eq!(t.edge(&T::key_of(&fens[2]), "e2e3"), None);
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "1. Nf3 f6 2. e3")], None));
    assert_eq!((r.status, location(&r)), (302, format!("/atomicdb/explore/{end}/?play=g1f3,f7f6,e2e3")));
    assert_eq!(t.edge(&T::key_of(&fens[2]), "e2e3"), Some(end.clone()), "the seeded position got its parent");
    // The route the box sends opens: every prefix is in the tree.
    let ok = t.st.reader.read(|g| api::site::validated_play_route(g, Some("g1f3,f7f6,e2e3"), &end));
    assert!(matches!(ok, Ok(Some(_))), "{ok:?}");
    // A line that comes back to a position writes nothing new and lands as
    // before, without a route.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "1. Nc3 Nc6 2. Nb1 Nb8")], None));
    assert_eq!(location(&r), format!("/atomicdb/explore/{start}/"));
    assert_eq!(t.edge(&start, "b1c3"), None);
}

/// The box adds at most 64 positions; a 70-ply line fits a link (150 plies
/// since rhaxier, 21-Dec-2026).
#[test]
fn a_long_pgn_in_the_box() {
    assert_eq!(av2_view::lineage::PLAY_ROUTE_MAX_PLIES, 150);
    assert!(api::site::PLAY_ROUTE_TOO_LONG.contains(&format!("at most {} plies", av2_view::lineage::PLAY_ROUTE_MAX_PLIES)));
    let t = server();
    t.start();
    let ucis: Vec<&str> = LONG_UCI.split(' ').collect();
    assert_eq!(ucis.len(), 70);
    let fens = replay(&ucis);
    let end = T::key_of(&fens[70]);
    // 70 new positions: more than the box adds, the end is seeded alone.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", LONG_SAN)], None));
    assert_eq!(location(&r), format!("/atomicdb/explore/{end}/"));
    assert!(t.exists(&end));
    assert_eq!(t.edge(&T::key_of(START), "c2c4"), None, "nothing linked");
    // With its first 10 moves in the tree, 60 are missing: linked, and opened
    // through the whole line.
    t.walk(&ucis[..10]);
    let r = t.send(&post("/atomicdb/fen/", &[("fen", LONG_SAN)], None));
    assert_eq!(location(&r), format!("/atomicdb/explore/{end}/?play={}", ucis.join(",")));
    assert_eq!(t.edge(&T::key_of(&fens[69]), ucis[69]), Some(end.clone()));
    let route = ucis.join(",");
    let ok = t.st.reader.read(|g| api::site::validated_play_route(g, Some(&route), &end));
    assert!(matches!(ok, Ok(Some(_))), "{ok:?}");
    // 151 plies is one too many for a link.
    let long: String = vec!["g1f3"; 151].join(",");
    let refused = t.st.reader.read(|g| api::site::validated_play_route(g, Some(&long), &end));
    assert!(matches!(&refused, Err(api::site::PlayRouteError::Refused(400, m)) if m == api::site::PLAY_ROUTE_TOO_LONG), "{refused:?}");
}

/// `test_opening_lookup.py`: a name the catalogue knows; several matches list them.
#[test]
fn opening_names_in_the_box() {
    let mut t = server();
    let e4 = av2_chess::apply_move(START, "e2e4").unwrap();
    let nf3 = av2_chess::apply_move(START, "g1f3").unwrap();
    let catalogue = format!(
        r#"{{"entries": [
            {{"position_key": "{}", "fen": "{e4}", "name": "King's Pawn Opening", "names": [], "aliases": ["Open Game"], "reference_line_uci": ["e2e4"], "reference_line_san": "1. e4", "ply": 1}},
            {{"position_key": "{}", "fen": "{nf3}", "name": "Zukertort Opening", "names": [], "aliases": [], "reference_line_uci": ["g1f3"], "reference_line_san": "1. Nf3", "ply": 1}}
        ]}}"#,
        T::key_of(&e4),
        T::key_of(&nf3)
    );
    t.st.opening_index = Some(Arc::new(api::site::OpeningIndex::parse(&catalogue).unwrap()));
    let cat = av2_view::openings::Catalog::parse(&catalogue).unwrap();
    t.st.openings = Some(Arc::new(api::openings::Openings::new(cat, None)));
    t.start();
    // One match: seeded and opened through its line (every prefix in the tree).
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "king's pawn")], None));
    assert_eq!((r.status, location(&r)), (302, format!("/atomicdb/explore/{}/?play=e2e4", T::key_of(&e4))));
    assert!(t.exists(&T::key_of(&e4)));
    // An alias matches too; an exact name beats the partial ones.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "open game")], None));
    assert_eq!(r.status, 302);
    // The top bar's list while typing: the openings of the tree only, with
    // their eval; nothing is seeded, and no text lists nothing.
    let list = |typed: &str| text(&t.send(&get("/atomicdb/fen/", &[("q", typed)])));
    let one = list("opening");
    assert!(one.contains("King's Pawn Opening") && one.contains("1. e4") && one.contains("?play=e2e4"), "{one}");
    assert!(one.contains("\"value\"") && !one.contains("Zukertort"), "{one}");
    assert!(list("Open Gmae").contains("King's Pawn Opening"), "a misspelt name");
    for nothing in ["", "banana split", START] {
        assert!(!list(nothing).contains("name"), "{nothing}");
    }
    assert!(!t.exists(&T::key_of(&nf3)));
    // Two matches: the list, with the lines.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "opening")], None));
    assert_eq!(r.status, 200);
    let html = text(&r);
    assert!(html.contains("Openings matching &ldquo;opening&rdquo;"), "{html}");
    let (a, b) = (html.find("King&#x27;s Pawn Opening").unwrap(), html.find("Zukertort Opening").unwrap());
    assert!(b < a, "shortest name first");
    assert!(html.contains("&middot; 1. Nf3"));
    // A bare position link where the line is not in the tree.
    assert!(html.contains(&format!("href=\"/atomicdb/explore/{}/\"", T::key_of(&nf3))), "{html}");
    // Same words in another order, without the punctuation: opened.
    for typed in ["opening kings pawn", "Pawn, King", "opengame"] {
        let r = t.send(&post("/atomicdb/fen/", &[("fen", typed)], None));
        assert_eq!((r.status, location(&r)), (302, format!("/atomicdb/explore/{}/?play=e2e4", T::key_of(&e4))), "{typed}");
    }
    // Misspelt: offered, not opened, even when there is only one.
    for typed in ["zukertrot", "zuckertort opning", "zukker tort"] {
        let r = t.send(&post("/atomicdb/fen/", &[("fen", typed)], None));
        let html = text(&r);
        assert!(r.status == 200 && html.contains("Did you mean:") && html.contains("Zukertort Opening"), "{typed}: {html}");
        assert!(!html.contains("Pawn Opening"), "{typed}: {html}");
    }
    // Too far from any name: the refusal as before.
    let r = t.send(&post("/atomicdb/fen/", &[("fen", "banana split")], None));
    assert!(r.status == 400 && text(&r).contains("No opening is called"), "{}", text(&r));
}

// ------------------------------------------------------------ request/

/// `test_depth_slider.py`, `test_then_verify.py`, `test_queue_fairness.py`:
/// the explorer's button.
#[test]
fn the_request_button() {
    let t = server();
    let start = t.start();
    let r = t.send(&post("/atomicdb/request/0000/", &[], None));
    assert_eq!((r.status, text(&r)), (404, r#"{"status": "unknown-position"}"#.to_string()));
    // A rung that is not on the ladder is refused whole.
    let r = t.send(&post(&format!("/atomicdb/request/{start}/"), &[("budget", "999")], None));
    assert_eq!((r.status, text(&r)), (400, r#"{"status": "bad-budget"}"#.to_string()));
    // The anonymous click: queued, its place, nothing of the API's fields.
    let r = t.send(&post(&format!("/atomicdb/request/{start}/"), &[("then_verify", "1")], None));
    assert_eq!((r.status, text(&r)), (200, r#"{"status": "queued", "ahead": 0, "then_verify": true}"#.to_string()));
    // The same address again while it waits.
    let r = t.send(&post(&format!("/atomicdb/request/{start}/"), &[], None));
    assert_eq!(text(&r), r#"{"status": "already-requested"}"#);
    // A signed-in visitor joins it (a chooser's budget is dropped for ana).
    let mut from_ana = post(&format!("/atomicdb/request/{start}/"), &[("budget", "2000000000")], Some("ana-session"));
    from_ana.headers.retain(|(k, _)| k != "x-forwarded-for");
    from_ana.headers.push(("x-forwarded-for".into(), "198.51.100.4".into()));
    let r = t.send(&from_ana);
    let v = body(&r);
    assert_eq!(v["status"], "already-queued", "{v}");
    // The last stop needs `confirm=1` from someone who may choose it.
    let e4 = t.walk(&["e2e4"]);
    let r = t.send(&post(&format!("/atomicdb/request/{e4}/"), &[("budget", "10000000000")], Some("boss-session")));
    assert_eq!((r.status, text(&r)), (400, r#"{"status": "confirm-10b"}"#.to_string()));
    // The page's `expect` holds a click back once a search reached it: none ran here.
    let r = t.send(&post(&format!("/atomicdb/request/{e4}/"), &[("expect", "128000000"), ("route", "e2e4")], Some("boss-session")));
    assert_eq!(body(&r)["status"], "queued");
    // The route the page sent is the request's line.
    let task = t.live_tasks(&e4)[0].clone();
    assert_eq!(task.route, "e2e4");
    assert_eq!(task.requested_by, "boss");
}

// ------------------------------------------------------------ request-unexplored/

/// `test_explorer_proof_ui.py` (`UnexploredButtonTests`).
#[test]
fn the_unexplored_button() {
    let t = server();
    t.walk(&["e2e4"]);
    let start = T::key_of(START);
    t.walk(&["d2d4"]);
    let r = t.send(&post("/atomicdb/request-unexplored/ffff/", &[], None));
    assert_eq!((r.status, text(&r)), (404, r#"{"status": "unknown-position"}"#.to_string()));
    let r = t.send(&post(&format!("/atomicdb/request-unexplored/{start}/"), &[("route", "")], Some("ana-session")));
    assert_eq!(text(&r), r#"{"status": "queued", "queued": 2, "candidates": 2, "moved_to_front": 0, "waiting": 0}"#);
    // Both children now wait under ana's name.
    let e4 = t.edge(&start, "e2e4").unwrap();
    assert_eq!(t.live_tasks(&e4)[0].requested_by, "ana");
    // `missing=1`: the replies that are not in the tree too, the limit
    // counting them (seaside_cliff, 26-Dec-2026); never for a visitor.
    let path = format!("/atomicdb/request-unexplored/{start}/");
    let counts = |r: &Resp| {
        let b = body(r);
        ["queued", "candidates", "moved_to_front", "waiting"].map(|k| b[k].as_i64().unwrap())
    };
    let r = t.send(&post(&path, &[("missing", "1")], None));
    assert_eq!(counts(&r), [0, 2, 0, 2], "{}", text(&r));
    assert!(t.edge(&start, "g1f3").is_none(), "a visitor adds nothing");
    let r = t.send(&post(&path, &[("missing", "1"), ("limit", "3")], Some("ana-session")));
    assert_eq!(counts(&r), [3, 20, 0, 2], "{}", text(&r));
    let r = t.send(&post(&path, &[("missing", "1")], Some("ana-session")));
    assert_eq!(counts(&r), [15, 20, 5, 0], "{}", text(&r));
    assert!(t.edge(&start, "g1f3").is_some());
    // Nothing left to queue: the click brings its own to the front, up to
    // the limit.
    let r = t.send(&post(&path, &[("missing", "1"), ("limit", "3")], Some("ana-session")));
    assert_eq!(counts(&r), [0, 20, 3, 17], "{}", text(&r));
    // The click left the address's receipt: its next click here is a repeat
    // only while a request of the position itself is live (none is).
    let r = t.send(&post(&format!("/atomicdb/request/{start}/"), &[], None));
    assert_eq!(body(&r)["status"], "queued");
}

/// "Analyzing beneath this position" (`api/frontier/`) counts the searches of
/// the replies, and the queue's lookups say the same as a walk over all of it.
#[test]
fn the_searches_beneath_a_position() {
    let t = server();
    t.walk(&["e2e4"]);
    t.walk(&["d2d4"]);
    let start = T::key_of(START);
    let beneath = |wanted: [i64; 5]| {
        let mut seen = [0; 5];
        for _ in 0..60 {
            let b = body(&t.send(&get(&format!("/atomicdb/api/frontier/{start}/"), &[])));
            seen = ["children_total", "children_solved", "running", "queued", "done"].map(|k| b[k].as_i64().unwrap());
            if seen == wanted {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(seen, wanted);
    };
    beneath([2, 0, 0, 0, 0]);
    let r = t.send(&post(&format!("/atomicdb/request-unexplored/{start}/"), &[("route", "")], Some("ana-session")));
    assert_eq!(body(&r)["queued"], 2);
    beneath([2, 0, 0, 2, 0]);
    t.work_by(|fen| (vec![if fen.contains("4P3") { "e7e5" } else { "d7d5" }.to_string()], 20));
    beneath([2, 0, 0, 1, 1]);
    let q = t.st.queue.read().unwrap();
    let ids = |v: Vec<&av2_queue::Task>| v.iter().map(|x| x.id).collect::<Vec<_>>();
    assert_eq!(ids(q.state.live_tasks().collect()), ids(q.state.tasks().filter(|x| x.state.charged()).collect()));
    for pos in q.state.tasks().map(|x| x.pos) {
        assert_eq!(ids(q.state.tasks_of(pos).collect()), ids(q.state.tasks().filter(|x| x.pos == pos).collect()));
    }
    assert_eq!(t.send(&get("/atomicdb/api/frontier/ffff/", &[])).status, 404);
}
// ------------------------------------------------------------ request-moves/

/// `test_multi_request.py`.
#[test]
fn the_multi_select() {
    let t = server();
    let start = t.start();
    let path = format!("/atomicdb/request-moves/{start}/");
    let r = t.send(&post(&path, &[("moves", "e2e4")], None));
    assert_eq!((r.status, text(&r)), (403, r#"{"status": "login-required"}"#.to_string()));
    let r = t.send(&post(&path, &[("moves", "zz,e9e9")], Some("ana-session")));
    assert_eq!((r.status, text(&r)), (400, r#"{"status": "no-moves", "ignored": ["zz", "e9e9"]}"#.to_string()));
    let r = t.send(&post(&path, &[("moves", "e2e4"), ("budget", "10000000000")], Some("boss-session")));
    assert_eq!((r.status, text(&r)), (400, r#"{"status": "top-rung-single"}"#.to_string()));
    // Legal moves deduplicated in order; the rest ignored and counted.
    let r = t.send(&post(&path, &[("moves", "e2e4,zz,g1f3,e2e4")], Some("ana-session")));
    assert_eq!(r.status, 200, "{}", text(&r));
    assert_eq!(
        text(&r),
        r#"{"status": "done", "counts": {"queued": 2, "illegal": 1}, "moves": [{"uci": "e2e4", "status": "queued"}, {"uci": "g1f3", "status": "queued"}], "ignored": ["zz"], "left_out": 0}"#
    );
    // Each move is a node with its edge now, requested under ana's name.
    assert!(t.edge(&start, "e2e4").is_some() && t.edge(&start, "g1f3").is_some());
    // A chosen depth is a target: the same moves at 128M are already waiting.
    let r = t.send(&post(&path, &[("moves", "e2e4"), ("budget", "128000000")], Some("boss-session")));
    assert_eq!(body(&r)["moves"][0]["status"], "already-queued");
    assert!(t.live_tasks(&t.edge(&start, "g1f3").unwrap()).iter().all(|k| !k.then_verify));
    // "After my searches: verify the line" goes with each of them.
    let r = t.send(&post(&path, &[("moves", "d2d4,e2e3"), ("then_verify", "1")], Some("ana-session")));
    assert_eq!(body(&r)["counts"], serde_json::json!({"queued": 2}), "{}", text(&r));
    for m in ["d2d4", "e2e3"] {
        assert!(t.live_tasks(&t.edge(&start, m).unwrap())[0].then_verify, "{m}");
    }
    // A move back into the page's line is blocked (the knights' dance).
    let back = t.walk(&["g1f3", "g8f6", "f3g1"]);
    let r =
        t.send(&post(&format!("/atomicdb/request-moves/{back}/"), &[("moves", "f6g8"), ("route", "g1f3,g8f6,f3g1")], Some("ana-session")));
    assert_eq!(body(&r)["moves"][0]["status"], "blocked", "{}", text(&r));
}

/// A page loaded before a search landed (math_god, 27-Dec-2026): a move it
/// showed without a search (`new`) gets its first search or nothing, never
/// the next rung.
#[test]
fn a_move_searched_since_the_page_was_loaded() {
    let t = server();
    let start = t.start();
    let path = format!("/atomicdb/request-moves/{start}/");
    let ask = |form: &[(&str, &str)]| body(&t.send(&post(&path, form, Some("ana-session"))));
    // The first search of e4 is asked for, runs and lands.
    assert_eq!(ask(&[("moves", "e2e4"), ("new", "e2e4")])["counts"], serde_json::json!({"queued": 1}));
    let e4 = t.edge(&start, "e2e4").unwrap();
    let first = av2_queue::consts::REQUEST_BUDGET_LADDER[0];
    assert_eq!(t.work("e7e5").1, first);
    // A page from before that asks for its three unanalysed moves.
    let v = ask(&[("moves", "e2e4,d2d4,g1f3"), ("new", "e2e4,d2d4,g1f3")]);
    assert_eq!(v["counts"], serde_json::json!({"already-analyzed": 1, "queued": 2}), "{v}");
    let d4 = t.edge(&start, "d2d4").unwrap();
    assert_eq!(t.live_tasks(&d4)[0].budget, first);
    assert_eq!(t.queued_now(&e4), 0);
    // The same click again: what waits keeps its size.
    let v = ask(&[("moves", "e2e4,d2d4"), ("new", "e2e4,d2d4")]);
    assert_eq!(v["moves"][0]["status"], "already-analyzed", "{v}");
    assert_eq!((t.live_tasks(&d4).len(), t.live_tasks(&d4)[0].budget), (1, first));
    // Ticked as a searched move, it gets its next rung as before.
    let v = ask(&[("moves", "e2e4")]);
    assert_eq!(v["counts"], serde_json::json!({"queued": 1}), "{v}");
    assert_eq!(t.live_tasks(&e4)[0].budget, av2_queue::consts::REQUEST_BUDGET_LADDER[1]);
}
/// "Tick moves: Always" (seaside_cliff, 23-Dec-2026): the page of a solved
/// position asks for its unsolved moves with `solved=1`.
#[test]
fn the_multi_select_on_a_solved_position() {
    let t = server();
    let fen = "7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1";
    assert_eq!(t.send(&post("/atomicdb/fen/", &[("fen", fen)], None)).status, 302);
    let key = T::key_of(fen);
    let path = format!("/atomicdb/request-moves/{key}/");
    // Qxg7 blows the king up: with it in the tree the position is won.
    let r = t.send(&post(&path, &[("moves", "a1g7"), ("search", "0")], Some("ana-session")));
    assert_eq!(body(&r)["counts"], serde_json::json!({"added": 1}), "{}", text(&r));
    let r = t.send(&post(&path, &[("moves", "a1a7")], Some("ana-session")));
    assert_eq!(text(&r), r#"{"status": "already-solved"}"#);
    // Asked for from the solved page: the open move is queued, the solved
    // one is not.
    let r = t.send(&post(&path, &[("moves", "a1a7,a1g7"), ("solved", "1")], Some("ana-session")));
    assert_eq!(body(&r)["counts"], serde_json::json!({"queued": 1, "already-solved": 1}), "{}", text(&r));
    assert_eq!(t.live_tasks(&t.edge(&key, "a1a7").unwrap())[0].requested_by, "ana");
    // Where the game ended there is nothing to ask for.
    let end = t.edge(&key, "a1g7").unwrap();
    let r = t.send(&post(&format!("/atomicdb/request-moves/{end}/"), &[("moves", "h8g8"), ("solved", "1")], Some("ana-session")));
    assert_eq!(text(&r), r#"{"status": "already-solved"}"#);
}

/// "Replies down the line" (seaside_cliff, 24-Dec-2026): the Black replies
/// nobody has searched on the way down a backed line, then the page's own
/// `request-moves/` calls for them.
#[test]
fn the_replies_down_a_line() {
    let t = server();
    let e4 = t.walk(&["e2e4"]);
    let start = T::key_of(START);
    let path = format!("/atomicdb/line-replies/{start}/");
    let signed = |query: &[(&str, &str)]| {
        let mut r = get(&path, query);
        r.headers.push(("cookie".into(), cookies(Some("ana-session"))));
        t.send(&r)
    };
    let r = t.send(&get(&path, &[("moves", "e2e4")]));
    assert_eq!((r.status, text(&r)), (403, r#"{"status": "login-required"}"#.to_string()));
    let r = signed(&[]);
    assert_eq!((r.status, text(&r)), (400, r#"{"status": "no-moves"}"#.to_string()));
    // No value came up to e4 yet, and d4 is not in the tree: nothing.
    let r = signed(&[("moves", "e2e4,d2d4"), ("play", "")]);
    assert_eq!(text(&r), r#"{"status": "ok", "replies": 0, "waiting": 0, "more": false, "positions": []}"#);
    // A search of e4 e5 gives e4 its value: e4 is on the way down.
    t.walk(&["e2e4", "e7e5"]);
    let e5 = t.edge(&e4, "e7e5").unwrap();
    t.land(&e5, "g1f3", 150);
    // d5 already waits in the queue, c5 is in the tree without a search.
    let moves = format!("/atomicdb/request-moves/{e4}/");
    let r = t.send(&post(&moves, &[("moves", "d7d5")], Some("ana-session")));
    assert_eq!(body(&r)["counts"], serde_json::json!({"queued": 1}));
    assert_eq!(t.live_tasks(&t.edge(&e4, "d7d5").unwrap()).len(), 1);
    t.send(&post(&moves, &[("moves", "c7c5"), ("search", "0")], Some("ana-session")));
    let v = body(&signed(&[("moves", "e2e4"), ("play", "")]));
    assert_eq!((v["replies"].as_i64(), v["waiting"].as_i64()), (Some(18), Some(1)), "{v}");
    let positions = v["positions"].as_array().unwrap();
    assert_eq!(positions.len(), 1);
    assert_eq!((positions[0]["key"].as_str(), positions[0]["route"].as_str()), (Some(e4.as_str()), Some("e2e4")));
    let list: Vec<&str> = positions[0]["moves"].as_array().unwrap().iter().map(|m| m.as_str().unwrap()).collect();
    assert!(list.contains(&"c7c5") && !list.contains(&"e7e5") && !list.contains(&"d7d5"), "{list:?}");
    // The second click: all of them enter the queue.
    let r = t.send(&post(&moves, &[("moves", &list.join(",")), ("route", "e2e4")], Some("ana-session")));
    assert_eq!(body(&r)["counts"], serde_json::json!({"queued": 18}), "{}", text(&r));
}

/// "Add all replies" (jean_heibig, 22-Dec-2026): `search=0` puts the moves
/// in the tree and queues nothing.
#[test]
fn adding_every_reply_queues_nothing() {
    let t = server();
    let key = t.walk(&["e2e4"]);
    let path = format!("/atomicdb/request-moves/{key}/");
    let r = t.send(&post(&path, &[("search", "0")], None));
    assert_eq!(r.status, 403, "signed in only");
    let r = t.send(&post(&path, &[("search", "0"), ("moves", "e7e5")], Some("ana-session")));
    assert_eq!(body(&r)["counts"], serde_json::json!({"added": 1}), "{}", text(&r));
    let r = t.send(&post(&path, &[("search", "0")], Some("ana-session")));
    assert_eq!(r.status, 200);
    assert_eq!(body(&r)["counts"], serde_json::json!({"added": 19, "in-tree": 1}), "{}", text(&r));
    // Again: every reply is there already.
    let r = t.send(&post(&path, &[("search", "0")], Some("ana-session")));
    assert_eq!(body(&r)["counts"], serde_json::json!({"in-tree": 20}));
    // A reply that repeats a position of the line is a reply too.
    let back = t.walk(&["g1f3", "g8f6", "f3g1"]);
    let all = [("search", "0"), ("route", "g1f3,g8f6,f3g1")];
    let r = t.send(&post(&format!("/atomicdb/request-moves/{back}/"), &all, Some("ana-session")));
    let counts = body(&r)["counts"].clone();
    assert!(counts.get("blocked").is_none() && t.edge(&back, "f6g8").is_some(), "{counts}");
    // A search asked for afterwards is the only live task: the queue copy
    // that shows it is newer than the additions.
    let child = t.edge(&key, "g8f6").expect("added");
    let r = t.send(&post(&path, &[("moves", "g8f6")], Some("ana-session")));
    assert_eq!(body(&r)["counts"], serde_json::json!({"queued": 1}));
    assert_eq!(t.live_tasks(&child).len(), 1);
    for uci in ["e7e5", "d7d5", "b8c6", "a7a6"] {
        let k = t.edge(&key, uci).expect("added");
        assert_eq!(t.queued_now(&k), 0, "{uci} was queued");
    }
}

// ------------------------------------------------------------ pv-verify/

/// `test_pv_verify.py` (the view's answers without stored lines).
#[test]
fn the_verify_button() {
    let t = server();
    let start = t.start();
    let path = format!("/atomicdb/pv-verify/{start}/");
    let r = t.send(&post(&path, &[], Some("ana-session")));
    assert_eq!(r.status, 200);
    let v = body(&r);
    assert_eq!(v["status"], "nothing-to-do");
    assert_eq!(v["message"], "No engine line is stored here yet, so there is nothing to verify.");
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys.len(), 7);
    // An unreadable line is refused, not rounded to the fall-through.
    let r = t.send(&post(&path, &[("line", "abc")], Some("ana-session")));
    assert_eq!(r.status, 400);
    let v = body(&r);
    assert_eq!(v["status"], "unknown-line");
    assert_eq!(
        v["message"],
        "That line is not one of the lines stored here right now, so nothing was queued. Reload the page to see the current list."
    );
    let r = t.send(&post(&path, &[("line", "3")], Some("ana-session")));
    let v = body(&r);
    assert_eq!((r.status, v["line"].as_i64()), (400, Some(3)));
    assert!(v["message"].as_str().unwrap().starts_with("Line 3 is not one of the lines stored here"));
}

/// With Black to move the button asks for one position at a time, while the
/// line is Black's best reply (Max, 29-Dec-2026); for any other line, and with
/// White to move, for the whole line.
#[test]
fn verify_pv_one_move_at_a_time() {
    use api::verify_steps::Steps;
    let mut t = server();
    let line = ["f7f6", "e2e3", "e7e5", "f1b5"];
    let key = t.walk(&["g1f3"]);
    t.land_pv(&key, &line, 20, 128_000_000);
    let other = t.walk(&["g1f3", "e7e6"]);
    t.land_pv(&other, &["d2d4", "g8f6"], 100, 128_000_000);
    let hand = Arc::new(Hand(std::sync::atomic::AtomicI64::new(api::time::now_ms())));
    let open = |t: &T| {
        let h = hand.clone();
        let clock: api::line_sweep::Clock = Arc::new(move || h.0.load(std::sync::atomic::Ordering::SeqCst));
        Arc::new(Steps::open(&t._dir.path().join("steps"), t.st.svc.clone(), t.st.reader.clone(), t.st.queue.clone(), clock).unwrap())
    };
    let steps = open(&t);
    t.st.steps = Some(steps.clone());
    let path = format!("/atomicdb/pv-verify/{key}/");
    let click = |t: &T, line: &str| body(&t.send(&post(&path, &[("line", line), ("route", "g1f3")], Some("ana-session"))));
    let v = click(&t, "1");
    assert_eq!((v["status"].as_str(), v["queued"].as_i64()), (Some("queued"), Some(1)), "{v}");
    assert!(v["message"].as_str().unwrap().ends_with("while this stays Black's best reply."), "{v}");
    steps.tick();
    let routes = |t: &T| t.tasks_of("ana").iter().map(|x| x.route.clone()).collect::<Vec<_>>();
    assert_eq!(routes(&t), ["g1f3,f7f6"], "it waits for the result");
    // Still the best reply: the next position.
    t.work_by(|_| (vec!["e2e3".into()], 30));
    steps.tick();
    assert_eq!(routes(&t), ["g1f3,f7f6", "g1f3,f7f6,e2e3"]);
    assert_eq!(open(&t).of("ana"), steps.of("ana"), "its file reads back as it was");
    // Now 1... e6 is better for Black: the rest of the line decides nothing.
    t.work_by(|_| (vec!["e7e5".into()], 150));
    steps.tick();
    assert_eq!((routes(&t).len(), steps.of("ana").len()), (2, 0));
    // The other reply is line 2 no more than the best: whichever is not the
    // best one is asked for as a whole.
    let best = ["1", "2", "3"].into_iter().find(|n| steps.takes("ana", t.id_of(&key), n.parse().unwrap()).is_some());
    assert!(best.is_some_and(|n| n != "1"), "{best:?}");
    let v = click(&t, "1");
    assert_eq!((v["queued"].as_i64(), steps.of("ana").len()), (Some(2), 0), "{v}");
    // A request that its owner takes back ends the line.
    click(&t, best.unwrap());
    assert_eq!(steps.of("ana").len(), 1);
    for task in t.tasks_of("ana") {
        let now = hand.0.load(std::sync::atomic::Ordering::SeqCst);
        let input = av2_queue::Input::Withdraw { now, account: "ana".into(), task: task.id };
        t.st.write(av2_server::pipeline::PipelineInput::Queue(Box::new(input))).map_err(|_| "busy").unwrap();
    }
    t.settle();
    steps.tick();
    assert_eq!(steps.of("ana").len(), 1, "the queue it reads may be a little behind");
    // The click counts from the real clock, some twenty seconds ahead of this
    // one by now.
    hand.on(180);
    steps.tick();
    assert_eq!(steps.of("ana").len(), 0);
    // So does one that somebody else wants too, at once: it is theirs now.
    click(&t, best.unwrap());
    t.settle();
    steps.tick();
    let next = t.st.reader.read(|g| av2_model::GraphRead::fen(g, av2_model::PosId(steps.of("ana")[0].next))).unwrap();
    t.send(&post(&format!("/atomicdb/request/{}/", T::key_of(&next)), &[], Some("boss-session")));
    for task in t.tasks_of("ana") {
        let now = hand.0.load(std::sync::atomic::Ordering::SeqCst);
        let input = av2_queue::Input::Withdraw { now, account: "ana".into(), task: task.id };
        t.st.write(av2_server::pipeline::PipelineInput::Queue(Box::new(input))).map_err(|_| "busy").unwrap();
    }
    t.settle();
    assert_eq!(t.tasks_of("boss").len(), 1);
    steps.tick();
    assert_eq!(steps.of("ana").len(), 0);
    // White to move: the whole line.
    let start = t.start();
    t.land_pv(&start, &["d2d4", "d7d5", "c2c3"], 20, 128_000_000);
    let v = body(&t.send(&post(&format!("/atomicdb/pv-verify/{start}/"), &[("line", "1")], Some("ana-session"))));
    assert_eq!((v["queued"].as_i64(), steps.of("ana").len()), (Some(3), 0), "{v}");
}

// ------------------------------------------------------------ goto/

/// math_god, 31-Dec-2026: a move played inside an open proof comes into the
/// tree solved, with the proof's mate; without the cache it comes in open.
#[test]
fn a_move_inside_an_open_proof_is_solved() {
    use av2_model::{GraphRead, Status};
    use av2_prepare::provari_walk::pack::{Opened, Packs};
    let file = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../av2-prepare/tests/fixtures/provari/turned-v3.pvr")).unwrap();
    let mut t = server();
    t.start();
    let packs = Arc::new(Packs::new(&t._dir.path().join("cache"), 1 << 20, 1_000).unwrap());
    let pack = loop {
        let bytes = file.clone();
        match packs.open(9, None, move || Some(bytes)) {
            Opened::Here(p) => break p,
            Opened::Soon => std::thread::sleep(std::time::Duration::from_millis(5)),
            Opened::Never(why) => panic!("{why}"),
        }
    };
    let root = av2_chess::canonical_fen(&pack.root_fen());
    t.send(&post("/atomicdb/fen/", &[("fen", &root)], Some("ana-session")));
    let core = |t: &T, key: &str| {
        let k = av2_model::Key::from_hex(key).unwrap();
        t.st.reader.read(|g| g.core(g.lookup(&k.fingerprint()).expect("in the tree")))
    };
    let play = |t: &T, key: &str, uci: &str| {
        t.send(&get(&format!("/atomicdb/goto/{key}/{uci}/"), &[]));
        t.edge(key, uci).expect("goto makes the edge")
    };
    let start = T::key_of(&root);
    let mut seen = packs.see(&root).unwrap().1;
    let first = seen.moves[0].uci.clone();
    let after = play(&t, &start, &first);
    assert!(core(&t, &after).is_open(), "no cache on this server");

    t.st.packs = Some(packs.clone());
    let mut at = start;
    for _ in 0..4 {
        let m = seen.moves[0].clone();
        at = play(&t, &at, &m.uci);
        seen = packs.see(&m.fen).unwrap().1;
        let c = core(&t, &at);
        let plies = 2 * seen.length - u32::from(seen.winner_to_move);
        assert_eq!((c.status(), c.mate().map(u32::from)), (Status::WhiteWin, Some(plies)), "{}", m.fen);
        assert_eq!(c.best_move.to_uci(), if seen.winner_to_move { seen.moves[0].uci.clone() } else { String::new() });
    }
    // One the proof does not play stays open.
    let other = av2_chess::legal_moves(&root).unwrap().into_iter().find(|m| *m != first).unwrap();
    assert!(core(&t, &play(&t, &T::key_of(&root), &other)).is_open());
}

/// `test_explorer_openings.py`, `test_repetition_ui.py`, `test_san.py`.
#[test]
fn following_a_move() {
    let t = server();
    assert_eq!(location(&t.send(&get("/atomicdb/goto/0000/e2e4/", &[]))), "/atomicdb/");
    let start = t.start();
    // An illegal move stays on the page, with its line.
    let r = t.send(&get(&format!("/atomicdb/goto/{start}/e2e5/"), &[]));
    assert_eq!(location(&r), format!("/atomicdb/explore/{start}/"));
    assert!(t.edge(&start, "e2e5").is_none());
    // A legal one makes the node and its edge and carries the route.
    let r = t.send(&get(&format!("/atomicdb/goto/{start}/e2e4/"), &[]));
    let e4 = t.edge(&start, "e2e4").expect("goto makes the edge");
    assert_eq!(location(&r), format!("/atomicdb/explore/{e4}/?play=e2e4"));
    let r = t.send(&get(&format!("/atomicdb/goto/{e4}/e7e5/"), &[("play", "e2e4")]));
    let e5 = t.edge(&e4, "e7e5").unwrap();
    assert_eq!(location(&r), format!("/atomicdb/explore/{e5}/?play=e2e4,e7e5"));
    // A malformed route is the view's 400, in plain text, not cached.
    let r = t.send(&get(&format!("/atomicdb/goto/{e4}/e7e5/"), &[("play", "zz")]));
    assert_eq!((r.status, text(&r)), (400, "move path contains an invalid UCI token at ply 1".to_string()));
    assert_eq!(header(&r, "cache-control"), Some("no-store"));
    // A route that does not reach the page: 409.
    let r = t.send(&get(&format!("/atomicdb/goto/{e4}/e7e5/"), &[("play", "d2d4")]));
    assert_eq!((r.status, text(&r)), (409, "move path does not reach the requested position".to_string()));
    // A route that crosses itself lands before the crossing, truncated.
    let r = t.send(&get(&format!("/atomicdb/goto/{start}/e2e4/"), &[("play", "g1f3,g8f6,f3g1,f6g8")]));
    assert_eq!(r.status, 302);
    let back = t.walk(&["g1f3", "g8f6", "f3g1"]);
    assert_eq!(location(&r), format!("/atomicdb/explore/{back}/?play=g1f3,g8f6,f3g1"));
    // A move back into the line rewinds to it (the edge itself was linked when
    // the position was born: its child, the start position, existed).
    let r = t.send(&get(&format!("/atomicdb/goto/{back}/f6g8/"), &[("play", "g1f3,g8f6,f3g1")]));
    assert_eq!(location(&r), format!("/atomicdb/explore/{start}/"));
    assert_eq!(header(&r, "cache-control"), Some("no-store"));
}

/// opabinia, 30-Nov-2026: on this explorer page (`?play=` without its first
/// three plies, which the page used to copy into every link), ...d4 went to
/// `goto/<key>/d5d4/` with that route and got "move path contains an illegal
/// Atomic move".  Every move of the line is legal (castling `e1g1`
/// included): with the page's real route from the start position the move
/// is followed; the truncated route is refused as v1 refuses it.  The page
/// side (links carry the route the page stands on) is av2-web's
/// `an_explorer_link_never_carries_a_route_that_does_not_replay`.
#[test]
fn following_d5d4_on_the_reported_line() {
    let t = server();
    const REPORTED: &str =
        "f7f6,b1c3,g8h6,g2g4,c7c6,d2d4,e7e6,e2e4,f6f5,h2h4,f8b4,g4g5,e6e5,f1h3,d7d5,e1g1,e5d4,c2c3,d8c7,f3e5,h6g4,g1h1,f5e4,f1e1,c7e5,e1e5";
    let reported: Vec<&str> = REPORTED.split(',').collect();
    // The page's own line from the start position: 1. Nf3 first.
    let mut full = vec!["g1f3"];
    full.extend(&reported);
    let key = t.walk(&full);
    assert_eq!(key, "09c0564b322a13ab815ba515199c2ecf1ff0ab1bc30a7505084fe981812ae7e3");
    let play = full.join(",");
    let r = t.send(&get(&format!("/atomicdb/goto/{key}/d5d4/"), &[("play", play.as_str())]));
    let child = t.edge(&key, "d5d4").expect("goto follows d5d4");
    assert_eq!(location(&r), format!("/atomicdb/explore/{child}/?play={play},d5d4"));
    let r = t.send(&get(&format!("/atomicdb/goto/{key}/d5d4/"), &[("play", REPORTED)]));
    assert_eq!((r.status, text(&r)), (400, "move path contains an illegal Atomic move".to_string()));
}

/// Django's signing, as `_signed_opening_anchor` writes it and
/// `_validated_opening_anchor` reads it.
#[test]
fn signed_anchors_round_trip() {
    use api::site::signing;
    let json = r#"{"v":1,"target":"ab","opening":"cd","matched_ply":3,"route_ply":70}"#;
    let token = signing::dumps(json, api::site::OPENING_ANCHOR_SALT, "s3cret", 1_795_000_000);
    assert_eq!(signing::loads(&token, api::site::OPENING_ANCHOR_SALT, "s3cret").as_deref(), Some(json));
    assert_eq!(signing::loads(&token, api::site::OPENING_ANCHOR_SALT, "other"), None);
    assert_eq!(signing::loads(&token, "another.salt", "s3cret"), None);
    let mut bad = token.clone();
    bad.insert(2, 'x');
    assert_eq!(signing::loads(&bad, api::site::OPENING_ANCHOR_SALT, "s3cret"), None);
}

// ------------------------------------------------------------ the jumps

/// `test_backed_source.py`, `test_explorer_queue_and_jump.py`: pure GETs
/// that redirect, never cached; unknown positions are the missing page.
#[test]
fn the_jumps() {
    let t = server();
    let r = t.send(&get("/atomicdb/backed-source/0000/", &[]));
    assert_eq!(r.status, 404);
    assert!(text(&r).contains("Position not in the tree (yet)."));
    t.walk(&["e2e4"]);
    let start = T::key_of(START);
    let e4 = t.edge(&start, "e2e4").unwrap();
    // No backing: the position is its own origin; an empty route travels.
    let r = t.send(&get(&format!("/atomicdb/backed-source/{start}/"), &[("play", "")]));
    assert_eq!((r.status, location(&r)), (302, format!("/atomicdb/explore/{start}/")));
    assert_eq!(header(&r, "cache-control"), Some("no-store"));
    // An open position proves nothing: the proven line ends where it starts.
    let r = t.send(&get(&format!("/atomicdb/proven-line-end/{e4}/"), &[("play", "e2e4")]));
    assert_eq!(location(&r), format!("/atomicdb/explore/{e4}/?play=e2e4"));
    // A borrowed row whose number nobody wrote: the child, labelled.
    let r = t.send(&get(&format!("/atomicdb/borrowed-source/{start}/e2e4/"), &[("play", "")]));
    assert_eq!(location(&r), format!("/atomicdb/explore/{e4}/?play=e2e4&incomplete=1"));
    let r = t.send(&get(&format!("/atomicdb/borrowed-source/{start}/d2d4/"), &[]));
    assert_eq!(r.status, 404);
    let r = t.send(&post(&format!("/atomicdb/borrowed-source/{start}/e2e4/"), &[], None));
    assert_eq!((r.status, header(&r, "allow")), (405, Some("GET, HEAD")));
}

/// Timings of the doors through the handler (no socket), each one a writer
/// round trip with fsync: `cargo test -p av2-server --test site_doors
/// door_timings -- --ignored --nocapture`.
#[test]
#[ignore]
fn door_timings() {
    let t = server();
    let start = t.start();
    let mut key = start.clone();
    let mut played: Vec<String> = Vec::new();
    let mut goto = Vec::new();
    let line = ["g1f3", "g8f6", "b1c3", "b8c6", "e2e4", "e7e5", "d2d4", "d7d5"];
    for uci in line {
        let q = played.join(",");
        let s = std::time::Instant::now();
        let r = t.send(&get(&format!("/atomicdb/goto/{key}/{uci}/"), &[("play", q.as_str())]));
        goto.push(s.elapsed().as_secs_f64() * 1e3);
        assert_eq!(r.status, 302);
        played.push(uci.to_string());
        key = t.edge(&key, uci).unwrap();
    }
    let mut req = Vec::new();
    let mut fen = av2_chess::start_fen();
    for (i, uci) in line.iter().enumerate() {
        fen = av2_chess::apply_move(&fen, uci).unwrap();
        let k = T::key_of(&fen);
        let route = line[..=i].join(",");
        let s = std::time::Instant::now();
        let r = t.send(&post(&format!("/atomicdb/request/{k}/"), &[("route", route.as_str())], Some("ana-session")));
        req.push(s.elapsed().as_secs_f64() * 1e3);
        assert_eq!(r.status, 200, "{}", text(&r));
    }
    let s = std::time::Instant::now();
    let r = t.send(&post(
        &format!("/atomicdb/request-moves/{start}/"),
        &[("moves", "a2a3,b2b3,c2c3,h2h3,a2a4,b2b4,c2c4,h2h4")],
        Some("ana-session"),
    ));
    let moves = s.elapsed().as_secs_f64() * 1e3;
    assert_eq!(r.status, 200);
    let s = std::time::Instant::now();
    let r = t.send(&post(&format!("/atomicdb/request-unexplored/{start}/"), &[], Some("ana-session")));
    let unexplored = s.elapsed().as_secs_f64() * 1e3;
    assert_eq!(r.status, 200);
    let mut jumps = Vec::new();
    for _ in 0..50 {
        let s = std::time::Instant::now();
        t.send(&get(&format!("/atomicdb/backed-source/{key}/"), &[("play", played.join(",").as_str())]));
        jumps.push(s.elapsed().as_secs_f64() * 1e3);
    }
    let med = |v: &mut Vec<f64>| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        (v[v.len() / 2], v[v.len() - 1])
    };
    let (g50, gmax) = med(&mut goto);
    let (r50, rmax) = med(&mut req);
    let (j50, jmax) = med(&mut jumps);
    eprintln!("goto: p50 {g50:.2} ms, max {gmax:.2} ms ({} clicks)", line.len());
    eprintln!("request: p50 {r50:.2} ms, max {rmax:.2} ms ({} clicks, with a route)", line.len());
    eprintln!("request-moves (8 moves, each a new node): {moves:.2} ms");
    eprintln!("request-unexplored (8 children): {unexplored:.2} ms");
    eprintln!("backed-source (8-ply route revalidated): p50 {j50:.3} ms, max {jmax:.3} ms");
}

/// The explorer's plain "Improve mate distance" form: it names the page to
/// come back to and gets a redirect there; any other `back` is ignored.
#[test]
fn a_plain_form_request_comes_back_to_the_explorer() {
    let t = server();
    let start = t.start();
    let page = format!("/atomicdb/explore/{start}/");
    let r = t.send(&post(&format!("/atomicdb/request/{start}/"), &[("improve", "1"), ("back", page.as_str())], Some("ana-session")));
    assert_eq!(r.status, 302);
    assert!(r.headers.iter().any(|(k, v)| k == "Location" && *v == page), "{:?}", r.headers);
    // Off the explorer: the usual JSON answer.
    let r = t.send(&post(&format!("/atomicdb/request/{start}/"), &[("back", "https://evil.example/")], Some("boss-session")));
    assert_eq!(r.status, 200);
}

// ------------------------------------------------------------ line-sweep/

/// A clock the sweep tests turn by hand.
struct Hand(std::sync::atomic::AtomicI64);

impl T {
    fn with_sweeps(&mut self) -> (Arc<api::line_sweep::Sweeper>, Arc<Hand>) {
        let hand = Arc::new(Hand(std::sync::atomic::AtomicI64::new(
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64,
        )));
        let s = self.sweeper(&hand);
        self.st.sweeps = Some(s.clone());
        (s, hand)
    }
    fn sweeper(&self, hand: &Arc<Hand>) -> Arc<api::line_sweep::Sweeper> {
        let h = hand.clone();
        let clock: api::line_sweep::Clock = Arc::new(move || h.0.load(std::sync::atomic::Ordering::SeqCst));
        let dir = self._dir.path().join("line-sweeps");
        let (svc, reader, queue) = (self.st.svc.clone(), self.st.reader.clone(), self.st.queue.clone());
        Arc::new(api::line_sweep::Sweeper::open(&dir, svc, reader, queue, None, clock).unwrap())
    }
    /// Wait until the queue copy shows what the writer did: two of its
    /// windows at most (`start_flusher`).
    fn settle(&self) {
        std::thread::sleep(std::time::Duration::from_millis(2_600));
    }
    fn tasks_of(&self, account: &str) -> Vec<av2_queue::Task> {
        self.settle();
        self.st.queue.read().unwrap().state.tasks().filter(|t| t.requested_by == account).cloned().collect()
    }
}

impl Hand {
    fn on(&self, secs: i64) {
        self.0.fetch_add(secs * 1000, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The door: who may use it, what it answers to a bad form, the preview.
#[test]
fn a_line_sweep_is_asked_for_and_stopped() {
    let mut t = server();
    let key = t.start();
    let path = format!("/atomicdb/line-sweep/{key}/");
    let ana = |mut r: Req| {
        r.headers.push(("cookie".into(), cookies(Some("ana-session"))));
        r
    };
    // Closed until the server opens it.
    assert_eq!(t.send(&ana(get(&path, &[]))).status, 404);
    let (sweeper, _) = t.with_sweeps();
    assert_eq!(t.send(&get(&path, &[])).status, 403, "signed in only");
    assert_eq!(t.send(&post(&path, &[("action", "start"), ("cap", "10")], None)).status, 403);
    for (form, word) in [
        (vec![("action", "start"), ("cap", "0")], "bad-cap"),
        (vec![("action", "start")], "bad-cap"),
        (vec![("action", "start"), ("cap", "10"), ("limit", "lots")], "bad-limit"),
        (vec![("action", "start"), ("cap", "10"), ("limit", "1e9")], "bad-limit"),
        (vec![("cap", "10")], "bad-action"),
        (vec![("action", "start"), ("cap", "10"), ("replies", "0")], "nothing-chosen"),
        (vec![("action", "start"), ("cap", "10"), ("weak", "lots")], "bad-limit"),
    ] {
        let r = t.send(&post(&path, &form, Some("ana-session")));
        assert_eq!((r.status, body(&r)["status"].as_str().unwrap().to_string()), (400, word.to_string()), "{form:?}");
    }
    let r = body(&t.send(&ana(get(&path, &[("limit", "5.5")]))));
    assert_eq!((r["requests"].as_i64(), r["complete"].as_bool(), r["max_cap"].as_i64()), (Some(1), Some(true), Some(10_000)), "{r}");
    // The limits offered: nothing below the start position but the main line.
    let r = body(&t.send(&ana(get(&path, &[("limits", "1")]))));
    assert_eq!((r["status"].as_str(), r["limits"].as_array().map(Vec::len)), (Some("ok"), Some(0)), "{r}");
    // One at a time per account; a stop is the owner's alone.
    let r = t.send(&post(&path, &[("action", "start"), ("cap", "999999"), ("limit", "5.5")], Some("ana-session")));
    let known = std::fs::read_to_string(t._dir.path().join("connections.json")).unwrap();
    assert!(known.contains("ana"), "a sweep tells where its owner asks from: {known}");
    let s = body(&r)["sweep"].clone();
    assert_eq!((s["cap"].as_i64(), s["limit_cp"].as_i64(), s["state"].as_str()), (Some(10_000), Some(550), Some("running")));
    let again = t.send(&post(&path, &[("action", "start"), ("cap", "5")], Some("ana-session")));
    assert_eq!((again.status, body(&again)["status"].as_str()), (409, Some("already-running")));
    let id = s["id"].to_string();
    let stop = |who| t.send(&post(&path, &[("action", "stop"), ("sweep", id.as_str())], Some(who))).status;
    assert_eq!((stop("boss-session"), stop("ana-session"), stop("ana-session")), (404, 200, 404));
    sweeper.tick();
    assert_eq!(t.tasks_of("ana").len(), 0, "a stopped sweep asks for nothing");
    let mine = body(&t.send(&ana(get("/atomicdb/line-sweep/mine/", &[]))));
    assert_eq!((mine["sweeps"].as_array().unwrap().len(), mine["sweeps"][0]["state"].as_str()), (1, Some("stopped")));
    // "Clear" takes what a sweep left waiting out of the queue, for its
    // owner alone, and stops it first.
    let r = t.send(&post(&path, &[("action", "start"), ("cap", "10")], Some("ana-session")));
    let id = body(&r)["sweep"]["id"].to_string();
    sweeper.tick();
    assert_eq!(t.tasks_of("ana").iter().filter(|t| t.state == av2_queue::TState::Pending).count(), 1);
    let mine = |t: &T| body(&t.send(&ana(get("/atomicdb/line-sweep/mine/", &[]))))["sweeps"][0].clone();
    assert_eq!((mine(&t)["state"].as_str(), mine(&t)["waiting"].as_i64()), (Some("running"), Some(1)));
    let clear = |t: &T, who| {
        let r = t.send(&post(&path, &[("action", "clear"), ("sweep", id.as_str())], Some(who)));
        (r.status, body(&r)["withdrawn"].as_i64())
    };
    assert_eq!(clear(&t, "boss-session"), (404, None));
    assert_eq!(clear(&t, "ana-session"), (200, Some(1)));
    assert_eq!(t.tasks_of("ana").iter().filter(|t| t.state == av2_queue::TState::Pending).count(), 0);
    let s = mine(&t);
    assert_eq!((s["state"].as_str(), s["waiting"].as_i64(), s["open"].as_i64()), (Some("stopped"), Some(0), Some(0)), "{s}");
    assert_eq!(clear(&t, "ana-session"), (200, Some(0)), "nothing left to clear");
    // "Resume" goes on with it, for its owner alone and one at a time, and
    // asks again for what was cleared.
    let resume = |t: &T, id: &str, who| {
        let r = t.send(&post(&path, &[("action", "resume"), ("sweep", id)], Some(who)));
        (r.status, body(&r)["status"].as_str().unwrap().to_string())
    };
    assert_eq!(resume(&t, &id, "boss-session"), (404, "not-stopped".into()));
    assert_eq!(resume(&t, "999", "ana-session"), (404, "not-stopped".into()));
    assert_eq!(resume(&t, &id, "ana-session"), (200, "resumed".into()));
    assert_eq!(resume(&t, &id, "ana-session"), (404, "not-stopped".into()), "it runs already");
    assert_eq!(resume(&t, "1", "ana-session"), (409, "already-running".into()), "the first one, stopped too");
    sweeper.tick();
    assert_eq!(t.tasks_of("ana").iter().filter(|t| t.state == av2_queue::TState::Pending).count(), 1);
    let s = mine(&t);
    assert_eq!((s["state"].as_str(), s["asked"].as_i64(), s["ended"].is_null()), (Some("running"), Some(1), true), "{s}");
    assert_eq!(clear(&t, "ana-session"), (200, Some(1)));
    // The list says where each one starts, with or without the visitor's route.
    let deep = t.walk(&["g1f3", "f7f6", "e2e3"]);
    for route in ["g1f3,f7f6,e2e3", ""] {
        let path = format!("/atomicdb/line-sweep/{deep}/");
        let r = t.send(&post(&path, &[("action", "start"), ("cap", "5"), ("route", route)], Some("ana-session")));
        let s = body(&r)["sweep"].clone();
        assert_eq!(s["line"].as_str().map(|l| l.replace('\u{a0}', " ")).as_deref(), Some("1. Nf3 f6 2. e3"), "{route:?}");
        t.send(&post(&path, &[("action", "stop"), ("sweep", &s["id"].to_string())], Some("ana-session")));
    }
}

/// It asks for the position, then for every Black reply when the result is
/// in, never twice, never over its cap, behind the requests made by hand; and
/// a restart takes it up where it was.
#[test]
fn a_line_sweep_goes_on_with_the_results() {
    let mut t = server();
    let key = t.start();
    let (sweeper, hand) = t.with_sweeps();
    let path = format!("/atomicdb/line-sweep/{key}/");
    let r = t.send(&post(&path, &[("action", "start"), ("cap", "8"), ("route", "")], Some("ana-session")));
    assert_eq!(r.status, 200, "{}", text(&r));
    sweeper.tick();
    let tasks = t.tasks_of("ana");
    assert_eq!(tasks.len(), 1, "White has no move yet: the position itself");
    assert!(tasks[0].background, "behind the requests made by hand");
    // Nothing new to say: more turns ask for nothing.
    for _ in 0..3 {
        hand.on(30);
        sweeper.tick();
    }
    assert_eq!(t.tasks_of("ana").len(), 1);
    // The search comes back with 1. Nf3: the sweep steps into it, puts all
    // twenty replies in the tree and asks for as many as its cap leaves.
    let (pos, _) = t.work("g1f3");
    assert_eq!(pos, tasks[0].pos);
    hand.on(30);
    sweeper.tick();
    hand.on(30);
    sweeper.tick();
    let asked = |t: &T| t.tasks_of("ana").iter().filter(|x| x.pos != pos).map(|x| x.pos).collect::<std::collections::BTreeSet<_>>();
    let first = asked(&t);
    let s = sweeper.of("ana")[0].clone();
    assert_eq!((s.asked(), s.done.len(), s.open.len(), first.len()), (8, 1, 7, 7), "{s:?}");
    let after = t.edge(&key, "g1f3").unwrap();
    let k = av2_model::Key::from_hex(&after).unwrap();
    let replies = t.st.reader.read(|g| {
        let id = av2_model::GraphRead::lookup(g, &k.fingerprint()).unwrap();
        let mut es = Vec::new();
        av2_model::GraphRead::children(g, id, &mut es);
        es.iter().map(|e| e.child.0).collect::<std::collections::BTreeSet<_>>()
    });
    assert!(replies.len() == 20 && first.is_subset(&replies));
    // A new process reads the same sweep from its file and asks no more.
    let restarted = t.sweeper(&hand);
    assert_eq!(restarted.of("ana")[0], s);
    hand.on(400);
    restarted.tick();
    assert_eq!(asked(&t), first);
    // All results in: the sweep is over, its cap used.
    for _ in 0..7 {
        let mv = "e2e4";
        let (p, _) = t.work(mv);
        assert!(first.contains(&p));
    }
    hand.on(30);
    restarted.tick();
    let s = restarted.of("ana")[0].clone();
    assert_eq!((s.state.as_str(), s.asked(), s.done.len()), ("cap", 8, 8), "{s:?}");
    // What it did: there was no line and no eval, now there is one.
    let (was, now) = (s.before.clone().unwrap(), s.after.clone().unwrap());
    assert_eq!((was.eval, was.line.len()), (None, 0));
    assert!(now.eval.is_some() && now.line[0] == "g1f3", "{now:?}");
    assert!(s.new_line().is_none(), "a longer line is not another one");
}

/// Started again while the searches of a stopped one still wait: it asks for
/// nothing twice, says how many it waits for, and goes on when they are back.
#[test]
fn a_line_sweep_waits_for_what_the_queue_already_has() {
    let mut t = server();
    let key = t.start();
    let (sweeper, hand) = t.with_sweeps();
    let path = format!("/atomicdb/line-sweep/{key}/");
    let form = [("action", "start"), ("cap", "8"), ("route", "")];
    assert_eq!(t.send(&post(&path, &form, Some("ana-session"))).status, 200);
    sweeper.tick();
    assert_eq!(t.tasks_of("ana").len(), 1);
    assert!(sweeper.stop("ana", sweeper.of("ana")[0].id));
    hand.on(30);
    assert_eq!(t.send(&post(&path, &form, Some("ana-session"))).status, 200);
    sweeper.tick();
    let mut mine = get("/atomicdb/line-sweep/mine/", &[]);
    mine.headers.push(("cookie".into(), cookies(Some("ana-session"))));
    let s = body(&t.send(&mine))["sweeps"][0].clone();
    let n = |k: &str| s[k].as_i64();
    assert_eq!((s["state"].as_str(), n("asked"), n("open"), n("elsewhere")), (Some("running"), Some(0), Some(0), Some(1)), "{s}");
    assert_eq!(t.tasks_of("ana").len(), 1);
    t.work("g1f3");
    hand.on(400);
    sweeper.tick();
    hand.on(30);
    sweeper.tick();
    let s = sweeper.of("ana")[0].clone();
    assert_eq!((s.elsewhere, s.asked()), (0, 8), "{s:?}");
}

/// White's best move becomes another one: what waits below the old one goes
/// out of the queue, but the reply that its owner asked for by hand, and the
/// requests are free for the new line (celierra, 29-Dec-2026).
#[test]
fn a_line_sweep_takes_back_what_the_line_does_not_need() {
    let mut t = server();
    let key = t.start();
    let (sweeper, hand) = t.with_sweeps();
    let form = [("action", "start"), ("cap", "8"), ("route", "")];
    assert_eq!(t.send(&post(&format!("/atomicdb/line-sweep/{key}/"), &form, Some("ana-session"))).status, 200);
    sweeper.tick();
    t.work("g1f3");
    hand.on(30);
    sweeper.tick();
    hand.on(30);
    sweeper.tick();
    let waits = |t: &T| {
        let w = t.tasks_of("ana").into_iter().filter(|x| x.state == av2_queue::TState::Pending);
        w.map(|x| (x.pos, x.route)).collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = waits(&t);
    assert_eq!((before.len(), before.values().filter(|r| r.starts_with("g1f3,")).count()), (7, 7), "{before:?}");
    let (mine, route) = before.iter().next().unwrap();
    let by_hand = t.walk(&route.split(',').collect::<Vec<_>>());
    assert_eq!(t.send(&post(&format!("/atomicdb/request/{by_hand}/"), &[("route", route)], Some("ana-session"))).status, 200);
    t.settle();
    // A larger search finds 1. e4.  Its replies are not in the tree yet.
    t.land_nodes(&key, "e2e4", 90, 4_000_000_000);
    hand.on(400);
    sweeper.tick();
    let s = sweeper.of("ana")[0].clone();
    assert_eq!((s.dropped, s.asked(), s.done.len()), (6, 8, 1), "{s:?}");
    let after = waits(&t);
    assert_eq!((after.len(), after.get(mine)), (7, Some(route)), "{after:?}");
    assert_eq!(after.values().filter(|r| r.starts_with("e2e4,")).count(), 6, "{after:?}");
    // Back to 1. Nf3: it may ask again for what it took back.
    t.land_nodes(&key, "g1f3", 95, 8_000_000_000);
    hand.on(400);
    sweeper.tick();
    let s = sweeper.of("ana")[0].clone();
    assert_eq!((s.dropped, s.asked()), (12, 8), "{s:?}");
    assert_eq!(waits(&t).values().filter(|r| r.starts_with("g1f3,")).count(), 7);
}

/// The sweep's own position is solved: nothing it asked for stays in the
/// queue, but what its owner asked for by hand.
#[test]
fn a_solved_line_sweep_leaves_nothing_in_the_queue() {
    let mut t = server();
    // No capture that wins at once, so the first search leaves it open.
    let fen = "7k/6p1/8/8/8/8/P7/4K3 w - - 0 1";
    assert_eq!(t.send(&post("/atomicdb/fen/", &[("fen", fen)], None)).status, 302);
    let key = T::key_of(fen);
    let (sweeper, hand) = t.with_sweeps();
    let form = [("action", "start"), ("cap", "8"), ("route", "")];
    assert_eq!(t.send(&post(&format!("/atomicdb/line-sweep/{key}/"), &form, Some("ana-session"))).status, 200);
    sweeper.tick();
    t.work("a2a4");
    hand.on(30);
    sweeper.tick();
    let waits = |t: &T| t.tasks_of("ana").into_iter().filter(|x| x.state == av2_queue::TState::Pending).map(|x| x.pos).collect::<Vec<_>>();
    // The four replies to 1. a4.
    assert_eq!(waits(&t).len(), 4);
    let a4 = t.edge(&key, "a2a4").unwrap();
    let by_hand = t.edge(&a4, "h8h7").unwrap();
    assert_eq!(t.send(&post(&format!("/atomicdb/request/{by_hand}/"), &[("route", "")], Some("ana-session"))).status, 200);
    // A table solves it.
    let won = av2_prepare::tb::PreparedTb {
        key: av2_model::Key::of_canonical_fen(fen),
        fen: fen.into(),
        wdl: 2,
        dtz: None,
        dtz_verified: false,
        mate: None,
        own: true,
    };
    let input = av2_server::maintenance::MaintInput::OwnTables { now: 0, rows: vec![(t.id_of(&key), won)] };
    assert!(t.st.write(av2_server::pipeline::PipelineInput::Maint(Box::new(input))).is_ok());
    t.settle();
    hand.on(30);
    sweeper.tick();
    let s = sweeper.of("ana")[0].clone();
    assert_eq!((s.running(), s.dropped), (false, 3), "{s:?}");
    assert_eq!(waits(&t), [t.id_of(&by_hand).0]);
}

/// The thread does not wait for its next turn when a result comes in.
#[test]
fn a_result_wakes_the_line_sweep_up() {
    let mut t = server();
    let key = t.start();
    let (sweeper, hand) = t.with_sweeps();
    api::line_sweep::spawn(sweeper.clone(), std::time::Duration::from_secs(3_600)).unwrap();
    let form = [("action", "start"), ("cap", "8"), ("route", "")];
    assert_eq!(t.send(&post(&format!("/atomicdb/line-sweep/{key}/"), &form, Some("ana-session"))).status, 200);
    assert_eq!(t.tasks_of("ana").len(), 1, "a new sweep starts at once");
    hand.on(30);
    let (pos, _) = t.work("g1f3");
    sweeper.result(pos + 1_000);
    assert_eq!(t.tasks_of("ana").len(), 1, "not a position of a sweep");
    sweeper.result(pos);
    assert_eq!(t.tasks_of("ana").len(), 8);
}

/// Only the leaves (seaside_cliff and Max, 29-Dec-2026): it verifies the line
/// one move at a time, until the eval is not below the number.
#[test]
fn a_sweep_verifies_the_leaves_one_move_at_a_time() {
    let mut t = server();
    t.start();
    let line = ["g1f3", "f7f6", "e2e3", "e7e5", "f1b5"];
    let mut fens = vec![START.to_string()];
    for m in line {
        fens.push(av2_chess::apply_move(fens.last().unwrap(), m).unwrap());
    }
    let keys: Vec<String> = fens.iter().map(|f| T::key_of(f)).collect();
    // The first search gives four moves of the line, the others the next one;
    // after the last move the eval is above the number.
    let answer = |fen: &str| {
        let i = keys.iter().position(|k| *k == T::key_of(fen)).expect("a position of the line");
        let pv = match i {
            0 => line[..4].to_vec(),
            5 => vec!["a7a6"],
            _ => vec![line[i]],
        };
        (pv.into_iter().map(str::to_string).collect(), if i == 5 { 700 } else { 20 })
    };
    let (sweeper, hand) = t.with_sweeps();
    let path = format!("/atomicdb/line-sweep/{}/", keys[0]);
    let form = [("action", "start"), ("cap", "50"), ("replies", "0"), ("weak", "6"), ("route", "")];
    let r = t.send(&post(&path, &form, Some("ana-session")));
    assert_eq!((r.status, body(&r)["sweep"]["weak_cp"].as_i64(), body(&r)["sweep"]["replies"].as_bool()), (200, Some(600), Some(false)));
    sweeper.tick();
    assert_eq!(t.tasks_of("ana").len(), 1, "no search yet: the position itself");
    t.work_by(answer);
    // Another order of moves reaches the third position of the line: it was
    // searched already, so the sweep goes on after it.
    let before = t.walk(&["e2e3", "f7f6", "g1f3"]);
    assert_eq!(before, keys[3]);
    t.land_nodes(&before, "e7e5", -30, 8_000_000);
    // What it would do now, for the page.
    let look = |t: &T, form: &[(&str, &str)]| {
        let mut look = get(&path, form);
        look.headers.push(("cookie".into(), cookies(Some("ana-session"))));
        body(&t.send(&look))
    };
    let p = look(&t, &[("replies", "0"), ("weak", "6")]);
    assert_eq!((p["requests"].as_i64(), p["ends"].as_i64(), p["checks"].as_i64()), (Some(0), Some(1), Some(1)), "{p}");
    // A number to pick: the leaf is at +0.20.
    let p = look(&t, &[("limits", "leaves")]);
    assert_eq!((p["limits"].clone(), p["complete"].as_bool()), (serde_json::json!([{"limit_cp": 50, "leaves": 1}]), Some(true)), "{p}");
    for (i, n) in [1, 2, 4, 5].into_iter().enumerate() {
        hand.on(30);
        sweeper.tick();
        let tasks = t.tasks_of("ana");
        let last = tasks.last().unwrap();
        assert_eq!((tasks.len(), last.route.clone()), (i + 2, line[..n].join(",")));
        assert!(last.background && last.budget == 64_000_000, "{last:?}");
        // Its file reads back as it was.
        assert_eq!(t.sweeper(&hand).of("ana")[0], sweeper.of("ana")[0]);
        t.work_by(answer);
    }
    hand.on(30);
    sweeper.tick();
    let s = sweeper.of("ana")[0].clone();
    assert_eq!((s.state.as_str(), s.asked(), s.done.len()), ("finished", 5, 5), "{s:?}");
}

/// A request its owner withdraws is not asked for again, and the sweep ends
/// when nothing else is left.
#[test]
fn a_withdrawn_request_stays_withdrawn() {
    let mut t = server();
    let key = t.start();
    let (sweeper, hand) = t.with_sweeps();
    sweeper
        .start(
            "ana",
            &key,
            t.st.reader.read(|g| av2_model::GraphRead::lookup(g, &av2_model::Key::from_hex(&key).unwrap().fingerprint())).unwrap().0,
            "",
            Goal::replies(None),
            50,
        )
        .unwrap();
    sweeper.tick();
    let task = t.tasks_of("ana")[0].id;
    let now = hand.0.load(std::sync::atomic::Ordering::SeqCst);
    t.st.write(av2_server::pipeline::PipelineInput::Queue(Box::new(av2_queue::Input::Withdraw { now, account: "ana".into(), task })))
        .map_err(|_| "busy")
        .unwrap();
    t.settle();
    hand.on(60);
    sweeper.tick();
    assert!(sweeper.of("ana")[0].running());
    hand.on(700);
    sweeper.tick();
    let s = sweeper.of("ana")[0].clone();
    assert_eq!((s.state.as_str(), s.asked()), ("finished", 1), "{s:?}");
    assert!(t.live_tasks(&key).is_empty());
}

/// "Stop after this search": the owner alone, his own workers alone; the
/// other answers of the door.
#[test]
fn a_worker_is_stopped_by_its_owner() {
    let t = server();
    let path = "/atomicdb/worker-stop/";
    let mine = |who| {
        let mut r = get(path, &[]);
        r.headers.push(("cookie".into(), cookies(Some(who))));
        body(&t.send(&r))["stopping"].clone()
    };
    assert_eq!(t.send(&get(path, &[])).status, 403);
    assert_eq!(t.send(&post(path, &[("machine", "pc"), ("action", "stop")], None)).status, 403);
    for bad in [vec![("action", "stop")], vec![("machine", "pc")], vec![("machine", "pc"), ("action", "burn")]] {
        assert_eq!(t.send(&post(path, &bad, Some("ana-session"))).status, 400, "{bad:?}");
    }
    let r = body(&t.send(&post(path, &[("machine", "pc#1"), ("action", "stop")], Some("ana-session"))));
    assert_eq!((r["account"].as_str(), r["stopping"][0].as_str()), (Some("ana"), Some("pc#1")));
    assert_eq!((mine("ana-session").as_array().unwrap().len(), mine("boss-session").as_array().unwrap().len()), (1, 0));
    // A whole computer at once.
    let all = |action| post(path, &[("machine", "box#0\nbox#1"), ("action", action)], Some("ana-session"));
    assert_eq!(body(&t.send(&all("stop")))["stopping"], serde_json::json!(["box#0", "box#1", "pc#1"]));
    assert_eq!(body(&t.send(&all("go")))["stopping"], serde_json::json!(["pc#1"]));
    // Somebody else's click changes nothing.
    t.send(&post(path, &[("machine", "pc#1"), ("action", "go")], Some("boss-session")));
    let now = t.st.now();
    assert!(t.st.stops.told("ana", "pc#1", None, now) && !t.st.stops.told("ana", "pc#2", None, now));
    let lease = |machine| {
        let form = [("machine", machine), ("worker_build", "2147483647"), ("lease_session", "s")];
        body(&t.send(&post("/atomicdb/api/lease", &form, Some("ana-session"))))
    };
    assert_eq!(lease("pc#1"), serde_json::json!({"tasks": [], "stop": true}));
    assert!(lease("pc#2").get("stop").is_none());
    t.send(&post(path, &[("machine", "pc#1"), ("action", "go")], Some("ana-session")));
    assert!(!t.st.stops.told("ana", "pc#1", None, now) && mine("ana-session").as_array().unwrap().is_empty());
}

// ------------------------------------------------------------ quick looks

/// `AV2_LOOK_BLOCKS` (Max and jean_heibig, 29-Dec-2026): the replies nobody
/// searched under an open position go out in blocks, what a worker saw is
/// kept outside the tree, and a mate counts only when its moves check.
#[test]
fn quick_looks_at_the_replies_nobody_searched() {
    use av2_model::GraphRead;
    use av2_server::api::looks::LookBlocks;
    use av2_store::looks::Look;
    let t = server();
    // 3.Nxf7 blows up the black king unless Black does something about it.
    let key = t.walk(&["g1f3", "a7a6", "f3g5"]);
    t.land(&key, "f7f6", 300);
    let dir = tempfile::tempdir().unwrap();
    let reader = t.st.svc.reader();
    let open = || LookBlocks::open(dir.path(), 3, 10_000).unwrap();
    let read = |b: &LookBlocks| b.take("ana", 0).map(|j| body(&Resp::json(200, &j)));
    let b = open();
    assert!(read(&b).is_none(), "nothing before the walk");
    while b.step(&reader, 0) {}

    let mut kids = Vec::new();
    reader.read(|v| v.children(t.id_of(&key), &mut kids));
    let first = read(&b).unwrap();
    assert_eq!((&first["nodes"], first["fens"].as_array().unwrap().len()), (&serde_json::json!(10_000), 3));
    let fens: Vec<String> = first["fens"].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()).collect();
    let ids: Vec<u64> = fens.iter().map(|f| t.id_of(&T::key_of(f)).0).collect();
    let lost = |fen: &str| av2_chess::mate::verify_mate_pv(fen, &["g5f7"], true, &mut av2_chess::mate::Steps::unlimited()).unwrap();
    let said: Vec<serde_json::Value> = fens.iter().map(|f| if lost(f) { "g5f7".into() } else { (-45).into() }).collect();
    let answer = |seen: serde_json::Value| serde_json::json!({ "block": first["block"], "seen": seen }).to_string();
    // Somebody else's block, another length, no JSON: nothing is kept.
    assert!(!b.answer("boss", &answer(said.clone().into())));
    assert!(!b.answer("ana", &answer(serde_json::json!([1]))));
    assert!(!b.answer("ana", "nonsense"));
    assert_eq!(b.counts().looked, 0);
    assert!(b.answer("ana", &answer(said.clone().into())));
    assert!(!b.answer("ana", &answer(said.clone().into())), "only once");
    for ((id, fen), s) in ids.iter().zip(&fens).zip(&said) {
        assert_eq!(b.looks().get(*id), Some(if s.is_string() { Look::Mate(1) } else { Look::Eval(-45) }), "{fen}");
        assert!(reader.read(|v| v.core(av2_model::PosId(*id)).is_open()), "the tree is as it was");
    }

    // A mate that is none, a move that is none, and nothing at all.
    let second = read(&b).unwrap();
    let seen = serde_json::json!(["g5h7", "g5f7 zz", null]);
    assert!(b.answer("ana", &serde_json::json!({ "block": second["block"], "seen": seen }).to_string()));
    assert_eq!((b.counts().given, b.counts().answered, b.counts().looked), (2, 2, 3));

    // After a restart the walk goes on behind the last block given, and what
    // has a look is not asked again.
    // An answer that comes only now belongs to no block of this server.
    b.save();
    drop(b);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let b = open();
    assert_eq!(b.counts().looked, 3);
    while b.step(&reader, 0) {}
    let mut rest = Vec::new();
    while let Some(block) = read(&b) {
        assert!(block["block"].as_u64() > second["block"].as_u64());
        rest.extend(block["fens"].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()));
    }
    assert!(!rest.is_empty() && rest.iter().all(|f| !fens.contains(f)));
    let mates = std::fs::read_to_string(dir.path().join("mates.txt")).unwrap();
    assert_eq!(mates.lines().count(), said.iter().filter(|s| s.is_string()).count());
    assert!(mates.lines().all(|l| l.ends_with(" g5f7")), "{mates}");

    // The replies a search looked at itself: once its landing is over.
    let e = kids.last().unwrap();
    let evals = [serde_json::json!([e.mv.to_uci(), "cp", 512]), serde_json::json!(["a1a8", "cp", 9])];
    b.after_search(t.id_of(&key).0, &evals, 0);
    b.step(&reader, 1_000);
    assert_ne!(b.looks().get(e.child.0), Some(Look::Eval(512)));
    b.step(&reader, 120_000);
    assert_eq!(b.looks().get(e.child.0), Some(Look::Eval(512)));
}

/// The replies below a position whose own search shows a mate go first, also
/// over a restart, and the others follow (Max, 29-Dec-2026).
#[test]
fn quick_looks_begin_where_a_search_saw_a_mate() {
    use av2_model::GraphRead;
    use av2_server::api::looks::LookBlocks;
    let t = server();
    let plain = t.walk(&["g1f3", "a7a6", "f3g5"]);
    t.land(&plain, "f7f6", 300);
    let mate = t.walk(&["g1f3", "b7b6", "f3g5"]);
    t.land_pv(&mate, &["a7a6", "g5f7"], 9_999, 128_000_000);
    let reader = t.st.svc.reader();
    let below = |key: &str| {
        let mut kids = Vec::new();
        reader.read(|v| {
            kids.clear();
            let id = t.id_of(key);
            assert!(v.core(id).is_open() && v.core(id).eval().is_some());
            v.children(id, &mut kids);
            kids.retain(|e| v.core(e.child).is_open() && v.core(e.child).eval().is_none());
        });
        kids.iter().map(|e| e.child.0).collect::<std::collections::HashSet<u64>>()
    };
    let (mates, others) = (below(&mate), below(&plain));
    assert!(mates.len() > 6 && others.len() > 6 && mates.is_disjoint(&others));

    let dir = tempfile::tempdir().unwrap();
    let open = || LookBlocks::open(dir.path(), 2, 10_000).unwrap();
    let read = |b: &LookBlocks| {
        let said = body(&Resp::json(200, &b.take("ana", 0)?));
        let fens: Vec<String> = said["fens"].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()).collect();
        let seen: Vec<i64> = vec![-45; fens.len()];
        assert!(b.answer("ana", &serde_json::json!({ "block": said["block"], "seen": seen }).to_string()));
        Some(fens.iter().map(|f| t.id_of(&T::key_of(f)).0).collect::<Vec<u64>>())
    };
    let b = open();
    while b.step(&reader, 0) {}
    let mut got = read(&b).unwrap();
    // Every block is made, but the round is not over before its last one is
    // given: a restart makes the others again.
    assert_eq!(b.counts().first, t.id_of(&mate).0);
    b.save();
    drop(b);
    let b = open();
    while b.step(&reader, 0) {}
    while let Some(more) = read(&b) {
        got.extend(more);
    }
    assert_eq!(b.counts().first, u64::MAX);
    assert!(got[..mates.len()].iter().all(|id| mates.contains(id)), "{got:?}");
    let all: std::collections::HashSet<u64> = got.iter().copied().collect();
    assert_eq!(all.len(), got.len(), "nothing twice");
    // The walk gives whole blocks only, so one reply may wait for the next.
    assert!(all.len() + 1 >= mates.union(&others).count());
    // Everything has its look now, so the walk asks for none of it again.
    b.save();
    drop(b);
    let path = dir.path().join("state.json");
    let mut state: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    (state["first"], state["cursor"]) = (0.into(), 0.into());
    std::fs::write(&path, state.to_string()).unwrap();
    let b = open();
    while b.step(&reader, 0) {}
    assert!(read(&b).is_none());
}
