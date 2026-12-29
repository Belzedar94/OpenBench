//! v1's community moderation as writer decisions (`PipelineInput::People`):
//! the name suggestions (`views.suggest_opening_name`, `views.suggestions`),
//! the review flags, hides and declared lines (`name_vote_views` over
//! `name_votes.apply_flag`, `hide_position`, `show_position`,
//! `declare_line`, `resolve_suggestion`), the name votes
//! (`name_votes.cast`) and the campaign doors (`views.campaign_propose`,
//! `campaign_vote`, `campaign_state`).
//!
//! v1 decides each of these inside one transaction from the rows' current
//! state (a PENDING row, an open flag, the approvals that make the names in
//! force, the votes on a name, the routes), so those rows are writer state
//! here ([`NameState`], inside `PeopleState`): every decision reads them and
//! logs `Meta` facts, which the projection mirrors and
//! `PeopleState::replay` re-applies.  The answers are v1's strings.
//!
//! Inputs carry what the HTTP layer knows and v1's view read from the
//! request (account, address, voter token, the raw form fields); the writer
//! normalises and validates as the view did.  Two things are the caller's:
//! the `line_san` label of a proposed campaign (a lineage reading, done
//! where the labels live), and materialising the positions along a declared
//! line (v1 `set_route` clicks every ply in the same transaction; here the
//! caller submits those `Door::Click`s first, `av2_view::routes::set_route`).

use av2_facts::Fact;
use av2_facts::meta::{Meta, MetaOp};
use av2_view::openings::{Catalog, OpeningNames};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub type Ms = av2_queue::Ms;

const DAY: Ms = 86_400_000;

// ---------------------------------------------------------------- v1 constants

/// `models.OPENING_NAME_MAX_CHARS` = `views.SUGGESTION_NAME_MAX_CHARS`.
pub const NAME_MAX_CHARS: usize = 80;
/// `views.SUGGESTION_NAME_MIN_CHARS`.
pub const NAME_MIN_CHARS: usize = 2;
/// `views.SUGGESTION_COMMENT_MAX_CHARS`.
pub const COMMENT_MAX_CHARS: usize = 280;
/// `views.SUGGESTIONS_PER_IP_DAY`.
pub const SUGGESTIONS_PER_IP_DAY: usize = 10;
/// `name_votes.DEFAULT_MIN_VOTES`.
pub const DEFAULT_MIN_VOTES: i64 = 4;

/// `name_votes.min_votes()`: the `ATOMICDB_NAME_REVIEW_MIN_VOTES` setting as
/// Python's `int` reads it, `DEFAULT_MIN_VOTES` when it is unset or does not
/// read, and at least 1.
pub fn min_votes_setting(raw: Option<&str>) -> i64 {
    raw.and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(DEFAULT_MIN_VOTES).max(1)
}
/// `name_votes.ANON_VOTES_PER_IP_POSITION`, `MINTED_VOTES_PER_IP_DAY`.
pub const ANON_VOTES_PER_IP_POSITION: usize = 3;
pub const MINTED_VOTES_PER_IP_DAY: usize = 20;
/// `name_votes.USER_PREFIX`, `TOKEN_PREFIX`.
pub const USER_PREFIX: &str = "u:";
pub const TOKEN_PREFIX: &str = "t:";
/// `name_votes.REVIEW_COMMENT`, `HIDE_COMMENT`, `SHOW_COMMENT`.
pub const REVIEW_COMMENT: &str = "Opening-name review";
pub const HIDE_COMMENT: &str = "Hidden by an approver";
pub const SHOW_COMMENT: &str = "Shown again by an approver";
/// `views.CAMPAIGN_PROPOSALS_PER_VOTER_DAY`, `CAMPAIGN_TITLE_MAX_CHARS`,
/// `CAMPAIGN_PROPOSER_MAX_CHARS`, `CAMPAIGN_TAG_MAX_NODES`.
pub const CAMPAIGN_PROPOSALS_PER_VOTER_DAY: usize = 3;
pub const CAMPAIGN_TITLE_MAX_CHARS: usize = 64;
pub const CAMPAIGN_PROPOSER_MAX_CHARS: usize = 64;
pub const CAMPAIGN_TAG_MAX_NODES: usize = 50_000;

/// `views.SUGGESTION_MESSAGES` (the explorer's notice after `suggest/`).
pub fn suggestion_message(outcome: &str) -> Option<&'static str> {
    Some(match outcome {
        "ok" => "Thanks: your name is queued for review.",
        "duplicate" => "You already have a pending suggestion for this position.",
        "updated" => "Thanks: your pending suggestion is updated.",
        "rate-limited" => "Daily suggestion limit reached, try again tomorrow.",
        "invalid" => "A name is 2 to 80 characters of ordinary text.",
        "unchanged" => "That is already the name this position shows.",
        "hide-ok" => "Thanks: your request to leave this position unnamed is queued for review.",
        "hide-why" => "To leave this position unnamed, say why in the comment.",
        "hide-unnamed" => "This position has no name of its own to hide.",
        "line-invalid" => "The line has to be the moves from the start position to this one, in SAN or UCI, without repeating a position.",
        _ => return None,
    })
}

