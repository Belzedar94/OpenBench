//! Games of Alice Atomic between two people: v1's `test_funquests_games.py`
//! (GameFlowTests, AccountsAndLimitsTests) at the decision level, and the
//! answers v1 gave on production replayed byte for byte
//! (`tests/data/v1_api_golden.json`, recorded on 29-Nov-2026).

use av2_alice::game::{self, Answer, Game, Games, Request, StateReply, state_reply};
use av2_alice::rules;

const T0: i64 = 1_795_000_000_000;

struct Pair {
    games: Games,
    wt: String,
    bt: String,
    now: i64,
    /// The row the create logged.
    created: Game,
}

fn token_of(url: &str) -> String {
    url.trim_end_matches('/').rsplit('/').next().unwrap().to_string()
}

impl Pair {
    fn new() -> Pair {
        Pair::with_tokens("w".repeat(24).as_str(), "b".repeat(24).as_str(), "white")
    }

    fn with_tokens(white: &str, black: &str, color: &str) -> Pair {
        let mut games = Games::default();
        let (a, row) = games.apply(&Request::Create {
            now: T0,
            color: color.into(),
            white_token: white.into(),
            black_token: black.into(),
            name: String::new(),
            ip: None,
        });
        assert_eq!(a.status(), 201);
        let created = row.expect("the create logs its row");
        let Answer::Created { your_url, invite_url, color: c } = a else { panic!() };
        assert_eq!(c, color);
        let (mine, theirs) = (token_of(&your_url), token_of(&invite_url));
        let (wt, bt) = if color == "white" { (mine, theirs) } else { (theirs, mine) };
        Pair { games, wt, bt, now: T0, created }
    }

    fn tick(&mut self) -> i64 {
        self.now += 1000;
        self.now
    }

    fn join(&mut self, token: &str) -> Answer {
        let now = self.tick();
        self.games.apply(&Request::Join { now, token: token.into(), name: String::new() }).0
    }

    fn mv(&mut self, token: &str, text: &str, ply: Option<&str>) -> Answer {
        let now = self.tick();
        self.games.apply(&Request::Move { now, token: token.into(), text: text.into(), ply: ply.map(str::to_string) }).0
    }

    fn draw(&mut self, token: &str, action: &str) -> Answer {
        let now = self.tick();
        self.games.apply(&Request::Draw { now, token: token.into(), action: action.into() }).0
    }

    fn resign(&mut self, token: &str) -> Answer {
        let now = self.tick();
        self.games.apply(&Request::Resign { now, token: token.into() }).0
    }

    fn start(&mut self) -> Answer {
        let (w, b) = (self.wt.clone(), self.bt.clone());
        self.join(&w);
        self.join(&b)
    }

    fn w(&self) -> String {
        self.wt.clone()
    }
    fn b(&self) -> String {
        self.bt.clone()
    }
}

fn game_of(a: &Answer) -> (&Game, char) {
    match a {
        Answer::Game { game, color, .. } => (game, *color),
        other => panic!("not a game: {other:?}"),
    }
}

fn sre(a: &Answer) -> (String, String, String) {
    let (g, _) = game_of(a);
    (g.state.clone(), g.result.clone(), g.reason.clone())
}

#[test]
fn the_game_waits_for_the_second_player() {
    let mut p = Pair::new();
    let (w, b) = (p.w(), p.b());
    let a = p.join(&w);
    let (g, you) = game_of(&a);
    assert_eq!((g.state.as_str(), you), ("waiting", 'w'));
    assert!(a.body().contains(&format!("\"invite_url\": \"/atomicdb/fun/alice-atomic/play/{b}/\"")));
    assert_eq!(p.mv(&w, "Ae2e4", None).status(), 409);
    let a = p.join(&b);
    let (g, you) = game_of(&a);
    assert_eq!((g.state.as_str(), you), ("live", 'b'));
    assert!(!a.body().contains("invite_url"));
}

