//! The Alice Atomic game between two people (v1 `funquests/views.py`): the
//! page of one side (`fun/alice-atomic/play/<token>/`) and the JSON API
//! (`fun/alice-atomic/api/...`), same URLs, same answers byte for byte.
//!
//! The games are writer state (av2-server `alice.rs`, through the people
//! door).  This side does what v1's views read from the request: the method,
//! Django's CSRF check (the page's script sends `X-CSRFToken`), the account
//! name, the client address (the last `X-Forwarded-For` entry, as v1's
//! `_client_ip`), the clock, and for a new game the two private tokens and
//! the colour drawn for `random`.  The decision and the JSON are
//! `av2_alice`'s.  Reads (the state poll, the page) use the writer's shared
//! copy and only ask the writer when a game is due to be abandoned.
//!
//! Mounted only with a writer, like the other write doors; without one,
//! nginx keeps sending these URLs to Django.

use super::{AppState, Output, Shared, build, busy, csrf_form, pages, respond};
use crate::auth::cookie;
use av2_alice::Answer;
use av2_alice::game::{StateReply, state_reply};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode, Uri, header};
use axum::routing::{any, get};
use std::collections::HashMap;
use std::time::Instant;

const API: &str = "/atomicdb/fun/alice-atomic/api";

pub(super) fn mount(router: Router<Shared>) -> Router<Shared> {
    router
        .route("/atomicdb/fun/alice-atomic/play/{token}/", get(play_page))
        .route(&format!("{API}/create"), any(create))
        .route(&format!("{API}/{{token}}/join"), any(join))
        .route(&format!("{API}/{{token}}/state"), any(state))
        .route(&format!("{API}/{{token}}/move"), any(play_move))
        .route(&format!("{API}/{{token}}/resign"), any(resign))
        .route(&format!("{API}/{{token}}/draw"), any(draw))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `secrets.token_hex(12)`.
fn token_hex() -> String {
    let mut b = [0u8; 12];
    getrandom::getrandom(&mut b).expect("the system's random source");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `_username`: the signed-in account's name, cut at 150 characters.
fn username(s: &AppState, h: &HeaderMap) -> String {
    h.get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| cookie(c, "sessionid"))
        .and_then(|sid| s.sessions.user(sid))
        .map(|u| u.username.chars().take(150).collect())
        .unwrap_or_default()
}

/// `_client_ip`: the last `X-Forwarded-For` entry (our own nginx put it
/// there).  v1 falls back to `REMOTE_ADDR`, which behind nginx is the
/// loopback; without the header no address is recorded and the cap does not
/// apply (v1: `if ip and ...`).
fn client_ip(h: &HeaderMap) -> Option<String> {
    let xff = h.get("x-forwarded-for").and_then(|v| v.to_str().ok())?;
    let last = xff.rsplit(',').next()?.trim();
    (!last.is_empty()).then(|| last.to_string())
}

/// A JSON answer as v1's `JsonResponse` sends it; `_respond` adds the ETag
/// and `no-store`; `Vary: Cookie` where v1 read the session.
fn json(status: u16, body: String, etag: Option<String>, vary_cookie: bool) -> Response<Body> {
    let mut b = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(header::CONTENT_TYPE, "application/json")
        .header("X-Frame-Options", "DENY")
        .header("X-Content-Type-Options", "nosniff");
    if let Some(e) = etag {
        b = b.header(header::ETAG, e).header(header::CACHE_CONTROL, "no-store");
    }
    if vary_cookie {
        b = b.header(header::VARY, "Cookie");
    }
    b.body(Body::from(body)).unwrap_or_default()
}

fn answer(a: &Answer, vary_cookie: bool) -> Response<Body> {
    json(a.status(), a.body(), a.etag(), vary_cookie)
}

/// `HttpResponseNotAllowed` (its empty body, as django-htmlmin leaves it).
fn not_allowed(allow: &'static str) -> Response<Body> {
    Response::builder()
        .status(StatusCode::METHOD_NOT_ALLOWED)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::ALLOW, allow)
        .header("X-Frame-Options", "DENY")
        .body(Body::from("<html><head></head><body></body></html>"))
        .unwrap_or_default()
}

