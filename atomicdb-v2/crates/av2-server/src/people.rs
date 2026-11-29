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

/// One input of the people door.
#[derive(Clone, Debug, PartialEq)]
pub enum PeopleInput {
    /// A meta op: validated against [`PeopleState`] when it touches a
    /// writer-owned table, logged as given otherwise.
    Meta { now: Ms, op: MetaOp },
    /// `views.campaign_propose`: the writer assigns the id.  A name already
    /// taken is refused; an open campaign on the same root is returned.
    ProposeCampaign { now: Ms, name: String, root: String, line_san: String, proposed_by: String, token: String, ip: String },
}

impl PeopleInput {
    pub fn now(&self) -> Ms {
        match self {
            PeopleInput::Meta { now, .. } | PeopleInput::ProposeCampaign { now, .. } => *now,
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
    /// `ok` (logged), `exists` (nothing to do: the campaign is returned in
    /// `campaign`), `already-voted`, `not-voted`, `unknown-campaign`,
    /// `duplicate-name`, `bad-state`, `unsupported` (an op this build does
    /// not know).
    pub status: &'static str,
    pub campaign: Option<u64>,
}

impl PeopleOutput {
    fn no(status: &'static str) -> PeopleOutput {
        PeopleOutput { status, campaign: None }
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
                s.campaigns.insert(c.id, CampaignRow { name: c.name, root: c.root_key, state: c.state, voters: BTreeSet::new() });
            }
        }
        for (id, token) in meta.campaign_tokens()? {
            if let Some(c) = s.campaigns.get_mut(&id) {
                c.voters.insert(token);
            }
        }
        s.next_campaign = s.campaigns.keys().next_back().map_or(1, |m| m + 1);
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
        Ok(s)
    }

    /// Apply a logged fact (recovery after [`PeopleState::load`]).  Facts
    /// other than `Meta` are ignored.
    pub fn replay(&mut self, f: &Fact) {
        if let Fact::Meta(raw) = f
            && let Ok(m) = Meta::parse(raw)
        {
            self.change(&m.op);
        }
    }

    /// The state change of an op already validated (or replayed).
    fn change(&mut self, op: &MetaOp) {
        match op {
            MetaOp::CampaignPropose { id, name, root, state, .. } => {
                self.campaigns
                    .insert(*id, CampaignRow { name: name.clone(), root: root.clone(), state: state.clone(), voters: BTreeSet::new() });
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
            _ => {}
        }
    }

    /// Decide one input: the answer, and the fact to log when it changed
    /// something.  Pure: no clock, no I/O.
    pub fn apply(&mut self, input: &PeopleInput) -> (PeopleOutput, Option<Fact>) {
        let (now, op) = match input {
            PeopleInput::ProposeCampaign { now, name, root, line_san, proposed_by, token, ip } => {
                if self.campaigns.values().any(|c| c.name == *name) {
                    return (PeopleOutput::no("duplicate-name"), None);
                }
                if let Some((id, _)) = self.campaigns.iter().find(|(_, c)| c.root == *root && OPEN_STATES.contains(&c.state.as_str())) {
                    return (PeopleOutput { status: "exists", campaign: Some(*id) }, None);
                }
                let id = self.next_campaign.max(1);
                let op = MetaOp::CampaignPropose {
                    id,
                    name: name.clone(),
                    root: root.clone(),
                    line_san: line_san.clone(),
                    state: "PROPOSED".into(),
                    proposed_by: proposed_by.clone(),
                    proposed_token: token.clone(),
                    proposed_ip: ip.clone(),
                };
                self.change(&op);
                return (PeopleOutput { status: "ok", campaign: Some(id) }, Some(Meta::new(*now, op).to_fact()));
            }
            PeopleInput::Meta { now, op } => (*now, op),
        };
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
                (PeopleOutput { status, campaign: campaign.filter(|_| status == "exists") }, None)
            }
            Ok(()) => {
                self.change(op);
                let campaign = match op {
                    MetaOp::CampaignPropose { id, .. } => Some(*id),
                    _ => None,
                };
                (PeopleOutput { status: "ok", campaign }, Some(Meta::new(now, op.clone()).to_fact()))
            }
        }
    }
}

impl crate::pipeline::PipelineRules {
    /// `PipelineInput::People`: decide against the shared state, log the
    /// fact.
    pub(crate) fn people_door(&mut self, input: &PeopleInput, facts: &mut Vec<Fact>) -> PeopleOutput {
        let (out, fact) = self.people.write().unwrap().apply(input);
        facts.extend(fact);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn propose(name: &str, root: &str) -> PeopleInput {
        PeopleInput::ProposeCampaign {
            now: 5,
            name: name.into(),
            root: root.into(),
            line_san: String::new(),
            proposed_by: String::new(),
            token: "t".into(),
            ip: String::new(),
        }
    }
    fn meta(op: MetaOp) -> PeopleInput {
        PeopleInput::Meta { now: 7, op }
    }

    #[test]
    fn campaigns_votes_trust_watched() {
        let mut s = PeopleState::default();
        let (o, f) = s.apply(&propose("A", "k1"));
        assert_eq!((o.status, o.campaign), ("ok", Some(1)));
        assert!(f.is_some());
        assert_eq!(s.apply(&propose("A", "k2")).0.status, "duplicate-name");
        assert_eq!(s.apply(&propose("B", "k1")).0, PeopleOutput { status: "exists", campaign: Some(1) });
        let vote = |t: &str| meta(MetaOp::CampaignVote { campaign: 1, token: t.into(), name: String::new() });
        assert!(s.apply(&vote("a")).0.logged());
        assert_eq!(s.apply(&vote("a")), (PeopleOutput::no("already-voted"), None));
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
        assert_eq!(s.apply(&propose("C", "k1")).0.campaign, Some(2));
        // Trust and watched keys.
        assert!(s.apply(&meta(MetaOp::TrustAdd { username: "x".into(), note: String::new() })).0.logged());
        assert!(s.trusted.contains("x"));
        let w = meta(MetaOp::WatchKey { key: "k".into(), source: "community".into(), added: None });
        assert!(s.apply(&w).0.logged());
        assert_eq!(s.apply(&w).0.status, "exists");
        // Ops logged as given.
        assert!(s.apply(&PeopleInput::notices_seen(9, "alice", Some("k"))).0.logged());
        assert_eq!(s.apply(&meta(MetaOp::Unknown)), (PeopleOutput::no("unsupported"), None));
    }

    #[test]
    fn replay_rebuilds_the_state() {
        let mut s = PeopleState::default();
        let mut facts = Vec::new();
        for i in [
            propose("A", "k1"),
            meta(MetaOp::CampaignVote { campaign: 1, token: "a".into(), name: String::new() }),
            meta(MetaOp::CampaignState { id: 1, state: "ACTIVE".into() }),
            meta(MetaOp::TrustAdd { username: "x".into(), note: String::new() }),
            meta(MetaOp::TrustRemove { username: "x".into() }),
            meta(MetaOp::WatchKey { key: "k".into(), source: "root".into(), added: None }),
            PeopleInput::notices_seen(1, "a", None),
        ] {
            facts.extend(s.apply(&i).1);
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
