//! The writer door for the people side (`PipelineInput::People`): every
//! relational change a page or a tool makes besides the graph and the queue
//! (`docs/projection.md` sections 1 and 2).  Each accepted input logs one
//! `Fact::Meta` (kind 13) in the batch's frame, and the projection reflects
//! it in `meta.sqlite`.
//!
//! Two kinds of tables:
//!
//! - **Writer-owned** (the writer decides, others read): campaigns (their
//!   ids, states and voters; the selector's `CAMPAIGN_BONUS` reads the vote
//!   counts), the trust state (the trusted accounts and the gate, REV-2.1;
//!   the TB-trusted list and the staff flags, TB-2.2 / SOL-2.6: one source,
//!   read by the landing's preparers and the solver submissions through
//!   [`PeopleState::trust_set`]), the watched keys (the extremes).  [`PeopleState`] holds them, shared as [`SharedPeople`]; the
//!   door validates against it (v1's unique constraints and lookups) and
//!   logs only what changed something.
//! - **Logged as given**: notices seen, notification settings, name
//!   suggestions and their resolution, routes, name votes, review flags,
//!   claims, the hourly snapshots and the extremes (measured outside the
//!   writer: a snapshot scans the graph, the writer must not).  The HTTP
//!   layer has validated them (v1's views); the door logs them.
//!
//! Recovery: [`PeopleState::load`] seeds the state from the projection once
//! it has caught up with the log (imported rows included), and
//! [`PeopleState::replay`] applies the `Meta` facts of any later frame.
//!
//! Like the queue, a batch the rules reject is not rolled back here; the
//! writer restarts and rebuilds.

use av2_facts::Fact;
use av2_facts::meta::{Meta, MetaOp};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

pub type Ms = av2_queue::Ms;

/// `Campaign.CState`.
pub const CAMPAIGN_STATES: [&str; 4] = ["PROPOSED", "ACTIVE", "PAUSED", "DONE"];
/// `Campaign.OPEN_STATES`: proposing an open campaign's root again returns it.
pub const OPEN_STATES: [&str; 3] = ["PROPOSED", "ACTIVE", "PAUSED"];

/// One input of the people door.  The v1 doors (`moderation.rs`) take the
/// raw form fields and answer v1's strings.
#[derive(Clone, Debug, PartialEq)]
pub enum PeopleInput {
    /// A meta op: validated against [`PeopleState`] when it touches a
    /// writer-owned table, logged as given otherwise.
    Meta { now: Ms, op: MetaOp },
    /// `views.campaign_propose` (`campaign/propose/`): `ok` (`data.id`),
    /// `exists`, `rate-limited`, `unknown-position`, `name-taken`.
    /// `proposed_by` is `_campaign_credit` (the account, or the anonymous
    /// visitor's typed name), `token`/`minted` `_voter_token`, `line_san`
    /// the root's lineage label (`_campaign_line_san`, read by the caller).
    ProposeCampaign { now: Ms, key: String, title: String, line_san: String, proposed_by: String, token: String, minted: bool, ip: String },
    /// `views.campaign_vote`: `voted` / `already` (`data.votes`),
    /// `unknown-campaign`.
    VoteCampaign { now: Ms, campaign: u64, token: String, name: String },
    /// `views.campaign_state` (`activate`, `pause`, `done`): `activated`
    /// (`data.tagged`, `data.visited`), `paused`, `done`, `forbidden`
    /// (`staff` is the session's `is_staff`), `unknown-campaign`,
    /// `bad-action`.
    CampaignAction { now: Ms, campaign: u64, action: String, staff: bool },
    /// `community_campaign.rotate` (Q-11.3, v1's 10-minute timer): the
    /// most-voted open campaign on an unsolved root becomes ACTIVE, the
    /// others PAUSED (`campaign_rotation.rs`): `ok` (`data` is v1's
    /// summary), `unchanged`.
    RotateCampaigns { now: Ms },
    /// `views.suggest_opening_name` (`suggest/<key>/`): the `suggested=`
    /// outcome (`moderation::suggestion_message`); `missing` when the
    /// position is not in the tree (v1's 404).
    Suggest { now: Ms, key: String, name: String, comment: String, line: String, account: String, ip: String },
    /// `views.suggestions` POST: `approve` / `reject` a PENDING suggestion.
    Moderate { now: Ms, approver: String, suggestion: Option<u64>, action: String },
    /// `describe/<key>/`: a description of the opening (`descriptions.rs`),
    /// the `described=` outcome; `missing` when the position is not in the
    /// tree.
    Describe { now: Ms, key: String, text: String, link: String, account: String, ip: String },
    /// `suggestions/description/`: `approve`, `reject` or `remove` one.
    ModerateDescription { now: Ms, approver: String, id: Option<u64>, action: String },
    /// `suggestions/flags/`: the `review=` outcome.
    ReviewFlag { now: Ms, approver: String, ip: String, flag: Option<u64>, action: String, name: String },
    /// `suggestions/hide/` (`hide`, `show`): the `hide=` outcome.
    HideName { now: Ms, approver: String, ip: String, position: String, comment: String, action: String },
    /// `suggestions/line/` (`clear` = `action == 'clear'`): the `line=`
    /// outcome.
    DeclareLine { now: Ms, approver: String, position: String, line: String, clear: bool },
    /// `names/vote/<key>/`: `data` is v1's JSON answer.  `voter` is
    /// `name_votes.voter_for`, `merge_voter` the signed-in visitor's cookie
    /// identity, `toggle` the page's buttons.
    NameVote { now: Ms, key: String, choice: String, voter: String, ip: String, minted: bool, merge_voter: Option<String>, toggle: bool },
    /// The Alice Atomic game API (`alice.rs`): `data` is the serialized
    /// `av2_alice::Answer` (`alice::answer_of`).
    Alice(Box<av2_alice::Request>),
    /// `then` (a `DeclareLine` or a `Moderate` approval) with the positions
    /// of the line it will declare made first, in the same writer step: v1
    /// `opening_routes.set_route` clicks every ply in the transaction that
    /// writes the route.  The writer clicks only when `then` will declare
    /// exactly `line.ucis` (`line_to_declare`, read inside the step).
    WithLine { line: Box<PreparedLine>, then: Box<PeopleInput> },
}

