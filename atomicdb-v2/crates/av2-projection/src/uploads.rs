//! The provari proofs that were sent, in memory: who sent which, and the
//! order of the lists of them.
//!
//! The list of an account's proofs read every proof ever sent for each page,
//! and since provari 0.12 the workers send tens of thousands a day: 12 to 28
//! seconds on 1-Jan-2027, with 190,000 of them.  Here each is 64 bytes, a page
//! sorts those, and only the rows it shows are read from the database.  The
//! events are never deleted; each call reads the ones since the last.

use crate::query::{HOUR_MS, Result};
use rusqlite::{Connection, params};
use std::cmp::Reverse;
use std::collections::HashMap;

/// One `PROVARI_ACCEPTED` or `PROVARI_REJECTED`.
#[derive(Clone, Copy)]
struct Upload {
    id: i64,
    ts: i64,
    /// The first half of the position's key, a SHA-256.
    place: u128,
    /// Positions in the proof; 0: a refused one, or not known.
    size: u64,
    /// Its length; 0: also a proof that ends in the tablebases, which bounds
    /// no mate.
    mate: u64,
    account: u32,
    accepted: bool,
    /// Sent by a person, not by a worker or the operator.
    person: bool,
}

/// Several proofs of one position: the smallest first, then the newest.
fn smallest(u: &Upload) -> (bool, u64, Reverse<i64>) {
    (u.size == 0, u.size, Reverse(u.id))
}

/// Every proof sent, up to an event.
#[derive(Default)]
pub(crate) struct Uploads {
    /// The last event read, and the latest time of one.
    id: i64,
    ts: i64,
    accounts: HashMap<String, u32>,
    /// Of each account: accepted ones and all.
    counts: Vec<(u64, u64)>,
    all: Vec<Upload>,
}

impl Uploads {
    /// Read the events since the last call.
    pub fn read(&mut self, c: &Connection) -> Result<()> {
        // Numbers only go up; times may step back a little, never an hour.
        let mut new = c.prepare_cached(
            "SELECT id, ts, kind = 'PROVARI_ACCEPTED', key, COALESCE(source, '') NOT IN ('operator', 'worker'),
                    json_extract(payload, '$.account'), CAST(json_extract(payload, '$.positions') AS INTEGER),
                    CAST(json_extract(payload, '$.moves') AS INTEGER), CAST(json_extract(payload, '$.tablebases') AS INTEGER)
             FROM db_event WHERE kind IN ('PROVARI_ACCEPTED', 'PROVARI_REJECTED') AND ts >= ?1 AND id > ?2",
        )?;
        let mut rows = new.query(params![self.ts - HOUR_MS, self.id])?;
        let (mut last, mut latest, mut read) = (self.id, self.ts, Vec::new());
        while let Some(r) = rows.next()? {
            let (id, ts, accepted): (i64, i64, bool) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let key: Option<String> = r.get(3)?;
            let number = |i: usize| -> Result<u64> { Ok(r.get::<_, Option<i64>>(i)?.map_or(0, |n| n.max(0) as u64)) };
            let account: Option<String> = r.get(5)?;
            let u = Upload {
                id,
                ts,
                place: key.as_deref().and_then(|k| k.get(..32)).and_then(|k| u128::from_str_radix(k, 16).ok()).unwrap_or(id as u128),
                size: if accepted { number(6)? } else { 0 },
                mate: if accepted && number(8)? == 0 { number(7)? } else { 0 },
                account: 0,
                accepted,
                person: r.get(4)?,
            };
            (last, latest) = (last.max(id), latest.max(ts));
            read.push((account.unwrap_or_default(), u));
        }
        // All of them or none: an error above leaves nothing counted twice.
        for (who, u) in read {
            let n = self.accounts.len() as u32;
            let account = *self.accounts.entry(who).or_insert(n);
            if account == n {
                self.counts.push((0, 0));
            }
            let c = &mut self.counts[account as usize];
            *c = (c.0 + u64::from(u.accepted), c.1 + 1);
            self.all.push(Upload { account, ..u });
        }
        (self.id, self.ts) = (last, latest);
        Ok(())
    }

