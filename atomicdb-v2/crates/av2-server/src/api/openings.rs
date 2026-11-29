//! Opening names for `api/query?opening=1` and `api/roots`: the committed
//! catalogue (`atomicdb/data/atomic_openings_v1.json`, `--openings FILE`)
//! with the community layer the projection serves
//! (`MetaReader::community_names`: approved names and hides), refreshed at
//! most every [`REFRESH`].

use av2_projection::MetaReader;
use av2_view::openings::{Catalog, CommunityName};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// How long a community layer is reused before it is read again.
pub const REFRESH: Duration = Duration::from_secs(60);

pub struct Openings {
    base: Catalog,
    meta: Option<Arc<MetaReader>>,
    current: RwLock<(Option<Instant>, Arc<Catalog>)>,
}

impl Openings {
    pub fn new(base: Catalog, meta: Option<Arc<MetaReader>>) -> Openings {
        let first = Arc::new(base.clone());
        Openings { base, meta, current: RwLock::new((None, first)) }
    }

    /// Load the catalogue file; the community layer comes from `meta`.
    pub fn load(path: &std::path::Path, meta: Option<Arc<MetaReader>>) -> Result<Openings, String> {
        Ok(Openings::new(Catalog::load(path)?, meta))
    }

    /// The names in force now (catalogue + approved community names - hides).
    pub fn current(&self) -> Arc<Catalog> {
        if let Ok(c) = self.current.read()
            && (self.meta.is_none() || c.0.is_some_and(|t| t.elapsed() < REFRESH))
        {
            return c.1.clone();
        }
        let mut cat = self.base.clone();
        if let Some(meta) = &self.meta {
            match meta.community_names() {
                Ok(names) => {
                    cat.community =
                        names.names.iter().map(|(k, e)| (k.clone(), CommunityName::from_v1(&e.name, &e.kind, &e.suggested_by))).collect();
                    cat.hidden = names.hidden.keys().cloned().collect();
                }
                Err(e) => eprintln!("av2-api: community names: {e}"),
            }
        }
        let cat = Arc::new(cat);
        if let Ok(mut c) = self.current.write() {
            *c = (Some(Instant::now()), cat.clone());
        }
        cat
    }
}
