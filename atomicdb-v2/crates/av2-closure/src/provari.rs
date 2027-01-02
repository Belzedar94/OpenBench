//! A checked provari proof, writer side (`docs/specs/provari-certificates.md`,
//! "What the tree gets").  The check itself is a preparer
//! (`av2_prepare::provari_check`); this module writes what the accepted
//! proof says.
//!
//! - An open position closes as `closure = SOLVE`, `proof = PROVARI`, the win
//!   of the proof's attacker, whoever is to move: with the other side to move
//!   the proof has every reply.  `mate_in` = `M<=moves` (in plies) or, when its
//!   lines may end in the tablebases, no mate distance.  The highest 50-move
//!   counter that the check names is its margin, so that the positions above
//!   close with it and not when the proof's rows are written, up to a minute
//!   later (math_god, 2-Jan-2027).
//! - A position already won by the attacker takes the proof's bound when it
//!   is lower than the one it holds (or it holds none), as a PROVARI closure
//!   of the same status; otherwise the proof is recorded and changes nothing
//!   (but the length kept of an older proof, `av2_rules::read::proof_length`,
//!   when it is lower than that).
//!   TERMINAL and TB closures are never touched.
//! - A position closed otherwise (a draw, the other side's win) is not
//!   changed: the proof is refused with the reason, for a human to look at.
//!
//! Every outcome is logged (`PROVARI_ACCEPTED`, `PROVARI_REJECTED`) with the
//! provari version, commit and sha256 that checked it and the stored proof's
//! blob, so the closures of a release can be listed and checked again.  The
//! caller runs it under `SOLVE` attribution.

use crate::{Out, Result, emit_closure, key_hex, winner_status, winner_word};
use av2_model::record::{F_EXPANDED, NO_MATE, NO_SLACK};
use av2_model::{BlobRef, Closure, GraphWrite, PosId, Proof};
use av2_prepare::provari_check::Report;
use av2_rules::climb::{ClimbEnv, climb};
use av2_rules::conv::{CLOCK_SLACK_MAX, closure_is_independent, mate_moves_to_plies};
use av2_rules::read::{by_provari, proof_length, set_proof_length};
use serde_json::{Value, json};

/// The account of the operator's own proof files (`/admin/proof-file`).
pub const OPERATOR: &str = "AtomicDB";
/// `source` in the events of its proofs and of those the workers make after a
/// search: they come by the ten thousand, and the page of everybody's uploads
/// leaves them out.
pub const OPERATOR_SOURCE: &str = "operator";
pub const WORKER_SOURCE: &str = "worker";

/// The `source` of a proof sent by `account`; none for one that somebody
/// uploaded.
pub fn source_of(account: &str, worker: bool) -> Option<&'static str> {
    if account == OPERATOR { Some(OPERATOR_SOURCE) } else { worker.then_some(WORKER_SOURCE) }
}

/// One accepted proof as the writer receives it.
#[derive(Clone, Debug, PartialEq)]
pub struct ProvariProof<'a> {
    pub pos: PosId,
    pub report: &'a Report,
    /// The `.pvr` bytes in the blob arena.
    pub blob: BlobRef,
    pub account: &'a str,
    /// Made by a worker of the account after a search.
    pub worker: bool,
}

/// What the proof did to the tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProvariSummary {
    /// The open position closed.
    pub closed: bool,
    /// A closed position took the proof's lower bound.
    pub improved: bool,
    /// Why the proof was refused (nothing written but the event).
    pub rejected: Option<String>,
    /// The position's `mate_in` afterwards (plies).
    pub mate_in: Option<u16>,
}

fn provenance(p: &ProvariProof) -> Vec<(String, Value)> {
    let r = p.report;
    vec![
        ("provari_version".into(), json!(r.version)),
        ("provari_commit".into(), json!(r.commit)),
        ("provari_sha256".into(), json!(r.sha256)),
        ("moves".into(), json!(r.moves)),
        ("tablebases".into(), json!(r.tablebases)),
        ("positions".into(), json!(r.positions)),
        ("proof_blob".into(), json!(p.blob.0)),
        ("account".into(), json!(p.account)),
    ]
}

fn payload(key: String, p: &ProvariProof, extra: Vec<(&str, Value)>) -> Value {
    let r = p.report;
    let mut m = serde_json::Map::new();
    m.insert("key".into(), json!(key));
    m.insert("attacker".into(), json!(winner_word(r.attacker_white)));
    for (k, v) in provenance(p) {
        m.insert(k, v);
    }
    if let Some(source) = source_of(p.account, p.worker) {
        m.insert("source".into(), json!(source));
    }
    m.insert("won_positions".into(), json!(r.won_positions));
    m.insert("highest_counter".into(), r.highest_counter.map(Value::from).unwrap_or(Value::Null));
    m.insert("bytes".into(), json!(r.bytes));
    m.insert("seconds".into(), json!((r.seconds * 1e4).round() / 1e4));
    for (k, v) in extra {
        m.insert(k.into(), v);
    }
    Value::Object(m)
}