#[test]
fn moves_are_checked_and_played_in_turn() {
    let mut p = Pair::new();
    p.start();
    let (w, b) = (p.w(), p.b());
    assert_eq!(p.mv(&b, "Ae7e5", None).status(), 409);
    assert_eq!(p.mv(&w, "Ae2e5", None).status(), 400);
    let a = p.mv(&w, "Ae2e4", Some("0"));
    assert_eq!(a.status(), 200);
    let (g, _) = game_of(&a);
    assert_eq!(g.moves, "Ae2e4");
    assert_eq!(g.ply, 1);
    assert_eq!(g.afen, rules::to_afen(&rules::play(&rules::start_state(), "Ae2e4").unwrap()));
    assert_eq!(p.mv(&b, "Ae7e5", Some("0")).status(), 409);
    assert_eq!(p.mv(&b, "Ae7e5", Some("1")).status(), 200);
}

#[test]
fn polling_answers_small_when_nothing_changed() {
    let mut p = Pair::new();
    let a = p.start();
    let (g, color) = game_of(&a);
    let version = g.version;
    match state_reply(g, color, Some(&version.to_string()), None) {
        StateReply::Unchanged { body, .. } => assert_eq!(body, format!("{{\"version\": {version}, \"changed\": false}}")),
        _ => panic!(),
    }
    assert!(matches!(state_reply(g, color, None, Some(&format!("\"{version}\""))), StateReply::NotModified { .. }));
    let w = p.w();
    p.mv(&w, "Ae2e4", None);
    let b = p.b();
    let (g, color) = p.games.find(&b).unwrap();
    match state_reply(g, color, Some(&version.to_string()), None) {
        StateReply::Full(a) => {
            let (g, _) = game_of(&a);
            assert_eq!(g.moves, "Ae2e4");
            assert!(g.version > version);
        }
        _ => panic!(),
    }
}

#[test]
fn resigning_ends_the_game() {
    let mut p = Pair::new();
    p.start();
    let (w, b) = (p.w(), p.b());
    assert_eq!(sre(&p.resign(&b)), ("finished".into(), "1-0".into(), "resignation".into()));
    assert_eq!(p.mv(&w, "Ae2e4", None).status(), 409);
}

#[test]
fn a_draw_offer_can_be_accepted_or_declined() {
    let mut p = Pair::new();
    p.start();
    let (w, b) = (p.w(), p.b());
    assert_eq!(game_of(&p.draw(&w, "offer")).0.draw_offer, "w");
    assert_eq!(p.draw(&w, "accept").status(), 409);
    assert_eq!(game_of(&p.draw(&b, "decline")).0.draw_offer, "");
    p.draw(&w, "offer");
    assert_eq!(sre(&p.draw(&b, "accept")), ("finished".into(), "1/2-1/2".into(), "agreement".into()));
}

#[test]
fn a_move_answers_a_draw_offer_with_no() {
    let mut p = Pair::new();
    p.start();
    let (w, b) = (p.w(), p.b());
    p.draw(&w, "offer");
    assert_eq!(game_of(&p.mv(&w, "Ae2e4", None)).0.draw_offer, "w");
    let a = p.mv(&b, "Ae7e5", None);
    assert_eq!(game_of(&a).0.draw_offer, "");
    assert_eq!(game_of(&a).0.state, "live");
}

#[test]
fn offering_back_a_standing_offer_agrees_to_it() {
    let mut p = Pair::new();
    p.start();
    let (w, b) = (p.w(), p.b());
    p.draw(&w, "offer");
    let a = p.draw(&b, "offer");
    assert_eq!((game_of(&a).0.result.as_str(), game_of(&a).0.reason.as_str()), ("1/2-1/2", "agreement"));
}

#[test]
fn withdrawing_an_offer() {
    let mut p = Pair::new();
    p.start();
    let (w, b) = (p.w(), p.b());
    assert_eq!(p.draw(&w, "withdraw").status(), 409);
    p.draw(&w, "offer");
    assert_eq!(p.draw(&b, "withdraw").status(), 409);
    assert_eq!(game_of(&p.draw(&w, "withdraw")).0.draw_offer, "");
}

#[test]
fn threefold_repetition_is_a_draw() {
    let mut p = Pair::new();
    p.start();
    let (w, b) = (p.w(), p.b());
    let shuffle = [(&w, "Ab1c3"), (&b, "Ag8f6"), (&w, "Bc3b1"), (&b, "Bf6g8")];
    let mut last = None;
    for (token, text) in shuffle.iter().chain(shuffle.iter()) {
        last = Some(p.mv(token, text, None));
    }
    assert_eq!(sre(&last.unwrap()), ("finished".into(), "1/2-1/2".into(), "repetition".into()));
}

