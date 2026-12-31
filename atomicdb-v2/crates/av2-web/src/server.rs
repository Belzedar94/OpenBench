//! HTTP: the routes of the ported pages (same URLs as v1), the page cache,
//! conditional requests and the static files.
//!
//! # Page cache
//!
//! A page is rendered once per (path + query, page version) and kept as two
//! shared pieces around the identity zone (`shell::Rendered`) plus the
//! anonymous variant fully assembled and precompressed (brotli and gzip).
//! The page version comes from `SiteRead::page_version`: the commit epoch of
//! what the page shows (for the store: the largest record version among the
//! position and its children; for the global pages a snapshot epoch).  An
//! anonymous hit is a hash-map lookup and a memcpy-free `Bytes` clone.
//!
//! A signed-in visitor gets the same cached pieces with their identity zone
//! spliced in, compressed on the fly (gzip level 1: about 0.2 ms for the
//! explorer).
//!
//! # Conditional requests
//!
//! `ETag` is `"<version>-<xxh3 of the anonymous body>"` (plus the account id
//! for a signed-in variant); `If-None-Match` answers 304 without a body.
//!
//! # Static files
//!
//! Everything under the site root's `static/` is loaded into memory at start
//! with its `.br`/`.gz` siblings (written by `av2-web assemble`), served with
//! a strong `ETag`; a `?v=` URL is immutable for a year, anything else
//! revalidates (`no-cache`).

mod alice;

use crate::auth::{Sessions, cookie};
use crate::pages::{
    self, Page,
    shell::{Assets, Identity, Rendered, User},
};
use crate::read::{PageKind, ProofLook, SiteRead};
use crate::write::{MetaWrite, QueueAnswer, QueueWrite, SiteWrite, WriteError};
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode, Uri, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// One cached response: a page (HTML, with the identity zone spliced per
/// visitor) or the JSON of an in-place navigation.
pub struct Cached {
    version: u64,
    built: Instant,
    rendered: Option<Rendered>,
    status: StatusCode,
    ctype: &'static str,
    etag: String,
    raw: Bytes,
    br: Bytes,
    gz: Bytes,
}

#[derive(Default)]
pub struct PageCache {
    /// Each entry with whether it is a slow page (stale-while-revalidate).
    map: RwLock<HashMap<String, (Arc<Cached>, bool)>>,
    rebuilding: Mutex<HashSet<String>>,
}

/// Entries kept before the cache is emptied (crude but bounded; explorer
/// URLs carry routes, so the key space is open).  A full cache drops the
/// cheap pages only: the slow ones (home, roots, workers) stay, so a
/// crawler walking the explorer never makes a visitor wait for their
/// inline rebuild (10-Dec-2026: the home page took 10-21 s every ~15 min).
const CACHE_MAX: usize = 20_000;

/// How long an outdated copy of a slow page may be served while one thread
/// rebuilds it (v1 `page_cache.stale_while_revalidate`: 600 s).
const STALE_MAX: Duration = Duration::from_secs(600);

/// The same for the roots page, whose table is about the values of now.  It
/// is built in some 50 ms (measured on the live site, 25-Dec-2026), so the
/// first visitor after a quiet hour can wait for it.
pub(crate) const ROOTS_STALE_MAX: Duration = Duration::from_secs(60);

impl PageCache {
    fn get(&self, key: &str) -> Option<Arc<Cached>> {
        self.map.read().ok()?.get(key).map(|(c, _)| c.clone())
    }
    fn put(&self, key: String, c: Arc<Cached>, slow: bool) {
        if let Ok(mut m) = self.map.write() {
            if m.len() >= CACHE_MAX {
                m.retain(|_, (_, s)| *s);
                if m.len() >= CACHE_MAX / 2 {
                    m.clear();
                }
            }
            m.insert(key, (c, slow));
        }
    }
    pub fn len(&self) -> usize {
        self.map.read().map(|m| m.len()).unwrap_or(0)
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Background rebuilds in flight.
    pub fn rebuilding(&self) -> usize {
        self.rebuilding.lock().map(|r| r.len()).unwrap_or(0)
    }
}

/// A static file in memory.
pub struct StaticFile {
    ctype: &'static str,
    etag: String,
    raw: Bytes,
    br: Option<Bytes>,
    gz: Option<Bytes>,
}

pub struct AppState {
    pub site: Arc<dyn SiteRead>,
    pub sessions: Arc<dyn Sessions>,
    /// The site's own write doors (`write.rs`), when the writer is here.
    pub writer: Option<Arc<dyn SiteWrite>>,
    pub assets: Assets,
    pub cache: PageCache,
    pub statics: HashMap<String, StaticFile>,
}

pub type Shared = Arc<AppState>;

// ---------------------------------------------------------------- compression

pub fn brotli(data: &[u8], quality: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 4);
    {
        let mut w = brotli::CompressorWriter::new(&mut out, 64 * 1024, quality, 22);
        let _ = w.write_all(data);
    }
    out
}

pub fn gzip(data: &[u8], level: u32) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::with_capacity(data.len() / 4), flate2::Compression::new(level));
    let _ = e.write_all(data);
    e.finish().unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Enc {
    Br,
    Gz,
    Identity,
}

fn negotiate(h: &HeaderMap) -> Enc {
    let ae = h.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).unwrap_or("");
    let has = |name: &str| ae.split(',').any(|p| p.trim().split(';').next().unwrap_or("").eq_ignore_ascii_case(name));
    if has("br") {
        Enc::Br
    } else if has("gzip") {
        Enc::Gz
    } else {
        Enc::Identity
    }
}

fn if_none_match(h: &HeaderMap, etag: &str) -> bool {
    h.get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim().trim_start_matches("W/") == etag || t.trim() == "*"))
}

// ---------------------------------------------------------------- pages

/// A request as the renderers see it: owned, so a rebuild can run on another
/// thread after the request is answered.
#[derive(Clone, Debug)]
pub struct Req {
    /// Path and query of the page (for a navigation JSON: of the page it
    /// navigates to).
    pub path: String,
    pub query: HashMap<String, String>,
    /// Path parameters in order (`<key>`, `<username>`...).
    pub params: Vec<String>,
    /// The visitor, for the few pages that differ by account: the cache key
    /// carries the account id.
    pub user: Option<User>,
}

impl Req {
    pub fn param(&self, i: usize) -> &str {
        self.params.get(i).map(String::as_str).unwrap_or("")
    }
}

/// What a route renders.
pub type RenderFn = fn(&AppState, &Req) -> (Page, StatusCode);

/// The two representations of a page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Output {
    Html,
    /// `{url, title, description, canonical, main}` for explore-nav.js.
    Nav,
    /// The page body is the whole document (lite: no base template).
    Standalone,
}

/// How a route is cached.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Policy {
    /// Render inline on a version change (cheap pages).
    Fresh,
    /// Serve the outdated copy and rebuild in the background (slow pages).
    StaleWhileRevalidate,
    /// The page differs by account: one cache entry per account.
    PerAccount,
}

pub(crate) fn identity(state: &AppState, h: &HeaderMap, uri: &Uri) -> Identity {
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    identity_of(state, h.get(header::COOKIE).and_then(|v| v.to_str().ok()), path)
}

/// Who is signed in, without the bell's notices: for the doors and the parts
/// of a page that need the account only.
fn account(state: &AppState, h: &HeaderMap) -> Option<User> {
    let cookies = h.get(header::COOKIE).and_then(|v| v.to_str().ok())?;
    state.sessions.user(cookie(cookies, "sessionid")?)
}

/// The visitor's identity zone from its `Cookie` header (`path`: the page's
/// path and query, which the sign-in links carry).
fn identity_of(state: &AppState, cookies: Option<&str>, path: &str) -> Identity {
    let mut id = Identity::anonymous(path);
    if let Some(c) = cookies
        && let Some(s) = cookie(c, "sessionid")
    {
        id.user = state.sessions.user(s);
        id.notices = id.user.as_ref().map(|u| state.site.notices(u.id, &u.username, 10));
        // v1 `_suggestions_badge`: approvers only.
        id.suggestions_pending = id.user.as_ref().filter(|u| u.approver).map(|_| state.site.suggestions_pending());
    }
    id
}

/// A page whose `<main>` content was rendered elsewhere, in the site's shell
/// (header, nav, identity zone, settings panel, footer, scripts) for the
/// visitor of `cookies` at `path`.  av2-server's request doors answer v1's
/// `missing.html` (FEN error, note) and `opening_search.html` with it
/// (`api::site::SitePages`).  `body` is trusted HTML (already escaped).
pub fn shell_page(state: &AppState, title: &str, body: String, cookies: Option<&str>, path: &str) -> String {
    let page = Page { meta: pages::shell::Meta { title: title.to_string(), ..Default::default() }, main_class: "", body, scripts: vec![] };
    pages::finish(page, &state.assets).with_identity(&identity_of(state, cookies, path))
}

#[derive(serde::Serialize)]
struct NavJson<'a> {
    url: &'a str,
    title: &'a str,
    description: Option<&'a str>,
    canonical: Option<&'a str>,
    main: &'a str,
}

/// Render `page` into a cache entry.  HTML: the anonymous variant is
/// assembled for `path` (the sign-in links carry it, and the path is the
/// cache key, so it is the same for every anonymous visitor of that URL).
pub(crate) fn build(state: &AppState, page: Page, version: u64, status: StatusCode, path: &str, out: Output) -> Cached {
    let (rendered, raw, ctype) = match out {
        Output::Html => {
            let rendered = pages::finish(page, &state.assets);
            let raw = rendered.with_identity(&Identity::anonymous(path));
            (Some(rendered), raw, "text/html; charset=utf-8")
        }
        Output::Nav => {
            let json = serde_json::to_string(&NavJson {
                url: path,
                title: &page.meta.title,
                description: page.meta.description.as_deref(),
                canonical: page.meta.canonical.as_deref(),
                main: &page.body,
            })
            .unwrap_or_default();
            (None, json, "application/json")
        }
        Output::Standalone => (None, page.body, "text/html; charset=utf-8"),
    };
    let hash = xxhash_rust::xxh3::xxh3_64(raw.as_bytes());
    Cached {
        version,
        built: Instant::now(),
        status,
        ctype,
        etag: format!("\"{version:x}-{hash:016x}\""),
        br: Bytes::from(brotli(raw.as_bytes(), 5)),
        gz: Bytes::from(gzip(raw.as_bytes(), 6)),
        raw: Bytes::from(raw),
        rendered,
    }
}

pub(crate) fn respond(state: &AppState, h: &HeaderMap, uri: &Uri, c: &Cached, started: Instant) -> Response<Body> {
    let id = if c.rendered.is_some() { identity(state, h, uri) } else { Identity::default() };
    let enc = negotiate(h);
    let mut b = Response::builder()
        .status(c.status)
        .header(header::CONTENT_TYPE, c.ctype)
        .header(header::VARY, if c.rendered.is_some() { "Accept-Encoding, Cookie" } else { "Accept-Encoding" })
        .header("X-Content-Type-Options", "nosniff")
        .header("X-Frame-Options", "DENY");
    let (etag, body, used) = match (&id.user, &c.rendered) {
        (Some(u), Some(rendered)) => {
            let s = rendered.with_identity(&id);
            // The visitor's own pieces count too: the bell and the
            // moderation link change the bytes without a new page version.
            // The count stops at `UNSEEN_CAP`, so the rows count as well.
            let unseen = id.notices.as_ref().map_or(0, |n| n.unseen);
            let bell = id.notices.iter().flat_map(|n| &n.rows).fold(0u64, |a, r| {
                let a = xxhash_rust::xxh3::xxh3_64_with_seed(r.key.as_bytes(), a.wrapping_mul(2).wrapping_add(u64::from(r.seen)));
                xxhash_rust::xxh3::xxh3_64_with_seed(r.what.as_bytes(), a)
            });
            let pending = id.suggestions_pending.map_or(String::new(), |p| format!("-s{p}"));
            let etag = format!("{}-u{}-n{unseen}-{bell:x}{pending}\"", c.etag.trim_end_matches('"'), u.id);
            match enc {
                Enc::Identity => (etag, Bytes::from(s), Enc::Identity),
                _ => (etag, Bytes::from(gzip(s.as_bytes(), 1)), Enc::Gz),
            }
        }
        _ => {
            let (bytes, used) = match enc {
                Enc::Br => (c.br.clone(), Enc::Br),
                Enc::Gz => (c.gz.clone(), Enc::Gz),
                Enc::Identity => (c.raw.clone(), Enc::Identity),
            };
            (c.etag.clone(), bytes, used)
        }
    };
    b = b
        .header(header::ETAG, &etag)
        .header(header::CACHE_CONTROL, if id.user.is_some() { "private, no-cache" } else { "public, no-cache" });
    if if_none_match(h, &etag) {
        return b.status(StatusCode::NOT_MODIFIED).body(Body::empty()).unwrap_or_default();
    }
    if used != Enc::Identity {
        b = b.header(header::CONTENT_ENCODING, if used == Enc::Br { "br" } else { "gzip" });
    }
    let us = started.elapsed().as_micros();
    b.header("Server-Timing", format!("app;dur={:.3}", us as f64 / 1000.0)).body(Body::from(body)).unwrap_or_default()
}

/// Everything a cached route needs.
pub struct Route {
    pub kind: PageKind,
    pub render: RenderFn,
    pub output: Output,
    pub policy: Policy,
}

