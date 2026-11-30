//! v1's deferred climbs owed at the archive the store was loaded from.
//!
//! With `ATOMICDB_DEFER_PROPAGATION` on, a v1 landing commits its stage (a)
//! and leaves a `PropagationSeed` row (Q-4.1); the drainer climbs it later
//! (30-Nov: ~39,000 rows, the oldest ~2.5 h).  The nightly `pg_dump` holds
//! the landed values *and* the seed rows still waiting.  `av2-load` copies
//! the values; the follower lands only the jobs after the archive, and v1's
//! later climb of those seeds rewrites existing rows the follower does not
//! read.  Without this module those ancestors would keep their archive
//! values in v2 until some later landing climbed through them.
//!
//! [`read_dump`] reads the archive's `atomicdb_propagationseed` rows, merges
//! them as the drainer does (Q-4.7 by closure source in first-appearance
//! order, Q-4.8 per position: lists extended with new keys, first-arrival
//! order) and maps keys to ids.  The follower (`av2-follow --start-dump`, at
//! its first start) submits each as `PipelineInput::Climb` before it lands
//! the first job after the archive, which is where v1's drainer climbed them
//! (after their landing, among the next jobs).  One climb per merged landing
//! (v1 also batches several landings into one climb; equal once at rest,
//! Q-4.21, owner decisions D2/D3).
//!
//! At the cut-over itself nothing is owed: `cutover.sh` step 2 waits until
//! v1's seed table is empty before it reads the marks.

use crate::pipeline::DeferredClimb;
use av2_model::PosId;
use av2_rules::effects::ClosureSource;
use serde_json::Value;

/// What [`read_dump`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeedReport {
    pub rows: u64,
    pub merged: u64,
    pub unknown_position: u64,
    pub unknown_keys: u64,
    pub bad_payload: u64,
}

/// One merged landing: its position and `closed`, `others`, `parents`,
/// `audience`.
type Merged = (PosId, [Vec<PosId>; 4]);

/// Merge v1 seed rows `(id, position key, source, payload)` and map them.
pub fn merge(
    rows: &mut [(u64, String, String, Value)],
    now: i64,
    lookup: &dyn Fn(&str) -> Option<PosId>,
) -> (Vec<DeferredClimb>, SeedReport) {
    rows.sort_by_key(|r| r.0);
    let mut rep = SeedReport { rows: rows.len() as u64, ..SeedReport::default() };
    // Groups by source, in the order a source first appears (Q-4.7).
    let mut groups: Vec<(String, Vec<Merged>)> = Vec::new();
    for (_, key, source, payload) in rows.iter() {
        let Some(pos) = lookup(key) else {
            rep.unknown_position += 1;
            continue;
        };
        if !payload.is_object() {
            rep.bad_payload += 1;
            continue;
        }
        let g = match groups.iter().position(|g| g.0 == *source) {
            Some(i) => i,
            None => {
                groups.push((source.clone(), Vec::new()));
                groups.len() - 1
            }
        };
        let list = |name: &str, rep: &mut SeedReport| -> Vec<PosId> {
            payload
                .get(name)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .filter_map(|k| {
                            let id = lookup(k);
                            if id.is_none() {
                                rep.unknown_keys += 1;
                            }
                            id
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let lists = [list("closed", &mut rep), list("others", &mut rep), list("parents", &mut rep), list("audience", &mut rep)];
        let entries = &mut groups[g].1;
        match entries.iter_mut().find(|e| e.0 == pos) {
            Some(e) => {
                for (have, add) in e.1.iter_mut().zip(lists) {
                    for p in add {
                        if !have.contains(&p) {
                            have.push(p);
                        }
                    }
                }
            }
            None => entries.push((pos, lists)),
        }
    }
    let mut out = Vec::new();
    for (source, entries) in groups {
        let source = ClosureSource::parse(&source);
        for (pos, [closed, others, parents, audience]) in entries {
            out.push(DeferredClimb { now, landing: av2_landing::Landing { pos, closed, others, parents, audience, source } });
        }
    }
    rep.merged = out.len() as u64;
    (out, rep)
}

/// The seed rows of a `pg_dump -Fc` archive (table `atomicdb_propagationseed`;
/// an archive without the table has none).
pub fn read_dump(path: &std::path::Path) -> Result<Vec<(u64, String, String, Value)>, String> {
    let mut ar = av2_tools::pgdump::Archive::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    ar.locate().map_err(|e| e.to_string())?;
    let Ok(mut rows) = ar.rows("atomicdb_propagationseed") else { return Ok(Vec::new()) };
    let cols = rows.columns().to_vec();
    let col = |n: &str| cols.iter().position(|c| c == n).ok_or_else(|| format!("no column {n} in atomicdb_propagationseed"));
    let (ci, cp, cs, cj) = (col("id")?, col("position_id")?, col("source")?, col("payload")?);
    let mut rec = csv::StringRecord::new();
    let mut out = Vec::new();
    while rows.next_record(&mut rec).map_err(|e| e.to_string())? {
        let id = rec.get(ci).and_then(|s| s.parse().ok()).unwrap_or(0);
        let payload = rec.get(cj).and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
        out.push((id, rec.get(cp).unwrap_or("").to_string(), rec.get(cs).unwrap_or("").to_string(), payload));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn seeds_merge_by_source_then_position() {
        let lookup = |k: &str| k.strip_prefix('k').and_then(|n| n.parse().ok()).map(PosId);
        let mut rows = vec![
            (3, "k1".to_string(), "AUTO".to_string(), json!({"parents": ["k2", "k9"], "closed": [], "cascade": ["kX"]})),
            (1, "k1".to_string(), "AUTO".to_string(), json!({"parents": ["k2"], "others": ["k3"]})),
            (2, "k5".to_string(), "".to_string(), json!({"parents": ["k6"], "audience": ["kzz"]})),
            (4, "kq".to_string(), "USER".to_string(), json!({})),
            (5, "k7".to_string(), "USER".to_string(), json!("not an object")),
        ];
        let (climbs, rep) = merge(&mut rows, 99, &lookup);
        assert_eq!(rep, SeedReport { rows: 5, merged: 2, unknown_position: 1, unknown_keys: 1, bad_payload: 1 });
        // AUTO first (row 1), then the empty source (row 2).
        assert_eq!(climbs[0].landing.pos, PosId(1));
        assert_eq!(climbs[0].landing.source, ClosureSource::Auto);
        assert_eq!(climbs[0].landing.parents, vec![PosId(2), PosId(9)]);
        assert_eq!(climbs[0].landing.others, vec![PosId(3)]);
        assert_eq!(climbs[1].landing.source, ClosureSource::None);
        assert_eq!(climbs[1].landing.audience, Vec::<PosId>::new());
        assert_eq!(climbs[1].now, 99);
    }
}
