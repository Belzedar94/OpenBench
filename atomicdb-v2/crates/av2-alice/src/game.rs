//! Games of Alice Atomic between two people: v1's `funquests/views.py`
//! endpoints as pure decisions over the `AliceGame` rows.
//!
//! In v2 the rows are writer state (`av2-server`, `alice.rs`): every request
//! that may change a game is one writer input, decided here against
//! [`Games`] (v1's `select_for_update` transaction becomes the writer's
//! serial order), and a changed row is logged whole (`MetaOp::AliceGame`,
//! which the projection upserts into `alice_game`).  The HTTP layer
//! (`av2-web`) supplies what v1 read from the request and the clock: `now`,
//! the two new tokens and the colour chosen for `random`, the account name,
//! the client address.  Decisions are pure: replaying the logged rows gives
//! the same state.
//!
//! The answers are v1's JSON, byte for byte ([`Answer::body`]).

use crate::json::Json;
use crate::rules;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `ABANDON_AFTER`: a game nobody has moved in for a day.
pub const ABANDON_AFTER_MS: i64 = 24 * 3600 * 1000;
pub const CREATE_LIMIT_PER_HOUR: usize = 30;
pub const MAX_PLIES: i64 = 1000;
pub const BASE_URL: &str = "/atomicdb/fun/alice-atomic/";
/// `AliceGame.State`.
pub const WAITING: &str = "waiting";
pub const LIVE: &str = "live";
pub const FINISHED: &str = "finished";
pub const ABANDONED: &str = "abandoned";

/// One `AliceGame` row (v1 column names; times in Unix milliseconds).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Game {
    pub id: u64,
    pub white_token: String,
    pub black_token: String,
    pub white_name: String,
    pub black_name: String,
    pub white_joined: bool,
    pub black_joined: bool,
    pub state: String,
    pub afen: String,
    pub moves: String,
    pub ply: i64,
    pub seen: String,
    pub result: String,
    pub reason: String,
    pub draw_offer: String,
    pub version: i64,
    pub creator_ip: Option<String>,
    pub created: i64,
    pub updated: i64,
}

pub type Row = serde_json::Map<String, serde_json::Value>;

impl Game {
    /// The row as the `alice_game` meta op carries it (v1 column names).
    pub fn to_row(&self) -> Row {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::Object(m)) => m,
            _ => Row::new(),
        }
    }

    /// A row from the meta op or the projection (`alice_game`): booleans may
    /// be stored as 0/1, missing fields take the table's defaults.
    pub fn from_row(r: &Row) -> Option<Game> {
        let s = |k: &str| r.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        let i = |k: &str| r.get(k).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(0);
        let b = |k: &str| r.get(k).is_some_and(|v| v.as_bool().unwrap_or_else(|| v.as_i64().is_some_and(|n| n != 0)));
        let id = r.get("id").and_then(|v| v.as_u64())?;
        let state = s("state");
        Some(Game {
            id,
            white_token: s("white_token"),
            black_token: s("black_token"),
            white_name: s("white_name"),
            black_name: s("black_name"),
            white_joined: b("white_joined"),
            black_joined: b("black_joined"),
            state: if state.is_empty() { WAITING.into() } else { state },
            afen: s("afen"),
            moves: s("moves"),
            ply: i("ply"),
            seen: s("seen"),
            result: s("result"),
            reason: s("reason"),
            draw_offer: s("draw_offer"),
            version: i("version"),
            creator_ip: r.get("creator_ip").and_then(|v| v.as_str()).map(str::to_string),
            created: i("created"),
            updated: i("updated"),
        })
    }

    fn token(&self, color: char) -> &str {
        if color == 'w' { &self.white_token } else { &self.black_token }
    }

    /// `_touch`.
    fn touch(&mut self, now: i64) {
        self.version += 1;
        self.updated = now;
    }

    /// Would `_expire` mark this game abandoned at `now`?
    pub fn expires(&self, now: i64) -> bool {
        (self.state == WAITING || self.state == LIVE) && now - self.updated > ABANDON_AFTER_MS
    }

    /// `_expire`: a game nobody has moved in for a day is abandoned (state,
    /// draw offer and version change; `updated` does not).  Whether it
    /// changed.
    fn expire(&mut self, now: i64) -> bool {
        if self.expires(now) {
            self.state = ABANDONED.into();
            self.draw_offer.clear();
            self.version += 1;
            true
        } else {
            false
        }
    }
}

