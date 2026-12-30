//! The closings (`NODE_CLOSED`), packed.
//!
//! Five events of six are closings, 7 million a day.  Until 29-Dec-2026 each
//! was two rows of text, one in `db_event` and one in `closure_provenance`,
//! both with the 64 letters of the key: 110 of the 126 GB of `meta.sqlite`.
//! Now it is one row of `closing`, with the key in 32 bytes and everything
//! that repeats (result, proof, source, account, engine) in `closing_kind`.
//!
//! The ids are `db_event`'s: one numbering for both tables.  The closings
//! written before stay where they are until [`crate::compact`] packs them, so
//! every reader asks both tables.

use crate::query::{Event, Provenance, Result};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;

/// The kind of the event.
pub const NODE_CLOSED: &str = "NODE_CLOSED";

/// What a `NODE_CLOSED` payload says, ready for a row.
#[derive(Clone, Debug, PartialEq)]
pub struct Closing {
    pub key: [u8; 32],
    pub status: String,
    pub closure: String,
    pub source: String,
    pub mate_in: Option<i64>,
    /// The other fields of the payload (tablebases, certificates), as JSON.
    pub extra: Option<String>,
}

/// Who closed it: what only the provenance has.
#[derive(Clone, Copy, Debug, Default)]
pub struct By<'a> {
    pub proof: &'a str,
    pub account: &'a str,
    pub engine_sha: &'a str,
}

/// A key as the 32 bytes a row keeps.
pub fn key_bytes(hex: &str) -> Option<[u8; 32]> {
    let key = hex::decode(hex).ok()?.try_into().ok()?;
    (hex::encode(key) == hex).then_some(key)
}

impl Closing {
    /// `None` when the payload is not one [`Closing::payload`] gives back.
    pub fn of(payload: Value) -> Option<Closing> {
        let Value::Object(mut rest) = payload else { return None };
        let mut text = |name: &str| match rest.remove(name) {
            Some(Value::String(s)) => Some(s),
            _ => None,
        };
        let (key, status, closure, source) = (text("key")?, text("status")?, text("closure")?, text("source")?);
        let mate_in = rest.get("mate_in").and_then(Value::as_i64);
        if mate_in.is_some() {
            rest.remove("mate_in");
        }
        let extra = (!rest.is_empty()).then(|| Value::Object(rest).to_string());
        Some(Closing { key: key_bytes(&key)?, status, closure, source, mate_in, extra })
    }

    pub fn payload(&self) -> Value {
        let mut p = self.extra.as_deref().and_then(|x| serde_json::from_str(x).ok()).unwrap_or_else(|| serde_json::json!({}));
        p["key"] = hex::encode(self.key).into();
        p["status"] = self.status.as_str().into();
        p["closure"] = self.closure.as_str().into();
        p["source"] = self.source.as_str().into();
        if let Some(n) = self.mate_in {
            p["mate_in"] = n.into();
        }
        p
    }

    pub fn insert(&self, c: &Connection, id: i64, ts: i64, kind: i64, task: Option<i64>) -> Result<()> {
        c.prepare_cached("INSERT INTO closing(id, ts, key, kind, mate_in, task_id, extra) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?
            .execute(params![id, ts, self.key, kind, self.mate_in, task, self.extra])?;
        Ok(())
    }
}

/// The row of `closing_kind` for these words, added when it is new.
pub fn kind_of(c: &Connection, x: &Closing, by: &By) -> Result<i64> {
    let words = params![x.status, x.closure, by.proof, x.source, by.account, by.engine_sha];
    let known = c
        .prepare_cached(
            "SELECT id FROM closing_kind
             WHERE status = ?1 AND closure = ?2 AND proof = ?3 AND source = ?4 AND account = ?5 AND engine_sha = ?6",
        )?
        .query_row(words, |r| r.get(0))
        .optional()?;
    if let Some(id) = known {
        return Ok(id);
    }
    c.prepare_cached("INSERT INTO closing_kind(status, closure, proof, source, account, engine_sha) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?
        .execute(words)?;
    Ok(c.last_insert_rowid())
}

/// What the searches of an account closed in some time (`solved_hour`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Solved {
    pub n: u64,
    /// The longest mate among them, in plies; 0: none had one.
    pub mate: u64,
    /// The position of that mate.
    pub key: [u8; 32],
}

impl Solved {
    pub fn add(&mut self, x: &Closing) {
        let mate = x.mate_in.unwrap_or(0).unsigned_abs();
        if self.n == 0 || mate > self.mate {
            (self.mate, self.key) = (mate, x.key);
        }
        self.n += 1;
    }

    pub fn key_hex(&self) -> String {
        hex::encode(self.key)
    }

