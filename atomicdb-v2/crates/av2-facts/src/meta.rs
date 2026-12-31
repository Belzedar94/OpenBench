//! Typed view of `Fact::Meta` (kind 13): the relational changes of the
//! people side that the graph and the queue do not carry.
//!
//! v1 keeps these as rows of its Django models (`atomicdb/models.py`);
//! `atomicdb-v2/docs/projection.md` lists every model and which op feeds it.
//! The payload is one JSON object `{"op": "...", "at": ms, ...fields}`:
//!
//! - `at` is the wall clock of the action in Unix milliseconds (data: the
//!   rows it stamps, `created`, `resolved_at`...).  0 means "the frame's
//!   clock" (`Fact::Clock`).
//! - Field names are v1's column names where they mean the same thing; keys
//!   are position keys (64 hex), never v2 ids, so an op means the same thing
//!   before and after a re-import.
//! - An op this build does not know parses as [`MetaOp::Unknown`] and is
//!   skipped; the fact itself is kept byte for byte (`Fact::Meta(RawJson)`).
//! - New fields are optional (`#[serde(default)]`); nothing is renamed.
//!
//! Who writes which op is part of the contract: an op whose table the writer
//! reads (campaigns: the selector's bonus; trust: the trust gate; watched
//! keys: the extremes) is logged by the writer as it changes its own state;
//! the others (names, votes, notification marks) are inputs the HTTP
//! layer hands to the writer, which logs them unchanged.  The projection
//! never decides anything the writer reads.

use crate::{Fact, RawJson};
use serde::{Deserialize, Serialize};

/// A JSON object with v1 column names (snapshot rows, upserted rows).
pub type Row = serde_json::Map<String, serde_json::Value>;