/// `views.CAMPAIGN_MESSAGES`.
pub fn campaign_message(outcome: &str) -> Option<&'static str> {
    Some(match outcome {
        "ok" => "Thanks: your line is on the board and open to votes.",
        "exists" => "That line was already proposed. Your vote counts on its row.",
        "rate-limited" => "Daily proposal limit reached, try again tomorrow.",
        "unknown-position" => "That position is not in the tree yet.",
        "name-taken" => "That title is already in use. Pick another one.",
        "voted" => "Vote counted.",
        "already" => "You had already voted for that campaign.",
        "activated" => "Campaign activated.",
        "paused" => "Campaign paused.",
        "done" => "Campaign closed.",
        _ => return None,
    })
}

/// `' '.join(text.split())`.
pub fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn name_char(c: char, first: bool) -> bool {
    c.is_ascii_alphanumeric() || ('\u{C0}'..='\u{FF}').contains(&c) || (!first && " .,:'\u{2019}-()/".contains(c))
}

/// `views.SUGGESTION_NAME_RE` (`^[0-9A-Za-zÀ-ÿ][0-9A-Za-zÀ-ÿ .,:'’\-()/]*$`)
/// with the length bounds.
pub fn valid_name(name: &str) -> bool {
    let n = name.chars().count();
    let mut cs = name.chars();
    (NAME_MIN_CHARS..=NAME_MAX_CHARS).contains(&n) && cs.next().is_some_and(|c| name_char(c, true)) && cs.all(|c| name_char(c, false))
}

/// `name_votes.position_key_in`: the 64-hex key in a pasted text, `''`
/// when there is none.
pub fn position_key_in(text: &str) -> String {
    let low = text.trim().to_lowercase();
    let b = low.as_bytes();
    let hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    let mut i = 0;
    while i + 64 <= b.len() {
        if (i == 0 || !hex(b[i - 1])) && b[i..i + 64].iter().all(|&c| hex(c)) && (i + 64 == b.len() || !hex(b[i + 64])) {
            return low[i..i + 64].to_string();
        }
        i += 1;
    }
    String::new()
}

/// `opening_routes.san_text(ucis)`: the numbered SAN of a line from the
/// start position, `''` when it does not replay.
pub fn san_text(ucis: &[String]) -> String {
    let mut fen = av2_chess::start_fen();
    let mut sans = Vec::with_capacity(ucis.len());
    for u in ucis {
        let (Ok(s), Ok(next)) = (av2_chess::san_plus(&fen, u), av2_chess::apply_move(&fen, u)) else { return String::new() };
        sans.push(s);
        fen = next;
    }
    let toks: Vec<&str> = sans.iter().map(String::as_str).collect();
    av2_view::roots::numbered(&toks)
}

// ---------------------------------------------------------------- rows

/// `OpeningNameSuggestion`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub id: u64,
    pub key: String,
    pub proposed_name: String,
    pub kind: String,
    pub previous_name: String,
    pub comment: String,
    pub suggested_by: String,
    pub ip: String,
    pub created: Ms,
    pub status: String,
    pub resolved_by: String,
    pub resolved_at: Option<Ms>,
    pub line: String,
}

/// `OpeningNameFlag` (what the decisions read).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlagRow {
    pub id: u64,
    pub key: String,
    pub name: String,
    pub resolution: String,
    pub resolved_at: Option<Ms>,
}

/// `OpeningNameVote` (keyed by position and voter).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoteRow {
    pub name: String,
    pub value: i64,
    pub ip: Option<String>,
    pub minted: bool,
    pub created: Ms,
}

/// The approved community name in force on a position (v1's entry of
/// `community_names.approved_map`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: String,
    pub suggested_by: String,
}

/// A hidden position: `(previous name, approved_by, approved_at)`
/// (`community_names.hidden_map`).
pub type Hidden = (String, String, Option<Ms>);

/// The moderation tables the writer decides from.
#[derive(Clone, Debug)]
pub struct NameState {
    /// The audited catalogue (names only; hides and community names come
    /// from `suggestions`).
    pub catalog: Arc<Catalog>,
    pub suggestions: BTreeMap<u64, Suggestion>,
    pub flags: BTreeMap<u64, FlagRow>,
    pub votes: BTreeMap<(String, String), VoteRow>,
    /// key -> line (comma-separated UCI).
    pub routes: BTreeMap<String, String>,
    /// The descriptions of openings (`descriptions.rs`).
    pub descriptions: BTreeMap<u64, crate::descriptions::Description>,
    /// `name_votes.min_votes()` (`ATOMICDB_NAME_REVIEW_MIN_VOTES`).
    pub min_votes: i64,
}