/// A declared line's walk prepared off the writer (`set_route`: the start
/// position, then `_materialise_child` for every ply).
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedLine {
    pub ucis: Vec<String>,
    pub start: av2_expand::NewPosition,
    pub start_moves: av2_landing::link::Moves,
    pub plies: Vec<PreparedPly>,
}

/// One ply of a [`PreparedLine`]: the `Door::Click` from the previous
/// position (`parent_moves`: `complete_parent=True`, the default).
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedPly {
    pub mv: av2_model::Move,
    pub child: av2_expand::NewPosition,
    pub child_moves: av2_landing::link::Moves,
    pub parent_moves: av2_landing::link::Moves,
}

impl PreparedLine {
    /// The movegen of every position along `ucis` (a line already replayed).
    pub fn prepare(ucis: &[String]) -> Result<PreparedLine, String> {
        let unreadable = |what: &str| format!("line: {what} could not be prepared");
        let prepare = |fen: &str| av2_landing::link::prepare_moves(fen).map_err(|_| unreadable(fen));
        let position = |fen: &str| av2_expand::NewPosition::from_fen(fen).map_err(|_| unreadable(fen));
        let start = position(&av2_chess::start_fen())?;
        let start_moves = prepare(&start.fen)?;
        let (mut fen, mut parent_moves) = (start.fen.clone(), start_moves.clone());
        let mut plies = Vec::with_capacity(ucis.len());
        for uci in ucis {
            let mv = av2_model::Move::parse(uci).map_err(|_| unreadable(uci))?;
            let child = position(&av2_chess::apply_move(&fen, uci).map_err(|_| unreadable(uci))?)?;
            let child_moves = prepare(&child.fen)?;
            fen = child.fen.clone();
            let next_parent = child_moves.clone();
            plies.push(PreparedPly { mv, child, child_moves, parent_moves });
            parent_moves = next_parent;
        }
        Ok(PreparedLine { ucis: ucis.to_vec(), start, start_moves, plies })
    }
}

/// The line `input` will declare when decided against `s`: a `DeclareLine`
/// that sets one (`name_votes.declare_line`: it reads, replays, ends on the
/// position given, and that position has a name), or the approval of a
/// PENDING NEW or EDIT row carrying a line that still reaches its position
/// and is not turned into a rejection (`resolve_suggestion`).
pub fn line_to_declare(s: &PeopleState, input: &PeopleInput) -> Option<Vec<String>> {
    match input {
        PeopleInput::DeclareLine { position, line, clear: false, .. } => {
            let ucis = av2_view::routes::parse(line).ok().filter(|u| !u.is_empty())?;
            let (_fens, keys) = av2_view::routes::validate(&ucis, None).ok()?;
            let last = keys.last()?;
            let key = crate::moderation::position_key_in(position);
            if !key.is_empty() && &key != last {
                return None;
            }
            s.names.current_name(last).0?;
            Some(ucis)
        }
        PeopleInput::Moderate { suggestion, action, .. } if action == "approve" => {
            let row = s.names.suggestions.get(&(*suggestion)?)?;
            if row.status != "PENDING" || row.line.is_empty() || !matches!(row.kind.as_str(), "NEW" | "EDIT") {
                return None;
            }
            if row.kind == "NEW" && s.names.catalog_name(&row.key).is_some() && !s.names.is_hidden(&row.key) {
                return None;
            }
            let ucis: Vec<String> = row.line.split(',').map(str::to_string).collect();
            av2_view::routes::validate(&ucis, Some(&row.key)).ok()?;
            Some(ucis)
        }
        _ => None,
    }
}

impl PeopleInput {
    pub fn now(&self) -> Ms {
        match self {
            PeopleInput::WithLine { then, .. } => then.now(),
            PeopleInput::Meta { now, .. }
            | PeopleInput::ProposeCampaign { now, .. }
            | PeopleInput::VoteCampaign { now, .. }
            | PeopleInput::CampaignAction { now, .. }
            | PeopleInput::RotateCampaigns { now }
            | PeopleInput::Suggest { now, .. }
            | PeopleInput::Moderate { now, .. }
            | PeopleInput::Describe { now, .. }
            | PeopleInput::ModerateDescription { now, .. }
            | PeopleInput::ReviewFlag { now, .. }
            | PeopleInput::HideName { now, .. }
            | PeopleInput::DeclareLine { now, .. }
            | PeopleInput::NameVote { now, .. } => *now,
            PeopleInput::Alice(r) => r.now(),
        }
    }