fn proposed() -> String {
    "PROPOSED".to_string()
}
fn yes() -> bool {
    true
}
fn new_kind() -> String {
    "NEW".to_string()
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MetaOp {
    // ------------------------------------------------------------ campaigns
    /// `Campaign` created (v1 `views.campaign_propose`).  The id is the
    /// writer's: positions carry it as their campaign label.
    CampaignPropose {
        id: u64,
        name: String,
        /// Root position key.
        root: String,
        #[serde(default)]
        line_san: String,
        #[serde(default = "proposed")]
        state: String,
        #[serde(default)]
        proposed_by: String,
        #[serde(default)]
        proposed_token: String,
        #[serde(default)]
        proposed_ip: String,
    },
    /// `Campaign.apply_state` (`PROPOSED`, `ACTIVE`, `PAUSED`, `DONE`);
    /// `activated_at` is stamped when it becomes `ACTIVE`.
    CampaignState {
        id: u64,
        state: String,
    },
    /// One `CampaignVote` (unique per campaign and token; a repeat is a no-op).
    CampaignVote {
        campaign: u64,
        token: String,
        #[serde(default)]
        name: String,
    },
    /// A vote withdrawn.
    CampaignUnvote {
        campaign: u64,
        token: String,
    },

    // ---------------------------------------------------------------- names
    /// `OpeningNameSuggestion` created (`NEW`, `EDIT`, `DEL`, `HIDE`).  `id`
    /// is assigned by the projection when absent (next id).
    NameSuggest {
        #[serde(default)]
        id: Option<u64>,
        key: String,
        #[serde(default)]
        proposed_name: String,
        #[serde(default = "new_kind")]
        kind: String,
        #[serde(default)]
        previous_name: String,
        #[serde(default)]
        comment: String,
        #[serde(default)]
        suggested_by: String,
        #[serde(default)]
        ip: String,
        #[serde(default)]
        line: String,
    },
    /// The author re-sent a PENDING suggestion: its text, kind, the name it
    /// corrects and its line are rewritten (`created`, `ip`, `suggested_by`
    /// stay; `views.suggest_opening_name`, `suggested=updated`).
    NameSuggestEdit {
        id: u64,
        #[serde(default)]
        proposed_name: String,
        #[serde(default = "new_kind")]
        kind: String,
        #[serde(default)]
        previous_name: String,
        #[serde(default)]
        comment: String,
        #[serde(default)]
        line: String,
    },
    /// A suggestion approved or rejected (`APPROVED`, `REJECTED`).
    NameResolve {
        id: u64,
        status: String,
        resolved_by: String,
        /// The kind the approval wrote, when it changed it (a NEW approved
        /// where the catalogue's name is hidden becomes an EDIT,
        /// `name_votes.resolve_suggestion`).
        #[serde(default)]
        kind: Option<String>,
    },
    /// The description of an opening suggested, or the author's own waiting
    /// one sent again (the row of that id is written whole).
    DescriptionSuggest {
        id: u64,
        key: String,
        text: String,
        #[serde(default)]
        link: String,
        #[serde(default)]
        suggested_by: String,
        #[serde(default)]
        ip: String,
    },
    /// A description decided: `APPROVED` (the one approved before it on the
    /// position becomes `REPLACED`), `REJECTED` or `REMOVED`.
    DescriptionResolve {
        id: u64,
        status: String,
        resolved_by: String,
    },
    /// `OpeningRoute` written (upsert by key).
    RouteSet {
        key: String,
        line: String,
        #[serde(default)]
        line_san: String,
        #[serde(default)]
        set_by: String,
    },
    RouteClear {
        key: String,
    },
    /// `OpeningNameVote` written (upsert by key and voter).
    NameVote {
        key: String,
        voter: String,
        name: String,
        value: i32,
        #[serde(default)]
        ip: Option<String>,
        #[serde(default)]
        minted: bool,
    },
    NameUnvote {
        key: String,
        voter: String,
    },
    /// `OpeningNameFlag` born (unique per key and name; a repeat is a no-op).
    NameFlag {
        #[serde(default)]
        id: Option<u64>,
        key: String,
        name: String,
        #[serde(default)]
        catalogue_name: String,
        #[serde(default)]
        named_by: String,
        #[serde(default)]
        community: bool,
        #[serde(default)]
        up: i64,
        #[serde(default)]
        down: i64,
    },
    /// Fields of a flag that changed (poster, approver); absent = unchanged.
    /// `posted` stamps `posted_at`, `resolution` stamps `resolved_at`.
    NameFlagUpdate {
        id: u64,
        #[serde(default)]
        discord_message_id: Option<String>,
        #[serde(default)]
        discord_thread_id: Option<String>,
        #[serde(default)]
        posted: bool,
        #[serde(default)]
        post_attempts: Option<i64>,
        #[serde(default)]
        post_error: Option<String>,
        #[serde(default)]
        up: Option<i64>,
        #[serde(default)]
        down: Option<i64>,
        #[serde(default)]
        resolution: Option<String>,
        #[serde(default)]
        resolved_by: Option<String>,
    },

    // -------------------------------------------------------- notifications
    /// Notices marked seen: every unseen one of `username`, or only those
    /// on `key` (a visit to the position), or only ids `<= up_to`.
    NoticesSeen {
        username: String,
        #[serde(default)]
        key: Option<String>,
        #[serde(default)]
        up_to: Option<u64>,
    },
    /// `ContributorPref.notify_ready` (the queue's `Pref` does not carry it).
    NotifyPref {
        account: String,
        notify_ready: bool,
    },
    /// What the bell tells the account (Max and math_god, 27-Dec-2026).
    NoticePref {
        account: String,
        mate: bool,
        eval: bool,
        /// How far the eval has to move, in centipawns.
        eval_cp: u32,
        batch: bool,
        single: bool,
        /// One of the account's computers stopped (Max, 28-Dec-2026).
        #[serde(default = "yes")]
        workers: bool,
        /// Only mates of at least this many moves (seaside_cliff,
        /// 28-Dec-2026); 0 is every one.
        #[serde(default)]
        mate_min: u32,
    },
    /// What a requested search changed on its position: the value before and
    /// after from White's side, and the status it left (`UNKNOWN` while
    /// open).  The writer logs it for the searches people asked for, on a
    /// position that was open; the bell's notices are derived from it.
    AnalysisNews {
        task: u64,
        #[serde(default)]
        before: Option<i32>,
        #[serde(default)]
        after: Option<i32>,
        status: String,
        /// The mate's length in plies from the position, when it is known.
        #[serde(default)]
        mate: Option<u16>,
    },
    /// How many replies "Request N unanalysed" asks for by default
    /// (seaside_cliff, 9-Dec-2026): `None` is all of them (the button's
    /// cap), as before the setting existed.
    RequestDefault {
        account: String,
        #[serde(default)]
        unanalysed: Option<u32>,
    },
    /// "Discreet requests" (jean_heibig, 21-Dec-2026): the account's requests
    /// stay in the tree, but no public page ties them to the account (nor to
    /// a machine) while they wait or run, and its profile does not list them.
    Discreet {
        account: String,
        discreet: bool,
    },
    /// The account follows a position, or stops (Max, 27-Dec-2026): the
    /// moves it came by, and the value and status the page showed then.
    Follow {
        account: String,
        key: String,
        #[serde(default)]
        route: String,
        #[serde(default)]
        value: Option<i32>,
        #[serde(default)]
        status: String,
        on: bool,
    },
    /// What a player says of an endgame (jean_heibig, 29-Dec-2026): the
    /// `result` (v1 status word), how `sure` (3 provable, 2 confident,
    /// 1 intuition), and why.  One note per account and position, written
    /// again when it changes.  The evals, mates and counts never read it.
    Note {
        account: String,
        key: String,
        result: String,
        sure: u8,
        #[serde(default)]
        tags: Vec<String>,
        #[serde(default)]
        why: String,
    },
    /// The account takes its note back.
    NoteGone {
        account: String,
        key: String,
    },
    /// The value and status a followed position has now, for the bells of
    /// the accounts that follow it.  The server logs it when it changed
    /// enough for one of them.
    FollowNews {
        key: String,
        #[serde(default)]
        value: Option<i32>,
        status: String,
    },
    /// A line sweep of the account ended by itself, for its bell (Max,
    /// 28-Dec-2026): `state` is `finished`, `cap` or `solved`.
    SweepEnded {
        account: String,
        key: String,
        #[serde(default)]
        route: String,
        state: String,
        /// Its searches that came back, and how many solved their position.
        searches: u32,
        solved: u32,
    },

    // --------------------------------------------------------- trust, claims
    /// `TrustedAccount` added (writer state: the trust gate reads it).
    TrustAdd {
        username: String,
        #[serde(default)]
        note: String,
    },
    TrustRemove {
        username: String,
    },
    /// `ATOMICDB_CLOSURE_TRUST_GATE` (REV-2.1): with the gate off every
    /// account may close on unproven lines.  Writer state (`PeopleState`).
    TrustGate {
        enabled: bool,
    },
    /// `ATOMICDB_TB_TRUSTED` (TB-2.2, SOL-2.6): the whole list, replacing the
    /// previous one.  Writer state.
    TbTrusted {
        usernames: Vec<String>,
    },
    /// `User.is_staff` of an account (SOL-2.6: staff solver submissions are
    /// believed).  Writer state.
    StaffFlag {
        username: String,
        staff: bool,
    },
    /// `PendingClaim` stored (stage (a): an untrusted closing line).
    ClaimStored {
        #[serde(default)]
        id: Option<u64>,
        position_key: String,
        parent_key: String,
        #[serde(default)]
        task: Option<u64>,
        account: String,
        #[serde(default)]
        engine_sha: String,
        /// `MATE` or `TB`.
        kind: String,
        /// `WHITE` or `BLACK`.
        winner: String,
        pv: String,
    },
    /// An exhaustive search refuted the very line (`REFUTED`).
    ClaimRefuted {
        position_key: String,
        pv: String,
        #[serde(default)]
        parent_key: Option<String>,
    },

    // ------------------------------------------------------------ snapshots
    /// `ProgressSnapshot` (append-only, unique `bucket_start` in ms): v1
    /// column names, unknown columns ignored.
    Progress {
        row: Row,
    },
    /// `MainLineSnapshot` (append-only, unique `bucket_start`).
    MainLine {
        row: Row,
    },
    /// `RootExtreme` (upsert by `key`, every column).
    RootExtreme {
        row: Row,
    },
    /// `RootRecord` (append-only).
    RootRecord {
        key: String,
        value: i64,
        #[serde(default)]
        status: String,
        /// Unix ms of the record.
        at_ms: i64,
    },
    /// `WatchedKey` added (never removed).
    WatchKey {
        key: String,
        source: String,
        #[serde(default)]
        added: Option<i64>,
    },

    // ---------------------------------------------------------------- other
    /// `ProofCampaign` (writer configuration of av2-proof), upsert by `id`.
    ProofCampaign {
        row: Row,
    },
    /// `AliceGame` (Fun side quests), upsert by `id`.
    AliceGame {
        row: Row,
    },

    /// An op this build does not know.
    #[serde(other)]
    Unknown,
}

/// One `Fact::Meta` payload.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Meta {
    /// Unix ms of the action (0: the frame's clock).
    #[serde(default)]
    pub at: i64,
    #[serde(flatten)]
    pub op: MetaOp,
}

