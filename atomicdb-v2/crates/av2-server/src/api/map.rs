//! `api/map/v1` (`docs/api-contract.md` 3.7) served from a published
//! snapshot artifact by `av2-map`, as v1's `conquest_map.map_api` does:
//! the artifact is loaded and authenticated once per file identity (a
//! corrupt one stays a 503 until the file changes), rendered views are kept
//! per snapshot identity and query, and the answer carries v1's weak ETag,
//! 304, gzip and cache headers.  Never reads the live tree.
//!
//! [`MapService::build_once_and_publish`] is the v2 side of
//! `build_conquest_map`: a bounded snapshot of the store (v1's stored
//! priority from `v1prio.col`, open tasks from the queue copy), built in one
//! non-retrying read and published after it with a same-directory rename.

use super::SharedQueue;
use super::http::{Req, Resp};
use av2_map::api::{Rendered, parse_query, render, respond_rendered, unavailable};
use av2_map::build::{DEFAULT_MAX_POSITIONS, MapSource, build_from_source};
use av2_map::render::MapOpenings;
use av2_map::snapshot::Snapshot;
use av2_model::{GraphRead, PosId};
use av2_store::Reader;
use av2_view::openings::Catalog;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, SystemTime};

/// One daily build: the receipt line, whether no batch was applied while it
/// read the store, and its wall time.
#[derive(Clone, Debug)]
pub struct MapBuild {
    pub receipt: String,
    pub consistent: bool,
    pub secs: f64,
}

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

    /// `build_conquest_map` on the live store, once: build the snapshot in
    /// one non-retrying read ([`Reader::read_once`]), then publish it outside
    /// the read.  Under [`Reader::read`] the build (minutes on the
    /// production graph) was re-run, and re-published, every time the writer
    /// applied a batch meanwhile: on 6-Dec-2026 the 05:30 build spun for five
    /// hours rewriting the artifact.  A batch applied during the build only
    /// makes part of the map a few seconds newer than the rest (reported as
    /// `consistent: false`); the next daily build catches up.
    pub fn build_once_and_publish(
        &self,
        reader: &Reader,
        queue: &SharedQueue,
        priority: &dyn av2_queue::env::StoredPriority,
        generated_at: &str,
        max_positions: Option<u64>,
    ) -> Result<MapBuild, String> {
        let started = Instant::now();
        let (built, consistent) = reader.read_once(|g| self.build(g, queue, priority, generated_at, max_positions));
        let receipt = self.publish(&built?)?;
        Ok(MapBuild { receipt, consistent, secs: started.elapsed().as_secs_f64() })
    }

    /// `build_conquest_map`'s build: a bounded snapshot of the store (keeping
    /// the published one's display parents and SAN).  No side effects, so it
    /// may run inside a store read.  `priority` is `av2_queue::V1Priority`
    /// of the store.
    pub fn build(
        &self,
        graph: &dyn GraphRead,
        queue: &SharedQueue,
        priority: &dyn av2_queue::env::StoredPriority,
        generated_at: &str,
        max_positions: Option<u64>,
    ) -> Result<Snapshot, String> {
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
        build_from_source(&src, prior.as_deref(), generated_at, max_positions.unwrap_or(DEFAULT_MAX_POSITIONS)).map_err(|e| e.0)
    }

    /// Publish a built snapshot over `path` (same-directory rename) and
    /// return the receipt line.
    pub fn publish(&self, snap: &Snapshot) -> Result<String, String> {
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

    /// A v1 priority that commits a batch the first time the build asks for
    /// one: the writer moving on mid-build, deterministically.
    struct CommitsMidBuild {
        store: std::cell::RefCell<av2_store::Store>,
        calls: std::cell::Cell<u32>,
    }

    impl av2_queue::env::StoredPriority for CommitsMidBuild {
        fn get(&self, _pos: u64) -> f64 {
            let n = self.calls.get() + 1;
            self.calls.set(n);
            if n == 1 {
                let mut s = self.store.borrow_mut();
                let fen = av2_chess::apply_move(&av2_chess::start_fen(), "e2e4").unwrap();
                let new = av2_expand::NewPosition::from_fen(&fen).unwrap();
                let mut b = s.batch();
                av2_expand::get_or_create_position(&mut b, &new, None).unwrap();
                s.commit(b, &[]).unwrap();
            }
            0.0
        }
    }

    #[test]
    fn the_daily_build_runs_once_and_publishes_once_while_the_writer_commits() {
        let d = tempfile::tempdir().unwrap();
        let cfg = av2_store::Config {
            durable: false,
            background_checkpoint: false,
            prealloc: false,
            shard_bits: 2,
            initial_positions: 1024,
            ..av2_store::Config::default()
        };
        let mut store = av2_store::Store::create(&d.path().join("db"), cfg).unwrap();
        let new = av2_expand::NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
        let mut b = store.batch();
        av2_expand::get_or_create_position(&mut b, &new, None).unwrap();
        store.commit(b, &[]).unwrap();
        let reader = store.reader();
        let prio = CommitsMidBuild { store: std::cell::RefCell::new(store), calls: std::cell::Cell::new(0) };
        let path = d.path().join("map.json.gz");
        let svc = MapService::new(path.clone(), "sha".into());
        let queue: SharedQueue = Arc::new(av2_queue::Published::new(super::super::QueueCopy::default()));
        let b = svc.build_once_and_publish(&reader, &queue, &prio, "2026-12-06T05:30:00.000000Z", None).unwrap();
        // The build asked for the root's priority once: one pass, not a
        // second one after the batch it caused.
        assert_eq!(prio.calls.get(), 1, "the build ran once");
        assert!(!b.consistent, "a batch was applied during the build");
        assert_eq!(reader.applied_seq(), 2);
        // Published once, from the one pass: the receipt names the artifact
        // on disk.
        let published = Snapshot::read_artifact(&path).unwrap();
        assert!(b.receipt.contains(&published.id().to_string()), "{}", b.receipt);
        assert!(b.receipt.contains("\"positions\": 1"), "{}", b.receipt);
        // Quiet writer: consistent, and published again (one per call).
        let again = svc.build_once_and_publish(&reader, &queue, &prio, "2026-12-07T05:30:00.000000Z", None).unwrap();
        assert!(again.consistent);
        assert_eq!(prio.calls.get(), 2);
        prio.store.into_inner().close().unwrap();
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