    /// Shorthand for the commonest page write: a visit to `key` (or the
    /// button, `key = None`) marks the account's notices seen.
    pub fn notices_seen(now: Ms, username: &str, key: Option<&str>) -> PeopleInput {
        PeopleInput::Meta { now, op: MetaOp::NoticesSeen { username: username.to_string(), key: key.map(str::to_string), up_to: None } }
    }
}

/// What the door answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeopleOutput {
    /// For a `Meta` input: `ok` (logged), `exists` (nothing to do: the
    /// campaign is returned in `campaign`), `already-voted`, `not-voted`,
    /// `unknown-campaign`, `bad-state`, `unsupported` (an op this build does
    /// not know).  For the v1 doors: v1's outcome word (see each input).
    pub status: &'static str,
    pub campaign: Option<u64>,
    /// v1's JSON answer where the door has one (campaigns, name votes).
    pub data: Option<serde_json::Value>,
}

impl PeopleOutput {
    fn no(status: &'static str) -> PeopleOutput {
        PeopleOutput { status, campaign: None, data: None }
    }
    /// The input changed something (and was logged).
    pub fn logged(&self) -> bool {
        self.status == "ok"
    }
}

/// A campaign as the writer keeps it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CampaignRow {
    pub name: String,
    pub root: String,
    pub state: String,
    /// Voter tokens (`CampaignVote`, unique per campaign).
    pub voters: BTreeSet<String>,
    /// `proposed_token`, `proposed_ip`, `created`: the proposal caps.
    pub token: String,
    pub ip: String,
    pub created: Ms,
}

/// Is `key` a position of the graph (v1 `Position.objects.filter(key=)`)?
pub fn position_exists(g: &dyn av2_model::GraphRead, key: &str) -> bool {
    position_of(g, key).is_some()
}

pub fn position_of(g: &dyn av2_model::GraphRead, key: &str) -> Option<av2_model::PosId> {
    let k = av2_model::Key::from_hex(key).ok()?;
    g.lookup(&k.fingerprint())
}

/// The writer-owned people tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeopleState {
    pub campaigns: BTreeMap<u64, CampaignRow>,
    pub next_campaign: u64,
    /// `TrustedAccount` usernames.
    pub trusted: BTreeSet<String>,
    /// `ATOMICDB_CLOSURE_TRUST_GATE` (default on).
    pub trust_gate: bool,
    /// `ATOMICDB_TB_TRUSTED` (default `belzedar`).
    pub tb_trusted: BTreeSet<String>,
    /// Accounts with `is_staff`.
    pub staff: BTreeSet<String>,
    /// key -> source.
    pub watched: BTreeMap<String, String>,
    /// The moderation tables (suggestions, flags, name votes, routes) and
    /// the opening catalogue (`moderation.rs`).
    pub names: crate::moderation::NameState,
    /// The Alice Atomic games (`AliceGame`, `alice.rs`).
    pub alice: av2_alice::Games,
}

pub type SharedPeople = Arc<RwLock<PeopleState>>;

impl Default for PeopleState {
    fn default() -> Self {
        let t = av2_closure::trust::TrustSet::default();
        PeopleState {
            campaigns: BTreeMap::new(),
            next_campaign: 0,
            trusted: t.accounts,
            trust_gate: t.gate,
            tb_trusted: t.tb_trusted,
            staff: t.staff,
            watched: BTreeMap::new(),
            names: Default::default(),
            alice: Default::default(),
        }
    }
}

impl PeopleState {
    /// The trust state as the doors read it (REV-2.1 `account_trusted`,
    /// SOL-2.6 `trusted_submitter`).
    pub fn trust_set(&self) -> av2_closure::trust::TrustSet {
        av2_closure::trust::TrustSet {
            gate: self.trust_gate,
            accounts: self.trusted.clone(),
            tb_trusted: self.tb_trusted.clone(),
            staff: self.staff.clone(),
        }
    }

    /// Vote counts per campaign (the selector's `Votes`).
    pub fn votes(&self) -> BTreeMap<u64, u64> {
        self.campaigns.iter().map(|(id, c)| (*id, c.voters.len() as u64)).collect()
    }

    /// The campaigns the selector pushes (`ACTIVE`).
    pub fn active(&self) -> impl Iterator<Item = (u64, &CampaignRow)> {
        self.campaigns.iter().filter(|(_, c)| c.state == "ACTIVE").map(|(id, c)| (*id, c))
    }

