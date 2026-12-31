//! The site's own write doors: what a signed-in visitor's buttons change.
//!
//! v1 serves these as Django POST views (`queue/bump/<id>/`,
//! `queue/cancel/<id>/`, `queue/clear/`, `queue/lifo/`).  In v2 a page that
//! writes hands an input to the writer (owner decision: "page views that
//! write -> log inputs"), through [`SiteWrite`], which av2-server implements
//! over its service (`PipelineInput::Queue`).  The HTTP side here ports v1's
//! checks and answers line by line: POST only, a session, the CSRF token,
//! `back` accepted only when it is a path of this site, the receipt in the
//! query of the page the click came from.
//!
//! Without a writer (fixture mode, or av2-server started without one) the
//! routes are not mounted, and nginx keeps sending these POSTs to Django.

/// A change to the visitor's own queue (v1 views of the same names).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueWrite {
    /// `queue/bump/<id>/`: to the front of the account's own queue
    /// (`ingest.front_of_own_queue`, queue input `Bump`).
    Bump(u64),
    /// `queue/cancel/<id>/`: withdraw a PENDING request (`Withdraw`).
    Withdraw(u64),
    /// `queue/cancel/<id>/` with `undo=1`: put it back (`Undo`).
    Undo(u64),
    /// `queue/clear/` with `confirm=1` (`ClearQueue`).
    Clear,
    /// `queue/batch/<id>/`: these requests, in this order, to the front of
    /// the account's own queue, or withdrawn (Max, 27-Dec-2026).
    Batch { tasks: Vec<u64>, front: bool },
    /// `queue/lifo/`: newest first in the account's queue (`SetPref`).
    Lifo(bool),
    /// `notifications/settings/`: the account's preferences; `None` keeps a
    /// field as it is (v1: a form without the field leaves it).
    Prefs(PrefsChange),
    /// `notifications/settings/`, one machine (slot-free name): `mode` is
    /// `''` (as the account), `server`, `personal` or `house`; `campaign` `None`
    /// follows the account, `Some(0)` none, else a campaign id (`SetServing`).
    /// `serve_for`: `None` keeps the machine's share list as it is (a form
    /// without the field), `Some(None)` follows the account's, `Some(Some(names))`
    /// is the machine's own list (already parsed; empty: nobody).
    Serving { machine: String, mode: String, campaign: Option<i64>, serve_for: Option<Option<Vec<String>>> },
    /// `queue/adopt/`: up to `size` positions of a community backlog become
    /// the account's requests (`BacklogAdopt`).
    Adopt { backlog: String, size: i64 },
    /// `queue/subscribe/`: turn on or resize a subscription (`BacklogSubscribe`).
    Subscribe { backlog: String, size: i64 },
    /// `queue/subscribe/` with `action=unsubscribe` (`BacklogUnsubscribe`).
    Unsubscribe { backlog: String },
}

/// What the settings form changes in `ContributorPref`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrefsChange {
    pub lifo: Option<bool>,
    /// `own`, `queue` or `others`.
    pub serve_order: Option<String>,
    /// Already parsed (`parse_serve_for`).
    pub serve_for: Option<Vec<String>>,
    /// `Some(None)`: no campaign.
    pub serve_campaign: Option<Option<i64>>,
}

/// v1 `QUEUE_FULL_RETRY_AFTER_SECONDS` (av2-queue's constant of the same
/// name), the `Retry-After` of a full queue.
pub const QUEUE_FULL_RETRY_AFTER: &str = "300";

/// The writer's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueAnswer {
    /// v1's status word: `moved`, `already-first`, `not-yours` (bump);
    /// `cancelled`, `handed-over`, `not-yours` (withdraw); `restored`,
    /// `cannot-restore`, `nothing-to-undo` (undo).
    Status(String),
    /// "Clear my queue", done in chunks (`av2_queue::CLEAR_CHUNK`).
    /// `left` > 0 with `error` set: a later chunk failed after the earlier
    /// ones committed, so only `withdrawn + handed` of
    /// `withdrawn + handed + left` went (the page says so; never "done").
    Cleared {
        withdrawn: u64,
        handed: u64,
        left: u64,
        error: Option<String>,
    },
    /// How many requests of a batch are at the front now.
    Front(u64),
    /// v1 `backlog.Adoption`: `adopted`, `empty`, `adopted-full`,
    /// `queue-full`, `bad-request`, `sign-in`.
    Adopted {
        status: String,
        adopted: u64,
        dropped: u64,
    },
    Ok,
}