/// POST only, then Django's CSRF check (the middleware runs before the
/// view: a GET gets the 405, a POST without the token the 403).
fn post_form(s: &AppState, method: &Method, h: &HeaderMap, body: &Bytes) -> Result<HashMap<String, String>, Box<Response<Body>>> {
    if method != Method::POST {
        return Err(Box::new(not_allowed("POST")));
    }
    csrf_form(s, h, body)
}

fn ask(s: &AppState, r: av2_alice::Request, vary_cookie: bool) -> Response<Body> {
    let Some(w) = &s.writer else { return busy(crate::write::WriteError::Unsupported) };
    match w.alice(r) {
        Ok(a) => answer(&a, vary_cookie),
        Err(e) => busy(e),
    }
}

/// `api/create` (`color` = white, black or random).
async fn create(State(s): State<Shared>, method: Method, h: HeaderMap, body: Bytes) -> Response<Body> {
    let f = match post_form(&s, &method, &h, &body) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    let Some(w) = &s.writer else { return busy(crate::write::WriteError::Unsupported) };
    let mut color = f.get("color").cloned().unwrap_or_else(|| "white".into());
    if color == "random" {
        let mut b = [0u8; 1];
        getrandom::getrandom(&mut b).expect("the system's random source");
        color = if b[0] & 1 == 0 { "white" } else { "black" }.into();
    }
    let (name, ip) = (username(&s, &h), client_ip(&h));
    // A new token that is already a game's (96 random bits: never) is drawn
    // again.
    for _ in 0..3 {
        let r = av2_alice::Request::Create {
            now: now_ms(),
            color: color.clone(),
            white_token: token_hex(),
            black_token: token_hex(),
            name: name.clone(),
            ip: ip.clone(),
        };
        match w.alice(r) {
            Ok(Answer::TokenTaken) => continue,
            Ok(a) => return answer(&a, true),
            Err(e) => return busy(e),
        }
    }
    answer(&Answer::TokenTaken, true)
}

/// `api/<token>/join`.
async fn join(State(s): State<Shared>, Path(token): Path<String>, method: Method, h: HeaderMap, body: Bytes) -> Response<Body> {
    if let Err(r) = post_form(&s, &method, &h, &body) {
        return *r;
    }
    let name = username(&s, &h);
    ask(&s, av2_alice::Request::Join { now: now_ms(), token, name }, true)
}

/// `api/<token>/state?since=<version>`: a tiny "nothing new" when `since`
/// is the current version, 304 for a matching `If-None-Match`.
async fn state(
    State(s): State<Shared>,
    Path(token): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    method: Method,
    h: HeaderMap,
) -> Response<Body> {
    if method != Method::GET {
        return not_allowed("GET");
    }
    let Some(w) = &s.writer else { return busy(crate::write::WriteError::Unsupported) };
    let Some((mut game, mut color)) = w.alice_game(&token) else {
        return answer(&Answer::Error { status: 404, error: "No such game.".into() }, false);
    };
    let now = now_ms();
    // v1's `_expire` writes on a read: only then is the writer asked.
    if game.expires(now) {
        match w.alice(av2_alice::Request::Expire { now, token }) {
            Ok(Answer::Game { game: g, color: c, .. }) => (game, color) = (g, c),
            Ok(other) => return answer(&other, false),
            Err(e) => return busy(e),
        }
    }
    let inm = h.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok());
    match state_reply(&game, color, q.get("since").map(String::as_str), inm) {
        StateReply::NotModified { etag } => {
            let mut r = Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, etag)
                .header("X-Frame-Options", "DENY")
                .body(Body::empty())
                .unwrap_or_default();
            r.headers_mut().insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
            r
        }
        StateReply::Unchanged { etag, body } => json(200, body, Some(etag), false),
        StateReply::Full(a) => answer(&a, false),
    }
}