    /// Seed from the projection (after it caught up with the log).
    pub fn load(meta: &av2_projection::MetaReader) -> av2_projection::query::Result<PeopleState> {
        let mut s = PeopleState::default();
        for state in CAMPAIGN_STATES {
            for c in meta.campaigns(state)? {
                s.campaigns.insert(c.id, CampaignRow { name: c.name, root: c.root_key, state: c.state, ..CampaignRow::default() });
            }
        }
        for (id, token) in meta.campaign_tokens()? {
            if let Some(c) = s.campaigns.get_mut(&id) {
                c.voters.insert(token);
            }
        }
        for (id, token, ip, created) in meta.campaign_proposals()? {
            if let Some(c) = s.campaigns.get_mut(&id) {
                (c.token, c.ip, c.created) = (token, ip, created);
            }
        }
        s.next_campaign = s.campaigns.keys().next_back().map_or(1, |m| m + 1);
        // The moderation tables.
        use crate::moderation::{FlagRow, Suggestion, VoteRow};
        for (r, ip) in meta.all_suggestions()? {
            let row = Suggestion {
                id: r.id,
                key: r.key,
                proposed_name: r.proposed_name,
                kind: r.kind,
                previous_name: r.previous_name,
                comment: r.comment,
                suggested_by: r.suggested_by,
                ip,
                created: r.created,
                status: r.status,
                resolved_by: r.resolved_by,
                resolved_at: r.resolved_at,
                line: r.line,
            };
            s.names.suggestions.insert(row.id, row);
        }
        for (id, key, name, _cat, _by, _community, _up, _down, _at, resolution, _rby, resolved_at) in meta.all_flags()? {
            s.names.flags.insert(id, FlagRow { id, key, name, resolution, resolved_at });
        }
        for (key, voter, name, value, ip, minted, created, _updated) in meta.all_name_votes()? {
            s.names.votes.insert((key, voter), VoteRow { name, value, ip, minted, created });
        }
        for r in meta.routes()? {
            s.names.routes.insert(r.key, r.line);
        }
        for (r, ip) in meta.all_descriptions()? {
            let row = crate::descriptions::Description {
                id: r.id,
                key: r.key,
                text: r.text,
                link: r.link,
                suggested_by: r.suggested_by,
                ip,
                created: r.created,
                status: r.status,
            };
            s.names.descriptions.insert(row.id, row);
        }
        s.trusted = meta.trusted()?.into_iter().collect();
        for (name, value) in meta.trust_settings()? {
            match name.as_str() {
                "gate" => s.trust_gate = value == "1",
                "tb_trusted" => s.tb_trusted = serde_json::from_str::<Vec<String>>(&value).unwrap_or_default().into_iter().collect(),
                n => {
                    if let Some(u) = n.strip_prefix("staff:") {
                        s.staff.insert(u.to_string());
                    }
                }
            }
        }
        s.watched = meta.watched_keys()?.into_iter().map(|(k, src, _)| (k, src)).collect();
        for row in meta.alice_games()? {
            s.alice.upsert_row(&row);
        }
        Ok(s)
    }

    /// Apply a logged fact (recovery after [`PeopleState::load`]).  Facts
    /// other than `Meta` are ignored.
    pub fn replay(&mut self, f: &Fact) {
        if let Fact::Meta(raw) = f
            && let Ok(m) = Meta::parse(raw)
        {
            self.change(m.at, &m.op);
        }
    }

