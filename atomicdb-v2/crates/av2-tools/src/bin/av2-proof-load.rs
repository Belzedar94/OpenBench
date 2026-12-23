//! `av2-proof-load --live DB --scratch DIR [--most N] [--part ROWS] FILE.pvr...`
//!
//! What writing every position of a provari proof would cost: the walk, the
//! lookups in the live store (mapped read-only, nothing is written there) and
//! the writes, into a scratch store on the same disk, `ROWS` rows a commit.
//! Measurement only.

use av2_model::{Closure, Edge, GraphRead, GraphWrite, Key, Move, Proof, Status};
use av2_prepare::provari_walk::walk;
use av2_store::mapped::Maps;
use av2_store::store::{Config, Store};
use av2_store::view::View;
use std::time::Instant;

fn main() {
    let (mut live, mut scratch, mut most, mut part, mut files) = (String::new(), String::new(), usize::MAX, 500usize, Vec::new());
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut v = || args.next().expect("a value");
        match a.as_str() {
            "--live" => live = v(),
            "--scratch" => scratch = v(),
            "--most" => most = v().parse().expect("--most N"),
            "--part" => part = v().parse().expect("--part N"),
            _ => files.push(a),
        }
    }
    let maps = Maps::open_read_only(&std::path::Path::new(&live).join("graph")).expect("the live store");
    let view = View::new(&maps);
    let mut store = Store::create(std::path::Path::new(&scratch), Config::default()).expect("the scratch store");
    let secs = |t: Instant| (t.elapsed().as_secs_f64() * 1e3).round() / 1e3;
    for f in files {
        let bytes = std::fs::read(&f).expect("the proof");
        let t = Instant::now();
        let l = walk(&bytes, None, 5_000_000).expect("the walk").list(most);
        let keys: Vec<Key> = l.rows.iter().map(|r| Key::of_canonical_fen(&r.fen)).collect();
        let prepare = secs(t);

        let t = Instant::now();
        let (mut open, mut closed, mut slowest) = (0u64, 0u64, 0f64);
        for chunk in keys.chunks(part) {
            let t = Instant::now();
            for key in chunk {
                if let Some(id) = view.lookup(&key.fingerprint()) {
                    if view.core(id).is_open() { open += 1 } else { closed += 1 }
                }
            }
            slowest = slowest.max(t.elapsed().as_secs_f64());
        }
        let lookup = secs(t);

        // The rows first, then their edges: a child exists before its edge.
        let t = Instant::now();
        let before = store.batch().len();
        let (mut ids, mut parts) = (Vec::with_capacity(l.rows.len()), Vec::new());
        for (rows, keys) in l.rows.chunks(part).zip(keys.chunks(part)) {
            let t = Instant::now();
            let mut b = store.batch();
            for (r, key) in rows.iter().zip(keys) {
                let fp = key.fingerprint();
                let id = match b.lookup(&fp) {
                    Some(id) => id,
                    None => {
                        let mut c = av2_model::Core::default();
                        c.set_flag(av2_model::record::F_BLACK_TO_MOVE, r.fen.split(' ').nth(1) == Some("b"));
                        let (how, proof) =
                            if r.step.is_some() { (Closure::Solve, Proof::Provari) } else { (Closure::Minimax, Proof::Provari) };
                        c.set_status(Status::WhiteWin, how, proof);
                        c.mate_in = r.step.map_or(0, |s| (2 * s.length).saturating_sub(1) as u16);
                        b.create(fp, Some(&r.fen), c).expect("create")
                    }
                };
                ids.push(id);
            }
            store.commit(b, b"").expect("commit");
            parts.push(t.elapsed().as_secs_f64());
        }
        for (i, rows) in l.rows.chunks(part).enumerate() {
            let t = Instant::now();
            let mut b = store.batch();
            for (j, r) in rows.iter().enumerate().filter(|(_, r)| !r.next.is_empty()) {
                let new: Vec<Edge> = r.next.iter().map(|(m, to)| Edge { child: ids[*to], mv: Move::parse(m).expect("a move") }).collect();
                let mut edges = Vec::new();
                b.children(ids[i * part + j], &mut edges);
                for e in new {
                    if !edges.iter().any(|x| x.mv == e.mv) {
                        edges.push(e);
                    }
                }
                b.set_children(ids[i * part + j], &edges).expect("edges");
            }
            store.commit(b, b"").expect("commit");
            parts.push(t.elapsed().as_secs_f64());
        }
        let write = secs(t);
        parts.sort_by(f64::total_cmp);
        println!(
            "{}",
            serde_json::json!({"file": f, "rows": l.rows.len(), "winner_rows": l.winner_rows, "complete": l.complete, "prepare_s": prepare,
                "lookup_s": lookup, "lookup_slowest_part_s": slowest, "live_open": open, "live_closed": closed, "write_s": write,
                "created": store.batch().len() - before, "parts": parts.len(), "part_p50_s": parts[parts.len() / 2], "part_max_s": parts.last()})
        );
    }
}