/// `api/<token>/move` (`move`, optional `ply`).
async fn play_move(State(s): State<Shared>, Path(token): Path<String>, method: Method, h: HeaderMap, body: Bytes) -> Response<Body> {
    let f = match post_form(&s, &method, &h, &body) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    let text = f.get("move").cloned().unwrap_or_default();
    let ply = f.get("ply").cloned();
    ask(&s, av2_alice::Request::Move { now: now_ms(), token, text, ply }, false)
}

/// `api/<token>/resign`.
async fn resign(State(s): State<Shared>, Path(token): Path<String>, method: Method, h: HeaderMap, body: Bytes) -> Response<Body> {
    if let Err(r) = post_form(&s, &method, &h, &body) {
        return *r;
    }
    ask(&s, av2_alice::Request::Resign { now: now_ms(), token }, false)
}

/// `api/<token>/draw` (`action` = offer, accept, decline or withdraw).
async fn draw(State(s): State<Shared>, Path(token): Path<String>, method: Method, h: HeaderMap, body: Bytes) -> Response<Body> {
    let f = match post_form(&s, &method, &h, &body) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    let action = f.get("action").cloned().unwrap_or_default();
    ask(&s, av2_alice::Request::Draw { now: now_ms(), token, action }, false)
}

/// `play/<token>/` (v1 `alice_game_page`): the game page of one side, or
/// "Game not found" (404).  Rendered per request and never cached: the
/// token is the visitor's key to the game.
async fn play_page(State(s): State<Shared>, Path(token): Path<String>, h: HeaderMap, uri: Uri) -> Response<Body> {
    let started = Instant::now();
    let found = s.writer.as_ref().and_then(|w| w.alice_game(&token)).is_some();
    let (page, status) = if found {
        (pages::fun::alice_game(&s.assets.v(), &token), StatusCode::OK)
    } else {
        (pages::fun::alice_missing(), StatusCode::NOT_FOUND)
    };
    let path = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    let c = build(&s, page, 0, status, &path, Output::Html);
    let mut r = respond(&s, &h, &uri, &c, started);
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    r
}

