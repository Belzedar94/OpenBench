//! `api/map/v1` (`docs/api-contract.md` 3.7) served from a published
//! snapshot artifact by `av2-map`, as v1's `conquest_map.map_api` does:
//! the artifact is loaded and authenticated once per file identity (a
//! corrupt one stays a 503 until the file changes), rendered views are kept
//! per snapshot identity and query, and the answer carries v1's weak ETag,
//! 304, gzip and cache headers.  Never reads the live tree.
//!
//! [`MapService::build_and_publish`] is the v2 side of
//! `build_conquest_map`: a bounded snapshot of the store (v1's stored
//! priority from `v1prio.col`, open tasks from the queue copy), published
//! with a same-directory rename.

use super::SharedQueue;
use super::http::{Req, Resp};
use av2_map::api::{Rendered, parse_query, render, respond_rendered, unavailable};
use av2_map::build::{DEFAULT_MAX_POSITIONS, MapSource, build_from_source};
use av2_map::render::MapOpenings;
use av2_map::snapshot::Snapshot;
use av2_model::{GraphRead, PosId};
use av2_view::openings::Catalog;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

/// Rendered views kept per snapshot (the page asks for one or two).
pub const RENDER_CACHE_ENTRIES: usize = 64;

/// The file identity a publication changes (size, modification time;
/// a rename always gives a new mtime on the tower and on Linux).
type Signature = (u64, Option<SystemTime>);

struct Loaded {
    signature: Option<Signature>,
    snapshot: Option<Arc<Snapshot>>,
    error: Option<String>,
}

pub struct MapService {
    pub path: PathBuf,
    /// `openings.catalog_sha256()` of the committed catalogue.
    pub catalog_sha256: String,
    loaded: RwLock<Loaded>,
    load_lock: Mutex<()>,
    cache: Mutex<HashMap<(String, av2_map::api::MapQuery), Arc<Rendered>>>,
}

fn signature(path: &Path) -> Option<Signature> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()))
}

impl MapService {
    pub fn new(path: PathBuf, catalog_sha256: String) -> MapService {
        MapService {
            path,
            catalog_sha256,
            loaded: RwLock::new(Loaded { signature: None, snapshot: None, error: None }),
            load_lock: Mutex::new(()),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// The published snapshot, (re)loaded when the file identity changed;
    /// `None` while absent or invalid.
    pub fn current(&self) -> Option<Arc<Snapshot>> {
        let sig = signature(&self.path)?;
        if let Ok(l) = self.loaded.read()
            && l.signature == Some(sig)
        {
            return l.snapshot.clone();
        }
        // One loader at a time; the others wait for its answer.
        let _guard = self.load_lock.lock().ok()?;
        if let Ok(l) = self.loaded.read()
            && l.signature == Some(sig)
        {
            return l.snapshot.clone();
        }
        let result = Snapshot::read_artifact(&self.path);
        let mut l = self.loaded.write().ok()?;
        l.signature = Some(sig);
        match result {
            Ok(s) => {
                l.snapshot = Some(Arc::new(s));
                l.error = None;
            }
            Err(e) => {
                eprintln!("av2-api: map snapshot {} unavailable: {e}", self.path.display());
                l.snapshot = None;
                l.error = Some(e.0);
            }
        }
        if let Ok(mut c) = self.cache.lock() {
            c.clear();
        }
        l.snapshot.clone()
    }

    /// `GET|HEAD /atomicdb/api/map/v1`.
    pub fn answer(&self, req: &Req, names: &Catalog) -> Resp {
        let q = match parse_query(&req.method, &req.query) {
            Ok(q) => q,
            Err(r) => return to_resp(r),
        };
        let Some(snapshot) = self.current() else { return to_resp(unavailable()) };
        let cache_key = (snapshot.id().to_string(), q.clone());
        let cached = self.cache.lock().ok().and_then(|c| c.get(&cache_key).cloned());
        let rendered = match cached {
            Some(r) => r,
            None => {
                let openings = MapOpenings { names, catalog_sha256: &self.catalog_sha256 };
                match render(&snapshot, &q, &openings) {
                    Ok(r) => {
                        let r = Arc::new(r);
                        if let Ok(mut c) = self.cache.lock() {
                            if c.len() >= RENDER_CACHE_ENTRIES {
                                c.clear();
                            }
                            c.insert(cache_key, r.clone());
                        }
                        r
                    }
                    Err(r) => return to_resp(r),
                }
            }
        };
        to_resp(respond_rendered(&req.method, &rendered, req.header("if-none-match"), req.header("accept-encoding")))
    }

    /// `build_conquest_map`: build a bounded snapshot of the store (keeping
    /// the published one's display parents and SAN), publish it, and return
    /// the receipt line.  `v1prio` is `av2_queue::V1Priority` of the store.
    pub fn build_and_publish(
        &self,
        graph: &dyn GraphRead,
        queue: &SharedQueue,
        priority: &dyn av2_queue::env::StoredPriority,
        generated_at: &str,
        max_positions: Option<u64>,
    ) -> Result<String, String> {
        let mut open: HashMap<u64, (u64, u64)> = HashMap::new();
        if let Ok(q) = queue.read() {
            for t in q.state.tasks() {
                let slot = open.entry(t.pos).or_default();
                match t.state {
                    av2_queue::model::TState::Leased => slot.0 += 1,
                    av2_queue::model::TState::Pending => slot.1 += 1,
                    _ => {}
                }
            }
        }
        struct Src<'a> {
            g: &'a dyn GraphRead,
            open: &'a HashMap<u64, (u64, u64)>,
            priority: &'a dyn av2_queue::env::StoredPriority,
        }
        impl MapSource for Src<'_> {
            fn graph(&self) -> &dyn GraphRead {
                self.g
            }
            fn priority(&self, id: PosId) -> f64 {
                self.priority.get(id.0)
            }
            fn open_tasks(&self, id: PosId) -> (u64, u64) {
                self.open.get(&id.0).copied().unwrap_or((0, 0))
            }
        }
        let prior = self.current();
        let src = Src { g: graph, open: &open, priority };
        let snap =
            build_from_source(&src, prior.as_deref(), generated_at, max_positions.unwrap_or(DEFAULT_MAX_POSITIONS)).map_err(|e| e.0)?;
        snap.publish(&self.path).map_err(|e| e.0)?;
        let m = &snap.meta;
        Ok(format!(
            "{{\"edges\": {}, \"generated_at\": \"{}\", \"max_depth\": {}, \"positions\": {}, \"schema\": \"atomicdb.map.build-receipt.v1\", \"snapshot_id\": \"{}\"}}",
            m.edges,
            m.generated_at,
            m.max_depth,
            m.positions,
            snap.id()
        ))
    }
}