impl Meta {
    pub fn new(at: i64, op: MetaOp) -> Meta {
        Meta { at, op }
    }

    pub fn parse(raw: &RawJson) -> Result<Meta, serde_json::Error> {
        serde_json::from_str(&raw.0)
    }

    /// The op's name (`campaign_vote`...), `None` for an unknown one.
    pub fn name(&self) -> Option<String> {
        if self.op == MetaOp::Unknown {
            return None;
        }
        serde_json::to_value(&self.op).ok()?.get("op")?.as_str().map(str::to_string)
    }

    pub fn to_fact(&self) -> Fact {
        Fact::Meta(RawJson(serde_json::to_string(self).expect("meta ops serialise")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_unknown_ops() {
        let m = Meta::new(5, MetaOp::CampaignVote { campaign: 3, token: "t".into(), name: String::new() });
        let f = m.to_fact();
        let Fact::Meta(raw) = &f else { panic!() };
        assert_eq!(Meta::parse(raw).unwrap(), m);
        assert_eq!(m.name().as_deref(), Some("campaign_vote"));
        // Defaults.
        let m = Meta::parse(&RawJson(r#"{"op":"name_suggest","key":"ab","proposed_name":"X"}"#.into())).unwrap();
        assert_eq!(m.at, 0);
        assert!(matches!(m.op, MetaOp::NameSuggest { ref kind, id: None, .. } if kind == "NEW"));
        // A future op.
        let m = Meta::parse(&RawJson(r#"{"op":"teleport","at":9,"x":[1]}"#.into())).unwrap();
        assert_eq!(m, Meta { at: 9, op: MetaOp::Unknown });
        assert_eq!(m.name(), None);
    }
}
