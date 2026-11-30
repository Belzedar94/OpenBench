//! How a queue input goes into the log, and how the log rebuilds the queue.
//!
//! One fact per applied input: `Fact::Queue` (kind 11) whose payload is
//! `{"input": ..., "deltas": [...], "events": [...]}`.  The input is the
//! audit trail (and what a rule-change replay re-applies); the deltas are
//! what recovery applies, so rebuilding the queue needs neither the graph
//! nor the rules.  Logs written before kind 11 existed carried the same
//! payload as `Fact::Opaque { kind: "queue.v1" }`; `decode` still reads them.

use crate::apply::Applied;
use crate::input::Input;
use crate::state::{Delta, Event, QueueState};
use av2_facts::{Fact, RawJson};
use serde::{Deserialize, Serialize};

/// The `Opaque` kind of queue facts before kind 11.
pub const LEGACY_KIND: &str = "queue.v1";

#[derive(Serialize, Deserialize)]
struct Record<'a> {
    input: std::borrow::Cow<'a, Input>,
    deltas: std::borrow::Cow<'a, [Delta]>,
    #[serde(default)]
    events: std::borrow::Cow<'a, [Event]>,
}

/// The fact to log for an applied input.
pub fn record(input: &Input, applied: &Applied) -> Fact {
    let r = Record {
        input: std::borrow::Cow::Borrowed(input),
        deltas: std::borrow::Cow::Borrowed(&applied.deltas),
        events: std::borrow::Cow::Borrowed(&applied.events),
    };
    Fact::Queue(RawJson(serde_json::to_string(&r).expect("queue record serialises")))
}

/// Decode a queue fact: `(input, deltas)`.  `None` for any other fact.
pub fn decode(fact: &Fact) -> Option<Result<(Input, Vec<Delta>), String>> {
    let text = match fact {
        Fact::Queue(raw) => &raw.0,
        Fact::Opaque(o) if o.kind == LEGACY_KIND => &o.data.0,
        _ => return None,
    };
    Some(serde_json::from_str::<Record>(text).map(|r| (r.input.into_owned(), r.deltas.into_owned())).map_err(|e| e.to_string()))
}

/// The cut-over import of a whole queue as facts of at most about
/// `max_bytes` each (a log frame holds 16 MB): `state.import_deltas()` cut
/// into `Input::Import { part, parts }` records.  Part 0 starts with
/// `Delta::Reset`, so replaying the facts in order over any state gives
/// `state` (same digest); replaying them again is harmless.  A single delta
/// larger than `max_bytes` is an error (it cannot be logged).
pub fn import_facts(state: &QueueState, now: crate::consts::Ms, note: &str, max_bytes: usize) -> Result<Vec<Fact>, String> {
    let mut chunks: Vec<Vec<Delta>> = vec![Vec::new()];
    let mut size = 0usize;
    // Room for the record's own keys and the input.
    let budget = max_bytes.saturating_sub(512 + note.len());
    for d in state.import_deltas() {
        let n = serde_json::to_string(&d).map_err(|e| e.to_string())?.len() + 1;
        if n > budget {
            return Err(format!("one queue delta of {n} bytes is larger than a frame ({budget} bytes)"));
        }
        if size + n > budget && !chunks.last().unwrap().is_empty() {
            chunks.push(Vec::new());
            size = 0;
        }
        chunks.last_mut().unwrap().push(d);
        size += n;
    }
    let parts = chunks.len() as u32;
    Ok(chunks
        .into_iter()
        .enumerate()
        .map(|(i, deltas)| {
            let input = Input::Import { now, part: i as u32, parts, note: note.to_string() };
            let r = Record {
                input: std::borrow::Cow::Owned(input),
                deltas: std::borrow::Cow::Owned(deltas),
                events: std::borrow::Cow::Owned(Vec::new()),
            };
            Fact::Queue(RawJson(serde_json::to_string(&r).expect("queue record serialises")))
        })
        .collect())
}

/// `Some((part, parts))` if `fact` is a record of the cut-over import.
pub fn import_part(fact: &Fact) -> Option<(u32, u32)> {
    match decode(fact)? {
        Ok((Input::Import { part, parts, .. }, _)) => Some((part, parts)),
        _ => None,
    }
}

/// Replay the queue facts of a log onto a state (recovery after the last
/// queue snapshot).  Other facts are skipped.  Returns how many were applied.
pub fn replay<'a>(state: &mut QueueState, facts: impl IntoIterator<Item = &'a Fact>) -> Result<usize, String> {
    let mut n = 0;
    for f in facts {
        if let Some(r) = decode(f) {
            let (_, deltas) = r?;
            state.apply_deltas(&deltas);
            n += 1;
        }
    }
    Ok(n)
}