/// Serve a route from the cache: a hit at the current page version is a
/// lookup; a slow page with an outdated copy is served stale while one
/// background thread rebuilds it; anything else renders inline.
fn serve(state: &Shared, h: &HeaderMap, uri: &Uri, route: Route, req: Req) -> Response<Body> {
    let started = Instant::now();
    let key = req.params.first().map(String::as_str);
    let version = state.site.page_version(route.kind, key);
    let mut ckey = match route.output {
        Output::Html => req.path.clone(),
        Output::Nav => format!("nav:{}", req.path),
        Output::Standalone => format!("raw:{}", req.path),
    };
    if route.policy == Policy::PerAccount || req.user.is_some() {
        ckey.push_str(&format!("#u{}", req.user.as_ref().map(|u| u.id).unwrap_or(0)));
    }
    let version_ms = ms(started.elapsed());
    let current = state.cache.get(&ckey);
    if let Some(c) = &current {
        if c.version == version {
            return timed(respond(state, h, uri, c, started), &format!("version;dur={version_ms:.3}, cache;desc=hit"));
        }
        let oldest = if route.kind == PageKind::Roots { ROOTS_STALE_MAX } else { STALE_MAX };
        if route.policy == Policy::StaleWhileRevalidate && c.built.elapsed() < oldest {
            rebuild_in_background(state, ckey, route, req, version);
            return timed(respond(state, h, uri, c, started), &format!("version;dur={version_ms:.3}, cache;desc=stale"));
        }
    }
    let t = Instant::now();
    let (p, status) = (route.render)(state, &req);
    let render_ms = ms(t.elapsed());
    let t = Instant::now();
    let c = Arc::new(build(state, p, version, status, &req.path, route.output));
    let build_ms = ms(t.elapsed());
    state.cache.put(ckey, c.clone(), route.policy == Policy::StaleWhileRevalidate);
    // A miss says where its time went (render: the site's reads and the
    // HTML; build: the shell and the brotli/gzip copies), so a slow page
    // can be located from a browser or curl without a profiler.
    timed(
        respond(state, h, uri, &c, started),
        &format!("version;dur={version_ms:.3}, render;dur={render_ms:.3}, build;dur={build_ms:.3}, cache;desc=miss"),
    )
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Add Server-Timing entries next to the `app` one `respond` writes.
fn timed(mut r: Response<Body>, entries: &str) -> Response<Body> {
    if let Ok(v) = HeaderValue::from_str(entries) {
        r.headers_mut().append("Server-Timing", v);
    }
    r
}

fn rebuild_in_background(state: &Shared, ckey: String, route: Route, req: Req, version: u64) {
    let Ok(mut r) = state.cache.rebuilding.lock() else { return };
    if !r.insert(ckey.clone()) {
        return;
    }
    drop(r);
    let st = state.clone();
    let job = move || {
        let (p, status) = (route.render)(&st, &req);
        let c = Arc::new(build(&st, p, version, status, &req.path, route.output));
        st.cache.put(ckey.clone(), c, true);
        if let Ok(mut r) = st.cache.rebuilding.lock() {
            r.remove(&ckey);
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(h) => {
            h.spawn_blocking(job);
        }
        Err(_) => job(),
    }
}

fn req(uri: &Uri, query: HashMap<String, String>, params: Vec<String>) -> Req {
    Req { path: uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default(), query, params, user: None }
}

fn route_of(q: &HashMap<String, String>) -> Vec<String> {
    q.get("play").map(|p| p.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect()).unwrap_or_default()
}

pub(crate) fn is_key(k: &str) -> bool {
    k.len() == 64 && k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn render_explore(s: &AppState, r: &Req) -> (Page, StatusCode) {
    let k = r.param(0);
    let route = route_of(&r.query);
    // What the page's boxes answered (`suggest/<key>/` and `describe/<key>/`
    // come back with it).
    let word = |name: &str| r.query.get(name).map(String::as_str).unwrap_or("");
    let answers = pages::explore::Answers { suggested: word("suggested"), described: word("described") };
    match is_key(k).then(|| s.site.explorer(k, &route)).flatten() {
        Some(e) => {
            // v1 `active_ucis`: the links of the page (rows, board, goto,
            // play-a-line, jumps) carry the route the page stands on, which
            // is the validated `?play=` or else the canonical line from the
            // start position (the line box shows it), never a raw `?play=`
            // that does not replay.  Passing the raw one on made every link
            // carry a broken route, and `goto` then refused the move with
            // "move path contains an illegal Atomic move" (opabinia, 30-Nov).
            let route = active_route(&e);
            render_explore_with(s, r, e, &route, answers)
        }
        None => (pages::missing(None), StatusCode::NOT_FOUND),
    }
}

/// The route an explorer page stands on (v1 `active_ucis`): its line when
/// that line starts at the start position, else none.
fn active_route(e: &crate::read::ExplorerView) -> Vec<String> {
    if e.line_from_root { e.line.iter().map(|s| s.uci.clone()).collect() } else { Vec::new() }
}

fn render_explore_with(
    s: &AppState,
    r: &Req,
    e: crate::read::ExplorerView,
    route: &[String],
    answers: pages::explore::Answers<'_>,
) -> (Page, StatusCode) {
    let k = r.param(0);
    match &r.user {
        // A signed-in visitor's own parts (`pages::viewer`).
        Some(u) => {
            let viewer = pages::explore::Viewer {
                v: s.site.viewer(k, &u.username, u.is_staff),
                receipt: pages::contributor::queue_receipt(&r.query, true),
                name: u.username.clone(),
                staff: u.is_staff,
            };
            (pages::explore::render_full(e, route, Some(&viewer), answers), StatusCode::OK)
        }
        None => (pages::explore::render_full(e, route, None, answers), StatusCode::OK),
    }
}

/// v1 `notifications.mark_position_seen`: a signed-in visit to a position
/// marks its notices seen.  A writer input (a `notices_seen` meta op), only
/// when the account has an unseen notice there, so an ordinary page view
/// writes nothing.
fn mark_visit(s: &AppState, user: &User, key: &str) {
    let Some(w) = &s.writer else { return };
    if s.site.unseen_at(user.id, &user.username, key) {
        let _ = w.meta(MetaWrite::NoticesSeen { username: user.username.clone(), key: Some(key.to_string()) });
    }
}

/// The explorer route for this visitor: signed in, a page of its own (one
/// cache entry per account and URL, the anonymous copy stays shared).
fn explore_req(s: &AppState, h: &HeaderMap, uri: &Uri, q: HashMap<String, String>, key: String, output: Output) -> (Route, Req) {
    let user = account(s, h);
    // A page loaded before the click (explore-nav.js) is not a visit yet.
    if let Some(u) = &user
        && !h.contains_key("x-early")
    {
        mark_visit(s, u, &key);
    }
    let policy = if user.is_some() { Policy::PerAccount } else { Policy::Fresh };
    let mut r = req(uri, q, vec![key]);
    r.user = user;
    (Route { kind: PageKind::Explorer, render: render_explore, output, policy }, r)
}

async fn explore(
    State(s): State<Shared>,
    Path(key): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    uri: Uri,
) -> Response<Body> {
    let (route, r) = explore_req(&s, &h, &uri, q, key, Output::Html);
    let page = serve(&s, &h, &uri, route, r);
    let threads = crate::pages::explore::prove_here().is_some() || crate::pages::explore::search_here().is_some();
    if threads { isolated(page) } else { page }
}

/// The page may share memory with its workers, which the threads of provari and
/// of the engine need (prove-here.js).  In exchange the browser refuses what other sites do not
/// offer on purpose, and the position page asks other sites for nothing.
fn isolated(mut page: Response<Body>) -> Response<Body> {
    let h = page.headers_mut();
    h.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
    h.insert("cross-origin-embedder-policy", HeaderValue::from_static("require-corp"));
    page
}

/// `nav/explore/<key>/`: the explorer page as JSON, for explore-nav.js.
async fn nav_explore(
    State(s): State<Shared>,
    Path(key): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    uri: Uri,
) -> Response<Body> {
    let (route, mut r) = explore_req(&s, &h, &uri, q, key, Output::Nav);
    r.path = r.path.replacen("/atomicdb/nav/", "/atomicdb/", 1);
    serve(&s, &h, &uri, route, r)
}

// ---------------------------------------------------------------- write doors

/// A POST form body (`application/x-www-form-urlencoded`).
fn form(body: &Bytes) -> HashMap<String, String> {
    url_decode_pairs(body)
}

fn url_decode_pairs(body: &[u8]) -> HashMap<String, String> {
    let s = String::from_utf8_lossy(body);
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let dec = |v: &str| {
        let b = v.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'+' => out.push(b' '),
                b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                    (Some(h1), Some(h2)) => {
                        out.push(h1 * 16 + h2);
                        i += 3;
                        continue;
                    }
                    _ => out.push(b'%'),
                },
                c => out.push(c),
            }
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    s.split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| kv.split_once('=').map(|(k, v)| (dec(k), dec(v))).unwrap_or((dec(kv), String::new())))
        .collect()
}

pub(crate) fn json_response(status: StatusCode, v: serde_json::Value) -> Response<Body> {
    let mut r = (status, Json(v)).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

pub(crate) fn busy(e: WriteError) -> Response<Body> {
    let mut r = json_response(StatusCode::SERVICE_UNAVAILABLE, serde_json::json!({"status": "busy", "error": format!("{e:?}")}));
    r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
    r
}

/// What every queue door checks first (v1): a session (else to the login,
/// or 401 JSON for the settings switch) and Django's CSRF.
enum Gate {
    Ok(User, HashMap<String, String>),
    Answer(Response<Body>),
}

/// Django's CSRF check alone (anonymous doors: the campaign vote).
pub(crate) fn csrf_form(s: &AppState, h: &HeaderMap, body: &Bytes) -> Result<HashMap<String, String>, Box<Response<Body>>> {
    let f = form(body);
    let hv = |n: header::HeaderName| h.get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
    let cookie_hdr = hv(header::COOKIE).unwrap_or_default();
    let token = f.get("csrfmiddlewaretoken").cloned().or_else(|| h.get("x-csrftoken").and_then(|v| v.to_str().ok()).map(str::to_string));
    if crate::write::csrf_ok(
        cookie(&cookie_hdr, "csrftoken"),
        token.as_deref(),
        hv(header::ORIGIN).as_deref(),
        hv(header::REFERER).as_deref(),
        &s.assets.origin,
    ) {
        Ok(f)
    } else {
        Err(Box::new(csrf_failed()))
    }
}

/// Django's CSRF refusal, as plain text so a browser shows it instead of
/// offering an untyped download.
fn csrf_failed() -> Response<Body> {
    Response::builder()
        .status(StatusCode::FORBIDDEN)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("CSRF verification failed."))
        .unwrap_or_default()
}

/// CSRF, then a session, else the sign-in page coming back to `next`.
fn gate_login(s: &AppState, h: &HeaderMap, body: &Bytes, next: &str) -> Gate {
    let f = match csrf_form(s, h, body) {
        Ok(f) => f,
        Err(r) => return Gate::Answer(*r),
    };
    match account(s, h) {
        Some(u) => Gate::Ok(u, f),
        None => Gate::Answer(redirect(StatusCode::FOUND, &format!("/login/?next={next}"))),
    }
}

fn gate(s: &AppState, h: &HeaderMap, body: &Bytes, json_401: bool) -> Gate {
    let f = form(body);
    let hv = |n: header::HeaderName| h.get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
    let cookie_hdr = hv(header::COOKIE).unwrap_or_default();
    let token = f.get("csrfmiddlewaretoken").cloned().or_else(|| h.get("x-csrftoken").and_then(|v| v.to_str().ok()).map(str::to_string));
    if !crate::write::csrf_ok(
        cookie(&cookie_hdr, "csrftoken"),
        token.as_deref(),
        hv(header::ORIGIN).as_deref(),
        hv(header::REFERER).as_deref(),
        &s.assets.origin,
    ) {
        return Gate::Answer(csrf_failed());
    }
    match account(s, h) {
        Some(u) => Gate::Ok(u, f),
        None if json_401 => Gate::Answer(json_response(StatusCode::UNAUTHORIZED, serde_json::json!({"error": "login required"}))),
        None => Gate::Answer(redirect(StatusCode::FOUND, "/login/?next=%2Fatomicdb%2Fme%2F")),
    }
}

fn status_word(a: &QueueAnswer) -> String {
    match a {
        QueueAnswer::Status(s) => s.clone(),
        _ => String::new(),
    }
}

/// v1 `api_queue_bump`: `back` (a path of this site) or the account's page,
/// else JSON `{status, moved}`.
async fn queue_bump(State(s): State<Shared>, Path(id): Path<u64>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match gate(&s, &h, &body, false) {
        Gate::Ok(u, f) => (u, f),
        Gate::Answer(r) => return r,
    };
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    let status = match w.queue(&u.username, QueueWrite::Bump(id)) {
        Ok(a) => status_word(&a),
        Err(e) => return busy(e),
    };
    match f.get("back").filter(|b| !b.is_empty()) {
        Some(b) => redirect(StatusCode::FOUND, &crate::write::own_queue_page(Some(b), &u.username, "")),
        None => json_response(StatusCode::OK, serde_json::json!({"status": status, "moved": status == "moved"})),
    }
}

/// `queue/batch/<id>/`: a whole batch of the account's waiting requests to
/// the front of its own queue (`action=front`) or withdrawn
/// (`action=withdraw`).  Max, 27-Dec-2026.
async fn queue_batch(State(s): State<Shared>, Path(id): Path<u64>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match gate(&s, &h, &body, false) {
        Gate::Ok(u, f) => (u, f),
        Gate::Answer(r) => return r,
    };
    let front = match f.get("action").map(String::as_str) {
        Some("front") => true,
        Some("withdraw") => false,
        _ => return json_response(StatusCode::BAD_REQUEST, serde_json::json!({"status": "bad-request"})),
    };
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    let tasks = s.site.batch_waiting(&u.username, id);
    let done = match w.queue(&u.username, QueueWrite::Batch { tasks, front }) {
        Ok(QueueAnswer::Front(n)) => format!("?front={n}"),
        Ok(QueueAnswer::Cleared { withdrawn, handed, left: 0, .. }) => format!("?cleared={withdrawn}&handed={handed}"),
        Ok(QueueAnswer::Cleared { withdrawn, handed, left, .. }) => format!("?cleared={withdrawn}&handed={handed}&left={left}"),
        Ok(_) => String::new(),
        Err(e) if front => return busy(e),
        Err(_) => "?clear_failed=1".into(),
    };
    redirect(StatusCode::FOUND, &crate::write::own_queue_page(f.get("back").map(String::as_str), &u.username, &done))
}

/// v1 `api_queue_cancel` (and its undo): back with `?<status>=<id>`.
async fn queue_cancel(State(s): State<Shared>, Path(id): Path<u64>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match gate(&s, &h, &body, false) {
        Gate::Ok(u, f) => (u, f),
        Gate::Answer(r) => return r,
    };
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    let input = if f.get("undo").is_some_and(|v| v == "1") { QueueWrite::Undo(id) } else { QueueWrite::Withdraw(id) };
    let status = match w.queue(&u.username, input) {
        Ok(a) => status_word(&a),
        Err(e) => return busy(e),
    };
    match f.get("back").filter(|b| !b.is_empty()) {
        Some(b) => redirect(StatusCode::FOUND, &crate::write::own_queue_page(Some(b), &u.username, &format!("?{status}={id}"))),
        None => json_response(StatusCode::OK, serde_json::json!({"status": status, "task": id})),
    }
}

/// v1 `api_queue_clear`: needs `confirm=1`; back with `?cleared=N&handed=M`.
async fn queue_clear(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match gate(&s, &h, &body, false) {
        Gate::Ok(u, f) => (u, f),
        Gate::Answer(r) => return r,
    };
    if f.get("confirm").is_none_or(|v| v != "1") {
        return json_response(StatusCode::BAD_REQUEST, serde_json::json!({"status": "confirm-required", "cancelled": 0, "handed_over": 0}));
    }
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    let back = f.get("back").filter(|b| !b.is_empty());
    // The page shows what the writer confirmed, nothing more: a refusal
    // goes back to the page (queue unchanged) with the reason, a partial
    // clear with how many went and how many still wait.
    let (cancelled, handed, left, error) = match w.queue(&u.username, QueueWrite::Clear) {
        Ok(QueueAnswer::Cleared { withdrawn, handed, left, error }) => (withdrawn, handed, left, error),
        Ok(_) => (0, 0, 0, None),
        Err(e) => {
            return match back {
                Some(b) => redirect(StatusCode::FOUND, &crate::write::own_queue_page(Some(b), &u.username, "?clear_failed=1")),
                None => busy(e),
            };
        }
    };
    let partial = left > 0;
    match back {
        Some(b) => {
            let tail = if partial { format!("&left={left}") } else { String::new() };
            redirect(
                StatusCode::FOUND,
                &crate::write::own_queue_page(Some(b), &u.username, &format!("?cleared={cancelled}&handed={handed}{tail}")),
            )
        }
        None if partial => {
            let mut r = json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({
                    "status": "partial",
                    "cancelled": cancelled,
                    "handed_over": handed,
                    "left": left,
                    "error": error.unwrap_or_default(),
                    "detail": format!("Withdrew {} of {}; try again for the rest.", cancelled + handed, cancelled + handed + left),
                }),
            );
            r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
            r
        }
        None => json_response(StatusCode::OK, serde_json::json!({"status": "cleared", "cancelled": cancelled, "handed_over": handed})),
    }
}

/// v1 `api_pref_lifo`: the settings menu's "newest first" switch.
async fn queue_lifo(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match gate(&s, &h, &body, true) {
        Gate::Ok(u, f) => (u, f),
        Gate::Answer(r) => return r,
    };
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    if let Err(e) = w.queue(&u.username, QueueWrite::Lifo(f.get("lifo").is_some_and(|v| v == "1"))) {
        return busy(e);
    }
    let back = f.get("back").filter(|b| b.starts_with("/atomicdb/")).cloned();
    redirect(StatusCode::FOUND, &back.unwrap_or_else(|| crate::write::own_queue_page(None, &u.username, "")))
}

/// Python `int(raw)` for a form field (no underscores): `None` when it
/// raises.
fn py_int(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

/// v1 `backlog.QUEUE_PAGE`, where the box lives.
const BACKLOG_PAGE: &str = "/atomicdb/queue/";

/// The backlog doors' gate (v1 `api_adopt` / `api_subscribe`): CSRF, then a
/// session; `format=json` asks for JSON (401 `sign-in`), else the login.
/// A backlog door's caller: the account, the form, and whether it wants JSON.
type BacklogCaller = (User, HashMap<String, String>, bool);

fn backlog_gate(s: &AppState, h: &HeaderMap, body: &Bytes) -> Result<BacklogCaller, Box<Response<Body>>> {
    let f = csrf_form(s, h, body)?;
    let wants_json = f.get("format").is_some_and(|v| v == "json");
    match account(s, h) {
        Some(u) => Ok((u, f, wants_json)),
        None if wants_json => Err(Box::new(json_response(StatusCode::UNAUTHORIZED, serde_json::json!({"status": "sign-in"})))),
        None => Err(Box::new(redirect(StatusCode::FOUND, "/login/?next=/atomicdb/queue/%23backlog"))),
    }
}

/// How long one click keeps adopting.
const ADOPT_TIME: std::time::Duration = std::time::Duration::from_secs(30);

/// v1 `backlog.api_adopt`: the box's Adopt buttons.  Back to the queue page
/// with the outcome in the query (`?adopt=&backlog=&n=&dropped=#backlog`),
/// or JSON with `format=json`.
async fn queue_adopt(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f, wants_json) = match backlog_gate(&s, &h, &body) {
        Ok(g) => g,
        Err(r) => return *r,
    };
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    let backlog = f.get("backlog").cloned().unwrap_or_default();
    let size = f.get("size").and_then(|v| py_int(v)).unwrap_or(0);
    // Any amount (seaside_cliff, 27-Dec-2026), at most 100 per step of the
    // writer, so that other work gets its turn in between.
    let (mut status, mut adopted, mut dropped) = ("bad-request".to_string(), 0, 0);
    let mut left = if size > i64::from(crate::pages::backlog::ADOPT_OWN_MAX) { 0 } else { size };
    // Thousands take longer than a page may: the receipt says how many it took.
    let until = std::time::Instant::now() + ADOPT_TIME;
    while left > 0 && (adopted == 0 || std::time::Instant::now() < until) {
        let step = left.min(100);
        left -= step;
        match w.queue(&u.username, QueueWrite::Adopt { backlog: backlog.clone(), size: step }) {
            Ok(QueueAnswer::Adopted { status: s, adopted: a, dropped: d }) => {
                dropped += d;
                if s != "adopted" {
                    // What came before stands; the refusal only ends it.
                    if adopted == 0 {
                        status = s;
                    }
                    break;
                }
                status = s;
                adopted += a;
            }
            Ok(other) => {
                if adopted == 0 {
                    status = status_word(&other);
                }
                break;
            }
            Err(e) if adopted == 0 => return busy(e),
            Err(_) => break,
        }
    }
    if wants_json {
        let code = match status.as_str() {
            "bad-request" => StatusCode::BAD_REQUEST,
            "queue-full" => StatusCode::TOO_MANY_REQUESTS,
            _ => StatusCode::OK,
        };
        let mut r = json_response(code, serde_json::json!({"status": status, "adopted": adopted, "dropped": dropped}));
        if code == StatusCode::TOO_MANY_REQUESTS {
            r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static(crate::write::QUEUE_FULL_RETRY_AFTER));
        }
        return r;
    }
    let q = crate::format::query_value;
    redirect(
        StatusCode::FOUND,
        &format!("{BACKLOG_PAGE}?adopt={}&backlog={}&n={adopted}&dropped={dropped}#backlog", q(&status), q(&backlog)),
    )
}

/// v1 `backlog.api_subscribe`: Subscribe (with a batch size, by default the
/// backlog's middle one) and Unsubscribe; back with `?sub=&backlog=#backlog`.
async fn queue_subscribe(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f, wants_json) = match backlog_gate(&s, &h, &body) {
        Ok(g) => g,
        Err(r) => return *r,
    };
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    let backlog = f.get("backlog").cloned().unwrap_or_default();
    let change = if f.get("action").is_some_and(|a| a == "unsubscribe") {
        QueueWrite::Unsubscribe { backlog: backlog.clone() }
    } else {
        let size = match f.get("size") {
            Some(v) => py_int(v).unwrap_or(0),
            None => s
                .site
                .queue()
                .backlog
                .iter()
                .find(|b| b.name == backlog)
                .and_then(|b| b.sizes.get(b.sizes.len() / 2).map(|&n| i64::from(n)))
                .unwrap_or(crate::pages::backlog::SUBSCRIBE_DEFAULT_SIZE),
        };
        QueueWrite::Subscribe { backlog: backlog.clone(), size }
    };
    let status = match w.queue(&u.username, change) {
        Ok(a) => status_word(&a),
        Err(e) => return busy(e),
    };
    if wants_json {
        let code = if status == "bad-request" { StatusCode::BAD_REQUEST } else { StatusCode::OK };
        return json_response(code, serde_json::json!({"status": status}));
    }
    let q = crate::format::query_value;
    redirect(StatusCode::FOUND, &format!("{BACKLOG_PAGE}?sub={}&backlog={}#backlog", q(&status), q(&backlog)))
}

/// v1 `notifications_page` POST: "Mark all read".  Back to `back` when it
/// is a path of this site (else the notifications page); without `back`,
/// JSON `{ok, seen}`.
async fn notifications_post(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match gate_login(&s, &h, &body, "/atomicdb/notifications/") {
        Gate::Ok(u, f) => (u, f),
        Gate::Answer(r) => return r,
    };
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    let seen = s.site.notices(u.id, &u.username, 1).unseen;
    if let Err(e) = w.meta(MetaWrite::NoticesSeen { username: u.username.clone(), key: None }) {
        return busy(e);
    }
    match f.get("back").filter(|b| !b.is_empty()) {
        Some(b) => redirect(StatusCode::FOUND, if b.starts_with("/atomicdb/") { b } else { "/atomicdb/notifications/" }),
        None => json_response(StatusCode::OK, serde_json::json!({"ok": true, "seen": seen})),
    }
}

