//! The v2 side: what v2 holds and serves, read from any graph reader.
//!
//! Everything here is a pure function of a [`ViewSource`], so it runs
//! wherever the graph is: inside the follower's process (the store has one
//! writer and no read-only open, so a live shadow reads through the writer's
//! `Reader`), on a store opened by this tool when nothing else has it, or on
//! the golden fixture.  The follower's facts in the store's log give the
//! positions v1 touched and how far v2 has followed ([`log_tail`]).

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use av2_facts::Fact;
use av2_model::{Core, GraphRead, Move, PosId, Rng};
use av2_view::source::ViewSource;
use serde_json::Value;

use crate::compare::{Side, edges_of, id_of, key_of, row_of};
use crate::obs::Ids;

/// The opaque fact kind of the follower's cursor (`av2_server::mirror`).
pub const CURSOR_KIND: &str = "v1.cursor";

/// What v2 holds (and, for the keys in `bodies`, serves) for each key.
pub fn observe(src: &dyn ViewSource, keys: &[String], bodies: &HashSet<String>) -> Vec<Side> {
    let g = src.graph();
    keys.iter()
        .map(|k| match id_of(g, k) {
            None => Side::default(),
            Some(id) => {
                let row = row_of(g, id);
                let body = bodies.contains(k).then(|| {
                    let fen = row.get("fen").and_then(Value::as_str).unwrap_or("").to_string();
                    av2_view::api::api_query(src, &[("fen".to_string(), fen)]).body
                });
                Side { row: Some(row), edges: edges_of(g, id), body }
            }
        })
        .collect()
}

/// What decides a move for the side to move: `(status, mate_in, best known
/// eval)` of the child.
fn standing(c: &Core) -> (u8, Option<u16>, Option<i32>) {
    (c.status() as u8, c.mate(), av2_rules::conv::best_known_eval(c))
}

/// Do moves `a` and `b` of `key` lead to children that stand equal (a tie
/// that v1 and v2 may break differently, owner decision D3)?  `None` when
/// either move is not an edge of v2's position.
pub fn tie(g: &dyn GraphRead, key: &str, a: &str, b: &str) -> Option<bool> {
    let id = id_of(g, key)?;
    let (ma, mb) = (Move::parse(a).ok()?, Move::parse(b).ok()?);
    let mut buf = Vec::new();
    g.children(id, &mut buf);
    let ca = buf.iter().find(|e| e.mv == ma)?.child;
    let cb = buf.iter().find(|e| e.mv == mb)?.child;
    Some(standing(&g.core(ca)) == standing(&g.core(cb)))
}

/// The child move `mv` of `key` leads to in v2, with its status and `mate_in`.
pub fn best_child(g: &dyn GraphRead, key: &str, mv: &str) -> Option<crate::obs::BestChild> {
    let id = id_of(g, key)?;
    let m = Move::parse(mv).ok()?;
    let mut buf = Vec::new();
    g.children(id, &mut buf);
    let c = buf.iter().find(|e| e.mv == m)?.child;
    let core = g.core(c);
    Some(crate::obs::BestChild {
        mv: mv.into(),
        key: key_of(g, c),
        status: Some(core.status().v1().to_string()),
        mate_in: core.mate().map(i64::from),
    })
}

/// `n` distinct keys drawn uniformly over v2's ids (deterministic in `seed`).
pub fn random_keys(g: &dyn GraphRead, n: usize, seed: u64) -> Vec<String> {
    let len = g.len();
    if len == 0 {
        return Vec::new();
    }
    let mut rng = Rng::new(seed);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut tries = 0usize;
    while out.len() < n.min(len as usize) && tries < n * 4 + 16 {
        tries += 1;
        let id = PosId(rng.below(len));
        if seen.insert(id) {
            let k = key_of(g, id);
            if !k.is_empty() {
                out.push(k);
            }
        }
    }
    out
}