/// `_link`.
pub fn link(token: &str) -> String {
    format!("{BASE_URL}play/{token}/")
}

/// `_payload`: the game as one side sees it.
pub fn payload(g: &Game, color: char) -> Vec<(&'static str, Json)> {
    let other = if color == 'w' { 'b' } else { 'w' };
    let side = |name: &str, joined: bool| Json::Obj(vec![("name", Json::str(name)), ("joined", Json::Bool(joined))]);
    let mut data = vec![
        ("version", Json::Int(g.version)),
        ("state", Json::str(&g.state)),
        ("afen", Json::str(&g.afen)),
        ("moves", Json::Arr(g.moves.split_whitespace().map(Json::str).collect())),
        ("ply", Json::Int(g.ply)),
        ("result", Json::str(&g.result)),
        ("reason", Json::str(&g.reason)),
        ("draw_offer", Json::str(&g.draw_offer)),
        ("you", Json::str(color.to_string())),
        ("white", side(&g.white_name, g.white_joined)),
        ("black", side(&g.black_name, g.black_joined)),
    ];
    // The side that created the game still has to send the other link.
    let other_joined = if other == 'b' { g.black_joined } else { g.white_joined };
    if g.state == WAITING && !other_joined {
        data.push(("invite_url", Json::str(link(g.token(other)))));
    }
    data
}

/// One request of the game API, with what v1 read from the request and the
/// clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// `api/create`: `color` is the form's (the HTTP layer has replaced
    /// `random` by its pick); the tokens are new (`secrets.token_hex(12)`);
    /// `name` the signed-in account's (cut at 150 characters), else empty;
    /// `ip` the client address (`_client_ip`).
    Create { now: i64, color: String, white_token: String, black_token: String, name: String, ip: Option<String> },
    /// `api/<token>/join`.
    Join { now: i64, token: String, name: String },
    /// The abandonment `api/<token>/state` writes (`_expire` on a read).
    Expire { now: i64, token: String },
    /// `api/<token>/move`: `text` as posted, `ply` the form's (absent: `None`).
    Move { now: i64, token: String, text: String, ply: Option<String> },
    /// `api/<token>/resign`.
    Resign { now: i64, token: String },
    /// `api/<token>/draw`: `offer`, `accept`, `decline` or `withdraw`.
    Draw { now: i64, token: String, action: String },
}

impl Request {
    pub fn now(&self) -> i64 {
        match self {
            Request::Create { now, .. }
            | Request::Join { now, .. }
            | Request::Expire { now, .. }
            | Request::Move { now, .. }
            | Request::Resign { now, .. }
            | Request::Draw { now, .. } => *now,
        }
    }
}

/// What the API answers.  (The game variant is large; answers are built once
/// per request and moved, never stored.)
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    /// `api/create`: 201 `{color, your_url, invite_url}`.
    Created { color: String, your_url: String, invite_url: String },
    /// A bare `{"error": ...}` (400 colour, 429 cap, 404 no such game).
    Error { status: u16, error: String },
    /// `_respond`: the game as `color` sees it, with v1's error when there is
    /// one.
    Game { status: u16, game: Game, color: char, error: Option<String> },
    /// A new token is already a game's (never in practice: 96 random bits);
    /// the HTTP layer draws new ones and asks again.
    TokenTaken,
}

impl Answer {
    pub fn status(&self) -> u16 {
        match self {
            Answer::Created { .. } => 201,
            Answer::Error { status, .. } | Answer::Game { status, .. } => *status,
            Answer::TokenTaken => 503,
        }
    }