/// v1 `preferences.notification_settings` POST.  A field the form does not
/// carry is left as it was; the per-machine rows are written only for
/// machines the account is known to run; then back with `?saved=1`.
async fn account_settings_post(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let u = match gate_login(&s, &h, &body, "%2Fatomicdb%2Fnotifications%2Fsettings%2F") {
        Gate::Ok(u, _) => u,
        Gate::Answer(r) => return r,
    };
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    // A checkbox comes twice (hidden 0, checkbox 1): the last value wins, as in
    // Django's QueryDict.get.
    let multi = form_multi(&body);
    let last = |k: &str| multi.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let mut prefs = crate::write::PrefsChange::default();
    let order = last("serve_order").filter(|o| ["own", "mine", "queue", "others"].contains(&o.as_str()));
    prefs.serve_order = match (order, last("serve")) {
        (Some(o), _) => Some(o),
        (None, Some(v)) => Some(if v == "1" { "others".into() } else { "own".into() }),
        (None, None) => None,
    };
    prefs.serve_for = last("serve_for").map(|v| crate::pages::settings::parse_serve_for(&v));
    prefs.lifo = last("lifo").map(|v| v == "1");
    prefs.serve_campaign = last("serve_campaign").map(|v| crate::pages::settings::parse_pick(&v, false).filter(|&c| c > 0));
    if let Some(mate) = last("n_mate") {
        let on = |k: &str| last(k).is_some_and(|v| v == "1");
        let prefs = crate::read::NoticePrefs {
            mate: mate == "1",
            eval: on("n_eval"),
            eval_cp: crate::pages::settings::parse_pawns(&last("n_eval_by").unwrap_or_default()),
            batch: on("n_batch"),
            single: on("n_single"),
            // A page opened before the choice existed does not send it.
            workers: last("n_workers").is_none_or(|v| v == "1"),
            mate_min: crate::pages::settings::parse_moves(&last("n_mate_min").unwrap_or_default()),
        };
        if let Err(e) = w.meta(MetaWrite::NoticePref { account: u.username.clone(), prefs }) {
            return busy(e);
        }
    }
    // jean_heibig, 21-Dec-2026.  Hidden 0 + checkbox 1, as above; a form
    // without the field leaves it alone.
    if let Some(v) = last("discreet")
        && let Err(e) = w.meta(MetaWrite::Discreet { account: u.username.clone(), discreet: v == "1" })
    {
        return busy(e);
    }
    // seaside_cliff, 9-Dec-2026: blank (or anything unreadable) is every reply.
    if let Some(raw) = last("unanalysed") {
        let unanalysed = crate::pages::settings::parse_unanalysed(&raw);
        if let Err(e) = w.meta(MetaWrite::RequestDefault { account: u.username.clone(), unanalysed }) {
            return busy(e);
        }
    }
    if let Err(e) = w.queue(&u.username, QueueWrite::Prefs(prefs)) {
        return busy(e);
    }
    let known: Vec<String> = s.site.account_settings(&u.username).workers.into_iter().map(|w| w.machine).collect();
    for (_, machine) in multi.iter().filter(|(n, _)| n == "worker") {
        if !known.contains(machine) {
            continue;
        }
        let mode =
            last(&format!("mode:{machine}")).filter(|m| ["", "server", "personal", "house"].contains(&m.as_str())).unwrap_or_default();
        let campaign = last(&format!("campaign:{machine}")).and_then(|v| crate::pages::settings::parse_pick(&v, true));
        let serve_for = last(&format!("share:{machine}")).map(|v| crate::pages::settings::parse_machine_share(&v));
        if let Err(e) = w.queue(&u.username, QueueWrite::Serving { machine: machine.clone(), mode, campaign, serve_for }) {
            return busy(e);
        }
    }
    redirect(StatusCode::FOUND, "/atomicdb/notifications/settings/?saved=1")
}

/// v1 `CAMPAIGN_VOTER_COOKIE`, its shape and lifetime.
pub(crate) const VOTER_COOKIE: &str = "atomicdb_voter";
pub(crate) const VOTER_COOKIE_SECONDS: u64 = 400 * 24 * 3600;

/// v1 `_voter_token`: the visitor's voter cookie, or a fresh one
/// (`token_urlsafe(24)`, 32 characters) when it is missing or malformed.
pub(crate) fn voter_token(h: &HeaderMap) -> (String, bool) {
    let raw = h.get(header::COOKIE).and_then(|v| v.to_str().ok()).and_then(|c| cookie(c, VOTER_COOKIE)).unwrap_or("").trim().to_string();
    let ok = (16..=64).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if ok {
        return (raw, false);
    }
    // The token only groups the acts of one visitor (v1's own words), it is
    // not a secret: std's randomly keyed hashers over the clock are enough.
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(24);
    for i in 0..3u8 {
        let mut hs = std::collections::hash_map::RandomState::new().build_hasher();
        hs.write_u128(nanos);
        hs.write_u8(i);
        bytes.extend_from_slice(&hs.finish().to_le_bytes());
    }
    (base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes), true)
}

/// v1 `campaign_vote`: one vote per campaign and voter cookie; JSON, or back
/// to the page with `?campaign=<status>#campaigns` when the form sent `back`.
async fn campaign_vote(State(s): State<Shared>, Path(id): Path<u64>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let f = match csrf_form(&s, &h, &body) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    let (token, minted) = voter_token(&h);
    let name: String =
        f.get("name").map(|n| n.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default().chars().take(64).collect();
    let (status, code) = match w.meta(MetaWrite::CampaignVote { campaign: id, token: token.clone(), name }) {
        Ok(st) if st == "ok" => ("voted", StatusCode::OK),
        Ok(st) if st == "already-voted" => ("already", StatusCode::OK),
        Ok(_) => ("unknown-campaign", StatusCode::NOT_FOUND),
        Err(e) => return busy(e),
    };
    let votes = if status == "unknown-campaign" { 0 } else { w.campaign_votes(id).unwrap_or(0) };
    let mut r = match f.get("back").filter(|b| !b.is_empty()) {
        Some(_) => redirect(StatusCode::FOUND, &format!("/atomicdb/campaigns/?campaign={status}#campaigns")),
        None => json_response(code, serde_json::json!({"status": status, "votes": votes})),
    };
    if minted
        && let Ok(v) =
            HeaderValue::from_str(&format!("{VOTER_COOKIE}={token}; Max-Age={VOTER_COOKIE_SECONDS}; Path=/; HttpOnly; SameSite=Lax"))
    {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
    r
}

/// Repeated form fields in order (`worker=a&worker=b`).
fn form_multi(body: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for kv in String::from_utf8_lossy(body).split('&').filter(|kv| !kv.is_empty()) {
        let one = url_decode_pairs(kv.as_bytes());
        out.extend(one);
    }
    out
}

/// Any other method on a write door (v1: `{"error": "POST only"}`, 405).
pub(crate) async fn post_only() -> Response<Body> {
    json_response(StatusCode::METHOD_NOT_ALLOWED, serde_json::json!({"error": "POST only"}))
}

async fn roots(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let sort = r.query.get("sort").cloned().unwrap_or_default();
        let voted = r.query.get("voted").map(String::as_str).unwrap_or("");
        (pages::roots::render_voted(s.site.roots(), &sort, voted), StatusCode::OK)
    }
    let route = Route { kind: PageKind::Roots, render, output: Output::Html, policy: Policy::StaleWhileRevalidate };
    serve(&s, &h, &uri, route, req(&uri, q, vec![]))
}

async fn queue(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let viewer = r.user.as_ref().map(|u| s.site.backlog_viewer(&u.username)).unwrap_or_default();
        (pages::queue::render(s.site.queue(), r.user.as_ref(), viewer, r.query.clone()), StatusCode::OK)
    }
    // The backlog box offers its adopt buttons, the account's subscriptions
    // and the receipt of a click: one entry per account (and query).
    let mut r = req(&uri, q, vec![]);
    r.user = account(&s, &h);
    let route = Route { kind: PageKind::Queue, render, output: Output::Html, policy: Policy::PerAccount };
    serve(&s, &h, &uri, route, r)
}

/// `docs/` and `docs/<slug>/`: static per deploy (version 0).
async fn docs(State(s): State<Shared>, slug: Option<Path<String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let engine = pages::explore::search_here();
        match pages::docs::render(r.param(0), &s.assets.v(), s.site.plain_evals(), s.site.small_first(), engine) {
            Some(p) => (p, StatusCode::OK),
            None => (pages::missing(None), StatusCode::NOT_FOUND),
        }
    }
    let slug = slug.map(|Path(p)| p).unwrap_or_default();
    // "Run a worker" in the browser: the engine's threads need it.
    let threads = slug == "contributing" && pages::explore::search_here().is_some();
    let route = Route { kind: PageKind::Static, render, output: Output::Html, policy: Policy::Fresh };
    let page = serve(&s, &h, &uri, route, req(&uri, HashMap::new(), vec![slug]));
    if threads { isolated(page) } else { page }
}

async fn contributors(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let get = |name: &str| r.query.get(name).map(String::as_str).unwrap_or("");
        // The page everybody shares is kept ready and measures the totals.
        let boards = if r.user.is_some() { s.site.leaderboard_at_hand() } else { s.site.leaderboard() };
        (pages::contributors::render(boards, s.site.solved(get("since")), get("since"), get("sort"), r.user.as_ref()), StatusCode::OK)
    }
    // The reader's own row is always on the page: one copy per account.
    let mut r = req(&uri, q, vec![]);
    r.user = account(&s, &h);
    let route = Route { kind: PageKind::Contributors, render, output: Output::Html, policy: Policy::StaleWhileRevalidate };
    serve(&s, &h, &uri, route, r)
}

/// The name people guess for `roots/` (Max, 30-Dec-2026).
async fn openings() -> Response<Body> {
    redirect(StatusCode::MOVED_PERMANENTLY, "/atomicdb/roots/")
}

async fn map(State(s): State<Shared>, h: HeaderMap) -> Response<Body> {
    fn render(_: &AppState, _: &Req) -> (Page, StatusCode) {
        (pages::map::render(), StatusCode::OK)
    }
    // `?play=` is the script's: one page for every line.
    let uri = Uri::from_static("/atomicdb/map/");
    let route = Route { kind: PageKind::Static, render, output: Output::Html, policy: Policy::Fresh };
    serve(&s, &h, &uri, route, req(&uri, HashMap::new(), vec![]))
}

/// The two plies below a position, for the conquest map: `?play=` names the
/// line that leads to it.
async fn map_data(State(s): State<Shared>, Path(key): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response<Body> {
    let mut r = match s.site.conquest(&key, &route_of(&q)) {
        Some(v) => json_response(StatusCode::OK, v),
        None => json_response(StatusCode::NOT_FOUND, serde_json::json!({"error": "unknown position"})),
    };
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=15"));
    r
}

/// The moves to mate from a solved position as links, for the phone app;
/// `?play=` names the line that leads to it.
async fn mate_line(State(s): State<Shared>, Path(key): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response<Body> {
    let line = s.site.mate_line(&key, q.get("play").map_or("", String::as_str));
    let mut r = json_response(StatusCode::OK, serde_json::json!({"line": line}));
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=60"));
    r
}

/// `endgames/` and `endgames/<ending>/`: the finished tables of endings.
async fn endgames(State(s): State<Shared>, ending: Option<Path<String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let all = s.site.endings();
        if r.param(0).is_empty() {
            return (pages::endgames::list(all, &s.site.note_flags()), StatusCode::OK);
        }
        match all.and_then(|a| Some((a, a.by_slug(r.param(0))?))) {
            Some((a, e)) => (pages::endgames::one(a, e, r.query.contains_key("mirror")), StatusCode::OK),
            None => (pages::missing(Some("There is no table of this ending yet.")), StatusCode::NOT_FOUND),
        }
    }
    let route = Route { kind: PageKind::Endgames, render, output: Output::Html, policy: Policy::Fresh };
    serve(&s, &h, &uri, route, req(&uri, HashMap::new(), vec![ending.map(|Path(e)| e).unwrap_or_default()]))
}

/// What the tables say of `?fen=`.
async fn endgames_look(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response<Body> {
    let look = || {
        let fen = q.get("fen")?;
        Some(pages::endgames::look_json(fen, &s.site.endings()?.look(fen)?))
    };
    match look() {
        Some(v) => json_response(StatusCode::OK, v),
        None => json_response(StatusCode::NOT_FOUND, serde_json::json!({"error": "no table for this position"})),
    }
}

/// `proof/<key>/`: click through an uploaded proof; `?play=` begins after
/// these moves.
async fn proof_walk(
    State(s): State<Shared>,
    Path(key): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    uri: Uri,
) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        match s.site.proof_head(r.param(0)) {
            Some(p) => (pages::proof_walk::one(r.param(0), &p, r.query.get("play").map_or("", String::as_str)), StatusCode::OK),
            None => (pages::missing(Some("There is no proof of this position.")), StatusCode::NOT_FOUND),
        }
    }
    let route = Route { kind: PageKind::Proofs, render, output: Output::Html, policy: Policy::Fresh };
    serve(&s, &h, &uri, route, req(&uri, q, vec![key]))
}

/// Moves of a line in a proof: no mate of the site is as long.
const PROOF_LINE_MOST: usize = 400;

/// `proof/<key>/look/?play=`: what the proof plays after these moves.  202
/// while the proof is being unpacked: most are ready within the wait here.
async fn proof_look(State(s): State<Shared>, Path(key): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response<Body> {
    let play: Vec<&str> = q.get("play").map_or("", String::as_str).split(',').filter(|m| !m.is_empty()).collect();
    if play.len() > PROOF_LINE_MOST {
        return json_response(StatusCode::BAD_REQUEST, serde_json::json!({"error": "This line is too long."}));
    }
    for _ in 0..30 {
        match s.site.proof_look(&key, &play) {
            ProofLook::Seen(v) => return json_response(StatusCode::OK, pages::proof_walk::look_json(&v)),
            ProofLook::No(why) => return json_response(StatusCode::NOT_FOUND, serde_json::json!({"error": why})),
            ProofLook::Soon => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
        }
    }
    json_response(StatusCode::ACCEPTED, serde_json::json!({"wait": true}))
}

/// v1 `api/live-request/<key>/`: `{"live": false}` when nothing is in
/// flight, else the sentence and chip.
async fn live_request(State(s): State<Shared>, Path(key): Path<String>) -> impl IntoResponse {
    let mut r = match s.site.live_request(&key) {
        Some(l) => Json(serde_json::json!({"live": true, "text": l.text, "chip": l.chip})).into_response(),
        None => Json(serde_json::json!({"live": false})).into_response(),
    };
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

async fn not_ported(State(s): State<Shared>, h: HeaderMap, uri: Uri) -> Response<Body> {
    // math_god, 27-Dec-2026: every page ends in a slash, and an address
    // typed without it opens the page all the same.
    let path = uri.path();
    if path.starts_with("/atomicdb") && !path.ends_with('/') && !path.starts_with("/atomicdb/api/") {
        let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
        return redirect(StatusCode::FOUND, &format!("{path}/{query}"));
    }
    let started = Instant::now();
    let p = pages::missing(Some("There is no page at this address."));
    let path = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    let c = build(&s, p, 0, StatusCode::NOT_FOUND, &path, Output::Html);
    respond(&s, &h, &uri, &c, started)
}
fn render_home(s: &AppState, _: &Req) -> (Page, StatusCode) {
    (pages::home::render(s.site.home()), StatusCode::OK)
}

/// The visitor when it is staff (v1 `campaign_owner`): the pages with the
/// campaign owner's buttons keep a copy per staff account; everybody else
/// shares the page.
fn staff_visitor(s: &AppState, h: &HeaderMap) -> Option<User> {
    let c = h.get(header::COOKIE).and_then(|v| v.to_str().ok())?;
    s.sessions.user(cookie(c, "sessionid")?).filter(|u| u.is_staff)
}

async fn home(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    let root = s.site.root_key();
    let route = Route { kind: PageKind::Home, render: render_home, output: Output::Html, policy: Policy::StaleWhileRevalidate };
    serve(&s, &h, &uri, route, req(&uri, q, vec![root]))
}

async fn milestones(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let sort = r.query.get("sort").map(String::as_str).unwrap_or("");
        (pages::milestones::render(s.site.roots(), s.site.milestones(), sort), StatusCode::OK)
    }
    let route = Route { kind: PageKind::Milestones, render, output: Output::Html, policy: Policy::StaleWhileRevalidate };
    serve(&s, &h, &uri, route, req(&uri, q, vec![]))
}

/// `proofs/` and `proofs/<user>/`: the uploaded proofs, everybody's or one
/// account's.  The page of an account with "Discreet requests" on is for the
/// account itself.
async fn proofs(
    State(s): State<Shared>,
    user: Option<Path<String>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    uri: Uri,
) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let user = Some(r.param(0)).filter(|u| !u.is_empty());
        let sort = r.query.get("sort").map(String::as_str).filter(|q| pages::feeds::PROOF_ORDERS.contains(q)).unwrap_or("");
        let page = r.query.get("page").and_then(|p| p.parse::<usize>().ok()).unwrap_or(1).clamp(1, 1000);
        let rows = s.site.proofs(user, sort, page - 1);
        let is_self = r.user.is_some();
        if let Some(u) = user.filter(|_| !is_self)
            && (rows.is_empty() && page == 1 || s.site.keeps_requests_private(u))
        {
            return (pages::missing(Some("No proofs from this account to show.")), StatusCode::NOT_FOUND);
        }
        (pages::feeds::proofs(rows, user, sort, page), StatusCode::OK)
    }
    let user = user.map(|Path(u)| username_param(&u)).unwrap_or_default();
    let viewer = account(&s, &h).filter(|v| !user.is_empty() && v.username == user);
    let policy = if viewer.is_some() { Policy::PerAccount } else { Policy::Fresh };
    let mut r = req(&uri, q, vec![user]);
    r.user = viewer;
    serve(&s, &h, &uri, Route { kind: PageKind::Proofs, render, output: Output::Html, policy }, r)
}

async fn campaigns(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let owner = r.user.as_ref().is_some_and(|u| u.is_staff);
        let status = r.query.get("campaign").map(String::as_str);
        let sort = r.query.get("sort").map(String::as_str).unwrap_or("");
        (pages::feeds::campaigns_as(s.site.campaigns(), s.site.running_campaigns(), status, sort, owner), StatusCode::OK)
    }
    let mut r = req(&uri, q, vec![]);
    r.user = staff_visitor(&s, &h);
    let policy = if r.user.is_some() { Policy::PerAccount } else { Policy::Fresh };
    let route = Route { kind: PageKind::Campaigns, render, output: Output::Html, policy };
    serve(&s, &h, &uri, route, r)
}

/// `notifications/`: one account's page, never cached; anonymous visitors
/// are sent to sign in, as v1 does.
async fn notifications(State(s): State<Shared>, h: HeaderMap, uri: Uri) -> Response<Body> {
    let started = Instant::now();
    let id = identity(&s, &h, &uri);
    let Some(user) = id.user else {
        return Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, "/login/?next=/atomicdb/notifications/")
            .body(Body::empty())
            .unwrap_or_default();
    };
    let page = pages::feeds::notifications(s.site.notices(user.id, &user.username, 50));
    let path = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    let c = build(&s, page, 0, StatusCode::OK, &path, Output::Html);
    respond(&s, &h, &uri, &c, started)
}

