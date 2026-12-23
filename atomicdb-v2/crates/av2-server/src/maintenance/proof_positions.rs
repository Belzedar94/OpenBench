//! The positions of the accepted provari proofs, written into the tree
//! (jean, 23-Dec-2026: every position of a proof, up to a maximum).
//!
//! An accepted upload closes its own position at once (`av2_closure::provari`)
//! and is logged (`PROVARI_ACCEPTED`).  This job looks for accepted uploads
//! without a [`EVENT`] receipt, oldest first, walks the stored proof off the
//! writer (`av2_prepare::provari_walk`) and writes its positions from the ends
//! up, [`Config::part`] rows a writer input (`av2_closure::proof_rows`).  A
//! proof with more than [`Config::most`] positions with the winner to move is
//! written from its root down to that many.
//!
//! A run cut by a restart leaves no receipt: the next one starts the proof
//! again and finds the rows already there.  A proof that cannot be walked gets
//! a receipt with the reason, and is not tried again.

use super::{Ctx, MaintInput, MaintOutput, read};
use av2_closure::proof_rows::{ProofRow, RowsOut};
use av2_expand::NewPosition;
use av2_model::{BlobRef, Key, Move, PosId, Status};
use av2_prepare::provari_walk::{How, Listing, uci, walk};
use av2_rules::exact::{Board, edge_slack};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

/// The receipt of a written proof.
pub const EVENT: &str = "PROOF_POSITIONS";

#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Positions with the winner to move written per proof.
    pub most: usize,
    /// Positions a proof may have to be walked at all (its memory).
    pub walk: usize,
    /// Rows a writer input.
    pub part: usize,
    /// Positions already in the tree a writer input may change: each is
    /// climbed from.
    pub climbs: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config { most: 1_000_000, walk: 4_000_000, part: 500, climbs: 4 }
    }
}

/// The rows of one proof, shared with the writer.
pub struct Rows(pub Vec<ProofRow>);

impl std::fmt::Debug for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} rows", self.0.len())
    }
}

/// One part of a proof for the writer: `rows[from..to]`.
#[derive(Clone, Debug)]
pub struct Part {
    pub win: Status,
    pub rows: Arc<Rows>,
    pub from: usize,
    pub to: usize,
    /// The positions of the earlier rows this part leads to.
    pub known: Vec<(u32, PosId)>,
    pub proof: BlobRef,
    pub climbs: usize,
}

/// The listing as rows, children before parents, each with its bound and its
/// margin.  Every line of a listing shortens the win, so the length orders it.
pub fn rows(l: &Listing, tables: bool) -> Result<Vec<ProofRow>, String> {
    let length = |i: usize| l.rows[i].step.map_or(0, |s| s.length);
    let rank = |i: usize| match l.rows[i].step {
        Some(s) => 2 * s.length,
        None => 2 * l.rows[i].next.iter().map(|(_, j)| length(*j)).max().unwrap_or(0) + 1,
    };
    let mut order: Vec<usize> = (0..l.rows.len()).collect();
    order.sort_by_key(|&i| rank(i));
    let mut at = vec![0u32; order.len()];
    let mut out: Vec<ProofRow> = Vec::with_capacity(order.len());
    for (new, &old) in order.iter().enumerate() {
        at[old] = new as u32;
        let r = &l.rows[old];
        let mv = |m: &str| Move::parse(m).map_err(|_| format!("move {m}"));
        let next: Vec<(Move, u32)> = r.next.iter().map(|(m, j)| Ok((mv(m)?, at[*j]))).collect::<Result<_, String>>()?;
        if next.iter().any(|(_, j)| *j as usize >= new) {
            return Err(format!("{}: a move does not shorten the win", r.fen));
        }
        let kid = |j: u32| &out[j as usize];
        let (mate, slack) = match r.step {
            Some(s) => {
                let mate = match (s.how, next.first()) {
                    (How::Table, _) => None,
                    (How::Move, Some((_, j))) => kid(*j).mate.map(|m| m + 1),
                    // Without its move listed, or won in two by a check: the
                    // tables may have ended a line of it.
                    (How::Move | How::InTwo, _) if tables => None,
                    _ => Some((2 * s.length).saturating_sub(1).min(u32::from(u16::MAX) - 1) as u16),
                };
                (mate, s.holds.min(100) as u8)
            }
            None => {
                let board = Board::parse(&r.fen).ok_or("a bad board")?;
                let mate = next.iter().map(|(_, j)| kid(*j).mate).collect::<Option<Vec<u16>>>().and_then(|m| m.into_iter().max());
                let slack = next.iter().map(|(m, j)| edge_slack(board.is_zeroing(*m), Some(kid(*j).slack))).min();
                (mate.map(|m| m + 1), slack.unwrap_or(0))
            }
        };
        let best = r.step.and_then(|s| s.mv).map(uci);
        let best = best.as_deref().map(mv).transpose()?.unwrap_or(Move::NONE);
        let new = NewPosition { key: Key::of_canonical_fen(&r.fen), fen: r.fen.clone(), terminal: None };
        out.push(ProofRow { new, mate, slack, best, whole: r.step.is_none() && !next.is_empty(), next });
    }
    Ok(out)
}