#[cfg(test)]
mod tests {
    use super::super::{router, state_with_writer};
    use crate::auth::Sessions;
    use crate::fixture::FixtureSite;
    use crate::pages::shell::User;
    use crate::write::{MetaWrite, QueueAnswer, QueueWrite, SiteWrite, WriteError};
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, Response, StatusCode, header};
    use std::path::Path as FsPath;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    /// The writer's games in memory, decided by `av2_alice` as av2-server
    /// does through the people door.
    #[derive(Default)]
    struct GameWriter {
        games: Mutex<av2_alice::Games>,
        asked: Mutex<Vec<String>>,
    }
    impl SiteWrite for GameWriter {
        fn queue(&self, _: &str, _: QueueWrite) -> Result<QueueAnswer, WriteError> {
            Err(WriteError::Unsupported)
        }
        fn meta(&self, _: MetaWrite) -> Result<String, WriteError> {
            Err(WriteError::Unsupported)
        }
        fn alice(&self, r: av2_alice::Request) -> Result<av2_alice::Answer, WriteError> {
            self.asked.lock().unwrap().push(format!("{r:?}"));
            Ok(self.games.lock().unwrap().apply(&r).0)
        }
        fn alice_game(&self, token: &str) -> Option<(av2_alice::Game, char)> {
            self.games.lock().unwrap().find(token).map(|(g, c)| (g.clone(), c))
        }
    }

    struct Ann;
    impl Sessions for Ann {
        fn user(&self, key: &str) -> Option<User> {
            (key == "ann").then(|| User { id: 7, username: "ann".into(), is_staff: false, approver: false })
        }
    }

    const TOK: &str = "abcdefghijklmnopqrstuvwxyzABCDEF";
    const SITE: &str = "https://example.org";
    const API: &str = "/atomicdb/fun/alice-atomic/api/";

    fn app(w: Arc<GameWriter>) -> Router {
        let site = Arc::new(FixtureSite::load().unwrap());
        router(state_with_writer(site, Arc::new(Ann), Some(w), FsPath::new("does-not-exist"), SITE))
    }

    async fn call(app: &Router, method: &str, uri: &str, body: &str, extra: &[(&str, &str)]) -> Response<Body> {
        let mut r = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("x-csrftoken", TOK)
            .header("origin", SITE)
            .header("x-forwarded-for", "10.0.0.9, 192.0.2.7");
        if !extra.iter().any(|(k, _)| *k == "cookie") {
            r = r.header("cookie", format!("csrftoken={TOK}"));
        }
        for (k, v) in extra {
            // One value per header: an extra one replaces the default.
            r = match r.headers_mut() {
                Some(h) => {
                    h.remove(*k);
                    r
                }
                None => r,
            };
            r = r.header(*k, *v);
        }
        app.clone().oneshot(r.body(Body::from(body.to_string())).unwrap()).await.unwrap()
    }

    async fn text(r: Response<Body>) -> String {
        String::from_utf8(axum::body::to_bytes(r.into_body(), 1 << 24).await.unwrap().to_vec()).unwrap()
    }

    fn token_of(url: &str) -> String {
        url.trim_end_matches('/').rsplit('/').next().unwrap().to_string()
    }

    /// A game between two people through the HTTP side: the answers' bytes,
    /// statuses and headers as v1 sends them (see `av2-alice`'s golden test
    /// for the full recorded sequence).
    #[tokio::test]
    async fn a_game_over_http() {
        let w = Arc::new(GameWriter::default());
        let app = app(w.clone());
        // Methods and CSRF first, as Django's middleware and views do.
        let r = call(&app, "GET", &format!("{API}create"), "", &[]).await;
        assert_eq!((r.status(), r.headers()[header::ALLOW].to_str().unwrap()), (StatusCode::METHOD_NOT_ALLOWED, "POST"));
        assert_eq!(text(r).await, "<html><head></head><body></body></html>");
        let r = call(&app, "POST", &format!("{API}create"), "color=white", &[("x-csrftoken", "wrong")]).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = call(&app, "POST", &format!("{API}create"), "color=green", &[]).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert_eq!(text(r).await, r#"{"error": "Pick white, black or random."}"#);
        // A signed-in creator, black by choice of `random` or not.
        let r = call(&app, "POST", &format!("{API}create"), "color=black", &[("cookie", &format!("csrftoken={TOK}; sessionid=ann"))]).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        assert_eq!(r.headers()[header::VARY], "Cookie");
        let created: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        assert_eq!(created["color"], "black");
        let (bt, wt) = (token_of(created["your_url"].as_str().unwrap()), token_of(created["invite_url"].as_str().unwrap()));
        assert_eq!((bt.len(), wt.len()), (24, 24));
        assert!(bt.chars().all(|c| c.is_ascii_hexdigit()));
        let asked = w.asked.lock().unwrap().last().cloned().unwrap();
        assert!(asked.contains("name: \"ann\"") && asked.contains("ip: Some(\"192.0.2.7\")"), "{asked}");
        // The game pages: the token, out of search engines; an unknown link.
        let page = text(call(&app, "GET", &format!("/atomicdb/fun/alice-atomic/play/{bt}/"), "", &[]).await).await;
        assert!(page.contains(&format!("data-token=\"{bt}\"")) && page.contains("<meta name=\"robots\" content=\"noindex, nofollow\">"));
        assert!(page.contains("id=\"aa-setup\" hidden"));
        let r = call(&app, "GET", "/atomicdb/fun/alice-atomic/play/nope/", "", &[]).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let missing = text(r).await;
        assert!(missing.contains("<title>Game not found \u{b7} AtomicDB</title>") && missing.contains("start a new game"));
        // Join, then the white player opens the link.
        let r = call(&app, "POST", &format!("{API}{wt}/join"), "", &[]).await;
        assert_eq!((r.status(), r.headers()[header::ETAG].to_str().unwrap()), (StatusCode::OK, "\"2\""));
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        let body = text(r).await;
        assert_eq!(
            body,
            r#"{"version": 2, "state": "live", "afen": "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR|8/8/8/8/8/8/8/8 w KQkq - 0 1", "moves": [], "ply": 0, "result": "", "reason": "", "draw_offer": "", "you": "w", "white": {"name": "", "joined": true}, "black": {"name": "ann", "joined": true}}"#
        );
        // A move, the poll, the 304.
        let r = call(&app, "POST", &format!("{API}{wt}/move"), "move=Ae2e4&ply=0", &[]).await;
        assert_eq!(r.status(), StatusCode::OK);
        let r = call(&app, "GET", &format!("{API}{bt}/state?since=3"), "", &[]).await;
        assert_eq!(text(r).await, r#"{"version": 3, "changed": false}"#);
        let r = call(&app, "GET", &format!("{API}{bt}/state"), "", &[("if-none-match", "\"3\"")]).await;
        assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
        let r = call(&app, "GET", &format!("{API}{bt}/state?since=2"), "", &[]).await;
        assert!(text(r).await.contains("\"moves\": [\"Ae2e4\"]"));
        let r = call(&app, "POST", &format!("{API}{bt}/state"), "", &[]).await;
        assert_eq!((r.status(), r.headers()[header::ALLOW].to_str().unwrap()), (StatusCode::METHOD_NOT_ALLOWED, "GET"));
        // Refusals and the end.
        let r = call(&app, "POST", &format!("{API}{wt}/move"), "move=Ad2d4", &[]).await;
        assert_eq!(r.status(), StatusCode::CONFLICT);
        assert!(text(r).await.ends_with(r#""error": "It is not your turn."}"#));
        let r = call(&app, "POST", &format!("{API}{bt}/draw"), "action=offer", &[]).await;
        assert!(text(r).await.contains("\"draw_offer\": \"b\""));
        let r = call(&app, "POST", &format!("{API}{wt}/draw"), "action=accept", &[]).await;
        assert!(text(r).await.contains("\"result\": \"1/2-1/2\", \"reason\": \"agreement\""));
        let r = call(&app, "POST", &format!("{API}{bt}/resign"), "", &[]).await;
        assert!(text(r).await.ends_with(r#""error": "This game is over."}"#));
        let r = call(&app, "GET", &format!("{API}{}/state", "x".repeat(24)), "", &[]).await;
        assert_eq!((r.status(), text(r).await), (StatusCode::NOT_FOUND, r#"{"error": "No such game."}"#.to_string()));
    }

    /// A game nobody moved in for a day: the poll asks the writer to
    /// abandon it (v1's `_expire` on a read), then answers from the result.
    #[tokio::test]
    async fn the_poll_abandons_a_stale_game() {
        let w = Arc::new(GameWriter::default());
        let app = app(w.clone());
        let r = call(&app, "POST", &format!("{API}create"), "color=random", &[]).await;
        let created: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        assert!(created["color"] == "white" || created["color"] == "black");
        let mine = token_of(created["your_url"].as_str().unwrap());
        {
            let mut games = w.games.lock().unwrap();
            let mut g = games.find(&mine).unwrap().0.clone();
            g.updated -= 25 * 3600 * 1000;
            games.upsert(g);
        }
        let r = call(&app, "GET", &format!("{API}{mine}/state"), "", &[]).await;
        assert_eq!(r.headers()[header::ETAG], "\"2\"");
        assert!(text(r).await.contains("\"state\": \"abandoned\""));
        assert!(w.asked.lock().unwrap().last().unwrap().starts_with("Expire"));
        // Polling again reads the copy: nothing more to ask.
        let n = w.asked.lock().unwrap().len();
        call(&app, "GET", &format!("{API}{mine}/state"), "", &[]).await;
        assert_eq!(w.asked.lock().unwrap().len(), n);
    }
}