    /// How many an account sent: `(accepted, all)`.
    pub fn counts(&self, account: &str) -> (u64, u64) {
        self.accounts.get(account).map_or((0, 0), |&n| self.counts[n as usize])
    }

    /// One page of `MetaReader::proof_uploads`: the events of each row, the
    /// one it shows first.
    pub fn page(&self, account: Option<&str>, sort: &str, skip: usize, limit: usize) -> Vec<Vec<i64>> {
        struct Row<'a> {
            shown: &'a Upload,
            proofs: usize,
            latest: i64,
        }
        let who = match account {
            Some(a) => match self.accounts.get(a) {
                Some(&n) => Some(n),
                None => return Vec::new(),
            },
            None => None,
        };
        let listed = || self.all.iter().filter(|u| who.map_or(u.person, |n| u.account == n));
        let mut at: HashMap<u128, usize> = HashMap::new();
        let mut rows: Vec<Row> = Vec::new();
        for u in listed() {
            // A refused proof stands on its own.
            let i = if u.accepted { *at.entry(u.place).or_insert(rows.len()) } else { rows.len() };
            match rows.get_mut(i) {
                Some(r) => {
                    (r.proofs, r.latest) = (r.proofs + 1, r.latest.max(u.ts));
                    if smallest(u) < smallest(r.shown) {
                        r.shown = u;
                    }
                }
                None => rows.push(Row { shown: u, proofs: 1, latest: u.ts }),
            }
        }
        let up = sort.starts_with('-');
        rows.sort_unstable_by_key(|r| {
            let number = match sort.trim_start_matches('-') {
                "size" => r.shown.size,
                "mate" => r.shown.mate,
                _ => 0,
            };
            (number == 0, if up { number } else { u64::MAX - number }, Reverse(r.latest), Reverse(r.shown.id))
        });
        let rows = &rows[skip.min(rows.len())..skip.saturating_add(limit).min(rows.len())];
        let mut page: Vec<Vec<&Upload>> = rows.iter().map(|r| vec![r.shown]).collect();
        let several: HashMap<u128, usize> =
            rows.iter().enumerate().filter(|(_, r)| r.proofs > 1).map(|(i, r)| (r.shown.place, i)).collect();
        if !several.is_empty() {
            for u in listed().filter(|u| u.accepted) {
                if let Some(&i) = several.get(&u.place)
                    && u.id != page[i][0].id
                {
                    page[i].push(u);
                }
            }
        }
        page.iter_mut()
            .map(|row| {
                row[1..].sort_unstable_by_key(|u| smallest(u));
                row.iter().map(|u| u.id).collect()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The query that read them all, and that the page replaces.
    fn by_sql(c: &Connection, account: Option<&str>, sort: &str, skip: usize, limit: usize) -> Vec<Vec<i64>> {
        const SIZE: &str = "NULLIF(json_extract(payload, '$.positions'), 0)";
        let number = match sort.trim_start_matches('-') {
            "size" => "CASE WHEN kind = 'PROVARI_ACCEPTED' THEN NULLIF(json_extract(payload, '$.positions'), 0) END",
            "mate" => {
                "CASE WHEN kind = 'PROVARI_ACCEPTED' AND COALESCE(json_extract(payload, '$.tablebases'), 0) = 0
                 THEN NULLIF(json_extract(payload, '$.moves'), 0) END"
            }
            _ => "NULL",
        };
        let way = if sort.starts_with('-') { "ASC" } else { "DESC" };
        let rows: Vec<(i64, String, bool)> = c
            .prepare(&format!(
                "SELECT id, key, kind = 'PROVARI_ACCEPTED' FROM (
                   SELECT id, ts, kind, key, payload, {number} AS number, MAX(ts) OVER same AS latest,
                          ROW_NUMBER() OVER (PARTITION BY {one} ORDER BY {SIZE} IS NULL, {SIZE}, id DESC) AS place
                   FROM db_event WHERE kind IN ('PROVARI_ACCEPTED', 'PROVARI_REJECTED')
                   AND (?1 IS NOT NULL OR COALESCE(source, '') NOT IN ('operator', 'worker'))
                   AND (?1 IS NULL OR json_extract(payload, '$.account') = ?1)
                   WINDOW same AS (PARTITION BY {one}))
                 WHERE place = 1 ORDER BY number IS NULL, number {way}, latest DESC, id DESC LIMIT ?2 OFFSET ?3",
                one = "CASE kind WHEN 'PROVARI_ACCEPTED' THEN key ELSE id END"
            ))
            .unwrap()
            .query_map(params![account, limit as i64, skip as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_>>()
            .unwrap();
        let mut others = c
            .prepare(&format!(
                "SELECT id FROM db_event WHERE key = ?1 AND kind = 'PROVARI_ACCEPTED' AND id <> ?2
                 AND (?3 IS NOT NULL OR COALESCE(source, '') NOT IN ('operator', 'worker'))
                 AND (?3 IS NULL OR json_extract(payload, '$.account') = ?3) ORDER BY {SIZE} IS NULL, {SIZE}, id DESC"
            ))
            .unwrap();
        rows.into_iter()
            .map(|(id, key, accepted)| {
                let mut row = vec![id];
                if accepted {
                    row.extend(others.query_map(params![key, id, account], |r| r.get::<_, i64>(0)).unwrap().map(|r| r.unwrap()));
                }
                row
            })
            .collect()
    }

    /// The same lists as the query's, on events at random, also when they
    /// come in parts.
    #[test]
    fn the_lists_are_those_of_the_query() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE db_event (id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, kind TEXT NOT NULL, key TEXT, source TEXT,
                                    payload TEXT NOT NULL DEFAULT '{}', seq INTEGER NOT NULL DEFAULT 0)",
        )
        .unwrap();
        let mut seed = 20_270_101_u64;
        let mut any = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let mut up = Uploads::default();
        for i in 1..=600_i64 {
            let kind = ["PROVARI_ACCEPTED", "PROVARI_ACCEPTED", "PROVARI_ACCEPTED", "PROVARI_REJECTED", "NODE_CLOSED"][any(5) as usize];
            let account = ["amy", "Bob", "eve"][any(3) as usize];
            let payload = match any(8) {
                0 => serde_json::json!({"account": account}),
                1 => serde_json::json!({"account": account, "positions": null, "moves": any(9), "tablebases": null}),
                _ => serde_json::json!({"account": account, "positions": any(12), "moves": any(9), "tablebases": any(2) * 6}),
            };
            c.execute(
                "INSERT INTO db_event(ts, kind, key, source, payload) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    i * 1_000 - any(3_000) as i64,
                    kind,
                    format!("{:02x}", any(60) * 4).repeat(32),
                    [None, Some("worker"), Some("operator"), Some("people")][any(4) as usize],
                    payload.to_string()
                ],
            )
            .unwrap();
            if i % 150 != 0 {
                continue;
            }
            up.read(&c).unwrap();
            for account in [None, Some("amy"), Some("Bob"), Some("nobody")] {
                for sort in ["", "size", "-size", "mate", "-mate"] {
                    for (skip, limit) in [(0, 20), (20, 20), (37, 5), (0, 1_000), (900, 20)] {
                        let page = up.page(account, sort, skip, limit);
                        assert_eq!(page, by_sql(&c, account, sort, skip, limit), "{i} {account:?} {sort} {skip} {limit}");
                    }
                }
            }
            for account in ["amy", "Bob", "eve", "nobody"] {
                let sql = "SELECT COALESCE(SUM(kind = 'PROVARI_ACCEPTED'), 0), COUNT(*) FROM db_event
                           WHERE kind LIKE 'PROVARI%' AND json_extract(payload, '$.account') = ?1";
                let n: (i64, i64) = c.query_row(sql, [account], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
                assert_eq!(up.counts(account), (n.0 as u64, n.1 as u64), "{i} {account}");
            }
        }
        assert!(up.page(None, "", 0, 1_000).iter().any(|r| r.len() > 3), "several proofs of one position");
    }
}