    /// The JSON body, as v1's `JsonResponse` writes it.
    pub fn body(&self) -> String {
        match self {
            Answer::Created { color, your_url, invite_url } => {
                Json::Obj(vec![("color", Json::str(color)), ("your_url", Json::str(your_url)), ("invite_url", Json::str(invite_url))])
                    .dumps()
            }
            Answer::Error { error, .. } => Json::Obj(vec![("error", Json::str(error))]).dumps(),
            Answer::Game { game, color, error, .. } => {
                let mut data = payload(game, *color);
                if let Some(e) = error {
                    data.push(("error", Json::str(e)));
                }
                Json::Obj(data).dumps()
            }
            Answer::TokenTaken => Json::Obj(vec![("error", Json::str("Try again."))]).dumps(),
        }
    }

    /// `ETag: "<version>"` and `Cache-Control: no-store` (`_respond` only).
    pub fn etag(&self) -> Option<String> {
        match self {
            Answer::Game { game, .. } => Some(format!("\"{}\"", game.version)),
            _ => None,
        }
    }

    fn no_game() -> Answer {
        Answer::Error { status: 404, error: "No such game.".into() }
    }

    fn game(status: u16, g: &Game, color: char, error: Option<&str>) -> Answer {
        Answer::Game { status, game: g.clone(), color, error: error.map(str::to_string) }
    }
}

/// `api/<token>/state` on a game already found (and expired by the writer
/// if it had to be): v1's answer to `since` and `If-None-Match`.  (Built per
/// poll and consumed at once: the large variant is not boxed.)
#[allow(clippy::large_enum_variant)]
pub enum StateReply {
    /// 304 with the ETag.
    NotModified { etag: String },
    /// 200 `{"version": N, "changed": false}`, with the ETag and `no-store`.
    Unchanged { etag: String, body: String },
    /// 200, the whole game (`_respond`).
    Full(Answer),
}

pub fn state_reply(g: &Game, color: char, since: Option<&str>, if_none_match: Option<&str>) -> StateReply {
    let etag = format!("\"{}\"", g.version);
    if if_none_match == Some(etag.as_str()) {
        return StateReply::NotModified { etag };
    }
    if since == Some(g.version.to_string().as_str()) {
        let body = Json::Obj(vec![("version", Json::Int(g.version)), ("changed", Json::Bool(false))]).dumps();
        return StateReply::Unchanged { etag, body };
    }
    StateReply::Full(Answer::game(200, g, color, None))
}

/// Python's `str.strip()`: Unicode white space plus the separators
/// `\x1c`..`\x1f`.
pub fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// The `AliceGame` table as the writer keeps it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Games {
    games: BTreeMap<u64, Game>,
    tokens: BTreeMap<String, (u64, char)>,
}

impl Games {
    pub fn len(&self) -> usize {
        self.games.len()
    }

    pub fn is_empty(&self) -> bool {
        self.games.is_empty()
    }

    pub fn get(&self, id: u64) -> Option<&Game> {
        self.games.get(&id)
    }

    /// Insert or replace a row (a logged `alice_game` op, a projection row).
    pub fn upsert(&mut self, g: Game) {
        if let Some(old) = self.games.get(&g.id) {
            self.tokens.remove(&old.white_token);
            self.tokens.remove(&old.black_token);
        }
        self.tokens.insert(g.white_token.clone(), (g.id, 'w'));
        self.tokens.insert(g.black_token.clone(), (g.id, 'b'));
        self.games.insert(g.id, g);
    }

    pub fn upsert_row(&mut self, r: &Row) {
        if let Some(g) = Game::from_row(r) {
            self.upsert(g);
        }
    }

    /// `_find`: the game of `token` and the side it plays.
    pub fn find(&self, token: &str) -> Option<(&Game, char)> {
        if token.is_empty() || token.chars().count() > 32 {
            return None;
        }
        let (id, color) = self.tokens.get(token)?;
        Some((self.games.get(id)?, *color))
    }