    /// The state change of an op already validated (or replayed); `at` is
    /// the op's time (the rows it creates are stamped with it).
    pub(crate) fn change(&mut self, at: Ms, op: &MetaOp) {
        self.names.change(at, op);
        match op {
            MetaOp::CampaignPropose { id, name, root, state, proposed_token, proposed_ip, .. } => {
                self.campaigns.insert(
                    *id,
                    CampaignRow {
                        name: name.clone(),
                        root: root.clone(),
                        state: state.clone(),
                        voters: BTreeSet::new(),
                        token: proposed_token.clone(),
                        ip: proposed_ip.clone(),
                        created: at,
                    },
                );
                self.next_campaign = self.next_campaign.max(id + 1);
            }
            MetaOp::CampaignState { id, state } => {
                if let Some(c) = self.campaigns.get_mut(id) {
                    c.state = state.clone();
                }
            }
            MetaOp::CampaignVote { campaign, token, .. } => {
                if let Some(c) = self.campaigns.get_mut(campaign) {
                    c.voters.insert(token.clone());
                }
            }
            MetaOp::CampaignUnvote { campaign, token } => {
                if let Some(c) = self.campaigns.get_mut(campaign) {
                    c.voters.remove(token);
                }
            }
            MetaOp::TrustAdd { username, .. } => {
                self.trusted.insert(username.clone());
            }
            MetaOp::TrustRemove { username } => {
                self.trusted.remove(username);
            }
            MetaOp::TrustGate { enabled } => self.trust_gate = *enabled,
            // `ATOMICDB_TB_TRUSTED`: names stripped, empty ones dropped (v1).
            MetaOp::TbTrusted { usernames } => {
                self.tb_trusted = usernames.iter().map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).collect();
            }
            MetaOp::StaffFlag { username, staff } => {
                if *staff {
                    self.staff.insert(username.clone());
                } else {
                    self.staff.remove(username);
                }
            }
            MetaOp::WatchKey { key, source, .. } => {
                self.watched.entry(key.clone()).or_insert_with(|| source.clone());
            }
            MetaOp::AliceGame { row } => self.alice.upsert_row(row),
            _ => {}
        }
    }

    /// Decide one input that needs no graph (the `Meta` ops); see
    /// [`PeopleState::apply_in`].
    pub fn apply(&mut self, input: &PeopleInput) -> (PeopleOutput, Vec<Fact>) {
        self.apply_in(None, input)
    }

    /// Decide one input: the answer, and the facts to log (nothing when it
    /// changed nothing).  Pure: no clock, no I/O.  `g` is the graph, which
    /// the v1 doors read where v1 read the position table (does the
    /// position exist) and campaign activation writes (it tags the subtree);
    /// without it those doors answer as for a missing position.
    pub fn apply_in(&mut self, g: Option<&mut dyn av2_model::GraphWrite>, input: &PeopleInput) -> (PeopleOutput, Vec<Fact>) {
        // The clicks of a `WithLine` are the pipeline's (`people_step`).
        if let PeopleInput::WithLine { then, .. } = input {
            return self.apply_in(g, then);
        }
        let exists = |key: &str| g.as_deref().is_some_and(|g| position_exists(g, key));
        let words = |d: crate::moderation::Decision| (PeopleOutput { status: d.status, campaign: None, data: d.data }, d.facts);
        match input {
            PeopleInput::Meta { now, op } => self.apply_meta(*now, op),
            PeopleInput::Suggest { now, key, name, comment, line, account, ip } => {
                if !exists(key) {
                    return (PeopleOutput::no("missing"), Vec::new());
                }
                words(self.names.suggest(*now, key, name, comment, line, account, ip))
            }
            PeopleInput::Moderate { now, approver, suggestion, action } => words(self.names.moderate(*now, approver, *suggestion, action)),
            PeopleInput::Describe { now, key, text, link, account, ip } => {
                if !exists(key) {
                    return (PeopleOutput::no("missing"), Vec::new());
                }
                words(self.names.describe(*now, key, text, link, account, ip))
            }
            PeopleInput::ModerateDescription { now, approver, id, action } => {
                words(self.names.moderate_description(*now, approver, *id, action))
            }
            PeopleInput::ReviewFlag { now, approver, ip, flag, action, name } => {
                words(self.names.review_flag(*now, approver, ip, *flag, action, name, &exists))
            }
            PeopleInput::HideName { now, approver, ip, position, comment, action } => {
                words(self.names.hide_action(*now, approver, ip, position, comment, action, &exists))
            }
            PeopleInput::DeclareLine { now, approver, position, line, clear } => {
                words(self.names.declare_line(*now, approver, position, line, *clear))
            }
            PeopleInput::NameVote { now, key, choice, voter, ip, minted, merge_voter, toggle } => {
                words(self.names.cast(*now, key, choice, voter, ip, *minted, merge_voter.as_deref(), *toggle))
            }
            PeopleInput::ProposeCampaign { now, key, title, line_san, proposed_by, token, minted, ip } => {
                let trimmed: String = key.trim().chars().take(64).collect();
                self.propose_campaign(*now, key, title, line_san, proposed_by, token, *minted, ip, exists(&trimmed))
            }
            PeopleInput::VoteCampaign { now, campaign, token, name } => {
                let Some(c) = self.campaigns.get(campaign) else {
                    return (
                        PeopleOutput {
                            data: Some(serde_json::json!({"status": "unknown-campaign", "votes": 0})),
                            ..PeopleOutput::no("unknown-campaign")
                        },
                        Vec::new(),
                    );
                };
                let created = !c.voters.contains(token);
                let mut facts = Vec::new();
                if created {
                    let op = MetaOp::CampaignVote {
                        campaign: *campaign,
                        token: token.clone(),
                        name: crate::moderation::collapse(name).chars().take(64).collect(),
                    };
                    self.change(*now, &op);
                    facts.push(Meta::new(*now, op).to_fact());
                }
                let votes = self.campaigns[campaign].voters.len();
                let status = if created { "voted" } else { "already" };
                (
                    PeopleOutput { status, campaign: Some(*campaign), data: Some(serde_json::json!({"status": status, "votes": votes})) },
                    facts,
                )
            }
            PeopleInput::CampaignAction { now, campaign, action, staff } => self.campaign_action(g, *now, *campaign, action, *staff),
            PeopleInput::RotateCampaigns { now } => crate::campaign_rotation::decide(self, g, *now),
            PeopleInput::Alice(r) => crate::alice::decide(&mut self.alice, r),
            PeopleInput::WithLine { .. } => unreachable!("handled above"),
        }
    }

    /// `views.campaign_propose` after the request was read.
    #[allow(clippy::too_many_arguments)]
    fn propose_campaign(
        &mut self,
        now: Ms,
        key: &str,
        title: &str,
        line_san: &str,
        proposed_by: &str,
        token: &str,
        minted: bool,
        ip: &str,
        exists: bool,
    ) -> (PeopleOutput, Vec<Fact>) {
        use crate::moderation::{CAMPAIGN_PROPOSALS_PER_VOTER_DAY as CAP, CAMPAIGN_TITLE_MAX_CHARS, collapse};
        let reply = |status: &'static str, id: Option<u64>| PeopleOutput {
            status,
            campaign: id,
            data: Some(serde_json::json!({"status": status, "id": id})),
        };
        let key: String = key.trim().chars().take(64).collect();
        if !exists {
            return (reply("unknown-position", None), Vec::new());
        }
        let title: String = collapse(title).chars().take(CAMPAIGN_TITLE_MAX_CHARS).collect();
        let client_ip = if minted { ip.to_string() } else { String::new() };
        let day_ago = now - 86_400_000;
        if let Some((id, _)) = self.campaigns.iter().find(|(_, c)| c.root == key && OPEN_STATES.contains(&c.state.as_str())) {
            return (reply("exists", Some(*id)), Vec::new());
        }
        if self.campaigns.values().filter(|c| c.token == token && c.created >= day_ago).count() >= CAP {
            return (reply("rate-limited", None), Vec::new());
        }
        if minted && self.campaigns.values().filter(|c| c.ip == client_ip && c.created >= day_ago).count() >= CAP {
            return (reply("rate-limited", None), Vec::new());
        }
        if !title.is_empty() && self.campaigns.values().any(|c| c.name == title) {
            return (reply("name-taken", None), Vec::new());
        }
        let name = if title.is_empty() {
            crate::moderation::campaign_name_for(&key, line_san, &|n| self.campaigns.values().any(|c| c.name == n), now)
        } else {
            title
        };
        let id = self.next_campaign.max(1);
        let op = MetaOp::CampaignPropose {
            id,
            name,
            root: key,
            line_san: line_san.to_string(),
            state: "PROPOSED".into(),
            proposed_by: proposed_by.chars().take(crate::moderation::CAMPAIGN_PROPOSER_MAX_CHARS).collect(),
            proposed_token: token.to_string(),
            proposed_ip: client_ip,
        };
        self.change(now, &op);
        (reply("ok", Some(id)), vec![Meta::new(now, op).to_fact()])
    }

    /// `views.campaign_state` after the request was read; activation tags
    /// the subtree that already exists (`_tag_campaign_subtree`: breadth
    /// first from the root, at most `CAMPAIGN_TAG_MAX_NODES` positions,
    /// only those without a campaign).
    fn campaign_action(
        &mut self,
        g: Option<&mut dyn av2_model::GraphWrite>,
        now: Ms,
        id: u64,
        action: &str,
        staff: bool,
    ) -> (PeopleOutput, Vec<Fact>) {
        let reply = |status: &'static str, data: serde_json::Value| PeopleOutput { status, campaign: Some(id), data: Some(data) };
        if !staff {
            return (reply("forbidden", serde_json::json!({"status": "forbidden"})), Vec::new());
        }
        let Some(c) = self.campaigns.get(&id) else {
            return (reply("unknown-campaign", serde_json::json!({"status": "unknown-campaign"})), Vec::new());
        };
        let root = c.root.clone();
        let (state, status) = match action.trim().to_lowercase().as_str() {
            "activate" => ("ACTIVE", "activated"),
            "pause" => ("PAUSED", "paused"),
            "done" => ("DONE", "done"),
            _ => return (reply("bad-action", serde_json::json!({"status": "bad-action"})), Vec::new()),
        };
        let op = MetaOp::CampaignState { id, state: state.into() };
        self.change(now, &op);
        let facts = vec![Meta::new(now, op).to_fact()];
        if status != "activated" {
            return (reply(status, serde_json::json!({"status": status, "id": id})), facts);
        }
        let (tagged, visited) = match g {
            Some(g) => tag_subtree(g, &root, id),
            None => (0, 0),
        };
        (reply(status, serde_json::json!({"status": status, "id": id, "tagged": tagged, "visited": visited})), facts)
    }

    /// The `Meta` ops (the door before the v1 ports).
    fn apply_meta(&mut self, now: Ms, op: &MetaOp) -> (PeopleOutput, Vec<Fact>) {
        let verdict = match op {
            MetaOp::Unknown => Err("unsupported"),
            MetaOp::CampaignPropose { id, .. } if self.campaigns.contains_key(id) => Err("exists"),
            MetaOp::CampaignState { id, state } => {
                if !self.campaigns.contains_key(id) {
                    Err("unknown-campaign")
                } else if !CAMPAIGN_STATES.contains(&state.as_str()) {
                    Err("bad-state")
                } else {
                    Ok(())
                }
            }
            MetaOp::CampaignVote { campaign, token, .. } => match self.campaigns.get(campaign) {
                None => Err("unknown-campaign"),
                Some(c) if c.voters.contains(token) => Err("already-voted"),
                Some(_) => Ok(()),
            },
            MetaOp::CampaignUnvote { campaign, token } => match self.campaigns.get(campaign) {
                None => Err("unknown-campaign"),
                Some(c) if !c.voters.contains(token) => Err("not-voted"),
                Some(_) => Ok(()),
            },
            MetaOp::WatchKey { key, .. } if self.watched.contains_key(key) => Err("exists"),
            _ => Ok(()),
        };
        match verdict {
            Err(status) => {
                let campaign = match op {
                    MetaOp::CampaignPropose { id, .. }
                    | MetaOp::CampaignState { id, .. }
                    | MetaOp::CampaignVote { campaign: id, .. }
                    | MetaOp::CampaignUnvote { campaign: id, .. } => Some(*id),
                    _ => None,
                };
                (PeopleOutput { status, campaign: campaign.filter(|_| status == "exists"), data: None }, Vec::new())
            }
            Ok(()) => {
                // Rows the writer keeps get their id here, so that the fact
                // logged names the row the state holds.
                let mut op = op.clone();
                match &mut op {
                    MetaOp::NameSuggest { id, .. } if id.is_none() => {
                        *id = Some(self.names.suggestions.keys().next_back().map_or(1, |m| m + 1))
                    }
                    MetaOp::NameFlag { id, .. } if id.is_none() => *id = Some(self.names.flags.keys().next_back().map_or(1, |m| m + 1)),
                    _ => {}
                }
                self.change(now, &op);
                let campaign = match &op {
                    MetaOp::CampaignPropose { id, .. } => Some(*id),
                    _ => None,
                };
                (PeopleOutput { status: "ok", campaign, data: None }, vec![Meta::new(now, op).to_fact()])
            }
        }
    }
}