/// A people-side change the writer logs unchanged (`Fact::Meta`, see
/// `av2_facts::meta`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetaWrite {
    /// v1 `notifications.mark_position_seen` (a signed-in visit to `key`) or
    /// `mark_seen` (every notice, `key` = `None`).
    NoticesSeen { username: String, key: Option<String> },
    /// `notifications/settings/`: what the bell tells the account.
    NoticePref { account: String, prefs: crate::read::NoticePrefs },
    /// `notifications/settings/`: the default of "Request N unanalysed"
    /// (seaside_cliff, 9-Dec-2026); `None`: every reply.
    RequestDefault { account: String, unanalysed: Option<u32> },
    /// `notifications/settings/`: "Discreet requests" (jean_heibig,
    /// 21-Dec-2026).
    Discreet { account: String, discreet: bool },
    /// `follow/<key>/`: follow the position, or stop (Max, 27-Dec-2026);
    /// `value` and `status` are the ones shown now.
    Follow { account: String, key: String, route: String, value: Option<i32>, status: String, on: bool },
    /// `note/<key>/`: what the player says of an endgame (jean_heibig,
    /// 29-Dec-2026); see `MetaOp::Note`.
    Note { account: String, key: String, result: String, sure: u8, tags: Vec<String>, why: String },
    NoteGone { account: String, key: String },
    /// `campaign/<id>/vote/`: one vote per campaign and voter cookie.
    CampaignVote { campaign: u64, token: String, name: String },
}

/// A moderation or campaign door (`people_doors.rs`): the raw form fields
/// and what v1's view read from the request, handed to the writer's people
/// door (`av2_server::people::PeopleInput` of the same names), which
/// normalises, validates and answers v1's outcome word.  The writer adds the
/// time, the campaign root's `line_san` and, for a declared line, the clicks
/// that make its positions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeopleWrite {
    /// `suggest/<key>/`: `account` is `''` for an anonymous visitor.
    Suggest { key: String, name: String, comment: String, line: String, account: String, ip: String },
    /// `suggestions/` POST: `approve` / `reject`.
    Moderate { approver: String, suggestion: Option<u64>, action: String },
    /// `describe/<key>/`: a description of the opening and its link.
    Describe { key: String, text: String, link: String, account: String, ip: String },
    /// `suggestions/description/`: `approve`, `reject` or `remove`.
    ModerateDescription { approver: String, id: Option<u64>, action: String },
    /// `suggestions/flags/`.
    ReviewFlag { approver: String, ip: String, flag: Option<u64>, action: String, name: String },
    /// `suggestions/hide/` (`hide`, `show`); `position` as typed (a key or
    /// an explorer link).
    HideName { approver: String, ip: String, position: String, comment: String, action: String },
    /// `suggestions/line/`.
    DeclareLine { approver: String, position: String, line: String, clear: bool },
    /// `names/vote/<key>/`: `voter` is `name_votes.voter_for`, `merge_voter`
    /// the signed-in visitor's earlier cookie identity.
    NameVote { key: String, choice: String, voter: String, ip: String, minted: bool, merge_voter: Option<String>, toggle: bool },
    /// `campaign/propose/`: `proposed_by` is `_campaign_credit`.
    ProposeCampaign { key: String, title: String, proposed_by: String, token: String, minted: bool, ip: String },
    /// `campaign/<id>/state/`: `staff` is the session's `is_staff`.
    CampaignAction { campaign: u64, action: String, staff: bool },
}

/// The people door's answer: v1's outcome word, and v1's JSON where the
/// door has one (name votes, campaigns).
#[derive(Clone, Debug, PartialEq)]
pub struct PeopleAnswer {
    pub status: String,
    pub data: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// The writer is busy or stopping: 503 with `Retry-After`.
    Busy(String),
    /// This writer has no door for it yet.
    Unsupported,
}

/// What a signed-in visitor's buttons hand to the writer.
pub trait SiteWrite: Send + Sync {
    fn queue(&self, account: &str, w: QueueWrite) -> Result<QueueAnswer, WriteError>;
    /// The people door's status word (`ok`, `already-voted`,
    /// `unknown-campaign`...).
    fn meta(&self, w: MetaWrite) -> Result<String, WriteError>;
    /// A campaign's vote count after a vote (the writer's own table).
    fn campaign_votes(&self, _campaign: u64) -> Option<u64> {
        None
    }
    /// The Alice Atomic game API (`fun/alice-atomic/api/*`): one writer
    /// input (av2-server: the people door, `alice.rs`), v1's answer.
    fn alice(&self, _r: av2_alice::Request) -> Result<av2_alice::Answer, WriteError> {
        Err(WriteError::Unsupported)
    }
    /// The game of `token` and the side it plays, as the writer holds it
    /// (v1 `_find`): the state poll and the game page read it without a
    /// writer input.
    fn alice_game(&self, _token: &str) -> Option<(av2_alice::Game, char)> {
        None
    }
    /// The moderation and campaign doors (`people_doors.rs`).
    fn people(&self, _w: PeopleWrite) -> Result<PeopleAnswer, WriteError> {
        Err(WriteError::Unsupported)
    }
}

