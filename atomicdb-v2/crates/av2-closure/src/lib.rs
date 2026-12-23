//! The closure doors of stage (a): what the landing pipeline (and the solver
//! and tablebase doors) call to write a closure, take one back, or record
//! why not.  Every function works on `av2_model::GraphWrite` and an
//! `av2_rules::climb::ClimbEnv` (configuration, the effect sink that receives
//! `NODE_CLOSED`, the zeroing oracle, the task sink, the closure attribution),
//! and appends what v1 writes outside the graph to an [`Out`]:
//!
//! - [`Out::events`]: `DBEvent` rows other than `NODE_CLOSED` (which goes to
//!   `Effects::node_closed`), with v1's kinds and payloads (keys as v1 hex);
//! - [`Out::intents`]: work for other parts of v2 (claims, the queue).
//!
//! | Module | Rules |
//! |---|---|
//! | [`mate`] | MPV-2.6, MPV-2.7, MPV-2.8 (gate), MPV-3.1, MPV-4.1: one prepared line of a landing |
//! | [`chain`] | MPV-5.1 to MPV-5.4: a witness line made into closed positions |
//! | [`revoke`] | REV-1.1 to REV-1.4, REV-3.1 (as an intent, and the rule the queue applies) |
//! | [`trust`] | REV-2.1, SOL-2.6 (who is a trusted submitter), trust changes as inputs |
//! | [`claims`] | CLM-4.1: the pending-claim book the writer keeps |
//! | [`regrade`] | CMD-1, CMD-2, CMD-3 as writer inputs |
//! | [`tb`] | TB-2.4, TB-5.1 |
//! | [`solve`] | SOL-2.1 to SOL-2.5, SOL-3.4 (verification is `av2_prepare::solve`) |
//! | [`provari`] | provari proofs, phase 1 (the check is `av2_prepare::provari_check`) |
//! | [`proof_rows`] | the positions of a provari proof (listed by `av2_prepare::provari_walk`) |
//!
//! See `docs/stage-a.md`, section "Closure doors", for how the landing wires
//! them.

pub mod chain;
pub mod claims;
pub mod mate;
pub mod proof_rows;
pub mod provari;
pub mod regrade;
pub mod revoke;
pub mod solve;
pub mod tb;
pub mod trust;

use av2_model::record::{NO_MATE, NO_SLACK};
use av2_model::{BlobRef, Closure, Ext, GraphRead, GraphWrite, Key, Move, PosId, Proof, Status};
use av2_rules::climb::ClimbEnv;
use av2_rules::effects::NodeClosed;
use serde_json::{Map, Value};

pub use av2_model::graph::GraphError;

/// A `DBEvent` row v1 writes (kind and payload as v1 builds them).
#[derive(Clone, Debug, PartialEq)]
pub struct DbEvent {
    pub kind: &'static str,
    pub payload: Value,
}

/// Work a door hands to another part of v2, in the order v1 does it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Intent {
    /// REV-3.1 `_queue_disputed_reanalysis(pos)`: raise the position's
    /// highest-generation PENDING task to the top budget (2,000,000,000) and
    /// `multipv = 2`, or create one (`generation` = first unused from
    /// `max(visits, 0)`, `source = AUTO`).  The queue owns tasks.
    DisputedReanalysis { pos: PosId },
    /// CLM-4.1 `_record_pending_claim`: an unproven line from an untrusted
    /// account, kept without being used.
    RecordPendingClaim { child: PosId, parent: PosId, winner_white: bool, pv: Vec<String>, tb_line: bool },
    /// `_refute_pending_claims`: an exhaustive search found no mate on this
    /// exact line.
    RefutePendingClaims { child: PosId, pv: Vec<String> },
    /// REV-1.4: v1 lifts the tombstones of these positions (revoked keys and
    /// their children).  The queue's `Input::Revive { positions }` (D5).
    Revive { positions: Vec<PosId> },
}

/// What the doors produce besides graph writes and `Effects` calls.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Out {
    pub events: Vec<DbEvent>,
    pub intents: Vec<Intent>,
}