/// `following/`: one account's page, as `notifications/`.
async fn following(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    let started = Instant::now();
    let Some(user) = identity(&s, &h, &uri).user else {
        return redirect(StatusCode::FOUND, "/login/?next=/atomicdb/following/");
    };
    let page = pages::feeds::following(s.site.follows(&user.username), q.contains_key("full"));
    let path = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    let c = build(&s, page, 0, StatusCode::OK, &path, Output::Html);
    respond(&s, &h, &uri, &c, started)
}

/// `follow/<key>/`: `on=1` follows the position, `on=0` stops; back to `back`.
async fn follow_post(State(s): State<Shared>, Path(key): Path<String>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match gate_login(&s, &h, &body, "/atomicdb/following/") {
        Gate::Ok(u, f) => (u, f),
        Gate::Answer(r) => return r,
    };
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    let Some((value, status)) = s.site.shown_value(&key) else {
        return redirect(StatusCode::FOUND, "/atomicdb/following/");
    };
    let on = f.get("on").is_some_and(|v| v == "1");
    if on && s.site.follows(&u.username).len() >= crate::read::FOLLOW_MAX {
        return redirect(StatusCode::FOUND, "/atomicdb/following/?full=1");
    }
    let play = f.get("play").map(String::as_str).unwrap_or_default();
    let route = s.site.validated_play(&key, play).map(|_| play.to_string()).unwrap_or_default();
    let status = status.v1().to_string();
    if let Err(e) = w.meta(MetaWrite::Follow { account: u.username, key, route, value, status, on }) {
        return busy(e);
    }
    let back = f.get("back").filter(|b| b.starts_with("/atomicdb/")).map_or("/atomicdb/following/", String::as_str);
    redirect(StatusCode::FOUND, back)
}

/// The most notes from one address without an account in an hour.
const VISITOR_NOTES: usize = 60;

/// Whether a visitor at `ip` may write one more note now.
fn visitor_may(ip: String, now: Instant) -> bool {
    static SEEN: std::sync::Mutex<Option<HashMap<String, Vec<Instant>>>> = std::sync::Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_default();
    let fresh = |t: &Instant| now.saturating_duration_since(*t) < Duration::from_secs(3600);
    if seen.len() > 10_000 {
        seen.retain(|_, v| v.last().is_some_and(fresh));
    }
    let mine = seen.entry(ip).or_default();
    mine.retain(fresh);
    let ok = mine.len() < VISITOR_NOTES;
    if ok {
        mine.push(now);
    }
    ok
}

/// `note/<key>/`: what a player says of an endgame, with an account or
/// without one (jean_heibig, 30-Dec-2026: "anyone can make the click");
/// `gone=1` takes the note back, and `account` names somebody else's for a
/// moderator.  `quick=1` (notes.js, the first click) answers without a page.
async fn note_post(State(s): State<Shared>, Path(key): Path<String>, h: HeaderMap, body: Bytes) -> Response<Body> {
    use pages::notes::{SURE, TAGS, VISITOR, WHY_MAX};
    let f = match csrf_form(&s, &h, &body) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    let user = account(&s, &h);
    let (token, minted) = voter_token(&h);
    let visitor = format!("{VISITOR}{token}");
    if user.is_none() && !visitor_may(crate::people_doors::client_ip(&h), Instant::now()) {
        return Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .body(Body::from("Too many notes, try later."))
            .unwrap_or_default();
    }
    let (me, is_staff) = user.as_ref().map_or((visitor.clone(), false), |u| (u.username.clone(), u.is_staff));
    let Some(w) = &s.writer else { return busy(WriteError::Unsupported) };
    let field = |n: &str| f.get(n).map(String::as_str).unwrap_or_default();
    let gone = field("gone") == "1";
    let result = field("result");
    // A note on a position solved since can still be taken back.
    let known = if gone { s.site.shown_value(&key).is_some() } else { s.site.takes_note(&key) };
    if !known || !(gone || ["WHITE_WIN", "DRAW", "BLACK_WIN"].contains(&result)) {
        return redirect(StatusCode::FOUND, "/atomicdb/");
    }
    let op = if gone {
        let account = Some(field("account")).filter(|a| is_staff && !a.is_empty()).map_or(me, str::to_string);
        MetaWrite::NoteGone { account, key }
    } else {
        let sure = field("sure").parse().ok().filter(|v| SURE.iter().any(|s| s.0 == *v)).unwrap_or(1);
        let tags = TAGS.iter().enumerate().filter(|(i, _)| field(&format!("tag{i}")) == "1").map(|(_, t)| t.to_string()).collect();
        // A reason needs an account.
        let why = Some(field("why")).filter(|_| user.is_some()).unwrap_or_default();
        let why: String = why.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(WHY_MAX).collect();
        // The click from before signing in is this same player's.
        if user.is_some()
            && !minted
            && s.site.noted(&key, &visitor)
            && let Err(e) = w.meta(MetaWrite::NoteGone { account: visitor, key: key.clone() })
        {
            return busy(e);
        }
        MetaWrite::Note { account: me, key, result: result.to_string(), sure, tags, why }
    };
    if let Err(e) = w.meta(op) {
        return busy(e);
    }
    let back = Some(field("back")).filter(|b| b.starts_with("/atomicdb/")).unwrap_or("/atomicdb/");
    let r = if field("quick") == "1" {
        Response::builder().status(StatusCode::NO_CONTENT).body(Body::empty()).unwrap_or_default()
    } else {
        redirect(StatusCode::FOUND, back)
    };
    crate::people_doors::with_voter_cookie(r, &token, minted && user.is_none())
}

/// `note/next/`: a position where the player's note helps most.
async fn note_next(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap) -> Response<Body> {
    let me = account(&s, &h).map_or_else(|| format!("{}{}", pages::notes::VISITOR, voter_token(&h).0), |u| u.username);
    let next = s.site.next_note(q.get("after").map_or("", String::as_str), &me);
    redirect(StatusCode::FOUND, &next.map_or("/atomicdb/endgames/".into(), |k| format!("/atomicdb/explore/{k}/")))
}

/// `sitemap.xml` (v1 `views.sitemap`): the overview pages, the docs and every
/// named opening present in the tree.
async fn sitemap(State(s): State<Shared>) -> Response<Body> {
    let origin = &s.assets.origin;
    let mut xml =
        String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n");
    let mut add = |path: &str| xml.push_str(&format!("  <url><loc>{origin}{path}</loc></url>\n"));
    for p in ["/atomicdb/", "/atomicdb/roots/", "/atomicdb/docs/"] {
        add(p);
    }
    for (slug, _) in pages::docs::PAGES {
        add(&format!("/atomicdb/docs/{slug}/"));
    }
    for o in s.site.roots().openings.iter().filter(|o| o.present) {
        add(&format!("/atomicdb/explore/{}/", o.key));
    }
    xml.push_str("</urlset>\n");
    Response::builder()
        .header(header::CONTENT_TYPE, "application/xml")
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .body(Body::from(xml))
        .unwrap_or_default()
}
/// `queue/anonymous/` and `queue/<user>/`: one account's requests.
async fn account_queue(
    State(s): State<Shared>,
    user: Option<Path<String>>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    uri: Uri,
) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let is_self = r.user.is_some();
        match s.site.account_queue(r.param(0)) {
            // jean_heibig, 21-Dec-2026: only the account itself.
            Some(q) if q.discreet && !is_self => (pages::missing(Some(pages::contributor::DISCREET_QUEUE)), StatusCode::NOT_FOUND),
            Some(q) => {
                let receipt = pages::contributor::queue_receipt(&r.query, is_self).map(|(text, _)| text);
                (pages::account_queue::render(q, is_self, receipt), StatusCode::OK)
            }
            None => (pages::missing(Some("No requests from this account.")), StatusCode::NOT_FOUND),
        }
    }
    let user = user.map(|Path(u)| u).unwrap_or_default();
    // The account's own copy is cached apart from everyone else's.
    let viewer = account(&s, &h).filter(|v| !user.is_empty() && v.username == user);
    // The page a "batch is ready" notice leads to: those have no position.
    if let Some(u) = &viewer {
        mark_visit(&s, u, "");
    }
    let policy = if viewer.is_some() { Policy::PerAccount } else { Policy::Fresh };
    let route = Route { kind: PageKind::AccountQueue, render, output: Output::Html, policy };
    let mut r = req(&uri, if viewer.is_some() { q } else { HashMap::new() }, vec![user]);
    r.user = viewer;
    serve(&s, &h, &uri, route, r)
}

pub(crate) fn redirect(status: StatusCode, to: &str) -> Response<Body> {
    Response::builder().status(status).header(header::LOCATION, to).body(Body::empty()).unwrap_or_default()
}

/// v1 `method/`: the method page lives under the docs.
async fn method() -> Response<Body> {
    redirect(StatusCode::MOVED_PERMANENTLY, "/atomicdb/docs/method/")
}

/// v1 `me/`: the signed-in account's profile, or sign in first.
/// `explore/` alone (Max, 27-Dec-2026): the start position.
async fn explore_start(State(s): State<Shared>) -> Response<Body> {
    redirect(StatusCode::FOUND, &format!("/atomicdb/explore/{}/", s.site.root_key()))
}

/// `me/queue/`: the visitor's own queue page.
async fn my_queue(State(s): State<Shared>, h: HeaderMap) -> Response<Body> {
    match account(&s, &h) {
        Some(u) => redirect(StatusCode::FOUND, &format!("/atomicdb/queue/{}/", crate::format::query_value(&u.username))),
        None => redirect(StatusCode::FOUND, "/login/?next=/atomicdb/me/queue/"),
    }
}

async fn me(State(s): State<Shared>, h: HeaderMap) -> Response<Body> {
    match account(&s, &h) {
        Some(u) => redirect(StatusCode::FOUND, &format!("/atomicdb/user/{}/", crate::format::query_value(&u.username))),
        None => redirect(StatusCode::FOUND, "/login/?next=/atomicdb/me/"),
    }
}

/// v1 `user/<u>/queue/`: moved to `queue/<u>/`.
async fn user_queue_redirect(Path(user): Path<String>) -> Response<Body> {
    redirect(StatusCode::MOVED_PERMANENTLY, &format!("/atomicdb/queue/{}/", crate::format::query_value(&user)))
}
/// `workers/`: every live worker (v1 `cache_page(15)`).
async fn workers(State(s): State<Shared>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, _: &Req) -> (Page, StatusCode) {
        (pages::workers::render(s.site.workers()), StatusCode::OK)
    }
    // An outdated copy is served while one background thread rebuilds it:
    // the page labels every live worker's task, and a visitor never waits
    // for that (v1 cached it for 15 s).
    let route = Route { kind: PageKind::Workers, render, output: Output::Html, policy: Policy::StaleWhileRevalidate };
    serve(&s, &h, &uri, route, req(&uri, HashMap::new(), vec![]))
}

/// v1 `views.contributor`: usernames are cut at 64 characters.
fn username_param(u: &str) -> String {
    u.chars().take(64).collect()
}

/// `user/<user>/`: an account's page.  Public and the same for every
/// visitor except the account itself (its titles say "Your", it gets the
/// withdraw buttons and the receipt), so the cache keeps one shared entry
/// per URL plus one per account looking at its own page.
async fn contributor(
    State(s): State<Shared>,
    Path(user): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    uri: Uri,
) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let user = r.param(0);
        let is_self = r.user.as_ref().is_some_and(|u| u.username == user);
        let every = r.query.get("workers").is_some_and(|w| w == "all");
        match s.site.contributor(user, every) {
            Some(c) => (pages::contributor::render(c, is_self, &r.query), StatusCode::OK),
            // Your own page exists even before you did anything (v1: the
            // header links here, and a new account must not land on a 404).
            None if is_self => (
                pages::contributor::render(crate::read::ContributorView { user: user.to_string(), ..Default::default() }, true, &r.query),
                StatusCode::OK,
            ),
            None => (pages::missing(Some("No AtomicDB activity under that name (yet).")), StatusCode::NOT_FOUND),
        }
    }
    let user = username_param(&user);
    let viewer = account(&s, &h);
    let is_self = viewer.as_ref().is_some_and(|v| v.username == user);
    // The account lookup first: building the whole contributor view on every
    // request (cache hits included) just to know it is empty cost 0.3 to
    // 1.4 s per profile view on production.
    if !is_self
        && let Some(canonical) = s.site.account_named_any_case(&user).filter(|c| *c != user)
        && s.site.contributor(&user, false).is_none()
    {
        return redirect(StatusCode::FOUND, &format!("/atomicdb/user/{canonical}/"));
    }
    let mut r = req(&uri, q, vec![user]);
    r.user = viewer.filter(|_| is_self);
    let route = Route { kind: PageKind::Contributor, render, output: Output::Html, policy: Policy::PerAccount };
    serve(&s, &h, &uri, route, r)
}

/// `user/?q=<name>`: the header's user search (rhaxier, 10-Dec-2026).
/// Sends the visitor to the profile, which already fixes the name's case;
/// an empty search opens the contributors list.
/// Case, spaces and punctuation do not count (Eclipsia, 18-Dec-2026): one
/// account matching that way opens at once, several give the short list.
async fn user_search(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(_: &AppState, r: &Req) -> (Page, StatusCode) {
        (pages::user_matches(r.params.clone()), StatusCode::OK)
    }
    let name = q.get("q").map(|n| username_param(n.trim())).unwrap_or_default();
    if name.is_empty() {
        return redirect(StatusCode::FOUND, "/atomicdb/contributors/");
    }
    let hits = s.site.accounts_like(&name);
    match hits.as_slice() {
        [one] => redirect(StatusCode::FOUND, &format!("/atomicdb/user/{}/", crate::format::query_value(one))),
        [] => redirect(StatusCode::FOUND, &format!("/atomicdb/user/{}/", crate::format::query_value(&name))),
        _ => {
            let route = Route { kind: PageKind::Contributor, render, output: Output::Html, policy: Policy::Fresh };
            serve(&s, &h, &uri, route, req(&uri, HashMap::new(), hits))
        }
    }
}

/// `user/<user>/workers/`: the bare table of every worker, for the
/// profile's "Show all" (v1 `cache_page(30)`); an empty 404 without
/// activity.
async fn contributor_workers(State(s): State<Shared>, Path(user): Path<String>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let page = |body: String| Page { meta: Default::default(), main_class: "", body, scripts: vec![] };
        match s.site.contributor(r.param(0), true) {
            Some(c) => (page(pages::contributor::workers_table(&c)), StatusCode::OK),
            None => (page(String::new()), StatusCode::NOT_FOUND),
        }
    }
    let route = Route { kind: PageKind::Contributor, render, output: Output::Standalone, policy: Policy::Fresh };
    serve(&s, &h, &uri, route, req(&uri, HashMap::new(), vec![username_param(&user)]))
}

/// `clubs/` and `clubs/<slug>/` (v1 lower-cases the slug and cuts it at 16).
async fn clubs(State(s): State<Shared>, slug: Option<Path<String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let slug = r.params.first().filter(|p| !p.is_empty()).map(String::as_str);
        match pages::clubs::render(s.site.clubs(), slug) {
            Some(p) => (p, StatusCode::OK),
            None => (pages::missing(Some("There is no club with that name.")), StatusCode::NOT_FOUND),
        }
    }
    let slug: String = slug.map(|Path(p)| p.to_lowercase().chars().take(16).collect()).unwrap_or_default();
    let route = Route { kind: PageKind::Clubs, render, output: Output::Html, policy: Policy::Fresh };
    serve(&s, &h, &uri, route, req(&uri, HashMap::new(), vec![slug]))
}

/// A page of one account, rendered for this request and never cached (v1:
/// no cache on personal pages).
fn personal(s: &AppState, h: &HeaderMap, uri: &Uri, page: Page, started: Instant) -> Response<Body> {
    let path = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    let c = build(s, page, 0, StatusCode::OK, &path, Output::Html);
    let mut r = respond(s, h, uri, &c, started);
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    r
}

/// `notifications/settings/` (GET): the account's settings; sign in first.
async fn account_settings(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    let started = Instant::now();
    let Some(user) = account(&s, &h) else {
        return redirect(StatusCode::FOUND, "/login/?next=%2Fatomicdb%2Fnotifications%2Fsettings%2F");
    };
    let saved = q.get("saved").is_some_and(|v| v == "1");
    let page = pages::settings::render(s.site.account_settings(&user.username), saved);
    personal(&s, &h, &uri, page, started)
}

/// `suggestions/` (GET): the moderation page, for approvers only (v1
/// `_approver_gate`: anonymous visitors sign in, other accounts go to
/// OpenBench's index).
async fn suggestions(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    let started = Instant::now();
    match account(&s, &h) {
        None => redirect(StatusCode::FOUND, "/login/"),
        Some(u) if !u.approver => redirect(StatusCode::FOUND, "/index/"),
        Some(_) => {
            let page = pages::suggestions::render(s.site.suggestions(), &q);
            personal(&s, &h, &uri, page, started)
        }
    }
}

/// `fun/`, `fun/alice-atomic/`, `fun/tictactoedb/`, `new/` and `app/`: static
/// per deploy.
async fn fun(State(s): State<Shared>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let v = s.assets.v();
        let page = match r.path.as_str() {
            "/atomicdb/new/" => pages::whats_new::render(&v),
            "/atomicdb/app/" if pages::shell::phone_app() == pages::shell::PhoneApp::Off => {
                return (pages::missing(None), StatusCode::NOT_FOUND);
            }
            "/atomicdb/app/" => pages::app::render(&v),
            "/atomicdb/fun/alice-atomic/" => pages::fun::alice(&v),
            "/atomicdb/fun/tictactoedb/" => pages::fun::tictactoedb(&v),
            _ => pages::fun::index(&v),
        };
        (page, StatusCode::OK)
    }
    let mut r = req(&uri, HashMap::new(), vec![]);
    // The query plays no part: one entry per page.
    r.path = uri.path().to_string();
    let route = Route { kind: PageKind::Static, render, output: Output::Html, policy: Policy::Fresh };
    serve(&s, &h, &uri, route, r)
}

