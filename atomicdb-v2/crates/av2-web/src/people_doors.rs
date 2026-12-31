//! The moderation and campaign doors: v1's POST views of opening-name
//! suggestions, their moderation, name votes and campaigns, ported as thin
//! handlers over the writer's people door (`SiteWrite::people`, which
//! av2-server runs as `PipelineInput::People`; the decisions and the answer
//! words are `av2_server::moderation`'s, see `docs/projection.md` section 2).
//!
//! What stays here is what v1's views did around the decision, line by line:
//! Django's CSRF (the middleware runs before the view), the approver gate
//! (`views._approver_gate`: `/login/`, then `/index/`), the staff gate of
//! `campaign_state`, the voter cookie, the client address, v1's redirects,
//! JSON bodies and HTTP codes, and the return URL of the suggestion box
//! (`_suggestion_return_url`, its `play` route revalidated).
//!
//! | URL | v1 view | `PeopleWrite` |
//! |---|---|---|
//! | `suggest/<key>/` | `views.suggest_opening_name` | `Suggest` |
//! | `describe/<key>/` | new, 29-Dec-2026 | `Describe` |
//! | `suggestions/description/` | new, 29-Dec-2026 | `ModerateDescription` |
//! | `suggestions/` (POST) | `views.suggestions` | `Moderate` |
//! | `suggestions/flags/` | `name_vote_views.flag_action` | `ReviewFlag` |
//! | `suggestions/hide/` | `name_vote_views.hide_action` | `HideName` |
//! | `suggestions/line/` | `name_vote_views.line_action` | `DeclareLine` |
//! | `names/vote/<key>/` | `name_vote_views.vote` | `NameVote` |
//! | `campaign/propose/` | `views.campaign_propose` | `ProposeCampaign` |
//! | `campaign/<id>/state/` | `views.campaign_state` | `CampaignAction` |
//!
//! Mounted only with a writer (`av2-server --web-writes`), like the other
//! write doors.

use crate::auth::cookie;
use crate::pages::{self, shell::User};
use crate::server::{
    AppState, Output, Shared, VOTER_COOKIE, VOTER_COOKIE_SECONDS, build, busy, csrf_form, is_key, json_response, post_only, redirect,
    respond, voter_token,
};
use crate::write::{PeopleAnswer, PeopleWrite, WriteError};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode, Uri, header};
use axum::routing::{get, post};
use std::collections::HashMap;
use std::time::Instant;

/// The routes of this module, added to the site's router with a writer.
pub fn mount(router: Router<Shared>) -> Router<Shared> {
    router
        .route("/atomicdb/suggest/{key}/", post(suggest).get(suggest_get))
        .route("/atomicdb/describe/{key}/", post(describe).get(suggest_get))
        .route("/atomicdb/suggestions/", post(moderate))
        .route("/atomicdb/suggestions/description/", post(moderate_description).get(description_get))
        .route("/atomicdb/suggestions/flags/", post(review_flag).get(flags_get))
        .route("/atomicdb/suggestions/hide/", post(hide_name).get(hide_get))
        .route("/atomicdb/suggestions/line/", post(declare_line).get(line_get))
        .route("/atomicdb/names/vote/{key}/", post(name_vote).get(post_only))
        .route("/atomicdb/campaign/propose/", post(propose).get(post_only))
        .route("/atomicdb/campaign/{id}/state/", post(campaign_state).get(post_only))
}

/// The read of this module, mounted with or without a writer: the Openings
/// page's live tallies (`names/votes/`).
pub fn mount_reads(router: Router<Shared>) -> Router<Shared> {
    router.route("/atomicdb/names/votes/", get(name_votes_get))
}

// ---------------------------------------------------------------- helpers

/// The signed-in account (the Django session), without the bell's notices.
fn session_user(s: &AppState, h: &HeaderMap) -> Option<User> {
    let c = h.get(header::COOKIE).and_then(|v| v.to_str().ok())?;
    s.sessions.user(cookie(c, "sessionid")?)
}

/// v1 `_client_ip`: the last `X-Forwarded-For` entry (nginx wrote it, the
/// client cannot forge it).  Without the header the peer is nginx on the
/// loopback, which is what v1's `REMOTE_ADDR` reads there.
pub fn client_ip(h: &HeaderMap) -> String {
    h.get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("127.0.0.1")
        .to_string()
}

/// Python's `int(text)` for a form id: `None` where v1 catches the
/// `ValueError` (and for a negative id, which names no row either).
fn form_id(v: Option<&String>) -> Option<u64> {
    v.and_then(|v| v.trim().parse::<i64>().ok()).and_then(|v| u64::try_from(v).ok())
}

fn field(f: &HashMap<String, String>, k: &str) -> String {
    f.get(k).cloned().unwrap_or_default()
}

/// v1 `missing.html` with 404.
fn missing(s: &AppState, h: &HeaderMap, uri: &Uri) -> Response<Body> {
    let path = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
    let c = build(s, pages::missing(None), 0, StatusCode::NOT_FOUND, &path, Output::Html);
    respond(s, h, uri, &c, Instant::now())
}

/// v1 `_approver_gate`: sign in, then `Profile.approver`.
#[allow(clippy::result_large_err)]
fn approver(s: &AppState, h: &HeaderMap) -> Result<User, Response<Body>> {
    match session_user(s, h) {
        None => Err(redirect(StatusCode::FOUND, "/login/")),
        Some(u) if !u.approver => Err(redirect(StatusCode::FOUND, "/index/")),
        Some(u) => Ok(u),
    }
}

/// CSRF (Django's middleware, before the view), then the approver gate.
#[allow(clippy::result_large_err)]
fn approver_form(s: &AppState, h: &HeaderMap, body: &Bytes) -> Result<(User, HashMap<String, String>), Response<Body>> {
    let f = csrf_form(s, h, body).map_err(|r| *r)?;
    Ok((approver(s, h)?, f))
}

