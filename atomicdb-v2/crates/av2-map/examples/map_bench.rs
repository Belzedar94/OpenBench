//! The map on a realistic graph: v1's published artifact of 28-Nov-2026
//! (599,966 positions) read, authenticated and rendered, then rebuilt from a
//! store holding the same positions.
//!
//! ```text
//! cargo run --release -p av2-map --example map_bench -- <artifact.json.gz> <atomic_openings_v1.json> <scratch dir> [build]
//! ```
//!
//! 1. `Snapshot::read_artifact`: gunzip, parse, `validate_snapshot`
//!    (including the SHA-256 identity over the canonical re-serialisation:
//!    our writer reproduces v1's 300 MB byte for byte or this fails).
//! 2. Renders: the page's views (`frontier`/`explored`/`compute`, limit
//!    600, depth 16), every first move as root, and 500 roots spread over
//!    the snapshot; latency percentiles and body sizes.
//! 3. With `build`: a store with every position of the artifact (FEN,
//!    status, closure, proof, the display eval as point eval, own search
//!    nodes and seconds) and its display-tree edges, then
//!    `build_from_source` at the production budget, without and with the
//!    artifact as prior (SAN by the movegen vs reused).

use av2_map::build::{MapSource, build_from_source};
use av2_map::render::{MapCatalog, Weight, render_map};
use av2_map::snapshot::*;
use av2_model::record::{F_BLACK_TO_MOVE, F_EXPANDED, NO_CP};
use av2_model::{Core, Edge, Ext, GraphRead, GraphWrite, Key, Move, PosId};
use std::path::Path;
use std::time::Instant;

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f64 * p).round() as usize]
}

struct Src<'a>(&'a dyn GraphRead);
impl MapSource for Src<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.0
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let artifact = Path::new(&args[1]);
    let catalog = MapCatalog::load(Path::new(&args[2])).unwrap();
    let openings = catalog.openings();

    let t = Instant::now();
    let snap = Snapshot::read_artifact(artifact).expect("a valid artifact");
    println!("read_artifact: {} positions, id {} (authenticated), {:.2} s", snap.nodes.len(), snap.id(), t.elapsed().as_secs_f64());
    let t = Instant::now();
    let digest = snap.digest();
    println!("digest alone (canonical re-serialisation + SHA-256): {:.2} s, matches: {}", t.elapsed().as_secs_f64(), digest == snap.id());

    let mut roots: Vec<(String, u32, Weight)> = vec![
        ("default".into(), snap.meta.root, Weight::Frontier),
        ("explored".into(), snap.meta.root, Weight::Explored),
        ("compute".into(), snap.meta.root, Weight::Compute),
    ];
    for &c in &snap.node(snap.meta.root).children {
        roots.push(("first move".into(), c, Weight::Frontier));
    }
    let step = (snap.nodes.len() / 500).max(1);
    for i in (0..snap.nodes.len()).step_by(step).take(500) {
        roots.push(("spread".into(), i as u32, Weight::Frontier));
    }
    let mut by_kind: std::collections::BTreeMap<String, (Vec<f64>, usize)> = Default::default();
    for (kind, root, weight) in &roots {
        let t = Instant::now();
        let doc = render_map(&snap, *root, *weight, 600, 16, &openings).unwrap();
        let raw = av2_map::canon::to_vec(&doc);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        let e = by_kind.entry(kind.clone()).or_default();
        e.0.push(ms);
        e.1 = e.1.max(raw.len());
    }
    for (kind, (mut v, max_bytes)) in by_kind {
        let n = v.len();
        println!(
            "render+canonical {kind:>10}: n={n:4} p50 {:.2} ms, p99 {:.2} ms, max {:.2} ms, largest body {} KB",
            pct(&mut v, 0.5),
            pct(&mut v, 0.99),
            pct(&mut v, 1.0),
            max_bytes / 1024
        );
    }

    if args.get(4).map(String::as_str) != Some("build") {
        return;
    }
    let dir = Path::new(&args[3]).join("map-bench-store");
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = av2_store::Config { durable: false, background_checkpoint: false, ..av2_store::Config::default() };
    let t = Instant::now();
    let mut store = av2_store::Store::create(&dir, cfg).unwrap();
    let mut b = store.batch();
    let mut ids: Vec<PosId> = Vec::with_capacity(snap.nodes.len());
    for n in &snap.nodes {
        let own_nodes = n.m.get(M_NODES) - n.children.iter().map(|&c| snap.node(c).m.get(M_NODES)).sum::<u64>();
        let own_secs = n.m.seconds - n.children.iter().map(|&c| snap.node(c).m.seconds).sum::<f64>();
        let mut core = Core::default();
        core.set_status(n.status, n.closure, n.proof);
        core.eval_cp = n.eval.map(|e| e.clamp(-32767, 32767) as i16).unwrap_or(NO_CP);
        core.set_flag(F_EXPANDED, n.expanded);
        core.set_flag(F_BLACK_TO_MOVE, n.fen.split_whitespace().nth(1) == Some("b"));
        let id = b.create(Key(n.key).fingerprint(), Some(&n.fen), core).unwrap();
        let ext = Ext {
            nodes_invested: own_nodes,
            time_invested: own_secs.max(0.0),
            depth_invested: n.depth_invested as i32,
            visits: n.visits as i32,
            ..Ext::default()
        };
        if !ext.is_default() {
            b.put_ext(id, ext).unwrap();
        }
        ids.push(id);
        if ids.len().is_multiple_of(20_000) {
            store.commit(b, b"map bench").unwrap();
            b = store.batch();
        }
    }
    for (i, n) in snap.nodes.iter().enumerate() {
        if n.children.is_empty() {
            continue;
        }
        let edges: Vec<Edge> = n
            .children
            .iter()
            .map(|&c| Edge { child: ids[c as usize], mv: Move::parse(snap.node(c).mv.as_deref().unwrap()).unwrap() })
            .collect();
        b.set_children(ids[i], &edges).unwrap();
        if i.is_multiple_of(20_000) {
            store.commit(b, b"map bench").unwrap();
            b = store.batch();
        }
    }
    store.commit(b, b"map bench").unwrap();
    println!("store of {} positions written in {:.1} s (setup, not measured below)", snap.nodes.len(), t.elapsed().as_secs_f64());
    let reader = store.reader();
    reader.read(|g| {
        let src = Src(g);
        let t = Instant::now();
        let built = build_from_source(&src, Some(&snap), "2026-11-29T00:00:00.000000Z", 600_000).unwrap();
        println!("build_from_source with prior (SAN reused): {} positions, {:.2} s", built.nodes.len(), t.elapsed().as_secs_f64());
        let t = Instant::now();
        let built = build_from_source(&src, None, "2026-11-29T00:00:00.000000Z", 600_000).unwrap();
        println!("build_from_source cold (SAN by the movegen): {} positions, {:.2} s", built.nodes.len(), t.elapsed().as_secs_f64());
        let t = Instant::now();
        built.validate().unwrap();
        println!("validate of the build: {:.2} s", t.elapsed().as_secs_f64());
        let out = Path::new(&args[3]).join("map-bench-artifact.json.gz");
        let t = Instant::now();
        built.publish(&out).unwrap();
        println!(
            "publish (validate + gzip 6 + fsync + rename): {:.2} s, {} MB",
            t.elapsed().as_secs_f64(),
            std::fs::metadata(&out).unwrap().len() >> 20
        );
        let _ = std::fs::remove_file(&out);
    });
    drop(reader);
    store.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