/// Apply an accepted proof to `p.pos`, then climb from it when it changed.
pub fn apply_provari(g: &mut dyn GraphWrite, env: &mut ClimbEnv, out: &mut Out, p: &ProvariProof) -> Result<ProvariSummary> {
    let key = key_hex(g, p.pos);
    let r = p.report;
    let mut c = g.core(p.pos);
    let stm_white = !c.black_to_move();
    let win = winner_status(r.attacker_white);
    // The bound in plies (`_mate_moves_to_plies`); none when a line may end
    // in the tablebases.
    let plies = r.bound().map(|m| mate_moves_to_plies(m as i64, r.attacker_white, stm_white).min(NO_MATE as i64 - 1) as u16);
    let margin = r.highest_counter.map(|n| n.min(CLOCK_SLACK_MAX.into()) as u8);
    let mut s = ProvariSummary::default();
    let refuse = |out: &mut Out, s: &mut ProvariSummary, reason: String| {
        out.event("PROVARI_REJECTED", payload(key.clone(), p, vec![("reason", json!(reason)), ("stage", json!("tree"))]));
        s.rejected = Some(reason);
    };
    if c.is_open() {
        c.set_status(win, Closure::Solve, Proof::Provari);
        c.mate_in = plies.unwrap_or(NO_MATE);
        c.clock_slack = margin.unwrap_or(NO_SLACK);
        g.put_core(p.pos, c)?;
        set_proof_length(g, p.pos, plies)?;
        let mut extra = provenance(p);
        extra.push(("mate_in".into(), plies.map(Value::from).unwrap_or(Value::Null)));
        emit_closure(g, env, p.pos, extra);
        s.closed = true;
    } else if c.status() != win {
        let reason = format!("the position is closed as {}; the proof says {} wins", c.status().v1(), winner_word(r.attacker_white));
        refuse(out, &mut s, reason);
        return Ok(s);
    } else if !matches!(c.closure(), Closure::Terminal | Closure::Tb) && plies.is_some_and(|b| c.mate().is_none_or(|m| b < m)) {
        // The margin of a closure without a proof of its own goes with it.
        let own = if closure_is_independent(&c) { c.slack() } else { None };
        c.clock_slack = own.max(margin).unwrap_or(NO_SLACK);
        c.set_status(win, Closure::Solve, Proof::Provari);
        c.mate_in = plies.unwrap();
        g.put_core(p.pos, c)?;
        set_proof_length(g, p.pos, plies)?;
        s.improved = true;
    } else if by_provari(&c) && plies.is_some_and(|b| proof_length(g, p.pos, &c).is_none_or(|own| b < own)) {
        // Shorter than its proof so far, not than the mate it shows.
        set_proof_length(g, p.pos, plies)?;
    }
    s.mate_in = g.core(p.pos).mate();
    let outcome = if s.closed {
        "closed"
    } else if s.improved {
        "improved"
    } else {
        "unchanged"
    };
    out.event(
        "PROVARI_ACCEPTED",
        payload(
            key,
            p,
            vec![
                ("outcome", json!(outcome)),
                ("status", json!(win.v1())),
                ("mate_in", s.mate_in.map(Value::from).unwrap_or(Value::Null)),
                // Any 50-move margin the position holds now is a proof's
                // (`proof_rows`: `root_margin`).
                ("margin_proved", json!(true)),
            ],
        ),
    );
    if s.closed || s.improved {
        climb(g, &[p.pos], &[p.pos], env)?;
    }
    Ok(s)
}

/// Work out the mate length of positions closed by a proof again, after
/// marking those said to have all their moves as such, and climb.  Returns
/// how many got a new length.
pub fn shorten(g: &mut dyn GraphWrite, env: &mut ClimbEnv, rows: &[(PosId, bool)]) -> Result<u64> {
    let mut had = Vec::new();
    for &(pos, whole) in rows {
        let mut c = g.core(pos);
        if !by_provari(&c) {
            continue;
        }
        had.push((pos, c.mate()));
        if whole && !c.expanded() {
            c.set_flag(F_EXPANDED, true);
            g.put_core(pos, c)?;
        }
    }
    let seeds: Vec<PosId> = had.iter().map(|r| r.0).collect();
    if !seeds.is_empty() {
        climb(g, &seeds, &seeds, env)?;
    }
    Ok(had.iter().filter(|r| g.core(r.0).mate() != r.1).count() as u64)
}