    /// Decide one request: the answer, and the row to log when it changed.
    pub fn apply(&mut self, req: &Request) -> (Answer, Option<Game>) {
        match req {
            Request::Create { now, color, white_token, black_token, name, ip } => {
                self.create(*now, color, white_token, black_token, name, ip.as_deref())
            }
            Request::Join { now, token, name } => self.with_game(token, |g, color| {
                if g.expire(*now) {
                    return (Answer::game(200, g, color, None), true);
                }
                let name: String = name.chars().take(150).collect();
                let mut changed = false;
                let (joined, slot) =
                    if color == 'w' { (&mut g.white_joined, &mut g.white_name) } else { (&mut g.black_joined, &mut g.black_name) };
                if !*joined {
                    *joined = true;
                    changed = true;
                }
                if !name.is_empty() && slot.is_empty() {
                    *slot = name;
                    changed = true;
                }
                if g.state == WAITING && g.white_joined && g.black_joined {
                    g.state = LIVE.into();
                    changed = true;
                }
                if changed {
                    g.touch(*now);
                }
                (Answer::game(200, g, color, None), changed)
            }),
            Request::Expire { now, token } => self.with_game(token, |g, color| {
                let changed = g.expire(*now);
                (Answer::game(200, g, color, None), changed)
            }),
            Request::Move { now, token, text, ply } => self.with_game(token, |g, color| {
                if let Some(refused) = live_or_error(g, color, *now) {
                    return refused;
                }
                if let Some(expected) = ply.as_deref().filter(|p| !p.is_empty())
                    && expected != g.ply.to_string()
                {
                    return (Answer::game(409, g, color, Some("The game moved on; here it is as it stands.")), false);
                }
                let text = py_strip(text);
                let state = match rules::parse(&g.afen) {
                    Ok(s) => s,
                    Err(_) => return (Answer::Error { status: 500, error: "Server Error".into() }, false),
                };
                if state.turn != color as u8 {
                    return (Answer::game(409, g, color, Some("It is not your turn.")), false);
                }
                let Ok(after) = rules::play(&state, text) else {
                    return (Answer::game(400, g, color, Some("That move is not legal.")), false);
                };
                let mut seen: Vec<String> =
                    if after.halfmove != 0 { g.seen.split_whitespace().map(str::to_string).collect() } else { Vec::new() };
                let key = rules::position_hash(&after);
                seen.push(key.clone());
                g.afen = rules::to_afen(&after);
                g.moves = py_strip(&format!("{} {}", g.moves, text)).to_string();
                g.ply += 1;
                g.seen = seen.join(" ");
                // A move answers the opponent's draw offer with a no.
                if !g.draw_offer.is_empty() && g.draw_offer != color.to_string() {
                    g.draw_offer.clear();
                }
                let mut found = rules::outcome(&after, seen.iter().filter(|k| **k == key).count());
                if found.is_none() && g.ply >= MAX_PLIES {
                    found = Some(("1/2-1/2", "length"));
                }
                if let Some((result, reason)) = found {
                    g.result = result.into();
                    g.reason = reason.into();
                    g.state = FINISHED.into();
                    g.draw_offer.clear();
                }
                g.touch(*now);
                (Answer::game(200, g, color, None), true)
            }),
            Request::Resign { now, token } => self.with_game(token, |g, color| {
                if let Some(refused) = live_or_error(g, color, *now) {
                    return refused;
                }
                g.result = if color == 'w' { "0-1" } else { "1-0" }.into();
                g.reason = "resignation".into();
                g.state = FINISHED.into();
                g.draw_offer.clear();
                g.touch(*now);
                (Answer::game(200, g, color, None), true)
            }),
            Request::Draw { now, token, action } => self.with_game(token, |g, color| {
                if let Some(refused) = live_or_error(g, color, *now) {
                    return refused;
                }
                let me = color.to_string();
                let offer = g.draw_offer.clone();
                let theirs = !offer.is_empty() && offer != me;
                match action.as_str() {
                    // Offering a draw the other side already offered agrees to it.
                    "accept" | "offer" if theirs => {
                        g.result = "1/2-1/2".into();
                        g.reason = "agreement".into();
                        g.state = FINISHED.into();
                        g.draw_offer.clear();
                    }
                    "offer" if offer.is_empty() => g.draw_offer = me.clone(),
                    "decline" if theirs => g.draw_offer.clear(),
                    "withdraw" if offer == me => g.draw_offer.clear(),
                    _ => return (Answer::game(409, g, color, Some("Nothing to do with that.")), false),
                }
                g.touch(*now);
                (Answer::game(200, g, color, None), true)
            }),
        }
    }