#[allow(clippy::result_large_err)]
fn people(s: &AppState, w: PeopleWrite) -> Result<PeopleAnswer, Response<Body>> {
    let Some(writer) = &s.writer else { return Err(busy(WriteError::Unsupported)) };
    writer.people(w).map_err(busy)
}

pub(crate) fn with_voter_cookie(mut r: Response<Body>, token: &str, minted: bool) -> Response<Body> {
    if minted
        && let Ok(v) =
            HeaderValue::from_str(&format!("{VOTER_COOKIE}={token}; Max-Age={VOTER_COOKIE_SECONDS}; Path=/; HttpOnly; SameSite=Lax"))
    {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
    r
}

/// v1 `_explore_url(key, ucis)`.
fn explore_url(key: &str, ucis: Option<&[String]>) -> String {
    match ucis {
        Some(u) if !u.is_empty() => format!("/atomicdb/explore/{key}/?play={}", u.join(",")),
        _ => format!("/atomicdb/explore/{key}/"),
    }
}

// ---------------------------------------------------------------- suggest/

/// `suggest/<key>/` GET: v1 sends a visitor without a form to the explorer
/// (and answers 404 for a position the tree does not have).
async fn suggest_get(State(s): State<Shared>, Path(key): Path<String>, h: HeaderMap, uri: Uri) -> Response<Body> {
    if is_key(&key) && s.site.explorer(&key, &[]).is_some() {
        redirect(StatusCode::FOUND, &explore_url(&key, None))
    } else {
        missing(&s, &h, &uri)
    }
}

/// v1 `suggest_opening_name`: back to the same explorer page, its route
/// revalidated (`_suggestion_return_url`), with `suggested=<outcome>`; a
/// position not in the tree is v1's 404.
async fn suggest(State(s): State<Shared>, Path(key): Path<String>, h: HeaderMap, uri: Uri, body: Bytes) -> Response<Body> {
    let f = match csrf_form(&s, &h, &body) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    if !is_key(&key) {
        return missing(&s, &h, &uri);
    }
    let name = field(&f, "name");
    let mut line = field(&f, "line");
    let play = f.get("play").map(String::as_str).unwrap_or("");
    let route = s.site.validated_play(&key, play);
    // A first name keeps the moves its author came by, or the reviewer (and,
    // once approved, every link to it) gets the order the tree met them in.
    // A correction leaves the line the name already has.
    if line.trim().is_empty()
        && !name.trim().is_empty()
        && let Some(l) = s.site.play_as_line(&key, play)
        && s.site.explorer(&key, &[]).is_some_and(|e| e.opening.is_none_or(|o| o.url.is_some()))
    {
        line = l;
    }
    let input = PeopleWrite::Suggest {
        key: key.clone(),
        name,
        comment: field(&f, "comment"),
        line,
        account: session_user(&s, &h).map(|u| u.username).unwrap_or_default(),
        ip: client_ip(&h),
    };
    let a = match people(&s, input) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if a.status == "missing" {
        return missing(&s, &h, &uri);
    }
    // The signed opening anchor (`opening=`) is a v1 Django signature; the v2
    // explorer never sends one, so only the `play` route comes back.
    let url = explore_url(&key, route.as_deref());
    let joiner = if url.contains('?') { '&' } else { '?' };
    redirect(StatusCode::FOUND, &format!("{url}{joiner}suggested={}", a.status))
}

/// `describe/<key>/`: a description of the opening, back to its page with
/// `described=<outcome>`.
async fn describe(State(s): State<Shared>, Path(key): Path<String>, h: HeaderMap, uri: Uri, body: Bytes) -> Response<Body> {
    let f = match csrf_form(&s, &h, &body) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    if !is_key(&key) {
        return missing(&s, &h, &uri);
    }
    let route = s.site.validated_play(&key, f.get("play").map(String::as_str).unwrap_or(""));
    let input = PeopleWrite::Describe {
        key: key.clone(),
        text: field(&f, "text"),
        link: field(&f, "link"),
        account: session_user(&s, &h).map(|u| u.username).unwrap_or_default(),
        ip: client_ip(&h),
    };
    let a = match people(&s, input) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if a.status == "missing" {
        return missing(&s, &h, &uri);
    }
    let url = explore_url(&key, route.as_deref());
    let joiner = if url.contains('?') { '&' } else { '?' };
    redirect(StatusCode::FOUND, &format!("{url}{joiner}described={}", a.status))
}

// ---------------------------------------------------------------- moderation

/// v1 `views.suggestions` POST: approve or reject a PENDING suggestion, then
/// back to the moderation page whatever happened.
async fn moderate(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match approver_form(&s, &h, &body) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let action = field(&f, "action");
    let suggestion = form_id(f.get("suggestion"));
    if matches!(action.as_str(), "approve" | "reject")
        && suggestion.is_some()
        && let Err(r) = people(&s, PeopleWrite::Moderate { approver: u.username, suggestion, action })
    {
        return r;
    }
    redirect(StatusCode::FOUND, "/atomicdb/suggestions/")
}

/// An approver's decision on a description of an opening.
async fn moderate_description(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match approver_form(&s, &h, &body) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let action = field(&f, "action");
    let id = form_id(f.get("description"));
    if matches!(action.as_str(), "approve" | "reject" | "remove")
        && id.is_some()
        && let Err(r) = people(&s, PeopleWrite::ModerateDescription { approver: u.username, id, action })
    {
        return r;
    }
    redirect(StatusCode::FOUND, "/atomicdb/suggestions/#descriptions")
}

async fn description_get(State(s): State<Shared>, h: HeaderMap) -> Response<Body> {
    section_get(&s, &h, "descriptions")
}

/// The GETs of the review doors: the gate, then the section.
fn section_get(s: &AppState, h: &HeaderMap, anchor: &str) -> Response<Body> {
    match approver(s, h) {
        Ok(_) => redirect(StatusCode::FOUND, &format!("/atomicdb/suggestions/#{anchor}")),
        Err(r) => r,
    }
}

async fn flags_get(State(s): State<Shared>, h: HeaderMap) -> Response<Body> {
    section_get(&s, &h, "review")
}

async fn hide_get(State(s): State<Shared>, h: HeaderMap) -> Response<Body> {
    section_get(&s, &h, "hidden")
}

async fn line_get(State(s): State<Shared>, h: HeaderMap) -> Response<Body> {
    section_get(&s, &h, "lines")
}

/// v1 `flag_action`: an approver's decision on a name under review.
async fn review_flag(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match approver_form(&s, &h, &body) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let flag = form_id(f.get("flag"));
    let mut outcome = "invalid".to_string();
    if flag.is_some() {
        let input =
            PeopleWrite::ReviewFlag { approver: u.username, ip: client_ip(&h), flag, action: field(&f, "action"), name: field(&f, "name") };
        outcome = match people(&s, input) {
            Ok(a) => a.status,
            Err(r) => return r,
        };
    }
    redirect(StatusCode::FOUND, &format!("/atomicdb/suggestions/?review={outcome}#review"))
}

/// v1 `hide_action`: hide a name, or show a hidden one again.
async fn hide_name(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match approver_form(&s, &h, &body) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let action = field(&f, "action");
    let mut outcome = "invalid".to_string();
    if matches!(action.as_str(), "hide" | "show") {
        let input = PeopleWrite::HideName {
            approver: u.username,
            ip: client_ip(&h),
            position: field(&f, "position"),
            comment: field(&f, "comment"),
            action,
        };
        outcome = match people(&s, input) {
            Ok(a) => a.status,
            Err(r) => return r,
        };
    }
    redirect(StatusCode::FOUND, &format!("/atomicdb/suggestions/?hide={outcome}#hidden"))
}

/// v1 `line_action`: declare the move order of a named position, or clear
/// it.  The writer side makes the positions along the line first (v1
/// `set_route` clicks them).
async fn declare_line(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let (u, f) = match approver_form(&s, &h, &body) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let input = PeopleWrite::DeclareLine {
        approver: u.username,
        position: field(&f, "position"),
        line: field(&f, "line"),
        clear: f.get("action").is_some_and(|a| a == "clear"),
    };
    let outcome = match people(&s, input) {
        Ok(a) => a.status,
        Err(r) => return r,
    };
    redirect(StatusCode::FOUND, &format!("/atomicdb/suggestions/?line={outcome}#lines"))
}

// ---------------------------------------------------------------- names/vote/

/// `roots.SORTS`: the sorts the Openings page knows.
const ROOT_SORTS: [&str; 6] = ["name", "now", "best", "worst", "changes", "disputed"];

/// v1 `name_vote_views._wants_json`.
fn wants_json(h: &HeaderMap) -> bool {
    let hv = |n: &str| h.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
    hv("x-requested-with") == "fetch" || hv("accept").contains("application/json")
}

/// v1 `name_vote_views.vote`: JSON for the page's script (404 `unnamed`,
/// 400 `invalid`, 429 `rate-limited`), else back to the Openings page on the
/// row voted (`_back_url`).
async fn name_vote(State(s): State<Shared>, Path(key): Path<String>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let f = match csrf_form(&s, &h, &body) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    let key: String = key.chars().take(64).collect();
    let (token, minted) = voter_token(&h);
    let user = session_user(&s, &h);
    // `name_votes.voter_for`, and the cookie identity a signed-in visitor
    // voted with before signing in.
    let voter = match &user {
        Some(u) => format!("u:{}", u.username.chars().take(64).collect::<String>()),
        None => format!("t:{token}"),
    };
    let merge_voter = (user.is_some() && !minted).then(|| format!("t:{token}"));
    let input = PeopleWrite::NameVote {
        key: key.clone(),
        choice: field(&f, "vote").trim().to_lowercase(),
        voter,
        ip: client_ip(&h),
        minted,
        merge_voter,
        toggle: f.get("toggle").is_some_and(|t| t == "1"),
    };
    let a = match people(&s, input) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let r = if wants_json(&h) {
        let code = match a.status.as_str() {
            "unnamed" => StatusCode::NOT_FOUND,
            "invalid" => StatusCode::BAD_REQUEST,
            "rate-limited" => StatusCode::TOO_MANY_REQUESTS,
            _ => StatusCode::OK,
        };
        json_response(code, a.data.unwrap_or_else(|| serde_json::json!({"status": a.status})))
    } else {
        let sort = field(&f, "sort");
        let mut query = format!("voted={}", crate::format::query_value(&a.status));
        if ROOT_SORTS.contains(&sort.trim_start_matches('-')) {
            query.push_str(&format!("&sort={sort}"));
        }
        redirect(StatusCode::FOUND, &format!("/atomicdb/roots/?{query}#op-{}", crate::format::query_value(&key)))
    };
    with_voter_cookie(r, &token, minted)
}

/// v1 `name_vote_views.votes`: every tally of the names shown and the
/// visitor's own votes (the account, else a well-formed voter cookie; none
/// is minted here), `no-store`.
async fn name_votes_get(State(s): State<Shared>, h: HeaderMap) -> Response<Body> {
    let raw = h.get(header::COOKIE).and_then(|v| v.to_str().ok()).and_then(|c| cookie(c, VOTER_COOKIE)).unwrap_or("").trim().to_string();
    let voter = match session_user(&s, &h) {
        Some(u) => Some(format!("u:{}", u.username.chars().take(64).collect::<String>())),
        None if (16..=64).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') => {
            Some(format!("t:{raw}"))
        }
        None => None,
    };
    let v = s.site.name_votes(voter.as_deref());
    let votes: serde_json::Map<String, serde_json::Value> =
        v.votes.into_iter().map(|(k, (up, down))| (k, serde_json::json!([up, down]))).collect();
    json_response(
        StatusCode::OK,
        serde_json::json!({"votes": votes, "mine": v.mine, "under_review": v.under_review, "min_votes": v.min_votes}),
    )
}