/// `views._tag_campaign_subtree`: `(tagged, visited)`.  Children in edge
/// order (v1 reads them unordered from the edge table).
pub fn tag_subtree(g: &mut dyn av2_model::GraphWrite, root: &str, campaign: u64) -> (usize, usize) {
    let Some(r) = position_of(g, root) else { return (0, 0) };
    let cap = crate::moderation::CAMPAIGN_TAG_MAX_NODES;
    let mut seen = std::collections::HashSet::from([r]);
    let mut order = vec![r];
    let mut frontier = vec![r];
    let mut edges = Vec::new();
    while !frontier.is_empty() && seen.len() < cap {
        let mut next = Vec::new();
        'layer: for p in &frontier {
            edges.clear();
            g.children(*p, &mut edges);
            for e in &edges {
                if seen.insert(e.child) {
                    order.push(e.child);
                    next.push(e.child);
                    if seen.len() >= cap {
                        break 'layer;
                    }
                }
            }
        }
        frontier = next;
    }
    let mut tagged = 0;
    for id in &order {
        let mut ext = g.ext(*id).unwrap_or_default();
        if ext.campaign == 0 {
            ext.campaign = campaign as u32;
            if g.put_ext(*id, ext).is_ok() {
                tagged += 1;
            }
        }
    }
    (tagged, seen.len())
}