/// The keys on the line a root's arrows follow, `plies` deep from the root
/// (included): at each position the backed move, else the best move.
pub fn main_line(g: &dyn GraphRead, root_key: &str, plies: usize) -> Vec<String> {
    let mut out = Vec::new();
    let Some(mut id) = id_of(g, root_key) else { return out };
    let mut seen = HashSet::new();
    let mut buf = Vec::new();
    for _ in 0..=plies {
        if !seen.insert(id) {
            break;
        }
        out.push(key_of(g, id));
        let c = g.core(id);
        let mv = if c.backed_move.is_none() { c.best_move } else { c.backed_move };
        if mv.is_none() {
            break;
        }
        buf.clear();
        g.children(id, &mut buf);
        match buf.iter().find(|e| e.mv == mv) {
            Some(e) => id = e.child,
            None => break,
        }
    }
    out
}

/// The parents of `keys` in v2 (where a climb from them lands first).
pub fn parents(g: &dyn GraphRead, keys: &[String], cap: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = keys.iter().cloned().collect();
    let mut buf = Vec::new();
    for k in keys {
        let Some(id) = id_of(g, k) else { continue };
        buf.clear();
        g.parents(id, &mut buf);
        for p in &buf {
            let pk = key_of(g, *p);
            if out.len() < cap && seen.insert(pk.clone()) {
                out.push(pk);
            }
        }
    }
    out
}

/// What the follower's facts in the store's log say.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LogTail {
    /// The newest cursor: how far v2 has applied v1's tables.
    pub cursor: Option<Ids>,
    /// Keys v1 searched (ingest jobs) or created, newest first, since the
    /// cut-off, without duplicates.
    pub touched: Vec<String>,
}

/// Parse the follower's cursor JSON (`{"edge": {"last": N, ...}, "job":
/// ..., "event": ..., "at_unix": T}`).
pub fn parse_cursor(text: &str) -> Option<Ids> {
    let v: Value = serde_json::from_str(text).ok()?;
    let last = |t: &str| v.get(t).and_then(|x| x.get("last")).and_then(Value::as_u64);
    Some(Ids { edge: last("edge")?, job: last("job")?, event: last("event")?, at_unix: v.get("at_unix").and_then(Value::as_u64)? })
}

/// Read the newest frames of the store's log (newest segment first) until
/// a cursor older than `since_unix`, or `max_keys` touched keys, is reached.
/// Reading the log needs no lock: frames are appended and checksummed, a
/// torn tail is skipped.
pub fn log_tail(store_dir: &Path, since_unix: u64, max_keys: usize) -> Result<LogTail, String> {
    let mut out = LogTail::default();
    let mut seen = HashSet::new();
    for sub in ["log", "archive"] {
        let dir = store_dir.join(sub);
        if !dir.exists() {
            continue;
        }
        let segs = av2_store::log::scan(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for s in segs.iter().rev() {
            let r = av2_store::log::read_segment(&s.path).map_err(|e| format!("{}: {e}", s.path.display()))?;
            for &(at, len) in r.frames.iter().rev() {
                let Some(fr) = av2_store::log::parse_body(&r.data[at..at + len]) else { continue };
                let Ok(facts) = av2_facts::decode_all(fr.facts) else { continue };
                for f in facts.iter().rev() {
                    let key = match f {
                        Fact::Opaque(o) if o.kind == CURSOR_KIND => {
                            if let Some(ids) = parse_cursor(&o.data.0) {
                                if ids.at_unix < since_unix {
                                    return Ok(out);
                                }
                                if out.cursor.is_none() {
                                    out.cursor = Some(ids);
                                }
                            }
                            None
                        }
                        Fact::SearchLanded(l) => Some(&l.position),
                        Fact::PositionCreated(p) => Some(&p.key),
                        _ => None,
                    };
                    if let Some(k) = key
                        && seen.insert(k.clone())
                    {
                        out.touched.push(k.clone());
                    }
                    if out.touched.len() >= max_keys && out.cursor.is_some() {
                        return Ok(out);
                    }
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_follower_cursor() {
        let c =
            r#"{"edge":{"last":12,"holes":[[10,5]]},"job":{"last":7,"holes":[]},"event":{"last":3,"holes":[]},"polls":9,"at_unix":1700}"#;
        assert_eq!(parse_cursor(c), Some(Ids { edge: 12, job: 7, event: 3, at_unix: 1700 }));
        assert_eq!(parse_cursor("{}"), None);
    }
}