    /// Run `f` on a copy of the game of `token`; keep the copy when `f` says
    /// it changed.  An unknown token is v1's 404.
    fn with_game(&mut self, token: &str, f: impl FnOnce(&mut Game, char) -> (Answer, bool)) -> (Answer, Option<Game>) {
        let Some((id, color)) = self.tokens.get(token).copied() else {
            return (Answer::no_game(), None);
        };
        let Some(mut g) = self.games.get(&id).cloned() else {
            return (Answer::no_game(), None);
        };
        let (answer, changed) = f(&mut g, color);
        if changed {
            self.upsert(g.clone());
            (answer, Some(g))
        } else {
            (answer, None)
        }
    }

    fn create(
        &mut self,
        now: i64,
        color: &str,
        white_token: &str,
        black_token: &str,
        name: &str,
        ip: Option<&str>,
    ) -> (Answer, Option<Game>) {
        if color != "white" && color != "black" {
            return (Answer::Error { status: 400, error: "Pick white, black or random.".into() }, None);
        }
        let ip = ip.filter(|i| !i.is_empty());
        if let Some(ip) = ip {
            let hour_ago = now - 3600 * 1000;
            let recent = self.games.values().filter(|g| g.creator_ip.as_deref() == Some(ip) && g.created >= hour_ago).count();
            if recent >= CREATE_LIMIT_PER_HOUR {
                return (
                    Answer::Error { status: 429, error: "Too many new games from here in the last hour. Try again a bit later.".into() },
                    None,
                );
            }
        }
        if white_token == black_token || self.tokens.contains_key(white_token) || self.tokens.contains_key(black_token) {
            return (Answer::TokenTaken, None);
        }
        let start = rules::start_state();
        let mut g = Game {
            id: self.games.keys().next_back().map_or(1, |m| m + 1),
            white_token: white_token.into(),
            black_token: black_token.into(),
            state: WAITING.into(),
            afen: rules::START_AFEN.into(),
            seen: rules::position_hash(&start),
            creator_ip: ip.map(str::to_string),
            created: now,
            updated: now,
            version: 1,
            ..Game::default()
        };
        let name: String = name.chars().take(150).collect();
        if color == "white" {
            (g.white_joined, g.white_name) = (true, name);
        } else {
            (g.black_joined, g.black_name) = (true, name);
        }
        let (mine, theirs) = if color == "white" { (&g.white_token, &g.black_token) } else { (&g.black_token, &g.white_token) };
        let answer = Answer::Created { color: color.into(), your_url: link(mine), invite_url: link(theirs) };
        self.upsert(g.clone());
        (answer, Some(g))
    }
}

/// `_live_or_error` on a game that exists: `Some` refusal (and whether the
/// abandonment changed the row), `None` when the game is live.
fn live_or_error(g: &mut Game, color: char, now: i64) -> Option<(Answer, bool)> {
    if g.expire(now) {
        return Some((Answer::game(409, g, color, Some("This game was abandoned.")), true));
    }
    if g.state == WAITING {
        return Some((Answer::game(409, g, color, Some("Your opponent has not opened their link yet.")), false));
    }
    if g.state != LIVE {
        return Some((Answer::game(409, g, color, Some("This game is over.")), false));
    }
    None
}