impl Default for NameState {
    fn default() -> Self {
        NameState {
            catalog: Arc::new(Catalog::default()),
            suggestions: BTreeMap::new(),
            flags: BTreeMap::new(),
            votes: BTreeMap::new(),
            routes: BTreeMap::new(),
            descriptions: BTreeMap::new(),
            min_votes: DEFAULT_MIN_VOTES,
        }
    }
}

/// The catalogue is configuration, not state: two states are equal when
/// their rows are.
impl PartialEq for NameState {
    fn eq(&self, o: &Self) -> bool {
        self.suggestions == o.suggestions
            && self.flags == o.flags
            && self.votes == o.votes
            && self.routes == o.routes
            && self.descriptions == o.descriptions
            && self.min_votes == o.min_votes
    }
}
impl Eq for NameState {}

/// What one decision did: the answer and the facts to log, in order.
#[derive(Debug, Default)]
pub struct Decision {
    pub status: &'static str,
    pub data: Option<Value>,
    pub facts: Vec<Fact>,
}

fn approved_order(s: &Suggestion) -> (bool, Ms, u64) {
    (s.resolved_at.is_none(), s.resolved_at.unwrap_or(0), s.id)
}

impl NameState {
    // ------------------------------------------------------------ names

    /// `community_names._load`: `(names, hidden)`, latest approval wins
    /// (`resolved_at`, then id; Postgres puts NULLs last).
    pub fn approved_maps(&self) -> (HashMap<String, Entry>, HashMap<String, Hidden>) {
        let mut rows: Vec<&Suggestion> = self.suggestions.values().filter(|s| s.status == "APPROVED").collect();
        rows.sort_by_key(|s| approved_order(s));
        let (mut names, mut hidden) = (HashMap::new(), HashMap::new());
        for s in rows {
            if s.kind == "HIDE" {
                names.remove(&s.key);
                hidden.insert(s.key.clone(), (s.previous_name.clone(), s.resolved_by.clone(), s.resolved_at));
                continue;
            }
            hidden.remove(&s.key);
            if s.kind == "DEL" {
                names.remove(&s.key);
                continue;
            }
            names
                .insert(s.key.clone(), Entry { name: s.proposed_name.clone(), kind: s.kind.clone(), suggested_by: s.suggested_by.clone() });
        }
        (names, hidden)
    }

    /// `community_names.is_hidden`: the latest approval (by `resolved_at`
    /// descending, NULLs last, then `-id`) is a HIDE.
    pub fn is_hidden(&self, key: &str) -> bool {
        self.latest_approved(key).first().is_some_and(|s| s.kind == "HIDE")
    }

    /// The approved rows of a position, newest first (`resolved_at` desc
    /// NULLs last, `-id`).
    fn latest_approved(&self, key: &str) -> Vec<&Suggestion> {
        let mut rows: Vec<&Suggestion> = self.suggestions.values().filter(|s| s.key == key && s.status == "APPROVED").collect();
        rows.sort_by(|a, b| {
            let ka = (a.resolved_at.is_none(), std::cmp::Reverse(a.resolved_at.unwrap_or(0)), std::cmp::Reverse(a.id));
            let kb = (b.resolved_at.is_none(), std::cmp::Reverse(b.resolved_at.unwrap_or(0)), std::cmp::Reverse(b.id));
            ka.cmp(&kb)
        });
        rows
    }

    /// `community_names.catalog_name` (ignoring hides).
    pub fn catalog_name(&self, key: &str) -> Option<&str> {
        self.catalog.catalog_name(key)
    }