#[test]
fn blowing_up_the_king_ends_the_game() {
    let mut p = Pair::new();
    p.start();
    let w = p.w();
    let (g, _) = p.games.find(&w).unwrap();
    let mut g = g.clone();
    g.afen = "8/5p2/8/7Q/8/8/8/4K3|4k3/8/8/8/8/8/8/8 w - - 0 1".into();
    p.games.upsert(g);
    assert_eq!(sre(&p.mv(&w, "Ah5f7", None)), ("finished".into(), "1-0".into(), "explosion".into()));
}

#[test]
fn a_game_nobody_moves_in_for_a_day_is_abandoned() {
    let mut p = Pair::new();
    p.start();
    let w = p.w();
    let (g, _) = p.games.find(&w).unwrap();
    let mut g = g.clone();
    g.updated = p.now - 25 * 3600 * 1000;
    let version = g.version;
    p.games.upsert(g);
    // The state endpoint asks the writer to expire it.
    let now = p.tick();
    assert!(p.games.find(&w).unwrap().0.expires(now));
    let (a, row) = p.games.apply(&Request::Expire { now, token: w.clone() });
    let (g, _) = game_of(&a);
    assert_eq!(g.state, "abandoned");
    assert_eq!(g.version, version + 1);
    assert!(row.is_some());
    // `updated` is not touched by the abandonment (v1 `_expire`).
    assert_eq!(g.updated, p.now - 1000 - 25 * 3600 * 1000);
    assert_eq!(p.mv(&w, "Ae2e4", None).status(), 409);
    // Expiring again changes nothing.
    let now = p.tick();
    assert!(p.games.apply(&Request::Expire { now, token: w }).1.is_none());
}

#[test]
fn a_move_on_a_stale_game_abandons_it_and_says_so() {
    let mut p = Pair::new();
    p.start();
    let w = p.w();
    let mut g = p.games.find(&w).unwrap().0.clone();
    g.updated = p.now - 25 * 3600 * 1000;
    p.games.upsert(g);
    let now = p.tick();
    let (a, row) = p.games.apply(&Request::Move { now, token: w, text: "Ae2e4".into(), ply: None });
    assert_eq!(a.status(), 409);
    assert!(a.body().ends_with("\"error\": \"This game was abandoned.\"}"));
    assert_eq!(row.unwrap().state, "abandoned");
}