impl crate::pipeline::PipelineRules {
    /// `PipelineInput::People`: decide against the shared state, log the
    /// facts.
    pub(crate) fn people_door(&mut self, g: &mut dyn av2_model::GraphWrite, input: &PeopleInput, facts: &mut Vec<Fact>) -> PeopleOutput {
        let (out, fs) = self.people.write().unwrap().apply_in(Some(g), input);
        facts.extend(fs);
        out
    }

    /// `PipelineInput::People` with the clicks of a declared line
    /// (`PeopleInput::WithLine`): one writer step, so the positions and the
    /// route are written together or not at all, as in v1's transaction.
    pub(crate) fn people_step(
        &mut self,
        g: &mut dyn av2_model::GraphWrite,
        input: &PeopleInput,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<av2_model::PosId>>,
    ) -> Result<PeopleOutput, av2_rules::RulesError> {
        let PeopleInput::WithLine { line, then } = input else { return Ok(self.people_door(g, input, facts)) };
        let due = line_to_declare(&self.people.read().unwrap(), then);
        if due.as_deref() == Some(&line.ucis[..]) {
            self.make_line(g, then.now(), line, facts, calls)?;
        }
        Ok(self.people_door(g, then, facts))
    }

    /// `set_route`'s walk: the start position (created if missing), then a
    /// `Door::Click` for every ply.
    fn make_line(
        &mut self,
        g: &mut dyn av2_model::GraphWrite,
        now: Ms,
        line: &PreparedLine,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<av2_model::PosId>>,
    ) -> Result<(), av2_rules::RulesError> {
        use crate::landing::Door;
        use crate::pipeline::PipelineOutput;
        use av2_rules::RulesError;
        let pos_of = |o: PipelineOutput| match o {
            PipelineOutput::Door(s) => s.pos,
            _ => None,
        };
        let found = av2_expand::find(g, &line.start.key).map_err(|e| RulesError::Rejected(format!("line: {e}")))?;
        let mut node = match found {
            Some(id) => id,
            None => {
                let create = Door::Create { now, new: line.start.clone(), campaign: None, moves: line.start_moves.clone() };
                pos_of(self.door(g, &create, facts, calls)?)
                    .ok_or_else(|| RulesError::Rejected("line: the start position was not made".into()))?
            }
        };
        for (uci, p) in line.ucis.iter().zip(&line.plies) {
            let click = Door::Click {
                now,
                parent: node,
                mv: p.mv,
                child: p.child.clone(),
                child_moves: p.child_moves.clone(),
                parent_moves: Some(p.parent_moves.clone()),
            };
            node = pos_of(self.door(g, &click, facts, calls)?).ok_or_else(|| RulesError::Rejected(format!("line: {uci} was not made")))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A graph holding positions with the keys `k(c)` (`c` repeated 64 times).
    pub(crate) fn graph_with(keys: &[char]) -> av2_rules::testkit::TestGraph {
        use av2_model::GraphWrite;
        let mut g = av2_rules::testkit::TestGraph::new();
        for c in keys {
            let fp = av2_model::Key::from_hex(&k(*c)).unwrap().fingerprint();
            g.create(fp, None, av2_model::Core::default()).unwrap();
        }
        g
    }
    pub(crate) fn k(c: char) -> String {
        c.to_string().repeat(64)
    }
    fn propose(title: &str, root: char) -> PeopleInput {
        PeopleInput::ProposeCampaign {
            now: 5,
            key: k(root),
            title: title.into(),
            line_san: "1. Nf3".into(),
            proposed_by: String::new(),
            token: "tok".into(),
            minted: false,
            ip: String::new(),
        }
    }
    fn meta(op: MetaOp) -> PeopleInput {
        PeopleInput::Meta { now: 7, op }
    }

    #[test]
    fn campaigns_votes_trust_watched() {
        let mut s = PeopleState::default();
        let mut g = graph_with(&['1', '2']);
        let mut ap = |s: &mut PeopleState, i: &PeopleInput| s.apply_in(Some(&mut g), i);
        let (o, f) = ap(&mut s, &propose("A", '1'));
        assert_eq!((o.status, o.campaign), ("ok", Some(1)));
        assert_eq!(f.len(), 1);
        assert_eq!(ap(&mut s, &propose("A", '2')).0.status, "name-taken");
        assert_eq!(ap(&mut s, &propose("B", '1')).0.data, Some(serde_json::json!({"status": "exists", "id": 1})));
        assert_eq!(ap(&mut s, &propose("B", '3')).0.status, "unknown-position");
        let vote = |t: &str| meta(MetaOp::CampaignVote { campaign: 1, token: t.into(), name: String::new() });
        assert!(s.apply(&vote("a")).0.logged());
        assert_eq!(s.apply(&vote("a")), (PeopleOutput::no("already-voted"), Vec::new()));
        assert!(s.apply(&vote("b")).0.logged());
        assert_eq!(s.votes()[&1], 2);
        assert_eq!(s.apply(&meta(MetaOp::CampaignUnvote { campaign: 1, token: "zz".into() })).0.status, "not-voted");
        assert_eq!(
            s.apply(&meta(MetaOp::CampaignVote { campaign: 9, token: "a".into(), name: String::new() })).0.status,
            "unknown-campaign"
        );
        assert_eq!(s.apply(&meta(MetaOp::CampaignState { id: 1, state: "LIVE".into() })).0.status, "bad-state");
        assert!(s.apply(&meta(MetaOp::CampaignState { id: 1, state: "ACTIVE".into() })).0.logged());
        assert_eq!(s.active().count(), 1);
        // A DONE campaign frees its root for a new proposal.
        assert!(s.apply(&meta(MetaOp::CampaignState { id: 1, state: "DONE".into() })).0.logged());
        assert_eq!(ap(&mut s, &propose("C", '1')).0.campaign, Some(2));
        // Trust and watched keys.
        assert!(s.apply(&meta(MetaOp::TrustAdd { username: "x".into(), note: String::new() })).0.logged());
        assert!(s.trusted.contains("x"));
        let w = meta(MetaOp::WatchKey { key: "k".into(), source: "community".into(), added: None });
        assert!(s.apply(&w).0.logged());
        assert_eq!(s.apply(&w).0.status, "exists");
        // Ops logged as given.
        assert!(s.apply(&PeopleInput::notices_seen(9, "alice", Some("k"))).0.logged());
        assert_eq!(s.apply(&meta(MetaOp::Unknown)), (PeopleOutput::no("unsupported"), Vec::new()));
    }

    #[test]
    fn replay_rebuilds_the_state() {
        let mut s = PeopleState::default();
        let mut facts = Vec::new();
        let mut g = graph_with(&['1']);
        for i in [
            propose("A", '1'),
            meta(MetaOp::CampaignVote { campaign: 1, token: "a".into(), name: String::new() }),
            meta(MetaOp::CampaignState { id: 1, state: "ACTIVE".into() }),
            meta(MetaOp::TrustAdd { username: "x".into(), note: String::new() }),
            meta(MetaOp::TrustRemove { username: "x".into() }),
            meta(MetaOp::WatchKey { key: "k".into(), source: "root".into(), added: None }),
            PeopleInput::notices_seen(1, "a", None),
        ] {
            facts.extend(s.apply_in(Some(&mut g), &i).1);
        }
        let mut r = PeopleState::default();
        for f in &facts {
            r.replay(f);
        }
        assert_eq!(r, s);
    }

    /// One source of trust: the accounts, the gate, the TB-trusted list and
    /// the staff flags are people ops, and `trust_set` answers REV-2.1 and
    /// SOL-2.6 from them (replay gives the same state).
    #[test]
    fn the_trust_state_is_people_state() {
        let mut s = PeopleState::default();
        let t = s.trust_set();
        assert!(t.gate && t.trusted_submitter("belzedar") && !t.account_trusted("mallory") && !t.trusted_submitter("staffer"));
        let mut facts = Vec::new();
        for op in [
            MetaOp::TrustAdd { username: "math_god".into(), note: String::new() },
            MetaOp::StaffFlag { username: "staffer".into(), staff: true },
            MetaOp::TbTrusted { usernames: vec![" carol ".into(), String::new()] },
        ] {
            let (o, f) = s.apply(&meta(op));
            assert!(o.logged());
            facts.extend(f);
        }
        let t = s.trust_set();
        assert!(t.account_trusted("math_god") && !t.account_trusted("mallory"));
        assert!(t.trusted_submitter("staffer") && t.trusted_submitter("carol") && !t.trusted_submitter("belzedar"));
        facts.extend(s.apply(&meta(MetaOp::TrustGate { enabled: false })).1);
        assert!(s.trust_set().account_trusted("mallory"), "with the gate off every account is trusted");
        facts.extend(s.apply(&meta(MetaOp::StaffFlag { username: "staffer".into(), staff: false })).1);
        assert!(!s.trust_set().trusted_submitter("staffer"));
        let mut r = PeopleState::default();
        for f in &facts {
            r.replay(f);
        }
        assert_eq!(r, s);
    }
}