    /// `community_names.in_force(key, names)`.
    fn in_force<'a>(&self, names: &'a HashMap<String, Entry>, key: &str) -> Option<&'a Entry> {
        let e = names.get(key)?;
        let official = self.catalog_name(key);
        if e.kind != "EDIT" && official.is_some() {
            return None;
        }
        if Some(e.name.as_str()) == official {
            return None;
        }
        Some(e)
    }

    /// `name_votes.current_name` (= `views._named_right_here` with its
    /// entry): the name the position itself shows and the community entry
    /// in force, `(None, None)` without a name of its own.
    pub fn current_name(&self, key: &str) -> (Option<String>, Option<Entry>) {
        let (names, hidden) = self.approved_maps();
        if let Some(e) = self.in_force(&names, key) {
            return (Some(e.name.clone()), Some(e.clone()));
        }
        if hidden.contains_key(key) {
            return (None, None);
        }
        (self.catalog_name(key).map(str::to_string), None)
    }

    fn next_suggestion(&self) -> u64 {
        self.suggestions.keys().next_back().map_or(1, |m| m + 1)
    }

    fn next_flag(&self) -> u64 {
        self.flags.keys().next_back().map_or(1, |m| m + 1)
    }

    // ------------------------------------------------------------ changes

    /// The state change of a logged op (decisions and replay alike).
    pub fn change(&mut self, at: Ms, op: &MetaOp) {
        match op {
            MetaOp::NameSuggest { id, key, proposed_name, kind, previous_name, comment, suggested_by, ip, line } => {
                let id = id.unwrap_or_else(|| self.next_suggestion());
                self.suggestions.insert(
                    id,
                    Suggestion {
                        id,
                        key: key.clone(),
                        proposed_name: proposed_name.clone(),
                        kind: kind.clone(),
                        previous_name: previous_name.clone(),
                        comment: comment.clone(),
                        suggested_by: suggested_by.clone(),
                        ip: ip.clone(),
                        created: at,
                        status: "PENDING".into(),
                        resolved_by: String::new(),
                        resolved_at: None,
                        line: line.clone(),
                    },
                );
            }
            MetaOp::NameSuggestEdit { id, proposed_name, kind, previous_name, comment, line } => {
                if let Some(s) = self.suggestions.get_mut(id) {
                    s.proposed_name = proposed_name.clone();
                    s.kind = kind.clone();
                    s.previous_name = previous_name.clone();
                    s.comment = comment.clone();
                    s.line = line.clone();
                }
            }
            MetaOp::NameResolve { id, status, resolved_by, kind } => {
                if let Some(s) = self.suggestions.get_mut(id) {
                    s.status = status.clone();
                    s.resolved_by = resolved_by.clone();
                    s.resolved_at = Some(at);
                    if let Some(k) = kind {
                        s.kind = k.clone();
                    }
                }
            }
            MetaOp::NameFlag { id, key, name, .. } => {
                if !self.flags.values().any(|f| f.key == *key && f.name == *name) {
                    let id = id.unwrap_or_else(|| self.next_flag());
                    self.flags
                        .insert(id, FlagRow { id, key: key.clone(), name: name.clone(), resolution: String::new(), resolved_at: None });
                }
            }
            MetaOp::NameFlagUpdate { id, resolution: Some(r), .. } => {
                if let Some(f) = self.flags.get_mut(id) {
                    f.resolution = r.clone();
                    f.resolved_at = Some(at);
                }
            }
            MetaOp::NameVote { key, voter, name, value, ip, minted } => {
                let row = self.votes.entry((key.clone(), voter.clone())).or_insert(VoteRow {
                    name: String::new(),
                    value: 0,
                    ip: ip.clone(),
                    minted: *minted,
                    created: at,
                });
                row.name = name.clone();
                row.value = *value as i64;
                row.ip = ip.clone();
                row.minted = *minted;
            }
            MetaOp::NameUnvote { key, voter } => {
                self.votes.remove(&(key.clone(), voter.clone()));
            }
            MetaOp::RouteSet { key, line, .. } => {
                self.routes.insert(key.clone(), line.clone());
            }
            MetaOp::RouteClear { key } => {
                self.routes.remove(key);
            }
            MetaOp::DescriptionSuggest { .. } | MetaOp::DescriptionResolve { .. } => self.change_description(at, op),
            _ => {}
        }
    }

    /// Apply `op` and queue its fact.
    pub(crate) fn log(&mut self, d: &mut Decision, at: Ms, op: MetaOp) {
        self.change(at, &op);
        d.facts.push(Meta::new(at, op).to_fact());
    }

    // ------------------------------------------------------------ suggest/

    /// `views.suggest_opening_name` on an existing position: `ok`,
    /// `hide-ok`, `updated`, `duplicate`, `rate-limited`, `invalid`,
    /// `unchanged`, `hide-why`, `hide-unnamed`, `line-invalid`.
    #[allow(clippy::too_many_arguments)]
    pub fn suggest(&mut self, now: Ms, key: &str, name: &str, comment: &str, line: &str, account: &str, ip: &str) -> Decision {
        let mut d = Decision::default();
        let name = collapse(name);
        let comment = collapse(comment);
        if comment.chars().count() > COMMENT_MAX_CHARS {
            d.status = "invalid";
            return d;
        }
        let current = self.current_name(key).0;
        let (kind, ok) = if name.is_empty() {
            if current.is_none() {
                d.status = "hide-unnamed";
                return d;
            }
            if comment.is_empty() {
                d.status = "hide-why";
                return d;
            }
            ("HIDE", "hide-ok")
        } else {
            if !valid_name(&name) {
                d.status = "invalid";
                return d;
            }
            if current.as_deref() == Some(name.as_str()) {
                d.status = "unchanged";
                return d;
            }
            (if current.is_none() { "NEW" } else { "EDIT" }, "ok")
        };
        let mut line_text = String::new();
        if kind != "HIDE" {
            match av2_view::routes::parse(line) {
                Ok(ucis) if ucis.is_empty() => {}
                Ok(ucis) => {
                    if av2_view::routes::validate(&ucis, Some(key)).is_err() {
                        d.status = "line-invalid";
                        return d;
                    }
                    line_text = ucis.join(",");
                }
                Err(_) => {
                    d.status = "line-invalid";
                    return d;
                }
            }
        }
        let previous = current.unwrap_or_default();
        // The author's own PENDING row here is edited instead (newest first).
        let own = self
            .suggestions
            .values()
            .filter(|s| s.key == key && s.status == "PENDING")
            .filter(|s| if !account.is_empty() { s.suggested_by == account } else { s.ip == ip && s.suggested_by.is_empty() })
            .max_by_key(|s| (s.created, s.id))
            .map(|s| s.id);
        if let Some(id) = own {
            let op =
                MetaOp::NameSuggestEdit { id, proposed_name: name, kind: kind.into(), previous_name: previous, comment, line: line_text };
            self.log(&mut d, now, op);
            d.status = "updated";
            return d;
        }
        if self.suggestions.values().any(|s| s.ip == ip && s.key == key && s.status == "PENDING") {
            d.status = "duplicate";
            return d;
        }
        if self.suggestions.values().filter(|s| s.ip == ip && s.created >= now - DAY).count() >= SUGGESTIONS_PER_IP_DAY {
            d.status = "rate-limited";
            return d;
        }
        let op = MetaOp::NameSuggest {
            id: Some(self.next_suggestion()),
            key: key.into(),
            proposed_name: name,
            kind: kind.into(),
            previous_name: previous,
            comment,
            suggested_by: account.into(),
            ip: ip.into(),
            line: line_text,
        };
        self.log(&mut d, now, op);
        d.status = ok;
        d
    }

    // ------------------------------------------------------------ approval

    /// `name_votes.resolve_suggestion`: THE approval path.  Returns the
    /// state written (`APPROVED` or `REJECTED`).
    fn resolve(&mut self, d: &mut Decision, now: Ms, id: u64, decision: &str, username: &str) -> &'static str {
        let Some(row) = self.suggestions.get(&id).cloned() else { return "REJECTED" };
        let mut status: &'static str = if decision == "APPROVED" { "APPROVED" } else { "REJECTED" };
        let mut kind = None;
        if status == "APPROVED" && row.kind == "NEW" && self.catalog_name(&row.key).is_some() {
            if self.is_hidden(&row.key) {
                kind = Some("EDIT".to_string());
            } else {
                status = "REJECTED";
            }
        }
        let new_kind = kind.clone().unwrap_or(row.kind.clone());
        self.log(d, now, MetaOp::NameResolve { id, status: status.into(), resolved_by: cut(username, 64), kind });
        if status == "APPROVED" && !row.line.is_empty() && (new_kind == "NEW" || new_kind == "EDIT") {
            // `_declare_line`: a line that no longer replays leaves the name without it.
            let ucis: Vec<String> = row.line.split(',').map(str::to_string).collect();
            self.set_route(d, now, &row.key, &ucis, username);
        }
        status
    }

    /// `opening_routes.set_route` (without the clicks, see the module
    /// docs): `set`, `cleared`, `unchanged`, or `None` when the line does
    /// not replay to `key`.
    fn set_route(&mut self, d: &mut Decision, now: Ms, key: &str, ucis: &[String], by: &str) -> Option<&'static str> {
        if ucis.is_empty() {
            if self.routes.contains_key(key) {
                self.log(d, now, MetaOp::RouteClear { key: key.into() });
                return Some("cleared");
            }
            return Some("unchanged");
        }
        av2_view::routes::validate(ucis, Some(key)).ok()?;
        let line = ucis.join(",");
        if self.routes.get(key) == Some(&line) {
            return Some("unchanged");
        }
        let line_san = cut(&san_text(ucis), 1024);
        self.log(d, now, MetaOp::RouteSet { key: key.into(), line, line_san, set_by: cut(by, 64) });
        Some("set")
    }

    /// `views.suggestions` POST: approve or reject a PENDING row.  v1
    /// redirects whatever happened; the answer here is the state written,
    /// or `ignored`.
    pub fn moderate(&mut self, now: Ms, approver: &str, suggestion: Option<u64>, action: &str) -> Decision {
        let mut d = Decision { status: "ignored", ..Decision::default() };
        let decision = match action {
            "approve" => "APPROVED",
            "reject" => "REJECTED",
            _ => return d,
        };
        let Some(id) = suggestion else { return d };
        if self.suggestions.get(&id).is_none_or(|s| s.status != "PENDING") {
            return d;
        }
        d.status = self.resolve(&mut d, now, id, decision, approver);
        d
    }

    /// A new suggestion approved at once (the review actions' path).
    #[allow(clippy::too_many_arguments)]
    fn approve_new(
        &mut self,
        d: &mut Decision,
        now: Ms,
        key: &str,
        kind: &str,
        proposed: &str,
        previous: &str,
        suggested_by: &str,
        ip: &str,
        comment: &str,
        approver: &str,
    ) {
        let id = self.next_suggestion();
        let op = MetaOp::NameSuggest {
            id: Some(id),
            key: key.into(),
            proposed_name: proposed.into(),
            kind: kind.into(),
            previous_name: previous.into(),
            comment: comment.into(),
            suggested_by: suggested_by.into(),
            ip: if ip.is_empty() { "0.0.0.0".into() } else { ip.into() },
            line: String::new(),
        };
        self.log(d, now, op);
        self.resolve(d, now, id, "APPROVED", approver);
    }

    fn close_flag(&mut self, d: &mut Decision, now: Ms, id: u64, resolution: &str, approver: &str) {
        let op = MetaOp::NameFlagUpdate {
            id,
            discord_message_id: None,
            discord_thread_id: None,
            posted: false,
            post_attempts: None,
            post_error: None,
            up: None,
            down: None,
            resolution: Some(resolution.into()),
            resolved_by: Some(cut(approver, 64)),
        };
        self.log(d, now, op);
    }

    // ------------------------------------------------------------ flags/

    /// `name_votes.apply_flag` (+ `flag_action`): `kept`, `restored`,
    /// `removed`, `renamed`, `hidden`, `invalid`, `moved`, `done`.
    #[allow(clippy::too_many_arguments)]
    pub fn review_flag(
        &mut self,
        now: Ms,
        approver: &str,
        ip: &str,
        flag: Option<u64>,
        action: &str,
        new_name: &str,
        exists: &dyn Fn(&str) -> bool,
    ) -> Decision {
        let mut d = Decision { status: "invalid", ..Decision::default() };
        let resolution = match action {
            "keep" => "KEEP",
            "restore" => "RESTORE",
            "remove" => "REMOVE",
            "rename" => "RENAME",
            "hide" => "HIDE",
            _ => return d,
        };
        let new_name = collapse(new_name);
        let Some(flag_id) = flag else { return d };
        let Some(row) = self.flags.get(&flag_id).cloned() else { return d };
        if row.resolved_at.is_some() {
            d.status = "done";
            return d;
        }
        let key = row.key.clone();
        let (name, entry) = self.current_name(&key);
        if name.as_deref() != Some(row.name.as_str()) {
            d.status = "moved";
            return d;
        }
        let name = name.unwrap_or_default();
        let catalogue = self.catalog_name(&key).unwrap_or("").to_string();
        let change: Option<(&str, String, String)> = match action {
            "restore" => {
                if entry.is_none() || catalogue.is_empty() || catalogue == name {
                    return d;
                }
                Some(("EDIT", cut(&catalogue, NAME_MAX_CHARS), String::new()))
            }
            "remove" => {
                if entry.is_none() {
                    return d;
                }
                Some(("DEL", String::new(), String::new()))
            }
            "hide" => Some(("HIDE", String::new(), String::new())),
            "rename" => {
                if !valid_name(&new_name) || new_name == name {
                    return d;
                }
                Some(("EDIT", new_name.clone(), cut(approver, 64)))
            }
            _ => None,
        };
        if let Some((kind, proposed, by)) = change {
            if !exists(&key) {
                return d;
            }
            self.approve_new(&mut d, now, &key, kind, &proposed, &name, &by, ip, REVIEW_COMMENT, approver);
        }
        self.close_flag(&mut d, now, flag_id, resolution, approver);
        d.status = match action {
            "keep" => "kept",
            "restore" => "restored",
            "remove" => "removed",
            "rename" => "renamed",
            _ => "hidden",
        };
        d
    }

    // ------------------------------------------------------------ hide/

    /// `name_vote_views.hide_action`: `hidden`, `shown`, `unnamed`,
    /// `not-hidden`, `invalid`.
    #[allow(clippy::too_many_arguments)]
    pub fn hide_action(
        &mut self,
        now: Ms,
        approver: &str,
        ip: &str,
        position: &str,
        comment: &str,
        action: &str,
        exists: &dyn Fn(&str) -> bool,
    ) -> Decision {
        let mut d = Decision { status: "invalid", ..Decision::default() };
        let key = position_key_in(position);
        let comment = cut(&collapse(comment), COMMENT_MAX_CHARS);
        if key.is_empty() || !exists(&key) {
            return d;
        }
        if action == "hide" {
            let Some(name) = self.current_name(&key).0 else {
                d.status = "unnamed";
                return d;
            };
            let comment = if comment.is_empty() { HIDE_COMMENT.to_string() } else { comment };
            self.approve_new(&mut d, now, &key, "HIDE", "", &cut(&name, NAME_MAX_CHARS), "", ip, &cut(&comment, 280), approver);
            // `_close_flags`: every open flag of the position.
            let open: Vec<u64> = self.flags.values().filter(|f| f.key == key && f.resolved_at.is_none()).map(|f| f.id).collect();
            for id in open {
                self.close_flag(&mut d, now, id, "HIDE", approver);
            }
            d.status = "hidden";
        } else if action == "show" {
            if !self.is_hidden(&key) {
                d.status = "not-hidden";
                return d;
            }
            let approved = self.latest_approved(&key);
            let previous = approved.iter().find(|s| s.kind == "HIDE").map(|s| s.previous_name.clone()).unwrap_or_default();
            let catalogue = self.catalog_name(&key).unwrap_or("").to_string();
            let (kind, proposed, by) = if previous.is_empty() || previous == catalogue {
                ("DEL", String::new(), String::new())
            } else {
                let origin = approved.iter().find(|s| s.kind != "HIDE" && s.proposed_name == previous).map(|s| s.suggested_by.clone());
                ("EDIT", previous.clone(), origin.unwrap_or_default())
            };
            self.approve_new(&mut d, now, &key, kind, &proposed, "", &by, ip, SHOW_COMMENT, approver);
            d.status = "shown";
        }
        d
    }

    // ------------------------------------------------------------ line/

    /// `name_votes.declare_line` (+ `line_action`): `set`, `cleared`,
    /// `unchanged`, `invalid`, `elsewhere`, `unnamed`, `missing`.
    pub fn declare_line(&mut self, now: Ms, approver: &str, position: &str, raw_line: &str, clear: bool) -> Decision {
        let mut d = Decision::default();
        let key = position_key_in(position);
        if clear {
            if key.is_empty() {
                d.status = "missing";
                return d;
            }
            d.status = match self.set_route(&mut d, now, &key, &[], approver) {
                Some("cleared") => "cleared",
                _ => "missing",
            };
            return d;
        }
        let ucis = match av2_view::routes::parse(raw_line) {
            Ok(u) if !u.is_empty() => u,
            _ => {
                d.status = "invalid";
                return d;
            }
        };
        let Ok((_fens, keys)) = av2_view::routes::validate(&ucis, None) else {
            d.status = "invalid";
            return d;
        };
        let last = keys.last().cloned().unwrap_or_default();
        if !key.is_empty() && last != key {
            d.status = "elsewhere";
            return d;
        }
        if self.current_name(&last).0.is_none() {
            d.status = "unnamed";
            return d;
        }
        d.status = self.set_route(&mut d, now, &last, &ucis, approver).unwrap_or("invalid");
        d
    }

    // ------------------------------------------------------------ names/vote/

    fn tally(&self, key: &str, name: &str) -> (i64, i64) {
        let (mut up, mut down) = (0, 0);
        for ((k, _), v) in self.votes.range((key.to_string(), String::new())..) {
            if k != key {
                break;
            }
            if v.name == name {
                if v.value > 0 {
                    up += 1;
                } else {
                    down += 1;
                }
            }
        }
        (up, down)
    }

    /// `name_votes.under_review`.
    pub fn under_review(&self, up: i64, down: i64) -> bool {
        let total = up + down;
        total >= self.min_votes.max(1) && down * 4 >= total * 3
    }

    fn capped(&self, now: Ms, key: &str, ip: &str, minted: bool) -> bool {
        if ip.is_empty() {
            return false;
        }
        let per_position =
            self.votes.iter().filter(|((k, voter), v)| k == key && voter.starts_with(TOKEN_PREFIX) && v.ip.as_deref() == Some(ip)).count();
        if per_position >= ANON_VOTES_PER_IP_POSITION {
            return true;
        }
        minted
            && self.votes.values().filter(|v| v.ip.as_deref() == Some(ip) && v.minted && v.created >= now - DAY).count()
                >= MINTED_VOTES_PER_IP_DAY
    }

    /// `name_votes.cast`: `{status, up, down, mine, under_review}` with
    /// `status` one of `voted`, `withdrawn`, `unnamed`, `invalid`,
    /// `rate-limited`.  `choice` is `up`, `down` or `none`.
    #[allow(clippy::too_many_arguments)]
    pub fn cast(
        &mut self,
        now: Ms,
        key: &str,
        choice: &str,
        voter: &str,
        ip: &str,
        minted: bool,
        merge_voter: Option<&str>,
        toggle: bool,
    ) -> Decision {
        let mut d = Decision::default();
        let key = cut(key, 64);
        let (name, entry) = self.current_name(&key);
        let Some(name) = name else {
            d.status = "unnamed";
            d.data = Some(json!({"status": "unnamed", "up": 0, "down": 0, "mine": null, "under_review": false}));
            return d;
        };
        let value_of = |c: &str| match c {
            "up" => Some(1),
            "down" => Some(-1),
            _ => None,
        };
        let mut choice = choice.to_string();
        if choice != "none" && value_of(&choice).is_none() {
            let (up, down) = self.tally(&key, &name);
            d.status = "invalid";
            d.data = Some(json!({"status": "invalid", "up": up, "down": down, "mine": null, "under_review": false}));
            return d;
        }
        let mut status = if choice == "none" { "withdrawn" } else { "voted" };
        let anonymous = voter.starts_with(TOKEN_PREFIX);
        let row = self.votes.get(&(key.clone(), voter.to_string())).cloned();
        if let Some(m) = merge_voter
            && m != voter
            && self.votes.contains_key(&(key.clone(), m.to_string()))
        {
            self.log(&mut d, now, MetaOp::NameUnvote { key: key.clone(), voter: m.to_string() });
        }
        if toggle
            && let Some(r) = &row
            && let Some(v) = value_of(&choice)
            && r.name == name
            && r.value == v
        {
            choice = "none".into();
            status = "withdrawn";
        }
        let ip_opt = (!ip.is_empty()).then(|| ip.to_string());
        if choice == "none" {
            if row.is_some() {
                self.log(&mut d, now, MetaOp::NameUnvote { key: key.clone(), voter: voter.to_string() });
            }
        } else if let Some(r) = &row {
            let op = MetaOp::NameVote {
                key: key.clone(),
                voter: voter.into(),
                name: name.clone(),
                value: value_of(&choice).unwrap() as i32,
                ip: r.ip.clone(),
                minted: r.minted,
            };
            self.log(&mut d, now, op);
        } else if anonymous && self.capped(now, &key, ip, minted) {
            status = "rate-limited";
        } else {
            let op = MetaOp::NameVote {
                key: key.clone(),
                voter: voter.into(),
                name: name.clone(),
                value: value_of(&choice).unwrap() as i32,
                ip: ip_opt,
                minted,
            };
            self.log(&mut d, now, op);
        }
        let (up, down) = self.tally(&key, &name);
        let mut flagged = self.under_review(up, down);
        if flagged {
            // `flag`: born the first time only (unique key and name).
            if !self.flags.values().any(|f| f.key == key && f.name == name) {
                let named_by = entry
                    .as_ref()
                    .map(|e| if e.suggested_by.trim().is_empty() { "anonymous".to_string() } else { e.suggested_by.trim().to_string() });
                let op = MetaOp::NameFlag {
                    id: Some(self.next_flag()),
                    key: key.clone(),
                    name: name.clone(),
                    catalogue_name: self.catalog_name(&key).unwrap_or("").to_string(),
                    named_by: named_by.unwrap_or_default(),
                    community: entry.is_some(),
                    up,
                    down,
                };
                self.log(&mut d, now, op);
            }
        } else {
            flagged = self.flags.values().any(|f| f.key == key && f.name == name && f.resolved_at.is_none());
        }
        let mine = match status {
            "voted" => Value::from(choice.clone()),
            "rate-limited" => row.map(|r| Value::from(if r.value > 0 { "up" } else { "down" })).unwrap_or(Value::Null),
            _ => Value::Null,
        };
        d.status = status;
        d.data = Some(json!({"status": status, "up": up, "down": down, "mine": mine, "under_review": flagged}));
        d
    }
}