#[test]
fn an_unknown_token_is_a_404() {
    let mut p = Pair::new();
    let x = "x".repeat(24);
    assert!(p.games.find(&x).is_none());
    let a = p.mv(&x, "Ae2e4", None);
    assert_eq!((a.status(), a.body().as_str()), (404, r#"{"error": "No such game."}"#));
    // `_find` refuses empty and over-long tokens outright.
    assert!(p.games.find("").is_none());
    assert!(p.games.find(&"w".repeat(33)).is_none());
}

#[test]
fn signed_in_players_are_shown_by_name() {
    let mut games = Games::default();
    let (a, _) = games.apply(&Request::Create {
        now: T0,
        color: "black".into(),
        white_token: "a".repeat(24),
        black_token: "b".repeat(24),
        name: "alice".into(),
        ip: None,
    });
    let Answer::Created { color, your_url, invite_url } = a else { panic!() };
    assert_eq!(color, "black");
    let (a, _) = games.apply(&Request::Join { now: T0 + 1, token: token_of(&your_url), name: "alice".into() });
    assert_eq!(game_of(&a).0.black_name, "alice");
    let (a, _) = games.apply(&Request::Join { now: T0 + 2, token: token_of(&invite_url), name: "bob".into() });
    assert_eq!(game_of(&a).0.white_name, "bob");
    assert_eq!(game_of(&a).1, 'w');
}

#[test]
fn a_bad_colour_is_refused() {
    let mut games = Games::default();
    let (a, row) = games.apply(&Request::Create {
        now: T0,
        color: "green".into(),
        white_token: "a".repeat(24),
        black_token: "b".repeat(24),
        name: String::new(),
        ip: None,
    });
    assert_eq!((a.status(), a.body().as_str(), row), (400, r#"{"error": "Pick white, black or random."}"#, None));
}

#[test]
fn new_games_from_one_address_are_capped() {
    let mut games = Games::default();
    let create = |games: &mut Games, n: usize, ip: &str, now: i64| {
        games
            .apply(&Request::Create {
                now,
                color: "white".into(),
                white_token: format!("w{n:023}"),
                black_token: format!("b{n:023}"),
                name: String::new(),
                ip: Some(ip.into()),
            })
            .0
    };
    for n in 0..game::CREATE_LIMIT_PER_HOUR {
        assert_eq!(create(&mut games, n, "10.1.2.3", T0 + n as i64).status(), 201);
    }
    let refused = create(&mut games, 100, "10.1.2.3", T0 + 100);
    assert_eq!(refused.status(), 429);
    assert_eq!(refused.body(), r#"{"error": "Too many new games from here in the last hour. Try again a bit later."}"#);
    assert_eq!(create(&mut games, 101, "10.9.9.9", T0 + 101).status(), 201);
    // An hour after the first ones, the address may create again.
    assert_eq!(create(&mut games, 102, "10.1.2.3", T0 + 3_600_000 + 1).status(), 201);
    // The ids follow v1's sequence.
    assert_eq!(games.len(), game::CREATE_LIMIT_PER_HOUR + 2);
    assert!(games.get(1).is_some() && games.get(games.len() as u64).is_some());
}

#[test]
fn a_taken_token_asks_for_new_ones() {
    let mut p = Pair::new();
    let w = p.w();
    let (a, row) = p.games.apply(&Request::Create {
        now: T0,
        color: "white".into(),
        white_token: w,
        black_token: "z".repeat(24),
        name: String::new(),
        ip: None,
    });
    assert_eq!((a, row), (Answer::TokenTaken, None));
}

#[test]
fn rows_round_trip_and_replay() {
    let mut p = Pair::new();
    let mut log = Vec::new();
    let (w, b) = (p.w(), p.b());
    for r in [
        Request::Join { now: T0 + 1, token: w.clone(), name: "ann".into() },
        Request::Join { now: T0 + 2, token: b.clone(), name: String::new() },
        Request::Move { now: T0 + 3, token: w.clone(), text: " Ae2e4 ".into(), ply: Some("0".into()) },
        Request::Draw { now: T0 + 4, token: b.clone(), action: "offer".into() },
        Request::Resign { now: T0 + 5, token: w.clone() },
    ] {
        if let (_, Some(row)) = p.games.apply(&r) {
            log.push(row.to_row());
        }
    }
    assert_eq!(log.len(), 5);
    let mut replayed = Games::default();
    let first = p.games.find(&w).unwrap().0.clone();
    replayed.upsert(p.created.clone());
    for row in &log {
        replayed.upsert_row(row);
    }
    assert_eq!(replayed, p.games);
    let g = replayed.find(&b).unwrap().0;
    assert_eq!((g.moves.as_str(), g.result.as_str(), g.version), ("Ae2e4", "0-1", 6));
    // A projection row stores booleans as 0/1 and the address may be null.
    let mut r = first.to_row();
    r.insert("white_joined".into(), serde_json::json!(1));
    r.insert("creator_ip".into(), serde_json::Value::Null);
    let back = Game::from_row(&r).unwrap();
    assert!(back.white_joined && back.creator_ip.is_none());
}

// -- v1's answers on production, byte for byte ------------------------------------

#[derive(serde::Deserialize)]
struct Recorded {
    status: u16,
    etag: Option<String>,
    body: String,
}

#[derive(serde::Deserialize)]
struct Golden {
    white_token: String,
    black_token: String,
    responses: std::collections::BTreeMap<String, Recorded>,
}

/// The sequence `record_alice.ps1` played on production on 29-Nov-2026
/// (one game: create, both joins, refusals, moves, draw offers, resignation),
/// replayed through the decisions with v1's tokens: every status, ETag and
/// body is v1's.
#[test]
fn v1_answers_byte_for_byte() {
    let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/v1_api_golden.json")).unwrap();
    let golden: Golden = serde_json::from_str(&text).unwrap();
    let (wt, bt) = (golden.white_token.clone(), golden.black_token.clone());
    let mut games = Games::default();
    let mut now = T0;
    let mut checked = 0;
    let mut check = |name: &str, a: &Answer| {
        let want = &golden.responses[name];
        assert_eq!(a.status(), want.status, "{name}");
        assert_eq!(a.body(), want.body, "{name}");
        assert_eq!(a.etag(), want.etag.clone().filter(|e| !e.is_empty()), "{name}");
        checked += 1;
    };
    let ask = |games: &mut Games, r: Request| games.apply(&r).0;
    let mut tick = || {
        now += 1300;
        now
    };
    let state = |games: &Games, token: &str, since: Option<&str>, inm: Option<&str>| -> (u16, Option<String>, String) {
        let Some((g, color)) = games.find(token) else {
            let a = Answer::Error { status: 404, error: "No such game.".into() };
            return (404, None, a.body());
        };
        match state_reply(g, color, since, inm) {
            StateReply::NotModified { etag } => (304, Some(etag), String::new()),
            StateReply::Unchanged { etag, body } => (200, Some(etag), body),
            StateReply::Full(a) => (a.status(), a.etag(), a.body()),
        }
    };
    let check_state = |name: &str, got: (u16, Option<String>, String)| {
        let want = &golden.responses[name];
        assert_eq!((got.0, got.1, got.2), (want.status, want.etag.clone().filter(|e| !e.is_empty()), want.body.clone()), "{name}");
    };
    check_state("state_unknown", state(&games, &"x".repeat(24), None, None));
    let t = tick();
    check(
        "create_green",
        &ask(
            &mut games,
            Request::Create {
                now: t,
                color: "green".into(),
                white_token: wt.clone(),
                black_token: bt.clone(),
                name: String::new(),
                ip: None,
            },
        ),
    );
    let t = tick();
    check(
        "create_white",
        &ask(
            &mut games,
            Request::Create {
                now: t,
                color: "white".into(),
                white_token: wt.clone(),
                black_token: bt.clone(),
                name: String::new(),
                ip: None,
            },
        ),
    );
    let mv = |token: &str, text: &str, ply: Option<&str>, now: i64| Request::Move {
        now,
        token: token.into(),
        text: text.into(),
        ply: ply.map(str::to_string),
    };
    let draw = |token: &str, action: &str, now: i64| Request::Draw { now, token: token.into(), action: action.into() };
    check("join_white", &ask(&mut games, Request::Join { now: tick(), token: wt.clone(), name: String::new() }));
    check("move_waiting", &ask(&mut games, mv(&wt, "Ae2e4", None, tick())));
    check_state("state_black_before_join", state(&games, &bt, None, None));
    check("join_black", &ask(&mut games, Request::Join { now: tick(), token: bt.clone(), name: String::new() }));
    check_state("state_since_same", state(&games, &bt, Some("2"), None));
    check("move_not_your_turn", &ask(&mut games, mv(&bt, "Ae7e5", None, tick())));
    check("move_illegal", &ask(&mut games, mv(&wt, "Ae2e5", None, tick())));
    check("move_ok", &ask(&mut games, mv(&wt, "Ae2e4", Some("0"), tick())));
    check("move_stale", &ask(&mut games, mv(&bt, "Ae7e5", Some("0"), tick())));
    check_state("state_since_old", state(&games, &bt, Some("2"), None));
    check("draw_offer", &ask(&mut games, draw(&wt, "offer", tick())));
    check("draw_nonsense", &ask(&mut games, draw(&bt, "maybe", tick())));
    check("move_answers_offer", &ask(&mut games, mv(&bt, "Ag8f6", Some("1"), tick())));
    check("draw_offer_again", &ask(&mut games, draw(&wt, "offer", tick())));
    check("draw_decline", &ask(&mut games, draw(&bt, "decline", tick())));
    check("resign_black", &ask(&mut games, Request::Resign { now: tick(), token: bt.clone() }));
    check("move_after_end", &ask(&mut games, mv(&wt, "Ab1c3", None, tick())));
    check_state("state_white_final", state(&games, &wt, None, None));
    check_state("state_if_none_match", state(&games, &wt, None, Some("\"8\"")));
    assert_eq!(checked, 16);
}