pub struct ProofPositions {
    pub cfg: Config,
    tables: Option<av2_tb::Tablebases>,
}

impl ProofPositions {
    pub fn new(cfg: Config, tables: Option<av2_tb::Tablebases>) -> ProofPositions {
        ProofPositions { cfg, tables: tables.filter(|t| t.is_open()) }
    }

    /// Write every accepted proof that has no receipt.
    pub fn run(&self, ctx: &Ctx) -> Result<String, String> {
        let Some(log) = ctx.host.log() else { return Ok("no event log".into()) };
        let now = ctx.host.now_ms();
        let done: HashSet<i64> =
            log.since(EVENT, None, 0, now)?.iter().filter_map(|e| e.payload.get("accepted").and_then(Value::as_i64)).collect();
        let waiting: Vec<_> = log.since("PROVARI_ACCEPTED", None, 0, now)?.into_iter().filter(|e| !done.contains(&e.id)).collect();
        let mut last = String::new();
        for e in &waiting {
            if ctx.stopping() {
                return Err("stopping".into());
            }
            let t = Instant::now();
            let mut receipt = match self.write(ctx, &e.payload) {
                Ok(v) => v,
                Err(_) if ctx.stopping() => return Err("stopping".into()),
                Err(e) => json!({"error": e}),
            };
            receipt["accepted"] = json!(e.id);
            receipt["key"] = e.payload.get("key").cloned().unwrap_or(Value::Null);
            receipt["seconds"] = json!((t.elapsed().as_secs_f64() * 10.0).round() / 10.0);
            last = receipt.to_string();
            eprintln!("av2-server: proof positions: {last}");
            ctx.submit(MaintInput::Record { now: ctx.host.now_ms(), kind: EVENT.into(), payload: receipt })?;
            ctx.metrics.checked.inc(1);
        }
        Ok(format!("{} proofs written {last}", waiting.len()))
    }

    fn write(&self, ctx: &Ctx, accepted: &Value) -> Result<Value, String> {
        let blob = BlobRef(accepted.get("proof_blob").and_then(Value::as_u64).ok_or("the event names no proof")?);
        let bytes = read(ctx.host, |g| g.blob(blob).map(|b| b.to_vec())).ok_or("the proof is not stored")?;
        let probe = |fen: &str, men: usize| self.tables.as_ref().and_then(|t| t.probe_wdl(fen, men));
        let w = walk(&bytes, self.tables.is_some().then_some(&probe), self.cfg.walk)?;
        let win = if w.attacker_white { Status::WhiteWin } else { Status::BlackWin };
        let tables = w.tablebases > 0;
        let l = w.list(self.cfg.most);
        drop(w);
        let (winner_rows, complete) = (l.winner_rows, l.complete);
        let rows = Arc::new(Rows(rows(&l, tables)?));
        drop(l);
        let mut ids: Vec<PosId> = Vec::with_capacity(rows.0.len());
        let mut sum = RowsOut::default();
        while ids.len() < rows.0.len() {
            let from = ids.len();
            let to = (from + self.cfg.part).min(rows.0.len());
            let mut known: Vec<(u32, PosId)> = rows.0[from..to]
                .iter()
                .flat_map(|r| r.next.iter().map(|(_, j)| *j))
                .filter(|j| (*j as usize) < from)
                .map(|j| (j, ids[j as usize]))
                .collect();
            known.sort_unstable();
            known.dedup();
            let part = Part { win, rows: rows.clone(), from, to, known, proof: blob, climbs: self.cfg.climbs };
            let out = match ctx.submit(MaintInput::ProofRows { now: ctx.host.now_ms(), part })? {
                MaintOutput::ProofRows(o) => o,
                other => return Err(format!("unexpected output {other:?}")),
            };
            if out.ids.is_empty() {
                return Err("the writer took no row".into());
            }
            ctx.metrics.written.inc(out.created + out.closed + out.improved);
            sum.created += out.created;
            sum.closed += out.closed;
            sum.improved += out.improved;
            sum.conflicts.extend(out.conflicts);
            ids.extend(out.ids);
        }
        let named: Vec<String> = sum.conflicts.iter().take(20).map(|&p| read(ctx.host, |g| super::hex_of(g, p))).collect();
        Ok(json!({"positions": rows.0.len(), "winner_positions": winner_rows, "complete": complete, "created": sum.created,
                  "closed": sum.closed, "improved": sum.improved, "conflicts": sum.conflicts.len(), "conflict_keys": named}))
    }
}