/// `views._campaign_name_for(pos, line_san)` over the names in use.  v1's
/// last resort is a random suffix; here it is derived from `now` so that a
/// replay names the campaign the same way.
pub fn campaign_name_for(key: &str, line_san: &str, taken: &dyn Fn(&str) -> bool, now: Ms) -> String {
    let base = cut(line_san.trim(), 56).trim().to_string();
    let base = if base.is_empty() { format!("line-{}", cut(key, 12)) } else { base };
    let mut name = base.clone();
    for suffix in 2..12 {
        if !taken(&name) {
            return name;
        }
        name = cut(&format!("{base} #{suffix}"), 64);
    }
    cut(&format!("line-{}-{:08x}", cut(key, 16), now as u32), 64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `test_name_votes.test_the_minimum_is_a_setting`: the setting as
    /// `int()` reads it, 4 without it, never below 1.
    #[test]
    fn the_minimum_is_a_setting() {
        assert_eq!(min_votes_setting(None), 4);
        assert_eq!(min_votes_setting(Some(" 2 ")), 2);
        assert_eq!(min_votes_setting(Some("+99")), 99);
        assert_eq!(min_votes_setting(Some("two")), 4);
        assert_eq!(min_votes_setting(Some("0")), 1);
        assert_eq!(min_votes_setting(Some("-3")), 1);
    }

    #[test]
    fn helpers_read_like_v1() {
        assert_eq!(collapse("  King's   Pawn \n Opening "), "King's Pawn Opening");
        assert!(valid_name("King's Pawn (Atomic) 1.e4"));
        assert!(valid_name("Évora Attack"));
        assert!(!valid_name("a"));
        assert!(!valid_name(" leading space"));
        assert!(!valid_name("<script>"));
        assert!(!valid_name(&"x".repeat(81)));
        let k = "ab".repeat(32);
        assert_eq!(position_key_in(&format!("https://x/atomicdb/explore/{}/?play=e2e4", k.to_uppercase())), k);
        assert_eq!(position_key_in(&format!("{k}0")), "");
        assert_eq!(position_key_in("nothing"), "");
        assert_eq!(san_text(&["g1f3".into(), "f7f6".into()]), "1. Nf3 f6");
        assert_eq!(san_text(&["e2e5".into()]), "");
        let taken = |n: &str| n == "1. Nf3" || n == "1. Nf3 #2";
        assert_eq!(campaign_name_for("k", "1. Nf3", &taken, 0), "1. Nf3 #3");
        assert_eq!(campaign_name_for(&"c".repeat(64), " ", &|_| false, 0), format!("line-{}", "c".repeat(12)));
    }
}
