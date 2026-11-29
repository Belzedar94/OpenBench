//! Opening names for `api/query?opening=1`, `api/roots` and the website: the
//! committed catalogue (`atomicdb/data/atomic_openings_v1.json`, `--openings
//! FILE`) with the community layer the projection serves
//! (`MetaReader::community_names`: approved names and hides).
//!
//! The layer is read again as soon as a name decision changes it (v1
//! `name_votes.invalidate_names`): at most every [`CHECK`] the projection's
//! `names_epoch` is compared with the one the layer was read at.  The
//! website folds the same epoch into the version of the pages that show
//! names ([`Openings::epoch`]), so a cached page never outlives a decision.

use av2_projection::MetaReader;
use av2_view::openings::{Catalog, CommunityName};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// How often the projection's names epoch is asked at most.
pub const CHECK: Duration = Duration::from_secs(1);

struct Current {
    checked: Option<Instant>,
    epoch: u64,
    names: Arc<Catalog>,
}

pub struct Openings {
    base: Catalog,
    meta: Option<Arc<MetaReader>>,
    current: RwLock<Current>,
}

impl Openings {
    pub fn new(base: Catalog, meta: Option<Arc<MetaReader>>) -> Openings {
        let names = Arc::new(base.clone());
        Openings { base, meta, current: RwLock::new(Current { checked: None, epoch: 0, names }) }
    }

    /// Load the catalogue file; the community layer comes from `meta`.
    pub fn load(path: &std::path::Path, meta: Option<Arc<MetaReader>>) -> Result<Openings, String> {
        Ok(Openings::new(Catalog::load(path)?, meta))
    }

    /// The names in force now (catalogue + approved community names - hides).
    pub fn current(&self) -> Arc<Catalog> {
        self.refresh().1
    }

    /// The names epoch of [`Openings::current`]'s layer (0 without a
    /// projection): it changes with every approved name, hide or declared
    /// line.
    pub fn epoch(&self) -> u64 {
        self.refresh().0
    }

    fn refresh(&self) -> (u64, Arc<Catalog>) {
        let Some(meta) = &self.meta else {
            let c = self.current.read().unwrap_or_else(|e| e.into_inner());
            return (0, c.names.clone());
        };
        if let Ok(c) = self.current.read()
            && c.checked.is_some_and(|t| t.elapsed() < CHECK)
        {
            return (c.epoch, c.names.clone());
        }
        let epoch = match meta.names_epoch() {
            Ok(e) => e,
            Err(e) => {
                eprintln!("av2-api: names epoch: {e}");
                let c = self.current.read().unwrap_or_else(|e| e.into_inner());
                return (c.epoch, c.names.clone());
            }
        };
        {
            let mut c = self.current.write().unwrap_or_else(|e| e.into_inner());
            if c.checked.is_some() && c.epoch == epoch {
                c.checked = Some(Instant::now());
                return (c.epoch, c.names.clone());
            }
        }
        let mut cat = self.base.clone();
        match meta.community_names() {
            Ok(names) => {
                cat.community =
                    names.names.iter().map(|(k, e)| (k.clone(), CommunityName::from_v1(&e.name, &e.kind, &e.suggested_by))).collect();
                cat.hidden = names.hidden.keys().cloned().collect();
            }
            Err(e) => {
                eprintln!("av2-api: community names: {e}");
                let c = self.current.read().unwrap_or_else(|e| e.into_inner());
                return (c.epoch, c.names.clone());
            }
        }
        let names = Arc::new(cat);
        let mut c = self.current.write().unwrap_or_else(|e| e.into_inner());
        *c = Current { checked: Some(Instant::now()), epoch, names: names.clone() };
        (epoch, names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_facts::meta::{Meta, MetaOp};

    /// An approval changes the names at once (after at most `CHECK`), not a
    /// minute later: v1's `invalidate_names`.
    #[test]
    fn a_name_decision_is_seen_at_the_next_check() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("meta.sqlite");
        let mut p = av2_projection::Projector::open(&db, Box::new(av2_projection::NoResolver)).unwrap();
        p.commit().unwrap();
        let o = Openings::new(Catalog::default(), Some(Arc::new(MetaReader::open(&db).unwrap())));
        let e0 = o.epoch();
        assert!(o.current().community.is_empty());
        let key = "a".repeat(64);
        let suggest = MetaOp::NameSuggest {
            id: Some(1),
            key: key.clone(),
            proposed_name: "Test Name".into(),
            kind: "NEW".into(),
            previous_name: String::new(),
            comment: String::new(),
            suggested_by: String::new(),
            ip: String::new(),
            line: String::new(),
        };
        let resolve = MetaOp::NameResolve { id: 1, status: "APPROVED".into(), resolved_by: "boss".into(), kind: None };
        p.apply_frame(1, &[Meta::new(1_000, suggest).to_fact(), Meta::new(2_000, resolve).to_fact()]).unwrap();
        p.commit().unwrap();
        std::thread::sleep(CHECK + Duration::from_millis(50));
        assert_ne!(o.epoch(), e0);
        assert_eq!(o.current().community.get(&key).map(|c| c.name.as_str()), Some("Test Name"));
        let e1 = o.epoch();
        let route = MetaOp::RouteSet { key: key.clone(), line: "g1f3".into(), line_san: "1. Nf3".into(), set_by: "boss".into() };
        p.apply_frame(2, &[Meta::new(3_000, route).to_fact()]).unwrap();
        p.commit().unwrap();
        std::thread::sleep(CHECK + Duration::from_millis(50));
        assert_ne!(o.epoch(), e1, "a declared line moves the epoch too");
    }
}