fn to_resp(r: av2_map::api::Response) -> Resp {
    let mut content_type = String::new();
    let mut headers = Vec::new();
    for (k, v) in r.headers {
        if k.eq_ignore_ascii_case("content-type") {
            content_type = v;
        } else if k.eq_ignore_ascii_case("content-length") && !r.body.is_empty() {
            // The HTTP layer writes the length of a body it sends; a HEAD
            // keeps the length of the GET representation.
        } else {
            headers.push((k, v));
        }
    }
    Resp { status: r.status, content_type, headers, body: r.body }
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_map::build::{BuildOptions, PositionRow, build_snapshot_data};

    fn req(method: &str, query: &[(&str, &str)], headers: &[(&str, &str)]) -> Req {
        Req {
            method: method.into(),
            path: "/atomicdb/api/map/v1".into(),
            query: query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            ..Req::default()
        }
    }

    #[test]
    fn serves_the_published_artifact_and_follows_republication() {
        let dir = std::env::temp_dir().join(format!("av2-server-map-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("map.json.gz");
        let svc = MapService::new(path.clone(), "sha".into());
        let names = Catalog::default();
        // Nothing published: 503, no-store, v1's body.
        let r = svc.answer(&req("GET", &[], &[]), &names);
        assert_eq!(r.status, 503);
        assert!(r.headers.iter().any(|(k, v)| k == "Cache-Control" && v == "no-store"));
        let root = [7u8; 32];
        let build = |at: &str| {
            build_snapshot_data(
                &[PositionRow::new(root, "8/8/8/8/8/8/8/8 w - - 0 1")],
                &[],
                &[],
                &BuildOptions { prior: None, root_key: root, generated_at: at.into(), projection: None, san: &|_, u| u.to_string() },
            )
            .unwrap()
        };
        let first = build("2026-11-29T05:30:00.000000Z");
        first.publish(&path).unwrap();
        let r = svc.answer(&req("GET", &[], &[("accept-encoding", "gzip")]), &names);
        assert_eq!(r.status, 200);
        assert_eq!(r.content_type, "application/json; charset=utf-8");
        assert!(r.headers.iter().any(|(k, v)| k == "Content-Encoding" && v == "gzip"));
        let etag = r.headers.iter().find(|(k, _)| k == "ETag").unwrap().1.clone();
        let again = svc.answer(&req("GET", &[], &[("if-none-match", &etag)]), &names);
        assert_eq!(again.status, 304);
        assert!(again.body.is_empty());
        let bad = svc.answer(&req("GET", &[("weight", "x")], &[]), &names);
        assert_eq!(
            String::from_utf8(bad.body).unwrap(),
            r#"{"schema": "atomicdb.map.error.v1", "error": {"code": "invalid_weight", "message": "weight must be frontier, explored or compute"}}"#
        );
        // A new publication is picked up by its file identity.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let second = build("2026-11-30T05:30:00.000000Z");
        second.publish(&path).unwrap();
        assert_eq!(svc.current().unwrap().id(), second.id());
        // A corrupt file is a 503 until it changes.
        std::fs::write(&path, b"not gzip").unwrap();
        assert_eq!(svc.answer(&req("GET", &[], &[]), &names).status, 503);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