impl Out {
    pub(crate) fn event(&mut self, kind: &'static str, payload: Value) {
        self.events.push(DbEvent { kind, payload });
    }
}

/// Errors of the doors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoorError {
    Graph(GraphError),
    Chess(av2_chess::ChessError),
    Expand(String),
}

impl std::fmt::Display for DoorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DoorError::Graph(e) => write!(f, "{e}"),
            DoorError::Chess(e) => write!(f, "{e}"),
            DoorError::Expand(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for DoorError {}
impl From<GraphError> for DoorError {
    fn from(e: GraphError) -> Self {
        DoorError::Graph(e)
    }
}
impl From<av2_chess::ChessError> for DoorError {
    fn from(e: av2_chess::ChessError) -> Self {
        DoorError::Chess(e)
    }
}
impl From<av2_expand::ExpandError> for DoorError {
    fn from(e: av2_expand::ExpandError) -> Self {
        DoorError::Expand(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, DoorError>;

// ------------------------------------------------------------- helpers

/// The v1 key of a position (sha256 of its stored canonical FEN).
pub fn key_hex(g: &dyn GraphRead, id: PosId) -> String {
    match g.fen(id) {
        Some(f) => Key::of_canonical_fen(&f).to_hex(),
        None => format!("#{}", id.0),
    }
}

/// `Position.won_line` (empty when NULL).
pub fn won_line_text(g: &dyn GraphRead, id: PosId) -> String {
    let Some(ext) = g.ext(id) else { return String::new() };
    if ext.won_line.is_none() {
        return String::new();
    }
    g.blob(ext.won_line).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

/// Write `Position.won_line` (`None`: NULL).
pub fn set_won_line(g: &mut dyn GraphWrite, id: PosId, line: Option<&str>) -> Result<()> {
    let mut ext: Ext = g.ext(id).unwrap_or_default();
    if line.is_none() && ext.won_line.is_none() {
        return Ok(());
    }
    ext.won_line = match line {
        Some(s) => g.put_blob(s.as_bytes())?,
        None => BlobRef::NONE,
    };
    g.put_ext(id, ext)?;
    Ok(())
}

/// v1's `None`-or-string of a proof column.
pub(crate) fn proof_json(p: Proof) -> Value {
    if p == Proof::None { Value::Null } else { Value::from(p.v1()) }
}

pub(crate) fn mate_json(m: u16) -> Value {
    if m == NO_MATE { Value::Null } else { Value::from(m) }
}

pub(crate) fn slack_opt(s: u8) -> Option<u8> {
    (s != NO_SLACK).then_some(s)
}

pub(crate) fn winner_word(white: bool) -> &'static str {
    if white { "WHITE" } else { "BLACK" }
}

pub(crate) fn winner_status(white: bool) -> Status {
    if white { Status::WhiteWin } else { Status::BlackWin }
}

pub(crate) fn obj(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

/// `_emit_closure_events(pos, **extra)` (CAS-7.1): the one `NODE_CLOSED`
/// door, with the closure as now written and the apply's attribution.
pub fn emit_closure(g: &dyn GraphRead, env: &mut ClimbEnv, id: PosId, extra: Vec<(String, Value)>) {
    let c = g.core(id);
    env.effects.node_closed(NodeClosed {
        pos: id,
        status: c.status(),
        closure: c.closure(),
        proof: c.proof(),
        source: env.attribution.source,
        provenance: env.attribution.provenance.clone(),
        extra,
    });
}

/// Parse a stored line into moves (`split()`).
pub(crate) fn split_line(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

/// `best_move` from a UCI string (`Move::NONE` when it cannot be encoded).
pub(crate) fn mv(s: &str) -> Move {
    Move::parse(s).unwrap_or(Move::NONE)
}

/// True when the closure kind is a decisive mate line (`MATE_PV` with a
/// decisive status).
pub(crate) fn is_mate_pv(status: Status, closure: Closure) -> bool {
    closure == Closure::MatePv && matches!(status, Status::WhiteWin | Status::BlackWin)
}