/// `lite/?key=|fen=&path=&letters=1`: the explorer without JavaScript.
async fn lite(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>, h: HeaderMap, uri: Uri) -> Response<Body> {
    fn render(s: &AppState, r: &Req) -> (Page, StatusCode) {
        let letters = r.query.get("letters").is_some_and(|v| v == "1");
        let path: Vec<String> =
            r.query.get("path").map(|p| p.split(',').filter(|k| is_key(k)).map(str::to_string).collect()).unwrap_or_default();
        let fen = r.query.get("fen").map(|f| f.trim().to_string()).unwrap_or_default();
        let key = match (r.query.get("key"), fen.is_empty()) {
            (Some(k), _) => k.clone(),
            (None, false) => match av2_model::key::strip_counters(&fen) {
                Some(c) => av2_model::Key::of_canonical_fen(&c).to_hex(),
                None => String::new(),
            },
            (None, true) => s.site.root_key(),
        };
        let e = is_key(&key).then(|| s.site.explorer(&key, &[])).flatten();
        let (status, error) = match (&e, fen.is_empty()) {
            (Some(_), _) => (StatusCode::OK, None),
            (None, false) => (StatusCode::NOT_FOUND, Some("That position is not in AtomicDB (yet), or the FEN was not accepted.")),
            (None, true) => (StatusCode::NOT_FOUND, Some("That position is not in AtomicDB (yet).")),
        };
        let body = pages::lite::render(e.as_ref(), &path, letters, error, &fen);
        (Page { meta: Default::default(), main_class: "", body, scripts: vec![] }, status)
    }
    let route = Route { kind: PageKind::Explorer, render, output: Output::Standalone, policy: Policy::Fresh };
    let key = q.get("key").cloned();
    let mut r = req(&uri, q, vec![]);
    if let Some(k) = key {
        r.params = vec![k];
    }
    serve(&s, &h, &uri, route, r)
}
async fn static_file(State(s): State<Shared>, Path(path): Path<String>, h: HeaderMap, uri: Uri) -> Response<Body> {
    let Some(f) = s.statics.get(&path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let versioned = uri.query().is_some_and(|q| q.starts_with("v="));
    let mut b = Response::builder()
        .header(header::CONTENT_TYPE, f.ctype)
        .header(header::ETAG, &f.etag)
        .header(header::VARY, "Accept-Encoding")
        // An unversioned URL (the islands bundle, a v1 page that forgot its ?v=)
        // revalidates every time: a 304 costs one round trip, a stale WASM
        // after a deploy costs a broken page.
        .header(header::CACHE_CONTROL, if versioned { "public, max-age=31536000, immutable" } else { "public, no-cache" });
    if if_none_match(&h, &f.etag) {
        return b.status(StatusCode::NOT_MODIFIED).body(Body::empty()).unwrap_or_default();
    }
    let (bytes, enc) = match (negotiate(&h), &f.br, &f.gz) {
        (Enc::Br, Some(br), _) => (br.clone(), Some("br")),
        (Enc::Br | Enc::Gz, _, Some(gz)) => (gz.clone(), Some("gzip")),
        _ => (f.raw.clone(), None),
    };
    if let Some(e) = enc {
        b = b.header(header::CONTENT_ENCODING, e);
    }
    b.body(Body::from(bytes)).unwrap_or_default()
}

/// Pages that take seconds to make when nobody asked for them lately.
const KEPT_READY: [&str; 5] = ["/atomicdb/", "/atomicdb/contributors/", "/atomicdb/milestones/", "/atomicdb/roots/", "/atomicdb/workers/"];

/// Asks for the slow pages every two minutes, so that no visitor is the one
/// who waits for them (Max, 28-Dec-2026).  Runs as long as the site.
pub async fn keep_ready(site: Router) {
    use tower::ServiceExt;
    loop {
        for page in KEPT_READY {
            if let Ok(r) = axum::http::Request::builder().uri(page).body(Body::empty()) {
                let _ = site.clone().oneshot(r).await;
            }
        }
        tokio::time::sleep(Duration::from_secs(120)).await;
    }
}

pub fn router(state: Shared) -> Router {
    let router: Router<Shared> = Router::new()
        .route("/atomicdb/", get(home))
        .route("/atomicdb/explore/{key}/", get(explore))
        .route("/atomicdb/nav/explore/{key}/", get(nav_explore))
        .route("/atomicdb/roots/", get(roots))
        .route("/atomicdb/openings/", get(openings))
        .route("/atomicdb/queue/", get(queue))
        .route("/atomicdb/queue/anonymous/", get(account_queue))
        .route("/atomicdb/queue/{user}/", get(account_queue))
        .route("/atomicdb/method/", get(method))
        .route("/atomicdb/me/", get(me))
        .route("/atomicdb/me/queue/", get(my_queue))
        .route("/atomicdb/explore/", get(explore_start))
        .route("/atomicdb/user/{user}/queue/", get(user_queue_redirect))
        .route("/atomicdb/user/", get(user_search))
        .route("/atomicdb/user/{user}/", get(contributor))
        .route("/atomicdb/user/{user}/workers/", get(contributor_workers))
        .route("/atomicdb/workers/", get(workers))
        .route("/atomicdb/clubs/", get(clubs))
        .route("/atomicdb/clubs/{slug}/", get(clubs))
        .route("/atomicdb/notifications/settings/", get(account_settings))
        .route("/atomicdb/suggestions/", get(suggestions))
        .route("/atomicdb/fun/", get(fun))
        .route("/atomicdb/new/", get(fun))
        .route("/atomicdb/app/", get(fun))
        .route("/atomicdb/fun/alice-atomic/", get(fun))
        .route("/atomicdb/fun/tictactoedb/", get(fun))
        .route("/atomicdb/contributors/", get(contributors))
        .route("/atomicdb/map/", get(map))
        .route("/atomicdb/map/{key}/", get(map_data))
        .route("/atomicdb/mate-line/{key}/", get(mate_line))
        .route("/atomicdb/endgames/", get(endgames))
        .route("/atomicdb/endgames/look/", get(endgames_look))
        .route("/atomicdb/endgames/{ending}/", get(endgames))
        .route("/atomicdb/lite/", get(lite))
        .route("/atomicdb/milestones/", get(milestones))
        .route("/atomicdb/proofs/", get(proofs))
        .route("/atomicdb/proof/{key}/", get(proof_walk))
        .route("/atomicdb/proof/{key}/look/", get(proof_look))
        .route("/atomicdb/proofs/{user}/", get(proofs))
        .route("/atomicdb/campaigns/", get(campaigns))
        .route("/atomicdb/notifications/", get(notifications))
        .route("/atomicdb/following/", get(following))
        .route("/atomicdb/sitemap.xml", get(sitemap))
        .route("/atomicdb/docs/", get(docs))
        .route("/atomicdb/docs/{slug}/", get(docs))
        .route("/atomicdb/api/live-request/{key}/", get(live_request))
        .route("/static/{*path}", get(static_file));
    // The site's own write doors, only with a writer: without one nginx keeps
    // sending these POSTs to Django.
    let router = if state.writer.is_some() {
        // The Alice Atomic game page and API (`server/alice.rs`).
        alice::mount(router)
            .route("/atomicdb/queue/bump/{id}/", post(queue_bump).get(post_only))
            .route("/atomicdb/queue/cancel/{id}/", post(queue_cancel).get(post_only))
            .route("/atomicdb/queue/clear/", post(queue_clear).get(post_only))
            .route("/atomicdb/queue/lifo/", post(queue_lifo).get(post_only))
            .route("/atomicdb/queue/adopt/", post(queue_adopt).get(post_only))
            .route("/atomicdb/queue/subscribe/", post(queue_subscribe).get(post_only))
            .route("/atomicdb/notifications/", post(notifications_post))
            .route("/atomicdb/follow/{key}/", post(follow_post).get(post_only))
            .route("/atomicdb/note/next/", get(note_next))
            .route("/atomicdb/note/{key}/", post(note_post).get(post_only))
            .route("/atomicdb/queue/batch/{id}/", post(queue_batch).get(post_only))
            .route("/atomicdb/notifications/settings/", post(account_settings_post))
            .route("/atomicdb/campaign/{id}/vote/", post(campaign_vote).get(post_only))
    } else {
        router
    };
    // The moderation and campaign doors (`people_doors.rs`).
    let router = if state.writer.is_some() { crate::people_doors::mount(router) } else { router };
    let router = crate::people_doors::mount_reads(router);
    router.fallback(not_ported).with_state(state)
}

// ---------------------------------------------------------------- statics

pub fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "webmanifest" => "application/manifest+json",
        "wasm" => "application/wasm",
        "webp" => "image/webp",
        "png" => "image/png",
        "html" => "text/html; charset=utf-8",
        "md" | "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn compressible(path: &str) -> bool {
    matches!(path.rsplit('.').next().unwrap_or(""), "css" | "js" | "mjs" | "json" | "svg" | "wasm" | "html" | "txt" | "md")
}

fn walk(dir: &FsPath, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push(p);
            }
        }
    }
}

/// Load `<site_root>/static/**` into memory (with precompressed siblings).
/// Returns the files and the static version (first 10 hex characters of a
/// digest of every file, v1's `static_version`).
pub fn load_statics(site_root: &FsPath) -> (HashMap<String, StaticFile>, String) {
    let base = site_root.join("static");
    let mut files = Vec::new();
    walk(&base, &mut files);
    files.sort();
    let mut map = HashMap::new();
    let mut digest = xxhash_rust::xxh3::Xxh3::new();
    for p in files {
        let rel = p.strip_prefix(&base).unwrap_or(&p).to_string_lossy().replace('\\', "/");
        if rel.ends_with(".br") || rel.ends_with(".gz") {
            continue;
        }
        let Ok(raw) = std::fs::read(&p) else { continue };
        let read = |ext: &str| std::fs::read(format!("{}.{ext}", p.display())).ok().map(Bytes::from);
        let h = xxhash_rust::xxh3::xxh3_64(&raw);
        digest.update(rel.as_bytes());
        digest.update(&h.to_le_bytes());
        map.insert(
            rel.clone(),
            StaticFile { ctype: content_type(&rel), etag: format!("\"{h:016x}\""), br: read("br"), gz: read("gz"), raw: Bytes::from(raw) },
        );
    }
    (map, format!("{:016x}", digest.digest())[..10].to_string())
}

/// Copy the v1 static tree, the v2 assets and OpenBench's logo under `<site_root>/static/` and
/// write `.br` (quality 11) and `.gz` (level 9) siblings for text files.
pub fn assemble(v1_static: &FsPath, v2_assets: &FsPath, site_root: &FsPath, logo: Option<&FsPath>) -> std::io::Result<(usize, u64, u64)> {
    let dest = site_root.join("static");
    let mut copied = Vec::new();
    // The nav's OpenBench logo is OpenBench's /static/logo.svg.
    if let Some(logo) = logo.filter(|l| l.exists()) {
        std::fs::create_dir_all(&dest)?;
        std::fs::copy(logo, dest.join("logo.svg"))?;
        copied.push(dest.join("logo.svg"));
    }
    for (src, sub) in [(v1_static.to_path_buf(), PathBuf::from("atomicdb")), (v2_assets.to_path_buf(), PathBuf::from("atomicdb/v2"))] {
        let mut files = Vec::new();
        walk(&src, &mut files);
        for f in files {
            let rel = f.strip_prefix(&src).unwrap_or(&f);
            let to = dest.join(&sub).join(rel);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&f, &to)?;
            copied.push(to);
        }
    }
    // The islands' bundle, if cargo leptos built it.
    let mut pkg = Vec::new();
    walk(&dest.join("atomicdb/pkg"), &mut pkg);
    copied.extend(pkg.into_iter().filter(|p| !p.to_string_lossy().ends_with(".br") && !p.to_string_lossy().ends_with(".gz")));
    let (mut raw_total, mut br_total) = (0u64, 0u64);
    for f in &copied {
        let name = f.to_string_lossy().to_string();
        if !compressible(&name) {
            continue;
        }
        let data = std::fs::read(f)?;
        let br = brotli(&data, 11);
        raw_total += data.len() as u64;
        br_total += br.len() as u64;
        std::fs::write(format!("{name}.br"), br)?;
        std::fs::write(format!("{name}.gz"), gzip(&data, 9))?;
    }
    Ok((copied.len(), raw_total, br_total))
}

/// Build the app state from a site and the built site root.
pub fn state(site: Arc<dyn SiteRead>, sessions: Arc<dyn Sessions>, site_root: &FsPath, origin: &str) -> Shared {
    state_with_writer(site, sessions, None, site_root, origin)
}

/// The same, with the writer behind the site's own write doors (the queue
/// buttons, notices seen on visit); without one those routes are not
/// mounted and their POSTs stay on Django.
pub fn state_with_writer(
    site: Arc<dyn SiteRead>,
    sessions: Arc<dyn Sessions>,
    writer: Option<Arc<dyn SiteWrite>>,
    site_root: &FsPath,
    origin: &str,
) -> Shared {
    let (statics, version) = load_statics(site_root);
    let hydration = hydration_scripts(&version);
    Arc::new(AppState {
        site,
        sessions,
        writer,
        assets: Assets { version, hydration, origin: origin.to_string() },
        cache: PageCache::default(),
        statics,
    })
}

/// The islands bundle in the release: cargo-leptos writes
/// `static/atomicdb/pkg/av2_web.js` and `av2_web.wasm`.
pub const WASM_NAME: &str = "av2_web";