    /// Adds these to the hour's row of the account.
    pub fn save(&self, c: &Connection, account: &str, hour: i64) -> Result<()> {
        c.prepare_cached(
            "INSERT INTO solved_hour(account, hour, n, mate, key) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (account, hour) DO UPDATE SET
                 n = n + excluded.n,
                 key = CASE WHEN excluded.mate > mate THEN excluded.key ELSE key END,
                 mate = MAX(mate, excluded.mate)",
        )?
        .execute(params![account, hour, self.n as i64, self.mate as i64, self.key])?;
        Ok(())
    }
}

/// The number of the next event, in either table.
pub fn next_event(c: &Connection) -> Result<i64> {
    c.prepare_cached("SELECT 1 + MAX(IFNULL((SELECT MAX(id) FROM db_event), 0), IFNULL((SELECT MAX(id) FROM closing), 0))")?
        .query_row([], |r| r.get(0))
}

/// `closing` first: SQLite must not go through the kinds.
const ROWS: &str = "SELECT c.id, c.ts, c.key, k.status, k.closure, k.source, c.mate_in, c.extra
     FROM closing c CROSS JOIN closing_kind k ON k.id = c.kind";
/// Finds a key through the index `closing_key`.
const OF_KEY: &str = "substr(c.key, 1, 8) = substr(?1, 1, 8) AND c.key = ?1";

fn event(r: &Row<'_>) -> rusqlite::Result<Event> {
    let x = Closing { key: r.get(2)?, status: r.get(3)?, closure: r.get(4)?, source: r.get(5)?, mate_in: r.get(6)?, extra: r.get(7)? };
    Ok(Event {
        id: r.get::<_, i64>(0)? as u64,
        ts: r.get(1)?,
        kind: NODE_CLOSED.into(),
        key: Some(hex::encode(x.key)),
        payload: x.payload(),
    })
}

/// The latest closings, newest first.
pub fn latest(c: &Connection, limit: usize) -> Result<Vec<Event>> {
    c.prepare_cached(&format!("{ROWS} ORDER BY c.ts DESC, c.id DESC LIMIT ?1"))?.query_map([limit as i64], event)?.collect()
}

/// The closings of one position, newest first.
pub fn of_key(c: &Connection, key: &str, limit: usize) -> Result<Vec<Event>> {
    let Some(key) = key_bytes(key) else { return Ok(Vec::new()) };
    c.prepare_cached(&format!("{ROWS} WHERE {OF_KEY} ORDER BY c.ts DESC, c.id DESC LIMIT ?2"))?
        .query_map(params![key, limit as i64], event)?
        .collect()
}

/// Who closed a position last.  By the number and not the time: the check of
/// an uploaded proof carries the time it began.
pub fn provenance(c: &Connection, key: &str) -> Result<Option<Provenance>> {
    let Some(bytes) = key_bytes(key) else { return Ok(None) };
    c.prepare_cached(&format!(
        "SELECT c.ts, k.status, k.closure, k.proof, k.source, c.task_id, k.account, k.engine_sha
         FROM closing c CROSS JOIN closing_kind k ON k.id = c.kind WHERE {OF_KEY} ORDER BY c.id DESC LIMIT 1"
    ))?
    .query_row([bytes], |r| {
        Ok(Provenance {
            key: key.to_string(),
            closed_at: r.get(0)?,
            status: r.get(1)?,
            closure: r.get(2)?,
            proof: r.get(3)?,
            source: r.get(4)?,
            task_id: r.get::<_, Option<i64>>(5)?.map(|x| x as u64),
            account: r.get(6)?,
            engine_sha: r.get(7)?,
        })
    })
    .optional()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_comes_back_as_it_was_or_is_refused() {
        let key = "ab".repeat(32);
        let base = serde_json::json!({"key": key, "status": "WHITE_WIN", "closure": "TB", "source": "USER"});
        let mut full = base.clone();
        full["mate_in"] = 7.into();
        full["dtz"] = Value::Null;
        full["own_tables"] = true.into();
        let mut unknown = base.clone();
        unknown["mate_in"] = Value::Null;
        for p in [base.clone(), full, unknown] {
            assert_eq!(Closing::of(p.clone()).unwrap().payload(), p);
        }
        for (field, value) in [("key", "AB".repeat(32)), ("key", "ab".into())] {
            let mut p = base.clone();
            p[field] = value.into();
            assert_eq!(Closing::of(p), None);
        }
        assert_eq!(Closing::of(serde_json::json!({"key": key, "status": "DRAW", "closure": "TB"})), None);
    }

    /// The tables hold 160 million rows: every question goes through an index.
    #[test]
    fn no_question_reads_the_whole_table() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::schema::SCHEMA).unwrap();
        let plan = |sql: String| -> String {
            let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let n = st.parameter_count();
            let rows = st.query_map(rusqlite::params_from_iter(vec![1i64; n]), |r| r.get::<_, String>(3)).unwrap();
            rows.collect::<rusqlite::Result<Vec<_>>>().unwrap().join("; ")
        };
        let of_key = plan(format!("{ROWS} WHERE {OF_KEY} ORDER BY c.ts DESC, c.id DESC LIMIT ?2"));
        assert!(of_key.starts_with("SEARCH c USING INDEX closing_key"), "{of_key}");
        let latest = plan(format!("{ROWS} ORDER BY c.ts DESC, c.id DESC LIMIT ?1"));
        assert!(latest.starts_with("SCAN c USING INDEX closing_ts"), "{latest}");
        let since = plan("SELECT kind, COUNT(*) FROM closing WHERE ts >= ?1 GROUP BY kind".into());
        assert!(since.starts_with("SEARCH closing USING COVERING INDEX closing_ts"), "{since}");
    }
}
