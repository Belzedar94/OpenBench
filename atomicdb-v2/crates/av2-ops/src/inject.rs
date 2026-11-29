//! Rehearsals only: commit hand-written lines to a stopped store, one batch
//! per line, so that the rollback path can be rehearsed end to end before
//! v2's worker protocol accepts real submits.  Never point it at a
//! production store: what it writes is indistinguishable from accepted
//! facts.
//!
//! Lines (JSON):
//!
//! ```text
//! {"position": "<canonical FEN>"}            create the position (key = sha256 of the FEN),
//!                                             with a PositionCreated fact; a no-op if it exists
//! {"kind": "search_landed", "code": 4, "fact": {...}}   any fact, as `to_json_line` /
//!                                                       `av2-replay dump` writes it
//! ```

use av2_facts::{Fact, PositionCreated};
use av2_model::{Core, GraphRead, GraphWrite, Key};
use serde_json::Value;
use std::io::BufRead;
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Injected {
    pub batches: u64,
    pub positions_created: u64,
    pub facts: u64,
    pub first_seq: u64,
    pub last_seq: u64,
}

pub fn inject(db: &Path, input: &Path) -> Result<Injected, String> {
    let mut store = crate::rollback::open_quiet(db)?;
    let f = std::fs::File::open(input).map_err(|e| format!("{}: {e}", input.display()))?;
    let mut r = Injected::default();
    for (n, line) in std::io::BufReader::new(f).lines().enumerate() {
        let line = line.map_err(|e| e.to_string())?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let v: Value = serde_json::from_str(line).map_err(|e| format!("line {}: {e}", n + 1))?;
        let mut b = store.batch();
        let mut facts: Vec<Fact> = Vec::new();
        if let Some(fen) = v.get("position").and_then(Value::as_str) {
            let key = Key::of_canonical_fen(fen);
            let fp = key.fingerprint();
            if b.lookup(&fp).is_none() {
                let mut c = Core::default();
                if fen.split(' ').nth(1) == Some("b") {
                    c.set_flag(av2_model::record::F_BLACK_TO_MOVE, true);
                }
                let id = b.create(fp, Some(fen), c).map_err(|e| format!("line {}: {e}", n + 1))?;
                facts.push(Fact::PositionCreated(PositionCreated { id: id.0, key: key.to_hex(), fen: Some(fen.to_string()) }));
                r.positions_created += 1;
            }
        } else {
            let fact: Fact = serde_json::from_value(v).map_err(|e| format!("line {}: not a fact: {e}", n + 1))?;
            facts.push(fact);
        }
        if facts.is_empty() {
            continue;
        }
        r.facts += facts.len() as u64;
        let seq = store.commit(b, &av2_facts::encode_all(&facts)).map_err(|e| e.to_string())?;
        if r.first_seq == 0 {
            r.first_seq = seq;
        }
        r.last_seq = seq;
        r.batches += 1;
    }
    store.close().map_err(|e| e.to_string())?;
    Ok(r)
}