/// Leptos's `<HydrationScripts islands=true>` for our package path.
///
/// Leptos names the WASM file `<output-name>.wasm` only when the crate was
/// compiled by cargo-leptos (`LEPTOS_OUTPUT_NAME` set at compile time);
/// otherwise it asks for `<output-name>_bg.wasm`.  The release builds
/// av2-server (the site in the writer's process) with plain cargo, so the
/// page asked for `av2_web_bg.wasm` while the site ships `av2_web.wasm`
/// (prod survived on an nginx alias, PR #462).  The file name is pinned here
/// so every build asks for the file cargo-leptos writes.
///
/// `version` (the static version, a digest of every static file) goes on the
/// bundle's URLs as `?v=`: the files keep their names from release to
/// release, and a browser that cached them for 30 days (nginx's old policy)
/// kept running the previous release's islands (the board glue of #469).
pub fn hydration_scripts(version: &str) -> String {
    use leptos::prelude::*;
    let options = leptos::config::LeptosOptions::builder().output_name(WASM_NAME).site_pkg_dir("static/atomicdb/pkg").build();
    let html = pages::html(move || view! { <leptos::hydration::HydrationScripts options=options islands=true/> });
    let bg = format!("{WASM_NAME}_bg");
    let html =
        html.replace(&format!("/{bg}.wasm"), &format!("/{WASM_NAME}.wasm")).replace(&format!("\"{bg}\""), &format!("\"{WASM_NAME}\""));
    let html = if version.is_empty() {
        html
    } else {
        // The preload links, then the loader's two template URLs.
        html.replace(&format!("/{WASM_NAME}.js\""), &format!("/{WASM_NAME}.js?v={version}\""))
            .replace(&format!("/{WASM_NAME}.wasm\""), &format!("/{WASM_NAME}.wasm?v={version}\""))
            .replace("${output_name}.js`", &format!("${{output_name}}.js?v={version}`"))
            .replace("${wasm_output_name}.wasm`", &format!("${{wasm_output_name}}.wasm?v={version}`"))
    };
    format!("<style>leptos-island{{display:contents}}</style>\n{html}\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::NoSessions;
    use crate::fixture::FixtureSite;
    use axum::http::Request;
    use tower::ServiceExt;

    fn app() -> (Router, Arc<FixtureSite>) {
        let site = Arc::new(FixtureSite::load().unwrap());
        let st = state(site.clone(), Arc::new(NoSessions), FsPath::new("does-not-exist"), "https://example.org");
        (router(st), site)
    }

    async fn get(app: &Router, uri: &str, headers: &[(&str, &str)]) -> Response<Body> {
        let mut r = Request::builder().uri(uri);
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        app.clone().oneshot(r.body(Body::empty()).unwrap()).await.unwrap()
    }

    async fn text(r: Response<Body>) -> String {
        let b = axum::body::to_bytes(r.into_body(), 1 << 26).await.unwrap();
        String::from_utf8(b.to_vec()).unwrap()
    }

    const ROOT: &str = "b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879";

    /// A full cache drops the cheap pages and keeps the slow ones.
    #[test]
    fn a_full_cache_keeps_the_slow_pages() {
        let entry = || {
            Arc::new(Cached {
                version: 1,
                built: Instant::now(),
                rendered: None,
                status: StatusCode::OK,
                ctype: "text/html",
                etag: String::new(),
                raw: Bytes::new(),
                br: Bytes::new(),
                gz: Bytes::new(),
            })
        };
        let cache = PageCache::default();
        cache.put("home".into(), entry(), true);
        for i in 0..CACHE_MAX {
            cache.put(format!("explore/{i}"), entry(), false);
        }
        assert!(cache.get("home").is_some(), "the home page survives the overflow");
        assert!(cache.get("explore/0").is_none(), "the cheap pages went");
        assert_eq!(cache.len(), 2);
    }

    /// A body rendered elsewhere (the API's request doors) in the shell.
    #[test]
    fn shell_page_wraps_a_body() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let st = state(site, Arc::new(NoSessions), FsPath::new("does-not-exist"), "https://example.org");
        let body = "<p class=\"dim\">That FEN was not accepted:\n<strong>x</strong>\n<a href=\"/atomicdb/\">Back to the home page</a></p>"
            .to_string();
        let html = shell_page(&st, "AtomicDB", body.clone(), None, "/atomicdb/fen/");
        assert!(html.starts_with("<!DOCTYPE html>") || html.starts_with("<!doctype html>"), "{}", &html[..80.min(html.len())]);
        assert!(html.contains(&body) && html.contains("<title>AtomicDB"));
        assert!(html.contains("/login/?next=/atomicdb/fen/"), "the sign-in links carry the path");
    }

    #[tokio::test]
    async fn explorer_renders_like_v1() {
        let (app, _) = app();
        let r = get(&app, &format!("/atomicdb/explore/{ROOT}/"), &[]).await;
        assert_eq!(r.status(), StatusCode::OK);
        let html = text(r).await;
        for needle in [
            "<h2 id=\"opening-name\"",
            "Starting position",
            "class=\"pos-eval\"",
            "class=\"evalbar\"",
            "<span class=\"dim\">No moves yet</span>",
            "data-orig=\"+1184cp\"",
            "id=\"board\"",
            "class=\"atomic-board cg-wrap brown cburnett\"",
            "data-best-move=\"g1f3\"",
            "id=\"reqbtn\"",
            "<strong data-uci=\"g1f3\" title=\"g1f3\">Nf3</strong>",
            "<span class=\"opening-enters\">King's Knight Opening</span>",
            "class=\"dim proofnums\">170 / 967</td>",
            "<td title=\"searched to 10B nodes \u{b7} visits 2\" class=\"dim depthcol\">10B</td>",
            "class=\"wdl-w\" style=\"width:99%;\"",
            "visits 6 \u{b7} nodes 12.78B \u{b7} 3,504.9s",
            "https://lichess.org/analysis/atomic/rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR_w_KQkq_-_0_1",
            "<leptos-island",
            "/static/atomicdb/v2/explore.js",
        ] {
            assert!(html.contains(needle), "missing {needle:?}");
        }
    }

    #[tokio::test]
    async fn route_builds_line_and_links() {
        let (app, site) = app();
        let nf3 = site.explorer(ROOT, &[]).unwrap().rows[0].key.clone();
        let html = text(get(&app, &format!("/atomicdb/explore/{nf3}/?play=g1f3"), &[]).await).await;
        assert!(html.contains("<div class=\"linebox\">"));
        assert!(html.contains("<span class=\"dim\">1.</span>"));
        assert!(html.contains("?play=g1f3%2C"), "child links extend the route");
    }

    #[tokio::test]
    async fn unknown_position_is_404() {
        let (app, _) = app();
        let r = get(&app, &format!("/atomicdb/explore/{}/", "0".repeat(64)), &[]).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = get(&app, "/atomicdb/explore/not-a-key/", &[]).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn etag_and_compression() {
        let (app, site) = app();
        let r = get(&app, "/atomicdb/queue/", &[("accept-encoding", "gzip, deflate, br")]).await;
        assert_eq!(r.headers()[header::CONTENT_ENCODING], "br");
        let etag = r.headers()[header::ETAG].to_str().unwrap().to_string();
        let r = get(&app, "/atomicdb/queue/", &[("if-none-match", &etag)]).await;
        assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
        site.bump_epoch();
        let r = get(&app, "/atomicdb/queue/", &[("if-none-match", &etag)]).await;
        assert_eq!(r.status(), StatusCode::OK, "a new epoch is a new ETag");
        let r = get(&app, "/atomicdb/queue/", &[("accept-encoding", "gzip")]).await;
        assert_eq!(r.headers()[header::CONTENT_ENCODING], "gzip");
    }

    /// opabinia, 30-Nov-2026: a `?play=` that does not replay from the
    /// start position must not be copied into the page's links (goto then
    /// refuses the move); a valid one is.
    #[tokio::test]
    async fn an_explorer_link_never_carries_a_route_that_does_not_replay() {
        let (app, site) = app();
        let nf3 = site.explorer(ROOT, &[]).unwrap().rows.iter().find(|r| r.uci == "g1f3").unwrap().key.clone();
        let bad = text(get(&app, &format!("/atomicdb/explore/{nf3}/?play=f7f6"), &[]).await).await;
        // The page's own URL may still name it (the sign-in link's `next`);
        // no link to a move (`<route>,<move>`) and not the board's route.
        assert!(!bad.contains("play=f7f6%2C") && !bad.contains("&quot;play&quot;:&quot;f7f6"), "a broken route leaked into the links");
        let good = text(get(&app, &format!("/atomicdb/explore/{nf3}/?play=g1f3"), &[]).await).await;
        assert!(good.contains("?play=g1f3%2C"), "the valid route is carried on");
    }

    /// torom, 1-Dec-2026: "Copy this FEN" was an empty box.  The view macro
    /// wrote a literal `inner_html="<svg ...>"` out as an attribute named
    /// `inner_html`; the icons are in the button now (v1 explore.html), and
    /// no page carries such an attribute.
    #[tokio::test]
    async fn the_fen_box_has_its_icons_and_no_page_an_inner_html_attribute() {
        let (app, _) = app();
        let explorer = text(get(&app, &format!("/atomicdb/explore/{ROOT}/"), &[]).await).await;
        let copy = &explorer[explorer.find("id=\"fen-copy\"").unwrap()..];
        let copy = &copy[..copy.find("</button>").unwrap()];
        assert!(copy.contains("<svg") && copy.contains("class=\"ico-copy\"") && copy.contains("class=\"ico-done\""), "{copy}");
        let lichess = &explorer[explorer.find("id=\"fen-lichess\"").unwrap()..];
        let lichess = &lichess[..lichess.find("</a>").unwrap()];
        assert!(lichess.contains("<svg") && lichess.contains(">lichess</span>"), "{lichess}");
        for uri in [format!("/atomicdb/explore/{ROOT}/"), "/atomicdb/".into(), "/atomicdb/user/Torom/".into(), "/atomicdb/roots/".into()] {
            let page = text(get(&app, &uri, &[]).await).await;
            assert!(!page.contains(" inner_html="), "{uri}: a literal inner_html became an attribute");
        }
    }

    /// A miss says where its time went; a hit says it was one.
    #[tokio::test]
    async fn server_timing_breaks_a_miss_down() {
        let (app, _) = app();
        let timing = |r: &Response<Body>| {
            r.headers().get_all("server-timing").iter().map(|v| v.to_str().unwrap().to_string()).collect::<Vec<_>>().join(", ")
        };
        let uri = format!("/atomicdb/explore/{ROOT}/");
        let miss = timing(&get(&app, &uri, &[]).await);
        for part in ["app;dur=", "version;dur=", "render;dur=", "build;dur=", "cache;desc=miss"] {
            assert!(miss.contains(part), "{miss}");
        }
        let hit = timing(&get(&app, &uri, &[]).await);
        assert!(hit.contains("cache;desc=hit") && !hit.contains("render;dur="), "{hit}");
    }

    #[tokio::test]
    async fn other_pages_render() {
        let (app, _) = app();
        for (uri, needle) in [
            ("/atomicdb/roots/", "id=\"moves-plot\""),
            ("/atomicdb/roots/?sort=-now", "Named openings"),
            ("/atomicdb/queue/", "nodes searched in the last hour"),
            ("/atomicdb/contributors/", "lead-row lead-head"),
            ("/atomicdb/contributors/?since=all&sort=solved", "<b>M25</b>"),
            ("/atomicdb/map/", "id=\"conquest\""),
            ("/atomicdb/endgames/", "<h1>Endgames</h1>"),
            ("/atomicdb/", "Other openings"),
            ("/atomicdb/campaigns/", "campaign-cards"),
        ] {
            let r = get(&app, uri, &[]).await;
            assert_eq!(r.status(), StatusCode::OK, "{uri}");
            assert!(text(r).await.contains(needle), "{uri}: {needle}");
        }
        let r = get(&app, "/atomicdb/not-a-page/", &[]).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    /// math_god and jean_heibig, 31-Dec-2026: click through a proof.
    #[cfg(feature = "store")]
    #[tokio::test]
    async fn a_proof_has_a_page_to_click_through() {
        use crate::fixture::PROOF_KEY;
        let (app, _) = app();
        let page = format!("/atomicdb/proof/{PROOF_KEY}/");
        let html = text(get(&app, &format!("{page}?play=c4c5"), &[]).await).await;
        assert!(html.contains("<title>White wins in 8") && html.contains("data-play=\"c4c5\"") && html.contains("proof-walk.js"), "{html}");
        let look = |play: String| {
            let (app, uri) = (app.clone(), format!("{page}look/?play={play}"));
            async move {
                let r = get(&app, &uri, &[]).await;
                (r.status(), serde_json::from_str::<serde_json::Value>(&text(r).await).unwrap())
            }
        };
        let (status, first) = look(String::new()).await;
        assert_eq!((status, &first["winner"], &first["length"]), (StatusCode::OK, &true.into(), &8.into()), "{first}");
        assert_eq!(first["moves"].as_array().unwrap().len(), 1, "the winner's one move: {first}");
        let (_, then) = look(first["moves"][0][0].as_str().unwrap().into()).await;
        assert!(then["winner"] == false && then["line"].as_array().unwrap().len() == 1, "{then}");
        let left: Vec<u64> = then["moves"].as_array().unwrap().iter().map(|m| m[2].as_u64().unwrap()).collect();
        assert!(left.len() > 1 && left.is_sorted_by(|a, b| a >= b), "the longest first: {left:?}");
        let (status, no) = look("a1a1".into()).await;
        assert!(status == StatusCode::NOT_FOUND && no["error"].is_string(), "{no}");
        assert_eq!(look(vec!["a1a1"; 500].join(",")).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(get(&app, &format!("/atomicdb/proof/{ROOT}/"), &[]).await.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn people_pages_render() {
        let (app, _) = app();
        for (uri, needle) in [
            ("/atomicdb/workers/", "279 workers from 8 accounts"),
            ("/atomicdb/workers/", "<details class=\"fleet-server\">"),
            ("/atomicdb/workers/", "quiet, last heard 13\u{a0}minutes ago"),
            ("/atomicdb/user/Torom/", "<strong>#3</strong> of 40 all time"),
            ("/atomicdb/user/Torom/", "Torom\u{2019}s queue"),
            ("/atomicdb/user/Torom/", "Show all 57 workers"),
            ("/atomicdb/user/Torom/", "Nov 15 to Nov 28 \u{b7} "),
            ("/atomicdb/user/Torom/", "busiest day 6.04T"),
            ("/atomicdb/user/Torom/", "href=\"/atomicdb/clubs/100t/\""),
            ("/atomicdb/user/Torom/workers/", "<table class=\"contrib-workers\">"),
            ("/atomicdb/clubs/", "Pick a club to see who is in it."),
            ("/atomicdb/clubs/1T/", "accounts in the 1T club."),
        ] {
            let r = get(&app, uri, &[]).await;
            assert_eq!(r.status(), StatusCode::OK, "{uri}");
            assert!(text(r).await.contains(needle), "{uri}: {needle}");
        }
        let anon = text(get(&app, "/atomicdb/user/Torom/?cancelled=5", &[]).await).await;
        assert!(!anon.contains("Withdraw") && !anon.contains("queue-receipt"), "no controls on someone else's page");
        let r = get(&app, "/atomicdb/user/torom/", &[]).await;
        assert_eq!(r.status(), StatusCode::FOUND, "another case goes to the real page");
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/user/Torom/");
        // The header's user search.
        let r = get(&app, "/atomicdb/user/?q=+torom+", &[]).await;
        assert_eq!(r.status(), StatusCode::FOUND, "the search sends to the profile");
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/user/Torom/", "straight to the account's own spelling");
        // Eclipsia, 18-Dec-2026: spaces, dots, dashes and underscores do not count.
        let r = get(&app, "/atomicdb/user/?q=TO-ROM", &[]).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/user/Torom/", "a loose match opens the one account");
        let r = get(&app, "/atomicdb/user/?q=", &[]).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/contributors/", "an empty search lists everyone");
        assert!(text(get(&app, "/atomicdb/clubs/", &[]).await).await.contains(r#"action="/atomicdb/user/""#), "every page has the search");
        assert_eq!(get(&app, "/atomicdb/user/nobody-at-all/", &[]).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(get(&app, "/atomicdb/user/nobody-at-all/workers/", &[]).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(get(&app, "/atomicdb/clubs/nope/", &[]).await.status(), StatusCode::NOT_FOUND);
    }

    struct Approver;
    impl Sessions for Approver {
        fn user(&self, key: &str) -> Option<User> {
            match key {
                "mod" => Some(User { id: 1, username: "belzedar".into(), is_staff: true, approver: true }),
                "plain" => Some(User { id: 2, username: "plain".into(), is_staff: false, approver: false }),
                _ => None,
            }
        }
    }

    #[tokio::test]
    async fn account_and_fun_pages() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let app = router(state(site, Arc::new(Approver), FsPath::new("does-not-exist"), "https://example.org"));
        // Settings: sign in first; then the form with the account's values.
        let r = get(&app, "/atomicdb/notifications/settings/", &[]).await;
        assert_eq!(r.status(), StatusCode::FOUND);
        assert!(r.headers()[header::LOCATION].to_str().unwrap().starts_with("/login/?next="));
        let r = get(&app, "/atomicdb/notifications/settings/?saved=1", &[("cookie", "sessionid=mod")]).await;
        assert_eq!(r.headers()[header::CACHE_CONTROL], "private, no-store");
        let html = text(r).await;
        for needle in [
            "Account settings",
            "name=\"n_mate\" value=\"1\" checked",
            "name=\"n_eval_by\"",
            "value=\"Torom, anonymous\"",
            "<option value=\"7\" selected",
            ">desk<",
            "Same as account (Mine first)",
            "Same as account (King's Knight Opening)",
            "Older machines (1)",
            "class=\"acct-saved\"",
        ] {
            assert!(html.contains(needle), "settings: {needle}");
        }
        // The moderators' link stands on every page (math_god, 30-Dec-2026).
        for page in ["", "queue/", "docs/", "docs/queue/", "fun/", "roots/", "endgames/", "new/", "map/", "milestones/"] {
            for (who, seen) in [("sessionid=mod", true), ("sessionid=plain", false), ("", false)] {
                let html = text(get(&app, &format!("/atomicdb/{page}"), &[("cookie", who)]).await).await;
                assert_eq!(html.contains("href=\"/atomicdb/suggestions/\""), seen, "{page} {who}");
            }
        }
        // Moderation: approvers only.
        assert_eq!(get(&app, "/atomicdb/suggestions/", &[]).await.headers()[header::LOCATION], "/login/");
        assert_eq!(get(&app, "/atomicdb/suggestions/", &[("cookie", "sessionid=plain")]).await.headers()[header::LOCATION], "/index/");
        let r = get(&app, "/atomicdb/suggestions/?review=kept&line=set", &[("cookie", "sessionid=mod")]).await;
        assert_eq!(r.status(), StatusCode::OK);
        let html = text(r).await;
        for needle in [
            "Names under review <span class=\"dim\">(1)</span>",
            "Kept: the name stays and the review is closed.",
            "Saved: links to that name now take this line.",
            "Restore catalogue name",
            "now reads 'Reti Opening'",
            ">1. Nf3</a>",
            "<span class=\"dim\">HIDE NAME:</span>",
            "SHOW NAME AGAIN",
            "action=\"/atomicdb/suggestions/\"",
        ] {
            assert!(html.contains(needle), "suggestions: {needle}");
        }
        for (uri, needle) in [
            ("/atomicdb/fun/", "href=\"/atomicdb/fun/tictactoedb/\""),
            ("/atomicdb/new/", "class=\"news\""),
            ("/atomicdb/fun/alice-atomic/", "data-csrf=\"\""),
            ("/atomicdb/fun/alice-atomic/", "/static/atomicdb/funquests/alice_atomic_ui.js"),
            ("/atomicdb/fun/tictactoedb/", "/static/atomicdb/funquests/tictactoedb.js"),
        ] {
            let r = get(&app, uri, &[]).await;
            assert_eq!(r.status(), StatusCode::OK, "{uri}");
            assert!(text(r).await.contains(needle), "{uri}: {needle}");
        }
        // Its switch is off.
        assert_eq!(get(&app, "/atomicdb/app/", &[]).await.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn signed_in_explorer() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let app = router(state(site, Arc::new(Approver), FsPath::new("does-not-exist"), "https://example.org"));
        let page = format!("/atomicdb/explore/{ROOT}/?cancelled=12");
        // belzedar (staff): own request, slider, bar, pending name, receipt.
        let mine = text(get(&app, &page, &[("cookie", "sessionid=mod")]).await).await;
        for needle in [
            "Your request here is ",
            "#3",
            "12 of your requests started in the last hour, 38 wait",
            "action=\"/atomicdb/queue/bump/4242/\"",
            "action=\"/atomicdb/queue/cancel/4242/\"",
            "Other people asked for the same position",
            "class=\"depthrow\"",
            ">78\u{d7}64M<",
            "already searched to 128.0M",
            "id=\"msbar\"",
            "class=\"ms-box",
            "id=\"msdepth\"",
            "/static/atomicdb/v2/multiselect.js",
            "id=\"proofup\"",
            "/static/atomicdb/v2/proof-upload.js",
            "Edit your pending suggestion",
            "value=\"Starting position\"",
            "Update suggestion",
            "Request withdrawn.",
            "action=\"/atomicdb/queue/cancel/12/\"",
        ] {
            assert!(mine.contains(needle), "signed in: {needle}");
        }
        // Another account: the bar, no slider (not staff, no worker), none of belzedar's parts.
        let plain = text(get(&app, &page, &[("cookie", "sessionid=plain")]).await).await;
        assert!(plain.contains("id=\"msbar\"") && !plain.contains("id=\"msdepth\"") && !plain.contains("class=\"depthrow\""));
        assert!(!plain.contains("queue/bump/4242") && !plain.contains("Edit your pending suggestion"));
        // Anonymous: the shared page, none of it, and the receipt is not shown.
        let anon = text(get(&app, &page, &[]).await).await;
        for needle in ["msbar", "ms-box", "depthrow", "queue/bump", "Request withdrawn.", "multiselect.js", "proofup", "proof-upload.js"] {
            assert!(!anon.contains(needle), "anonymous: {needle}");
        }
        // The in-place navigation JSON is the account's page too.
        let nav = text(get(&app, &format!("/atomicdb/nav/explore/{ROOT}/"), &[("cookie", "sessionid=mod")]).await).await;
        assert!(nav.contains("msbar") && nav.contains("queue/bump/4242"));
        // A closed position has the bar for the browsers that ask for it
        // ("Tick moves: Always"), and no box of its own.
        let closed = "44f2d0896f686292aa2f8786c74e2c1a9553508683ed96f3ac86d6a90cb9f6d6";
        let page = text(get(&app, &format!("/atomicdb/explore/{closed}/"), &[("cookie", "sessionid=plain")]).await).await;
        assert!(page.contains("id=\"msbar\"") && page.contains("data-solved=\"1\"") && page.contains("/static/atomicdb/v2/multiselect.js"));
        assert!(!page.contains("class=\"ms-box") && page.contains("data-tick=\""), "{page}");
        assert!(!mine.contains("data-solved") && !mine.contains("data-tick"));
        let anon = text(get(&app, &format!("/atomicdb/explore/{closed}/"), &[]).await).await;
        assert!(!anon.contains("msbar") && !anon.contains("data-tick"));
    }

    /// arcg3, 30-Nov-2026: after a move clicked in place, the new position's
    /// multi-select bar stayed hidden and "Request N selected" stuck at 0,
    /// because explore-nav.js re-ran explore.js's per-position block but not
    /// multiselect.js's.  Every per-position script ends by calling its own
    /// `window.atomicdbX()`; the in-place navigation must call each of them.
    #[test]
    fn in_place_navigation_reruns_every_per_position_script() {
        let nav = include_str!("../assets/explore-nav.js");
        for (file, src) in [
            ("explore.js", include_str!("../assets/explore.js")),
            ("multiselect.js", include_str!("../assets/multiselect.js")),
            ("proof-upload.js", include_str!("../assets/proof-upload.js")),
            ("line-sweep.js", include_str!("../assets/line-sweep.js")),
            ("conquest.js", include_str!("../assets/conquest.js")),
            ("prove-here.js", include_str!("../assets/prove-here.js")),
            ("notes.js", include_str!("../assets/notes.js")),
            ("phone.js", include_str!("../assets/phone.js")),
        ] {
            let last = src.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap();
            let name =
                last.strip_prefix("window.").and_then(|l| l.strip_suffix("();")).unwrap_or_else(|| panic!("{file} ends with {last}"));
            assert!(src.contains(&format!("window.{name} = function")), "{file} defines {name}");
            assert!(nav.contains(&format!("window.{name}();")), "explore-nav.js apply() must call {name} ({file})");
        }
    }

    /// Eclipsia, 30-Nov-2026: the board stays mounted while the page moves
    /// around it, so Chessground's cached bounds must be dropped as each
    /// press starts (capture phase, before Chessground's handler), or a
    /// click lands rows away from the cursor.
    #[test]
    fn the_board_refreshes_its_bounds_on_every_press() {
        let glue = include_str!("islands/chessground_glue.js");
        assert!(glue.contains("ground.state.dom.bounds.clear()"));
        for ev in ["'mousedown'", "'touchstart'"] {
            assert!(glue.contains(&format!("el.addEventListener({ev}, fresh, {{ capture: true, passive: true }})")), "{ev}");
        }
    }

    /// The page's hydration script and the release agree on the WASM file:
    /// cargo-leptos writes `pkg/av2_web.wasm`, and a plain `cargo test`
    /// (no `LEPTOS_OUTPUT_NAME`, like the release's av2-server) is exactly
    /// the build that used to ask for `av2_web_bg.wasm`.
    #[test]
    fn hydration_asks_for_the_wasm_file_the_build_writes() {
        let h = hydration_scripts("");
        assert!(h.contains("\"av2_web\"") && h.contains("/static/atomicdb/pkg/av2_web.wasm"), "{h}");
        assert!(!h.contains("av2_web_bg"), "{h}");
    }

    /// The bundle keeps its file names across releases, so every URL the page
    /// loads it by carries the static version: the two preload links and the
    /// loader's import of the JS and fetch of the WASM.  (Cached for 30 days
    /// under one name, the #469 board glue never reached browsers that had
    /// the old one, and the board stopped taking clicks after an in-place
    /// move.)
    #[test]
    fn the_bundle_urls_carry_the_static_version() {
        let h = hydration_scripts("0123456789");
        assert!(h.contains("/static/atomicdb/pkg/av2_web.js?v=0123456789\""), "{h}");
        assert!(h.contains("/static/atomicdb/pkg/av2_web.wasm?v=0123456789\""), "{h}");
        assert!(h.contains("${output_name}.js?v=0123456789`"), "{h}");
        assert!(h.contains("${wasm_output_name}.wasm?v=0123456789`"), "{h}");
        assert!(
            !h.contains(".js\"") && !h.contains(".wasm\"") && !h.contains(".js`") && !h.contains(".wasm`"),
            "an unversioned URL is left: {h}"
        );
    }

    #[derive(Default)]
    struct FakeWriter {
        log: Mutex<Vec<String>>,
        /// How "Clear my queue" goes: 0 all of it, 1 a later chunk refused
        /// (partial), 2 the first chunk refused (nothing changed).
        clear_mode: Mutex<u8>,
    }
    impl SiteWrite for FakeWriter {
        fn queue(&self, account: &str, w: QueueWrite) -> Result<QueueAnswer, WriteError> {
            self.log.lock().unwrap().push(format!("{account} {w:?}"));
            let clear_mode = *self.clear_mode.lock().unwrap();
            Ok(match w {
                QueueWrite::Bump(_) => QueueAnswer::Status("moved".into()),
                QueueWrite::Batch { tasks, front: true } => QueueAnswer::Front(tasks.len() as u64),
                QueueWrite::Batch { tasks, .. } => QueueAnswer::Cleared { withdrawn: tasks.len() as u64, handed: 0, left: 0, error: None },
                QueueWrite::Withdraw(_) => QueueAnswer::Status("cancelled".into()),
                QueueWrite::Undo(_) => QueueAnswer::Status("restored".into()),
                QueueWrite::Clear if clear_mode == 2 => return Err(WriteError::Busy("frame too large".into())),
                QueueWrite::Clear if clear_mode == 1 => {
                    QueueAnswer::Cleared { withdrawn: 3_990, handed: 10, left: 36_000, error: Some("writer stopped".into()) }
                }
                QueueWrite::Clear => QueueAnswer::Cleared { withdrawn: 3, handed: 1, left: 0, error: None },
                QueueWrite::Lifo(_) | QueueWrite::Prefs(_) | QueueWrite::Serving { .. } => QueueAnswer::Ok,
                QueueWrite::Adopt { size, .. } if size > 0 => QueueAnswer::Adopted { status: "adopted".into(), adopted: 25, dropped: 2 },
                QueueWrite::Adopt { .. } => QueueAnswer::Adopted { status: "bad-request".into(), adopted: 0, dropped: 0 },
                QueueWrite::Subscribe { .. } => QueueAnswer::Status("subscribed".into()),
                QueueWrite::Unsubscribe { .. } => QueueAnswer::Status("unsubscribed".into()),
            })
        }
        fn meta(&self, w: MetaWrite) -> Result<String, WriteError> {
            let already = matches!(&w, MetaWrite::CampaignVote { token, .. } if token == "repeatvoter-0123456789");
            let unknown = matches!(&w, MetaWrite::CampaignVote { campaign: 999, .. });
            self.log.lock().unwrap().push(format!("{w:?}"));
            Ok(if unknown {
                "unknown-campaign"
            } else if already {
                "already-voted"
            } else {
                "ok"
            }
            .into())
        }
        fn campaign_votes(&self, _campaign: u64) -> Option<u64> {
            Some(5)
        }
    }

    #[tokio::test]
    async fn backlog_doors() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let w = Arc::new(FakeWriter::default());
        let app =
            router(state_with_writer(site, Arc::new(Approver), Some(w.clone()), FsPath::new("does-not-exist"), "https://example.org"));
        let tok = "abcdefghijklmnopqrstuvwxyzABCDEF";
        let cookie = format!("sessionid=mod; csrftoken={tok}");
        let ok = [("cookie", cookie.as_str()), ("origin", "https://example.org")];
        let r = post_form(&app, "/atomicdb/queue/adopt/", &format!("csrfmiddlewaretoken={tok}&backlog=deep-wins&size=10"), &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/queue/?adopt=adopted&backlog=deep-wins&n=25&dropped=2#backlog");
        assert!(w.log.lock().unwrap().last().unwrap().contains("belzedar Adopt { backlog: \"deep-wins\", size: 10 }"));
        let r = post_form(&app, "/atomicdb/queue/adopt/", &format!("csrfmiddlewaretoken={tok}&backlog=x&size=ten&format=json"), &ok).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert_eq!(text(r).await, r#"{"adopted":0,"dropped":0,"status":"bad-request"}"#);
        // A large amount goes to the writer in steps of at most 100.
        let before = w.log.lock().unwrap().len();
        let r = post_form(&app, "/atomicdb/queue/adopt/", &format!("csrfmiddlewaretoken={tok}&backlog=shallow&size=250"), &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/queue/?adopt=adopted&backlog=shallow&n=75&dropped=6#backlog");
        let steps: Vec<String> = w.log.lock().unwrap()[before..].to_vec();
        assert_eq!(steps.len(), 3, "{steps:?}");
        assert!(steps[0].contains("size: 100 }") && steps[2].contains("size: 50 }"), "{steps:?}");
        let r =
            post_form(&app, "/atomicdb/queue/adopt/", &format!("csrfmiddlewaretoken={tok}&backlog=shallow&size=10001&format=json"), &ok)
                .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        // Subscribe without a size: the backlog's middle size.
        let r = post_form(&app, "/atomicdb/queue/subscribe/", &format!("csrfmiddlewaretoken={tok}&backlog=deep-wins"), &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/queue/?sub=subscribed&backlog=deep-wins#backlog");
        assert!(w.log.lock().unwrap().last().unwrap().contains("Subscribe { backlog: \"deep-wins\", size: 10 }"));
        let r =
            post_form(&app, "/atomicdb/queue/subscribe/", &format!("csrfmiddlewaretoken={tok}&backlog=deep-wins&action=unsubscribe"), &ok)
                .await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/queue/?sub=unsubscribed&backlog=deep-wins#backlog");
        // Anonymous: the login, or 401 JSON.
        let anon = format!("csrftoken={tok}");
        let anon = [("cookie", anon.as_str()), ("origin", "https://example.org")];
        let r = post_form(&app, "/atomicdb/queue/adopt/", &format!("csrfmiddlewaretoken={tok}&backlog=deep-wins&size=10"), &anon).await;
        assert_eq!(r.headers()[header::LOCATION], "/login/?next=/atomicdb/queue/%23backlog");
        let r = post_form(&app, "/atomicdb/queue/subscribe/", &format!("csrfmiddlewaretoken={tok}&format=json"), &anon).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        // The receipt on the queue page, for the account only.
        let page =
            text(get(&app, "/atomicdb/queue/?adopt=adopted&backlog=deep-wins&n=25&dropped=2", &[("cookie", "sessionid=mod")]).await).await;
        assert!(page.contains("Adopted <strong>25</strong> positions from Deep wins"), "receipt");
        let page = text(get(&app, "/atomicdb/queue/?adopt=adopted&backlog=deep-wins&n=25&dropped=2", &[]).await).await;
        assert!(!page.contains("queue-receipt"), "no receipt for anonymous visitors");
    }

    /// The explorer loads the best move before anybody clicks it: that marks
    /// no notice as seen, the click does.
    #[tokio::test]
    async fn an_early_load_is_not_a_visit() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let user = Approver.user("mod").unwrap();
        let key = site.notices(user.id, &user.username, 50).rows.iter().find(|n| !n.seen).expect("an unseen notice").key.clone();
        let w = Arc::new(FakeWriter::default());
        let app =
            router(state_with_writer(site, Arc::new(Approver), Some(w.clone()), FsPath::new("does-not-exist"), "https://example.org"));
        let uri = format!("/atomicdb/nav/explore/{key}/");
        get(&app, &uri, &[("cookie", "sessionid=mod"), ("x-early", "1")]).await;
        assert!(w.log.lock().unwrap().is_empty(), "{:?}", w.log.lock().unwrap());
        get(&app, &uri, &[("cookie", "sessionid=mod")]).await;
        assert!(w.log.lock().unwrap().last().unwrap().contains("NoticesSeen"));
    }

    /// Max, 27-Dec-2026: a batch to the front, or out of the queue.
    #[tokio::test]
    async fn batch_doors() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let w = Arc::new(FakeWriter::default());
        let app =
            router(state_with_writer(site, Arc::new(Approver), Some(w.clone()), FsPath::new("does-not-exist"), "https://example.org"));
        let tok = "abcdefghijklmnopqrstuvwxyzABCDEF";
        let cookie = format!("sessionid=mod; csrftoken={tok}");
        let ok = [("cookie", cookie.as_str()), ("origin", "https://example.org")];
        let form = |action: &str| format!("csrfmiddlewaretoken={tok}&action={action}&back=%2Fatomicdb%2Fqueue%2Fbelzedar%2F");
        let r = post_form(&app, "/atomicdb/queue/batch/7/", &form("front"), &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/queue/belzedar/?front=3");
        assert!(w.log.lock().unwrap().last().unwrap().contains("belzedar Batch { tasks: [70, 71, 72], front: true }"));
        let r = post_form(&app, "/atomicdb/queue/batch/7/", &form("withdraw"), &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/queue/belzedar/?cleared=3&handed=0");
        assert_eq!(post_form(&app, "/atomicdb/queue/batch/7/", &form("burn"), &ok).await.status(), StatusCode::BAD_REQUEST);
        // The page: the buttons for the account only.
        let mine = text(get(&app, "/atomicdb/queue/belzedar/?front=3", &[("cookie", "sessionid=mod")]).await).await;
        assert!(mine.contains("Moved 3 requests to the front of your queue.") && mine.contains("Move to front"), "{mine}");
        assert!(mine.contains("<strong>15</strong> of 38 done"), "{mine}");
        let other = text(get(&app, "/atomicdb/queue/belzedar/?front=3", &[]).await).await;
        assert!(!other.contains("Move to front") && !other.contains("Moved 3"), "{other}");
    }

    /// Max, 27-Dec-2026: follow a position from its page, and stop.
    /// A note on an endgame: the first click, the whole form, taking it back,
    /// and what is not one.
    #[tokio::test]
    async fn note_doors() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let key = site.next_note("", "x").expect("the sample has an endgame");
        let w = Arc::new(FakeWriter::default());
        let app =
            router(state_with_writer(site, Arc::new(Approver), Some(w.clone()), FsPath::new("does-not-exist"), "https://example.org"));
        let tok = "abcdefghijklmnopqrstuvwxyzABCDEF";
        let cookie = format!("sessionid=mod; csrftoken={tok}");
        let ok = [("cookie", cookie.as_str()), ("origin", "https://example.org")];
        let door = format!("/atomicdb/note/{key}/");
        let last = || w.log.lock().unwrap().last().cloned().unwrap_or_default();
        let r = post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&result=DRAW&quick=1"), &ok).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        assert!(last().contains("result: \"DRAW\", sure: 1, tags: [], why: \"\""), "{}", last());
        let back = format!("%2Fatomicdb%2Fexplore%2F{key}%2F");
        let body = format!("csrfmiddlewaretoken={tok}&result=WHITE_WIN&sure=3&tag0=1&tag2=1&why=+a%0Ab+&back={back}");
        let r = post_form(&app, &door, &body, &ok).await;
        assert_eq!(r.headers()[header::LOCATION], format!("/atomicdb/explore/{key}/"));
        assert!(last().contains("sure: 3, tags: [\"Pawn race\", \"Zugzwang\"], why: \"a b\""), "{}", last());
        post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&gone=1"), &ok).await;
        assert!(last().starts_with("NoteGone { account: \"belzedar\""), "{}", last());
        // The click from before signing in goes away.
        let both = format!("{cookie}; atomicdb_voter=oldvisitor-0123456789");
        let signed = [("cookie", both.as_str()), ("origin", "https://example.org")];
        post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&result=DRAW"), &signed).await;
        let two = w.log.lock().unwrap().iter().rev().take(2).cloned().collect::<Vec<_>>();
        assert!(two[0].starts_with("Note { account: \"belzedar\""), "{two:?}");
        assert!(two[1].starts_with("NoteGone { account: \"t:oldvisitor-0123456789\""), "{two:?}");
        // A visitor: the click without the reason, a cookie to know them by.
        let anon_cookie = format!("csrftoken={tok}");
        let anon = [("cookie", anon_cookie.as_str()), ("origin", "https://example.org"), ("x-forwarded-for", "192.0.2.7")];
        let r = post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&result=DRAW&why=spam&account=bob"), &anon).await;
        assert!(r.headers()[header::SET_COOKIE].to_str().unwrap().starts_with("atomicdb_voter="));
        assert!(last().starts_with("Note { account: \"t:") && last().contains("why: \"\""), "{}", last());
        post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&gone=1&account=bob"), &anon).await;
        assert!(last().starts_with("NoteGone { account: \"t:"), "{}", last());
        for _ in 0..VISITOR_NOTES {
            post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&result=DRAW"), &anon).await;
        }
        let r = post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&result=DRAW"), &anon).await;
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        // Not a result, a position with too many men, no token.
        let before = w.log.lock().unwrap().len();
        post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&result=MAYBE"), &ok).await;
        let start = "/atomicdb/note/b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879/";
        post_form(&app, start, &format!("csrfmiddlewaretoken={tok}&result=DRAW"), &ok).await;
        assert_eq!(post_form(&app, &door, "result=DRAW", &ok).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(w.log.lock().unwrap().len(), before);
        // "Next one", and the page, with an account and without.
        let r = get(&app, "/atomicdb/note/next/", &[("cookie", "sessionid=mod")]).await;
        assert_eq!(r.headers()[header::LOCATION], format!("/atomicdb/explore/{key}/"));
        let r = get(&app, "/atomicdb/note/next/", &[]).await;
        assert_eq!(r.headers()[header::LOCATION], format!("/atomicdb/explore/{key}/"));
        let page = text(get(&app, &format!("/atomicdb/explore/{key}/"), &[("cookie", "sessionid=mod")]).await).await;
        assert!(page.contains("Who wins here?") && page.contains("With the notes") && page.contains("KPPPP v KPPP"), "{page}");
        let page = text(get(&app, &format!("/atomicdb/explore/{key}/"), &[]).await).await;
        assert!(page.contains("Who wins here?") && page.contains("to say why.") && page.contains("right in 12 of 14"));
    }

    #[tokio::test]
    async fn follow_doors() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let key = site.follows("x")[0].key.clone();
        let w = Arc::new(FakeWriter::default());
        let app =
            router(state_with_writer(site, Arc::new(Approver), Some(w.clone()), FsPath::new("does-not-exist"), "https://example.org"));
        let tok = "abcdefghijklmnopqrstuvwxyzABCDEF";
        let cookie = format!("sessionid=mod; csrftoken={tok}");
        let ok = [("cookie", cookie.as_str()), ("origin", "https://example.org")];
        let door = format!("/atomicdb/follow/{key}/");
        let r = post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&on=1&back=%2Fatomicdb%2Froots%2F"), &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/roots/");
        let last = w.log.lock().unwrap().last().unwrap().clone();
        assert!(last.contains("Follow { account: \"belzedar\"") && last.contains("on: true"), "{last}");
        // Another site is no way back.
        let r = post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&on=0&back=https%3A%2F%2Fexample.com"), &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/following/");
        assert!(w.log.lock().unwrap().last().unwrap().contains("on: false"));
        // A position that is not in the tree, and a visitor without a session.
        let before = w.log.lock().unwrap().len();
        post_form(&app, &format!("/atomicdb/follow/{}/", "0".repeat(64)), &format!("csrfmiddlewaretoken={tok}&on=1"), &ok).await;
        let anon_cookie = format!("csrftoken={tok}");
        let anon = [("cookie", anon_cookie.as_str()), ("origin", "https://example.org")];
        let r = post_form(&app, &door, &format!("csrfmiddlewaretoken={tok}&on=1"), &anon).await;
        assert!(r.headers()[header::LOCATION].to_str().unwrap().starts_with("/login/"));
        assert_eq!(w.log.lock().unwrap().len(), before);
        // The page: for the account only.
        let r = get(&app, "/atomicdb/following/", &[]).await;
        assert_eq!(r.headers()[header::LOCATION], "/login/?next=/atomicdb/following/");
        let page = text(get(&app, "/atomicdb/following/", &[("cookie", "sessionid=mod")]).await).await;
        assert!(page.contains("+1.21 since you followed it") && page.contains("Unfollow"), "{page}");
        assert!(page.contains(">+M12<"), "{page}");
        let page = text(get(&app, &format!("/atomicdb/explore/{key}/"), &[("cookie", "sessionid=mod")]).await).await;
        assert!(page.contains(&format!("action=\"{door}\"")), "the button");
    }

    #[tokio::test]
    async fn people_doors() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let w = Arc::new(FakeWriter::default());
        let app =
            router(state_with_writer(site, Arc::new(Approver), Some(w.clone()), FsPath::new("does-not-exist"), "https://example.org"));
        let tok = "abcdefghijklmnopqrstuvwxyzABCDEF";
        let cookie = format!("sessionid=mod; csrftoken={tok}");
        let ok = [("cookie", cookie.as_str()), ("origin", "https://example.org")];
        // Mark all read, back to the page it came from.
        let r = post_form(&app, "/atomicdb/notifications/", &format!("csrfmiddlewaretoken={tok}&back=%2Fatomicdb%2Froots%2F"), &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/roots/");
        assert!(w.log.lock().unwrap().last().unwrap().contains("NoticesSeen { username: \"belzedar\", key: None }"));
        // Settings: the checkbox wins over its hidden twin; only known machines.
        let body = format!(
            "csrfmiddlewaretoken={tok}&n_mate=0&n_mate=1&n_mate_min=10&n_eval=0&n_eval=1&n_eval_by=0.8&n_batch=0&n_single=0&lifo=0&serve_order=others&serve_for=Torom%2C+torom+anon&serve_campaign=9\
             &worker=belzedar-desk-atomicdb&mode%3Abelzedar-desk-atomicdb=personal&campaign%3Abelzedar-desk-atomicdb=0\
             &share%3Abelzedar-desk-atomicdb=Friend%2C+ally\
             &worker=someone-else&mode%3Asomeone-else=server"
        );
        let r = post_form(&app, "/atomicdb/notifications/settings/", &body, &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/notifications/settings/?saved=1");
        let log = w.log.lock().unwrap().join("\n");
        assert!(
            log.contains("NoticePrefs { mate: true, eval: true, eval_cp: 80, batch: false, single: false, workers: true, mate_min: 10 }"),
            "{log}"
        );
        assert!(log.contains("serve_order: Some(\"others\")") && log.contains("serve_for: Some([\"Torom\", \"anon\"])"), "{log}");
        assert!(log.contains("lifo: Some(false)") && log.contains("serve_campaign: Some(Some(9))"), "{log}");
        assert!(log.contains("Serving { machine: \"belzedar-desk-atomicdb\", mode: \"personal\", campaign: Some(0), serve_for: Some(Some([\"Friend\", \"ally\"])) }"), "{log}");
        assert!(!log.contains("someone-else"), "{log}");
        // jean_heibig, 21-Dec-2026: a form without "discreet" leaves it alone;
        // the checkbox wins over its hidden twin, as the others do.
        assert!(!log.contains("Discreet"), "{log}");
        let r =
            post_form(&app, "/atomicdb/notifications/settings/", &format!("csrfmiddlewaretoken={tok}&discreet=0&discreet=1"), &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/notifications/settings/?saved=1");
        let log = w.log.lock().unwrap().join("\n");
        assert!(log.contains("Discreet { account: \"belzedar\", discreet: true }"), "{log}");
        // The order jean_heibig asked for, 26-Dec-2026.
        post_form(&app, "/atomicdb/notifications/settings/", &format!("csrfmiddlewaretoken={tok}&serve_order=mine"), &ok).await;
        assert!(w.log.lock().unwrap().join("\n").contains("serve_order: Some(\"mine\")"));
        post_form(&app, "/atomicdb/notifications/settings/", &format!("csrfmiddlewaretoken={tok}&discreet=0"), &ok).await;
        let log = w.log.lock().unwrap().join("\n");
        assert!(log.contains("Discreet { account: \"belzedar\", discreet: false }"), "{log}");
        // House first (8-Dec-2026) is a mode the form accepts; an unknown word follows the account.
        let body = format!(
            "csrfmiddlewaretoken={tok}&worker=belzedar-desk-atomicdb&mode%3Abelzedar-desk-atomicdb=house&campaign%3Abelzedar-desk-atomicdb="
        );
        let r = post_form(&app, "/atomicdb/notifications/settings/", &body, &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/notifications/settings/?saved=1");
        let last = w.log.lock().unwrap().last().unwrap().clone();
        assert!(
            last.contains("Serving { machine: \"belzedar-desk-atomicdb\", mode: \"house\", campaign: None, serve_for: None }"),
            "{last}"
        );
        let body = format!("csrfmiddlewaretoken={tok}&worker=belzedar-desk-atomicdb&mode%3Abelzedar-desk-atomicdb=castle");
        post_form(&app, "/atomicdb/notifications/settings/", &body, &ok).await;
        let last = w.log.lock().unwrap().last().unwrap().clone();
        assert!(last.contains("mode: \"\""), "{last}");
        // Settings without a session: sign in first.
        let anon_cookie = format!("csrftoken={tok}");
        let anon = [("cookie", anon_cookie.as_str()), ("origin", "https://example.org")];
        let r = post_form(&app, "/atomicdb/notifications/settings/", &format!("csrfmiddlewaretoken={tok}"), &anon).await;
        assert_eq!(r.headers()[header::LOCATION], "/login/?next=%2Fatomicdb%2Fnotifications%2Fsettings%2F");
        // Campaign votes are anonymous: a fresh voter cookie, JSON or back.
        let r = post_form(&app, "/atomicdb/campaign/3/vote/", &format!("csrfmiddlewaretoken={tok}"), &anon).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers()[header::SET_COOKIE].to_str().unwrap().starts_with("atomicdb_voter="));
        assert_eq!(text(r).await, "{\"status\":\"voted\",\"votes\":5}");
        let again = format!("csrftoken={tok}; atomicdb_voter=repeatvoter-0123456789");
        let again = [("cookie", again.as_str()), ("origin", "https://example.org")];
        let r = post_form(&app, "/atomicdb/campaign/3/vote/", &format!("csrfmiddlewaretoken={tok}&back=campaigns"), &again).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/campaigns/?campaign=already#campaigns");
        assert!(r.headers().get(header::SET_COOKIE).is_none(), "a valid cookie is kept");
        let r = post_form(&app, "/atomicdb/campaign/999/vote/", &format!("csrfmiddlewaretoken={tok}"), &anon).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // The campaign pages say what the vote did.
        let page = text(get(&app, "/atomicdb/campaigns/?campaign=voted", &[]).await).await;
        assert!(page.contains("Vote counted."));
    }

    async fn post_form(app: &Router, uri: &str, body: &str, headers: &[(&str, &str)]) -> Response<Body> {
        let mut r = Request::builder().method("POST").uri(uri).header("content-type", "application/x-www-form-urlencoded");
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        app.clone().oneshot(r.body(Body::from(body.to_string())).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn write_doors() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let w = Arc::new(FakeWriter::default());
        let app =
            router(state_with_writer(site, Arc::new(Approver), Some(w.clone()), FsPath::new("does-not-exist"), "https://example.org"));
        let tok = "abcdefghijklmnopqrstuvwxyzABCDEF";
        let cookie = format!("sessionid=mod; csrftoken={tok}");
        let ok = [("cookie", cookie.as_str()), ("origin", "https://example.org")];
        let back = format!("/atomicdb/explore/{ROOT}/");
        // Withdraw from the position: back there with the receipt.
        let r = post_form(
            &app,
            "/atomicdb/queue/cancel/4242/",
            &format!("csrfmiddlewaretoken={tok}&back={}", crate::format::query_value(&back)),
            &ok,
        )
        .await;
        assert_eq!(r.status(), StatusCode::FOUND);
        assert_eq!(r.headers()[header::LOCATION], format!("{back}?cancelled=4242"));
        // Undo.
        let r = post_form(
            &app,
            "/atomicdb/queue/cancel/4242/",
            &format!("csrfmiddlewaretoken={tok}&undo=1&back=%2Fatomicdb%2Fuser%2Fbelzedar%2F"),
            &ok,
        )
        .await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/user/belzedar/?restored=4242");
        // A foreign `back` falls back to the account's page.
        let r = post_form(&app, "/atomicdb/queue/bump/7/", &format!("csrfmiddlewaretoken={tok}&back=https%3A%2F%2Fevil%2F"), &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/user/belzedar/");
        // Clear needs the confirmation.
        let r = post_form(&app, "/atomicdb/queue/clear/", &format!("csrfmiddlewaretoken={tok}"), &ok).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = post_form(
            &app,
            "/atomicdb/queue/clear/",
            &format!("csrfmiddlewaretoken={tok}&confirm=1&back=%2Fatomicdb%2Fuser%2Fbelzedar%2F"),
            &ok,
        )
        .await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/user/belzedar/?cleared=3&handed=1");
        let clear_back = format!("csrfmiddlewaretoken={tok}&confirm=1&back=%2Fatomicdb%2Fuser%2Fbelzedar%2F");
        let clear_json = format!("csrfmiddlewaretoken={tok}&confirm=1");
        // 2-dec: a later chunk refused.  The page is told how many went and
        // how many still wait; JSON is not a success.
        *w.clear_mode.lock().unwrap() = 1;
        let r = post_form(&app, "/atomicdb/queue/clear/", &clear_back, &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/user/belzedar/?cleared=3990&handed=10&left=36000");
        let r = post_form(&app, "/atomicdb/queue/clear/", &clear_json, &ok).await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        assert_eq!(body["status"], "partial");
        assert_eq!((body["cancelled"].as_u64(), body["handed_over"].as_u64(), body["left"].as_u64()), (Some(3990), Some(10), Some(36000)));
        assert_eq!(body["detail"], "Withdrew 4000 of 40000; try again for the rest.");
        // The first chunk refused: back to the page (queue unchanged) with
        // the reason, not a raw JSON error; JSON callers still get busy.
        *w.clear_mode.lock().unwrap() = 2;
        let r = post_form(&app, "/atomicdb/queue/clear/", &clear_back, &ok).await;
        assert_eq!(r.headers()[header::LOCATION], "/atomicdb/user/belzedar/?clear_failed=1");
        let r = post_form(&app, "/atomicdb/queue/clear/", &clear_json, &ok).await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(text(r).await.contains("\"status\":\"busy\""));
        *w.clear_mode.lock().unwrap() = 0;
        // No token, a foreign origin, no session: refused before the writer.
        let n = w.log.lock().unwrap().len();
        assert_eq!(post_form(&app, "/atomicdb/queue/bump/7/", "", &ok).await.status(), StatusCode::FORBIDDEN);
        let evil = [("cookie", cookie.as_str()), ("origin", "https://evil.example")];
        assert_eq!(
            post_form(&app, "/atomicdb/queue/bump/7/", &format!("csrfmiddlewaretoken={tok}"), &evil).await.status(),
            StatusCode::FORBIDDEN
        );
        let anon_cookie = format!("csrftoken={tok}");
        let anon = [("cookie", anon_cookie.as_str()), ("origin", "https://example.org")];
        let r = post_form(&app, "/atomicdb/queue/bump/7/", &format!("csrfmiddlewaretoken={tok}"), &anon).await;
        assert_eq!(r.status(), StatusCode::FOUND);
        assert!(r.headers()[header::LOCATION].to_str().unwrap().starts_with("/login/"));
        assert_eq!(w.log.lock().unwrap().len(), n, "nothing reached the writer");
        assert_eq!(get(&app, "/atomicdb/queue/clear/", &[]).await.status(), StatusCode::METHOD_NOT_ALLOWED);
        // Without a writer the doors are not mounted (their POSTs stay on Django).
        let (plain, _) = app_pair();
        assert_eq!(post_form(&plain, "/atomicdb/queue/clear/", "", &ok).await.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    fn app_pair() -> (Router, Arc<FixtureSite>) {
        app()
    }

    struct TheOwner;
    impl Sessions for TheOwner {
        fn user(&self, key: &str) -> Option<User> {
            match key {
                "torom" => Some(User { id: 3, username: "Torom".into(), is_staff: false, approver: false }),
                "newbie" => Some(User { id: 9, username: "newbie".into(), is_staff: false, approver: false }),
                _ => None,
            }
        }
    }

    #[tokio::test]
    async fn own_page_has_controls() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let app = router(state(site, Arc::new(TheOwner), FsPath::new("does-not-exist"), "https://example.org"));
        let mine = text(get(&app, "/atomicdb/user/Torom/?cancelled=77", &[("cookie", "sessionid=torom")]).await).await;
        assert!(mine.contains("Your queue") && mine.contains("Your workers"));
        assert!(mine.contains(">Withdraw<") && mine.contains("Clear my queue") && mine.contains("Withdraw all 281"));
        assert!(mine.contains("Request withdrawn.") && mine.contains("action=\"/atomicdb/queue/cancel/77/\""));
        // The shared copy is untouched by the owner's visit.
        let anon = text(get(&app, "/atomicdb/user/Torom/?cancelled=77", &[]).await).await;
        assert!(anon.contains("Torom\u{2019}s queue") && !anon.contains("Request withdrawn."));
        // A brand-new account's own page exists.
        let r = get(&app, "/atomicdb/user/newbie/", &[("cookie", "sessionid=newbie")]).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(text(r).await.contains("No analysis requests yet."));
    }

    #[tokio::test]
    async fn nav_json_matches_the_page() {
        let (app, site) = app();
        let nf3 = site.explorer(ROOT, &[]).unwrap().rows[0].key.clone();
        let r = get(&app, &format!("/atomicdb/nav/explore/{nf3}/?play=g1f3"), &[]).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()[header::CONTENT_TYPE], "application/json");
        let v: serde_json::Value = serde_json::from_str(&text(r).await).unwrap();
        assert_eq!(v["url"], format!("/atomicdb/explore/{nf3}/?play=g1f3"));
        let main = v["main"].as_str().unwrap();
        assert!(main.contains("<div class=\"linebox\">") && main.contains("data-component=\"Board_"));
        let page = text(get(&app, &format!("/atomicdb/explore/{nf3}/?play=g1f3"), &[]).await).await;
        assert!(page.contains(main), "the JSON carries exactly the page's <main>");
        assert!(page.contains("/static/atomicdb/v2/explore-nav.js"));
    }

    #[tokio::test]
    async fn slow_pages_are_served_stale_and_rebuilt() {
        let (app, site) = app();
        let first = get(&app, "/atomicdb/roots/", &[]).await;
        let etag1 = first.headers()[header::ETAG].to_str().unwrap().to_string();
        site.bump_epoch();
        // The outdated copy answers at once; a rebuild runs in the background.
        let stale = get(&app, "/atomicdb/roots/", &[]).await;
        assert_eq!(stale.headers()[header::ETAG].to_str().unwrap(), etag1);
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let r = get(&app, "/atomicdb/roots/", &[]).await;
            if r.headers()[header::ETAG].to_str().unwrap() != etag1 {
                return;
            }
        }
        panic!("the background rebuild never landed");
    }
    #[tokio::test]
    async fn more_pages_render() {
        let (app, _) = app();
        for (uri, needle) in [
            ("/atomicdb/milestones/", "<h3>Solved just now"),
            ("/atomicdb/campaigns/", "positions to prove a White win"),
            ("/atomicdb/proofs/", "<a href=\"?sort=size\""),
            ("/atomicdb/proofs/?sort=size", "aria-sort=\"descending\""),
            ("/atomicdb/proofs/?page=2", "No more proofs."),
            ("/atomicdb/queue/anonymous/", "Requests made without an account"),
            ("/atomicdb/lite/", "<h1>AtomicDB lite</h1>"),
            ("/atomicdb/lite/?key=b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879&letters=1", "class=\"letters\""),
            ("/atomicdb/queue/Torom/", "Torom's queue"),
            ("/atomicdb/docs/", "AtomicDB documentation"),
            ("/atomicdb/docs/queue/", "docs-pager"),
            ("/atomicdb/sitemap.xml", "/atomicdb/docs/api/"),
            ("/atomicdb/roots/", "root-chart-svg"),
            ("/atomicdb/roots/", "Main line by day"),
            ("/atomicdb/queue/", "Community backlog"),
            ("/atomicdb/campaigns/", "<h3>Proposed</h3>"),
        ] {
            let r = get(&app, uri, &[]).await;
            assert_eq!(r.status(), StatusCode::OK, "{uri}");
            assert!(text(r).await.contains(needle), "{uri}: {needle}");
        }
        let r = get(&app, "/atomicdb/docs/nope/", &[]).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // Max and math_god, 27-Dec-2026.
        for (from, to) in [
            ("/atomicdb/explore/", format!("/atomicdb/explore/{ROOT}/")),
            ("/atomicdb/user/wolfie?all=1", "/atomicdb/user/wolfie/?all=1".into()),
            ("/atomicdb/me/queue/", "/login/?next=/atomicdb/me/queue/".into()),
        ] {
            let r = get(&app, from, &[]).await;
            assert_eq!((r.status(), r.headers()[header::LOCATION].to_str().unwrap()), (StatusCode::FOUND, to.as_str()), "{from}");
        }
        assert_eq!(get(&app, "/atomicdb/nope/", &[]).await.status(), StatusCode::NOT_FOUND);
        let r = get(&app, "/atomicdb/proofs/nobody/", &[]).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = get(&app, "/atomicdb/notifications/", &[]).await;
        assert_eq!(r.status(), StatusCode::FOUND, "anonymous visitors sign in first");
    }

    struct OneUser;
    impl Sessions for OneUser {
        fn user(&self, key: &str) -> Option<User> {
            (key == "s1").then(|| User { id: 7, username: "belzedar".into(), is_staff: false, approver: false })
        }
    }

    #[tokio::test]
    async fn signed_in_visitor_gets_bell_and_account_parts() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let app = router(state(site, Arc::new(OneUser), FsPath::new("does-not-exist"), "https://example.org"));
        let cookie = [("cookie", "sessionid=s1")];
        let home = text(get(&app, "/atomicdb/", &cookie).await).await;
        assert!(home.contains("identity-user") && home.contains("belzedar"));
        assert!(
            home.contains("class=\"bell-badge\"")
                && home.contains("<b>White wins</b> \u{b7} Zukertort Opening, \u{2026}\u{a0}2.\u{a0}e3 d5 3.\u{a0}Bb5+ c6")
        );
        let anon = text(get(&app, "/atomicdb/", &[]).await).await;
        assert!(anon.contains("Sign in") && !anon.contains("bell-badge"), "the anonymous copy is untouched");
        let queue = text(get(&app, "/atomicdb/queue/", &cookie).await).await;
        assert!(queue.contains(">Adopt 10<"), "adopt buttons for an account");
        let queue_anon = text(get(&app, "/atomicdb/queue/", &[]).await).await;
        assert!(!queue_anon.contains(">Adopt 10<") && queue_anon.contains("to adopt a batch"));
        let r = get(&app, "/atomicdb/notifications/", &cookie).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(text(r).await.contains("notif-row unseen"));
    }

    /// A click inside the explorer needs the account only: it must not read
    /// the bell's notices (an account can have millions of unseen ones).
    #[tokio::test]
    async fn a_click_does_not_read_the_notices() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let app = router(state(site.clone(), Arc::new(OneUser), FsPath::new("does-not-exist"), "https://example.org"));
        let cookie = [("cookie", "sessionid=s1")];
        let before = site.notices_read();
        let r = get(&app, &format!("/atomicdb/nav/explore/{ROOT}/"), &cookie).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(site.notices_read(), before);
        let r = get(&app, &format!("/atomicdb/explore/{ROOT}/"), &cookie).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(site.notices_read(), before + 1, "the whole page draws the bell once");
    }

    #[test]
    fn negotiation() {
        let mut h = HeaderMap::new();
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip;q=1.0, br;q=0.9"));
        assert_eq!(negotiate(&h), Enc::Br);
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        assert_eq!(negotiate(&h), Enc::Identity);
    }
}