/// Django's CSRF check for a form POST (`CsrfViewMiddleware`, 4.2):
/// the `csrftoken` cookie and the form's `csrfmiddlewaretoken` (or the
/// `X-CSRFToken` header) must carry the same secret, masked or not, and an
/// HTTPS request must come from this site (`Origin`, else `Referer`).
pub fn csrf_ok(cookie: Option<&str>, token: Option<&str>, origin: Option<&str>, referer: Option<&str>, site: &str) -> bool {
    let same_site = match (origin, referer) {
        (Some(o), _) => o.trim_end_matches('/') == site.trim_end_matches('/'),
        (None, Some(r)) => r == site || r.starts_with(&format!("{}/", site.trim_end_matches('/'))),
        // Django requires a Referer on HTTPS; plain-HTTP development servers
        // (no Origin, no Referer) are let through as Django lets them.
        (None, None) => !site.starts_with("https://"),
    };
    if !same_site {
        return false;
    }
    match (cookie.and_then(unmask), token.and_then(unmask)) {
        (Some(a), Some(b)) => a.len() == 32 && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0 && a.len() == b.len(),
        _ => false,
    }
}

const CSRF_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// Django `_unmask_cipher_token`: a 64-character token is a mask and a
/// cipher; a 32-character one is the secret itself.
fn unmask(t: &str) -> Option<String> {
    let pos = |c: u8| CSRF_CHARS.iter().position(|&x| x == c);
    match t.len() {
        32 if t.bytes().all(|c| pos(c).is_some()) => Some(t.to_string()),
        64 => {
            let (mask, cipher) = t.as_bytes().split_at(32);
            let mut out = String::with_capacity(32);
            for (m, c) in mask.iter().zip(cipher) {
                let (m, c) = (pos(*m)?, pos(*c)?);
                out.push(CSRF_CHARS[(c + 62 - m) % 62] as char);
            }
            Some(out)
        }
        _ => None,
    }
}

/// v1 `_own_queue_page`: `back` when it is a path of this site, else the
/// account's own page, with the receipt query appended.
pub fn own_queue_page(back: Option<&str>, username: &str, query: &str) -> String {
    let own = format!("/atomicdb/user/{}/", crate::format::query_value(username));
    let back = back.filter(|b| b.starts_with("/atomicdb/")).map(str::to_string).unwrap_or(own);
    if query.is_empty() {
        back
    } else {
        let joiner = if back.contains('?') { '&' } else { '?' };
        format!("{back}{joiner}{}", query.trim_start_matches('?'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csrf_like_django() {
        let secret = "abcdefghijklmnopqrstuvwxyzABCDEF";
        let site = "https://belzedar.duckdns.org";
        assert!(csrf_ok(Some(secret), Some(secret), Some(site), None, site));
        // A masked token: mask "a"*32 (index 0) leaves the cipher equal to the secret.
        let masked = format!("{}{}", "a".repeat(32), secret);
        assert!(csrf_ok(Some(secret), Some(&masked), None, Some("https://belzedar.duckdns.org/atomicdb/"), site));
        assert!(!csrf_ok(Some(secret), Some("x".repeat(32).as_str()), Some(site), None, site));
        assert!(!csrf_ok(Some(secret), Some(secret), Some("https://evil.example"), None, site));
        assert!(!csrf_ok(Some(secret), Some(secret), None, None, site), "HTTPS needs a Referer");
        assert!(!csrf_ok(None, Some(secret), Some(site), None, site));
        assert!(!csrf_ok(Some(secret), Some(secret), None, Some("https://belzedar.duckdns.org.evil/"), site));
    }

    #[test]
    fn back_like_v1() {
        assert_eq!(
            own_queue_page(Some("/atomicdb/explore/k/?play=e2e4"), "a b", "?cancelled=4"),
            "/atomicdb/explore/k/?play=e2e4&cancelled=4"
        );
        assert_eq!(own_queue_page(Some("https://evil/"), "a b", "?cancelled=4"), "/atomicdb/user/a%20b/?cancelled=4");
        assert_eq!(own_queue_page(None, "me", ""), "/atomicdb/user/me/");
    }
}