// ---------------------------------------------------------------- campaigns

/// v1 `_campaign_reply`: JSON by default; with `back`, the campaigns page
/// with `?campaign=<status>`.
fn campaign_reply(f: &HashMap<String, String>, data: serde_json::Value, code: StatusCode) -> Response<Body> {
    match f.get("back").filter(|b| !b.is_empty()) {
        Some(_) => {
            let status = data.get("status").and_then(|s| s.as_str()).unwrap_or("").to_string();
            redirect(StatusCode::FOUND, &format!("/atomicdb/campaigns/?campaign={}#campaigns", crate::format::query_value(&status)))
        }
        None => json_response(code, data),
    }
}

/// v1 `campaign_propose`: 404 `unknown-position`, 429 `rate-limited`, 409
/// `name-taken`, else 200 (`ok` with the new id, `exists` with the open one).
async fn propose(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Response<Body> {
    let f = match csrf_form(&s, &h, &body) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    let (token, minted) = voter_token(&h);
    // `_campaign_credit`: the account when signed in (the typed name is then
    // ignored), else the typed name.
    let proposed_by: String = match session_user(&s, &h) {
        Some(u) => u.username.chars().take(64).collect(),
        None => field(&f, "name").split_whitespace().collect::<Vec<_>>().join(" ").chars().take(64).collect(),
    };
    let input = PeopleWrite::ProposeCampaign {
        key: field(&f, "key").trim().chars().take(64).collect(),
        title: field(&f, "title"),
        proposed_by,
        token: token.clone(),
        minted,
        ip: client_ip(&h),
    };
    let a = match people(&s, input) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let code = match a.status.as_str() {
        "unknown-position" => StatusCode::NOT_FOUND,
        "rate-limited" => StatusCode::TOO_MANY_REQUESTS,
        "name-taken" => StatusCode::CONFLICT,
        _ => StatusCode::OK,
    };
    let data = a.data.unwrap_or_else(|| serde_json::json!({"status": a.status, "id": null}));
    with_voter_cookie(campaign_reply(&f, data, code), &token, minted)
}

/// v1 `campaign_state`: staff only (403 JSON otherwise), 404 for an unknown
/// campaign, 400 for an unknown action; activate, pause and done answer
/// like the other campaign doors (`back` or JSON).
async fn campaign_state(State(s): State<Shared>, Path(id): Path<String>, h: HeaderMap, uri: Uri, body: Bytes) -> Response<Body> {
    let f = match csrf_form(&s, &h, &body) {
        Ok(f) => f,
        Err(r) => return *r,
    };
    // `<int:campaign_id>`: anything else is not this URL.
    let Some(id) = id.parse::<u64>().ok().filter(|_| id.bytes().all(|b| b.is_ascii_digit())) else { return missing(&s, &h, &uri) };
    if !session_user(&s, &h).is_some_and(|u| u.is_staff) {
        return json_response(StatusCode::FORBIDDEN, serde_json::json!({"status": "forbidden"}));
    }
    let a = match people(&s, PeopleWrite::CampaignAction { campaign: id, action: field(&f, "action"), staff: true }) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let data = a.data.unwrap_or_else(|| serde_json::json!({"status": a.status}));
    match a.status.as_str() {
        "forbidden" => json_response(StatusCode::FORBIDDEN, data),
        "unknown-campaign" => json_response(StatusCode::NOT_FOUND, data),
        "bad-action" => json_response(StatusCode::BAD_REQUEST, data),
        _ => campaign_reply(&f, data, StatusCode::OK),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Sessions;
    use crate::fixture::FixtureSite;
    use crate::server::{router, state_with_writer};
    use crate::write::{MetaWrite, QueueAnswer, QueueWrite, SiteWrite};
    use axum::http::Request;
    use std::path::Path as FsPath;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    const ROOT: &str = "b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879";
    const TOK: &str = "abcdefghijklmnopqrstuvwxyzABCDEF";
    const SITE: &str = "https://example.org";

    /// Accounts: `boss` (staff and approver), `mod` (approver), `plain`.
    struct Accounts;
    impl Sessions for Accounts {
        fn user(&self, key: &str) -> Option<User> {
            let u = |id, name: &str, is_staff, approver| Some(User { id, username: name.into(), is_staff, approver });
            match key {
                "boss" => u(1, "belzedar", true, true),
                "mod" => u(2, "lesha", false, true),
                "plain" => u(3, "plain", false, false),
                _ => None,
            }
        }
    }

    /// Records every people input and answers what the test scripted.
    #[derive(Default)]
    struct Writer {
        log: Mutex<Vec<PeopleWrite>>,
        answer: Mutex<Option<PeopleAnswer>>,
    }
    impl Writer {
        fn answer(&self, status: &str, data: Option<serde_json::Value>) {
            *self.answer.lock().unwrap() = Some(PeopleAnswer { status: status.into(), data });
        }
        fn last(&self) -> Option<PeopleWrite> {
            self.log.lock().unwrap().last().cloned()
        }
        fn count(&self) -> usize {
            self.log.lock().unwrap().len()
        }
    }
    impl SiteWrite for Writer {
        fn queue(&self, _: &str, _: QueueWrite) -> Result<QueueAnswer, WriteError> {
            Ok(QueueAnswer::Ok)
        }
        fn meta(&self, _: MetaWrite) -> Result<String, WriteError> {
            Ok("ok".into())
        }
        fn people(&self, w: PeopleWrite) -> Result<PeopleAnswer, WriteError> {
            self.log.lock().unwrap().push(w);
            Ok(self.answer.lock().unwrap().clone().unwrap_or(PeopleAnswer { status: "ok".into(), data: None }))
        }
    }

    fn app() -> (Router, Arc<Writer>, Arc<FixtureSite>) {
        let site = Arc::new(FixtureSite::load().unwrap());
        let w = Arc::new(Writer::default());
        let st = state_with_writer(site.clone(), Arc::new(Accounts), Some(w.clone()), FsPath::new("does-not-exist"), SITE);
        (router(st), w, site)
    }

    /// The headers of a form posted from this site: the CSRF cookie, the
    /// session (if any) and more cookies.
    fn from_site(session: Option<&str>, more: &str) -> Vec<(String, String)> {
        let mut cookie = format!("csrftoken={TOK}");
        if let Some(s) = session {
            cookie.push_str(&format!("; sessionid={s}"));
        }
        if !more.is_empty() {
            cookie.push_str(&format!("; {more}"));
        }
        vec![("cookie".into(), cookie), ("origin".into(), SITE.into()), ("x-forwarded-for".into(), "10.0.0.9, 203.0.113.7".into())]
    }

    async fn send(app: &Router, method: &str, uri: &str, body: &str, headers: &[(String, String)]) -> Response<Body> {
        let mut r = Request::builder().method(method).uri(uri).header("content-type", "application/x-www-form-urlencoded");
        for (k, v) in headers {
            r = r.header(k.as_str(), v.as_str());
        }
        app.clone().oneshot(r.body(Body::from(body.to_string())).unwrap()).await.unwrap()
    }

    async fn post(app: &Router, uri: &str, body: &str, headers: &[(String, String)]) -> Response<Body> {
        send(app, "POST", uri, &format!("csrfmiddlewaretoken={TOK}&{body}"), headers).await
    }

    fn location(r: &Response<Body>) -> String {
        r.headers().get(header::LOCATION).map(|v| v.to_str().unwrap().to_string()).unwrap_or_default()
    }

    async fn json(r: Response<Body>) -> serde_json::Value {
        serde_json::from_str(&text(r).await).unwrap()
    }

    async fn text(r: Response<Body>) -> String {
        let b = axum::body::to_bytes(r.into_body(), 1 << 26).await.unwrap();
        String::from_utf8(b.to_vec()).unwrap()
    }

    // ------------------------------------------------------------ suggest/

    /// `test_name_suggestions` / `test_opening_routes.SuggestionLineTests`:
    /// the form's fields go to the writer as typed, with the account and the
    /// last forwarded address; the answer comes back to the explorer.
    #[tokio::test]
    async fn a_suggestion_comes_back_to_the_explorer() {
        let (app, w, _) = app();
        let uri = format!("/atomicdb/suggest/{ROOT}/");
        let r = post(&app, &uri, "name=Belfast+Gambit&comment=+from+a+book+&line=1.+Nf3&play=", &from_site(Some("plain"), "")).await;
        assert_eq!(r.status(), StatusCode::FOUND);
        assert_eq!(location(&r), format!("/atomicdb/explore/{ROOT}/?suggested=ok"));
        assert_eq!(
            w.last(),
            Some(PeopleWrite::Suggest {
                key: ROOT.into(),
                name: "Belfast Gambit".into(),
                comment: " from a book ".into(),
                line: "1. Nf3".into(),
                account: "plain".into(),
                ip: "203.0.113.7".into(),
            })
        );
        // Anonymous: no account; the writer's refusal is the outcome word.
        w.answer("hide-why", None);
        let r = post(&app, &uri, "name=", &from_site(None, "")).await;
        assert_eq!(location(&r), format!("/atomicdb/explore/{ROOT}/?suggested=hide-why"));
        assert!(matches!(w.last(), Some(PeopleWrite::Suggest { account, .. }) if account.is_empty()));
        // The explorer says it, and opens the box on a refusal only.
        let page = text(send(&app, "GET", &format!("/atomicdb/explore/{ROOT}/?suggested=hide-why"), "", &[]).await).await;
        assert!(page.contains("<p class=\"suggest-status\">To leave this position unnamed, say why in the comment.</p>"), "{page}");
        assert!(page.contains("<details open class=\"suggest-name\">"), "the box opens on a refusal");
        let page = text(send(&app, "GET", &format!("/atomicdb/explore/{ROOT}/?suggested=ok"), "", &[]).await).await;
        assert!(page.contains("<p class=\"suggest-status ok\">Thanks: your name is queued for review.</p>"));
        assert!(!page.contains("<details open"));
    }

    /// v1: a position the tree does not have is a 404, a GET goes to the
    /// explorer, a POST without the CSRF token is refused before anything.
    #[tokio::test]
    async fn suggest_404_get_and_csrf() {
        let (app, w, _) = app();
        w.answer("missing", None);
        let other = "0".repeat(64);
        let r = post(&app, &format!("/atomicdb/suggest/{other}/"), "name=Nice+Name", &from_site(None, "")).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert!(text(r).await.contains("Position not in the tree (yet)."));
        let r = post(&app, "/atomicdb/suggest/not-a-key/", "name=Nice+Name", &from_site(None, "")).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = send(&app, "GET", &format!("/atomicdb/suggest/{ROOT}/"), "", &[]).await;
        assert_eq!(location(&r), format!("/atomicdb/explore/{ROOT}/"));
        let n = w.count();
        let r = send(&app, "POST", &format!("/atomicdb/suggest/{ROOT}/"), "name=x", &from_site(None, "")).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "no token in the form");
        let evil = vec![("cookie".to_string(), format!("csrftoken={TOK}")), ("origin".to_string(), "https://evil.example".to_string())];
        let r = post(&app, &format!("/atomicdb/suggest/{ROOT}/"), "name=x", &evil).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "another site");
        assert_eq!(w.count(), n, "nothing reached the writer");
    }

    /// The description's box: its fields go to the writer as typed, and the
    /// page says what became of them.
    #[tokio::test]
    async fn a_description_comes_back_to_the_explorer() {
        let (app, w, _) = app();
        let uri = format!("/atomicdb/describe/{ROOT}/");
        let body = "text=+Where+it+all+starts.+&link=https%3A%2F%2Flichess.org%2Fabcd1234&play=";
        let r = post(&app, &uri, body, &from_site(Some("plain"), "")).await;
        assert_eq!(location(&r), format!("/atomicdb/explore/{ROOT}/?described=ok"));
        let text_of = |w: Option<PeopleWrite>| match w {
            Some(PeopleWrite::Describe { text, link, account, ip, .. }) => (text, link, account, ip),
            other => panic!("{other:?}"),
        };
        let sent = text_of(w.last());
        assert_eq!((sent.0.as_str(), sent.1.as_str()), (" Where it all starts. ", "https://lichess.org/abcd1234"));
        assert_eq!((sent.2.as_str(), sent.3.as_str()), ("plain", "203.0.113.7"));
        let page = text(send(&app, "GET", &format!("/atomicdb/explore/{ROOT}/?described=ok"), "", &[]).await).await;
        assert!(page.contains("<p class=\"suggest-status ok\">Thanks: your description is queued for review.</p>"), "{page}");
        // The gates are the name form's.
        let n = w.count();
        let r = send(&app, "POST", &uri, "text=x", &from_site(None, "")).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "no token in the form");
        assert_eq!(w.count(), n);
        w.answer("missing", None);
        let r = post(&app, &format!("/atomicdb/describe/{}/", "0".repeat(64)), body, &from_site(None, "")).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // The approver's buttons.
        let door = "/atomicdb/suggestions/description/";
        for (action, id) in [("approve", 4), ("reject", 5), ("remove", 6)] {
            let r = post(&app, door, &format!("action={action}&description={id}"), &from_site(Some("mod"), "")).await;
            assert_eq!(location(&r), "/atomicdb/suggestions/#descriptions");
            assert_eq!(w.last(), Some(PeopleWrite::ModerateDescription { approver: "lesha".into(), id: Some(id), action: action.into() }));
        }
        let n = w.count();
        for bad in ["action=hide&description=4", "action=approve&description=four", "action=approve"] {
            post(&app, door, bad, &from_site(Some("mod"), "")).await;
        }
        assert_eq!(w.count(), n);
    }

    // ------------------------------------------------------------ moderation

    /// `test_name_votes.FlagActionTests.test_only_approvers_act`,
    /// `test_opening_routes.test_only_an_approver_can`: `/login/` without a
    /// session, `/index/` for an account that is not an approver, and the
    /// writer is never asked.
    #[tokio::test]
    async fn only_approvers_moderate() {
        let (app, w, _) = app();
        let doors = ["", "flags/", "hide/", "line/", "description/"].map(|d| format!("/atomicdb/suggestions/{d}"));
        let body = "action=approve&suggestion=1&flag=1&position=x&description=1";
        for uri in &doors {
            let r = post(&app, uri, body, &from_site(None, "")).await;
            assert_eq!(location(&r), "/login/", "{uri}");
            let r = post(&app, uri, body, &from_site(Some("plain"), "")).await;
            assert_eq!(location(&r), "/index/", "{uri}");
        }
        assert_eq!(w.count(), 0);
        // The GETs: the gate, then the section of the moderation page.
        for (uri, anchor) in [("flags", "review"), ("hide", "hidden"), ("line", "lines"), ("description", "descriptions")] {
            let mod_ = from_site(Some("mod"), "");
            let r = send(&app, "GET", &format!("/atomicdb/suggestions/{uri}/"), "", &mod_).await;
            assert_eq!(location(&r), format!("/atomicdb/suggestions/#{anchor}"));
            let r = send(&app, "GET", &format!("/atomicdb/suggestions/{uri}/"), "", &[]).await;
            assert_eq!(location(&r), "/login/");
        }
    }

    /// `test_name_votes.test_the_queue_approves_through_the_same_resolver`:
    /// the queue's buttons, back to the page whatever happened.
    #[tokio::test]
    async fn the_queue_buttons() {
        let (app, w, _) = app();
        w.answer("APPROVED", None);
        let r = post(&app, "/atomicdb/suggestions/", "action=approve&suggestion=+12+", &from_site(Some("mod"), "")).await;
        assert_eq!(location(&r), "/atomicdb/suggestions/");
        assert_eq!(w.last(), Some(PeopleWrite::Moderate { approver: "lesha".into(), suggestion: Some(12), action: "approve".into() }));
        // An unknown action or an unreadable id decides nothing.
        let n = w.count();
        for body in ["action=delete&suggestion=12", "action=reject&suggestion=twelve", "action=reject"] {
            let r = post(&app, "/atomicdb/suggestions/", body, &from_site(Some("mod"), "")).await;
            assert_eq!(location(&r), "/atomicdb/suggestions/");
        }
        assert_eq!(w.count(), n);
    }

    /// `flag_action`, `hide_action`, `line_action`: the outcome in the query
    /// of the moderation page's section.
    #[tokio::test]
    async fn the_review_doors_answer_on_their_section() {
        let (app, w, _) = app();
        let m = from_site(Some("mod"), "");
        w.answer("renamed", None);
        let r = post(&app, "/atomicdb/suggestions/flags/", "flag=4&action=rename&name=+Two++Knights+", &m).await;
        assert_eq!(location(&r), "/atomicdb/suggestions/?review=renamed#review");
        assert_eq!(
            w.last(),
            Some(PeopleWrite::ReviewFlag {
                approver: "lesha".into(),
                ip: "203.0.113.7".into(),
                flag: Some(4),
                action: "rename".into(),
                name: " Two  Knights ".into(),
            })
        );
        let n = w.count();
        let r = post(&app, "/atomicdb/suggestions/flags/", "flag=&action=keep", &m).await;
        assert_eq!(location(&r), "/atomicdb/suggestions/?review=invalid#review");
        let r = post(&app, "/atomicdb/suggestions/hide/", "position=abc&action=bury", &m).await;
        assert_eq!(location(&r), "/atomicdb/suggestions/?hide=invalid#hidden");
        assert_eq!(w.count(), n, "v1 answers invalid without a decision");
        w.answer("hidden", None);
        let r =
            post(&app, "/atomicdb/suggestions/hide/", &format!("position=%2Fatomicdb%2Fexplore%2F{ROOT}%2F&action=hide&comment=spam"), &m)
                .await;
        assert_eq!(location(&r), "/atomicdb/suggestions/?hide=hidden#hidden");
        assert!(matches!(w.last(), Some(PeopleWrite::HideName { position, comment, .. }) if position.contains(ROOT) && comment == "spam"));
        w.answer("set", None);
        let r = post(&app, "/atomicdb/suggestions/line/", "position=&line=1.+Nf3+f6&action=set", &m).await;
        assert_eq!(location(&r), "/atomicdb/suggestions/?line=set#lines");
        assert_eq!(
            w.last(),
            Some(PeopleWrite::DeclareLine { approver: "lesha".into(), position: String::new(), line: "1. Nf3 f6".into(), clear: false })
        );
        w.answer("cleared", None);
        let r = post(&app, "/atomicdb/suggestions/line/", &format!("position={ROOT}&action=clear"), &m).await;
        assert_eq!(location(&r), "/atomicdb/suggestions/?line=cleared#lines");
        assert!(matches!(w.last(), Some(PeopleWrite::DeclareLine { clear: true, .. })));
    }

    // ------------------------------------------------------------ names/vote/

    /// `test_name_votes.NameVoteTests`: the voter is the cookie (minted on
    /// the first vote) or the account, which absorbs the cookie it voted
    /// with before; JSON for the script with v1's codes, else back to the
    /// Openings page on the row.
    #[tokio::test]
    async fn name_votes() {
        let (app, w, _) = app();
        let uri = format!("/atomicdb/names/vote/{ROOT}/");
        let fetch = {
            let mut h = from_site(None, "");
            h.push(("x-requested-with".into(), "fetch".into()));
            h
        };
        w.answer("voted", Some(serde_json::json!({"status": "voted", "up": 1, "down": 0, "mine": 1, "under_review": false})));
        let r = post(&app, &uri, "vote=+UP+", &fetch).await;
        assert_eq!(r.status(), StatusCode::OK);
        let cookie = r.headers()[header::SET_COOKIE].to_str().unwrap().to_string();
        assert!(cookie.starts_with("atomicdb_voter=") && cookie.contains("Max-Age=34560000") && cookie.contains("HttpOnly"));
        let token = cookie.trim_start_matches("atomicdb_voter=").split(';').next().unwrap().to_string();
        assert_eq!(json(r).await, serde_json::json!({"status": "voted", "up": 1, "down": 0, "mine": 1, "under_review": false}));
        assert_eq!(
            w.last(),
            Some(PeopleWrite::NameVote {
                key: ROOT.into(),
                choice: "up".into(),
                voter: format!("t:{token}"),
                ip: "203.0.113.7".into(),
                minted: true,
                merge_voter: None,
                toggle: false,
            })
        );
        // Signed in with the cookie of earlier votes: counted by account.
        let mut signed = from_site(Some("plain"), &format!("atomicdb_voter={token}"));
        signed.push(("accept".into(), "application/json".into()));
        let r = post(&app, &uri, "vote=down&toggle=1", &signed).await;
        assert!(r.headers().get(header::SET_COOKIE).is_none(), "a valid cookie is kept");
        assert!(matches!(w.last(), Some(PeopleWrite::NameVote { voter, merge_voter: Some(m), minted: false, toggle: true, .. })
            if voter == "u:plain" && m == format!("t:{token}")));
        for (status, code) in [("unnamed", 404), ("invalid", 400), ("rate-limited", 429)] {
            w.answer(status, Some(serde_json::json!({"status": status})));
            assert_eq!(post(&app, &uri, "vote=up", &fetch).await.status().as_u16(), code, "{status}");
        }
        // `test_a_plain_form_post_goes_back_to_the_page`: on the row voted,
        // the sort kept only when the page knows it.
        w.answer("withdrawn", Some(serde_json::json!({"status": "withdrawn"})));
        let r = post(&app, &uri, "vote=up&sort=-disputed", &from_site(None, "")).await;
        assert_eq!(location(&r), format!("/atomicdb/roots/?voted=withdrawn&sort=-disputed#op-{ROOT}"));
        let r = post(&app, &uri, "vote=up&sort=evil", &from_site(None, "")).await;
        assert_eq!(location(&r), format!("/atomicdb/roots/?voted=withdrawn#op-{ROOT}"));
        // `test_a_vote_without_script_is_answered_on_the_page`.
        let page = text(send(&app, "GET", "/atomicdb/roots/?voted=withdrawn", "", &[]).await).await;
        assert!(page.contains("<p role=\"status\" class=\"campaign-status\">Your vote is withdrawn.</p>"));
        // POST only.
        assert_eq!(send(&app, "GET", &uri, "", &[]).await.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    // ------------------------------------------------------------ campaigns

    /// `test_campaigns.ProposeTests` and `ProposerCreditTests`.
    #[tokio::test]
    async fn campaign_proposals() {
        let (app, w, _) = app();
        w.answer("ok", Some(serde_json::json!({"status": "ok", "id": 7})));
        let r =
            post(&app, "/atomicdb/campaign/propose/", &format!("key=+{ROOT}+&title=My+line&name=+Some++One+"), &from_site(None, "")).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers()[header::SET_COOKIE].to_str().unwrap().starts_with("atomicdb_voter="));
        assert_eq!(json(r).await, serde_json::json!({"status": "ok", "id": 7}));
        assert!(matches!(w.last(), Some(PeopleWrite::ProposeCampaign { key, title, proposed_by, minted: true, ip, .. })
            if key == ROOT && title == "My line" && proposed_by == "Some One" && ip == "203.0.113.7"));
        // Signed in: the account signs, the free field is ignored.
        let r =
            post(&app, "/atomicdb/campaign/propose/", &format!("key={ROOT}&name=Someone+Else&back=1"), &from_site(Some("plain"), "")).await;
        assert_eq!(location(&r), "/atomicdb/campaigns/?campaign=ok#campaigns", "a button press lands on the campaigns");
        assert!(matches!(w.last(), Some(PeopleWrite::ProposeCampaign { proposed_by, .. }) if proposed_by == "plain"));
        for (status, code) in [("unknown-position", 404), ("rate-limited", 429), ("name-taken", 409), ("exists", 200)] {
            w.answer(status, Some(serde_json::json!({"status": status, "id": null})));
            assert_eq!(post(&app, "/atomicdb/campaign/propose/", "key=x", &from_site(None, "")).await.status().as_u16(), code, "{status}");
        }
        assert_eq!(send(&app, "GET", "/atomicdb/campaign/propose/", "", &[]).await.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    /// `test_campaigns.CampaignStateTests`: staff only, and hiding the button
    /// is not the protection.
    #[tokio::test]
    async fn campaign_state_is_the_owners() {
        let (app, w, _) = app();
        for who in [None, Some("plain"), Some("mod")] {
            let r = post(&app, "/atomicdb/campaign/3/state/", "action=activate", &from_site(who, "")).await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{who:?}");
            assert_eq!(json(r).await, serde_json::json!({"status": "forbidden"}));
        }
        assert_eq!(w.count(), 0);
        let boss = from_site(Some("boss"), "");
        w.answer("activated", Some(serde_json::json!({"status": "activated", "id": 3, "tagged": 21, "visited": 21})));
        let r = post(&app, "/atomicdb/campaign/3/state/", "action=+Activate+", &boss).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(json(r).await, serde_json::json!({"status": "activated", "id": 3, "tagged": 21, "visited": 21}));
        assert_eq!(w.last(), Some(PeopleWrite::CampaignAction { campaign: 3, action: " Activate ".into(), staff: true }));
        w.answer("paused", Some(serde_json::json!({"status": "paused", "id": 3})));
        let r = post(&app, "/atomicdb/campaign/3/state/", "action=pause&back=1", &boss).await;
        assert_eq!(location(&r), "/atomicdb/campaigns/?campaign=paused#campaigns");
        for (status, code) in [("bad-action", 400), ("unknown-campaign", 404)] {
            w.answer(status, Some(serde_json::json!({"status": status})));
            let r = post(&app, "/atomicdb/campaign/3/state/", "action=x&back=1", &boss).await;
            assert_eq!(r.status().as_u16(), code, "never a redirect: {status}");
        }
        assert_eq!(send(&app, "GET", "/atomicdb/campaign/3/state/", "", &[]).await.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    /// `test_campaigns.HomeCampaignTests`: the owner's buttons for staff only,
    /// on the campaigns page; everybody else shares one copy.
    #[tokio::test]
    async fn the_owner_buttons() {
        let (app, _, _) = app();
        for page in ["/atomicdb/campaigns/"] {
            let anon = text(send(&app, "GET", page, "", &[]).await).await;
            assert!(!anon.contains("/state/"), "{page}");
            let plain = text(send(&app, "GET", page, "", &from_site(Some("plain"), "")).await).await;
            assert!(!plain.contains("/state/"), "{page}");
            let boss = text(send(&app, "GET", page, "", &from_site(Some("boss"), "")).await).await;
            assert!(boss.contains("action=\"/atomicdb/campaign/2/state/\""), "{page}");
            assert!(boss.contains("<input type=\"hidden\" name=\"action\" value=\"activate\">"), "{page}");
            assert!(boss.contains("<button class=\"reqbtn ghost\">Pause</button>"), "{page}");
            let again = text(send(&app, "GET", page, "", &[]).await).await;
            assert_eq!(anon, again, "the anonymous copy is untouched");
        }
        let boss = text(send(&app, "GET", "/atomicdb/campaigns/", "", &from_site(Some("boss"), "")).await).await;
        assert!(boss.contains("<input type=\"hidden\" name=\"action\" value=\"done\">"), "Close on the running card");
    }

    /// `names/votes/`: served without a writer too, never cached, no cookie
    /// minted (the fixture counts nothing).
    #[tokio::test]
    async fn live_tallies() {
        let site = Arc::new(FixtureSite::load().unwrap());
        let app = router(crate::server::state(site, Arc::new(Accounts), FsPath::new("does-not-exist"), SITE));
        let r = send(&app, "GET", "/atomicdb/names/votes/", "", &[]).await;
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        assert!(r.headers().get(header::SET_COOKIE).is_none());
        assert_eq!(json(r).await, serde_json::json!({"votes": {}, "mine": {}, "under_review": {}, "min_votes": 4}));
        // Without a writer the doors are not mounted (nginx keeps them on Django).
        let r = post(&app, "/atomicdb/campaign/propose/", "key=x", &from_site(None, "")).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
    #[test]
    fn client_ip_like_v1() {
        let mut h = HeaderMap::new();
        assert_eq!(client_ip(&h), "127.0.0.1");
        h.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4, 5.6.7.8 "));
        assert_eq!(client_ip(&h), "5.6.7.8");
        assert_eq!(form_id(Some(&" 12 ".to_string())), Some(12));
        assert_eq!(form_id(Some(&"-3".to_string())), None);
        assert_eq!(form_id(None), None);
    }
}
