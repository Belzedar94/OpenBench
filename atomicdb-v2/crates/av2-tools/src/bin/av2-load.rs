//! av2-load: build a v2 store from a v1 export (plan section 8.2).
//!
//! ```text
//! av2-load --pos position.csv --edges edge.csv --out DIR [--shard-bits 12] [--root KEY] [--lenient]
//! av2-load --pgdump FILE --out DIR [--tmp DIR] [--window 16000000] [--positions-hint N] [--edges-hint N] ...
//! ```
//!
//! `--pgdump` reads a `pg_dump -Fc` archive directly (no Postgres): three
//! passes over its data blocks (position keys, edges, positions), memory
//! about 16 bytes per position plus 14 per edge.  Position records go
//! through id-range bucket files under `--tmp` so the columns are written a
//! window at a time; see `docs/fullscale.md`.
//!
//! Ids follow creation order: positions without an incoming edge first (the
//! root, `--root`, default the start position, at id 0; the others in file
//! order), then every other position in the order of its first incoming
//! edge id.  Out-edge blocks keep v1's edge order (by edge id); parent lists
//! hold each distinct parent once, in the order of its first edge.

use av2_facts::{Fact, Genesis};
use av2_model::{Edge, Fingerprint, Move, PosId};
use av2_store::Config;
use av2_store::loader::BulkLoader;
use av2_tools::export::{self, Cols};
use av2_tools::{Args, die, emit};
use std::collections::HashMap;
use std::time::Instant;

const START_KEY: &str = "b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879";

fn main() {
    let a = Args::parse();
    if a.get("pgdump").is_some() {
        return pgload::run(&a);
    }
    let pos_path = a.path("pos");
    let edge_path = a.path("edges");
    let out_dir = a.path("out");
    let out = a.get("json").map(std::path::PathBuf::from);
    let lenient = a.flag("lenient");
    let root = Fingerprint::from_hex(&a.s("root", START_KEY)).unwrap_or_else(|e| die(&e.to_string()));
    let cfg = Config { shard_bits: a.n("shard-bits", 12) as u32, durable: true, ..Config::default() };
    let t0 = Instant::now();

    // Pass 1: the keys of every position, in file order.
    let mut rdr = export::reader(&pos_path).unwrap_or_else(|e| die(&e));
    let cols = Cols::new(&rdr.headers().unwrap().clone());
    let mut fps: Vec<Fingerprint> = Vec::new();
    let mut rec = csv::StringRecord::new();
    while rdr.read_record(&mut rec).unwrap_or_else(|e| die(&e.to_string())) {
        let k = cols.req(&rec, "key").unwrap_or_else(|e| die(&e));
        fps.push(Fingerprint::from_hex(k).unwrap_or_else(|e| die(&e.to_string())));
    }
    let n = fps.len();
    let mut row_of: HashMap<Fingerprint, u32> = HashMap::with_capacity(n);
    for (i, fp) in fps.iter().enumerate() {
        if row_of.insert(*fp, i as u32).is_some() {
            die(&format!("duplicate key {fp:?} in the position export"));
        }
    }
    let t_keys = t0.elapsed();

    // Pass 2: edges, as (edge id, parent row, child row, move); sorted by edge id.
    let mut rdr = export::reader(&edge_path).unwrap_or_else(|e| die(&e));
    let ecols = Cols::new(&rdr.headers().unwrap().clone());
    let mut edges: Vec<(u64, u32, u32, Move)> = Vec::new();
    let (mut dangling, mut bad_edges) = (0u64, 0u64);
    while rdr.read_record(&mut rec).unwrap_or_else(|e| die(&e.to_string())) {
        match export::parse_edge(&ecols, &rec) {
            Ok((id, p, mv, c)) => match (row_of.get(&p), row_of.get(&c)) {
                (Some(&pr), Some(&cr)) => edges.push((id, pr, cr, mv)),
                _ => dangling += 1,
            },
            Err(e) => {
                bad_edges += 1;
                if !lenient {
                    die(&format!("edge row {}: {e}", rec.position().map(|p| p.line()).unwrap_or(0)));
                }
            }
        }
    }
    edges.sort_unstable_by_key(|e| e.0);
    if edges.windows(2).any(|w| w[0].0 == w[1].0) {
        die("duplicate edge id in the edge export");
    }
    let t_edges = t0.elapsed();

    // Ids in creation order.
    let mut first_in = vec![u64::MAX; n];
    for &(id, _, c, _) in &edges {
        let f = &mut first_in[c as usize];
        if *f == u64::MAX {
            *f = id;
        }
    }
    let root_row = row_of.get(&root).copied();
    let mut order: Vec<u32> = (0..n as u32).collect();
    // Orphans (no incoming edge) first, root before the others, then by first incoming edge.
    order.sort_by_key(|&r| {
        let orphan = first_in[r as usize] == u64::MAX;
        (!orphan, if orphan { if Some(r) == root_row { 0 } else { 1 + r as u64 } } else { first_in[r as usize] })
    });
    let mut id_of = vec![0u64; n];
    for (id, &r) in order.iter().enumerate() {
        id_of[r as usize] = id as u64;
    }
    let orphans = first_in.iter().filter(|&&f| f == u64::MAX).count();
    drop(order);
    drop(row_of);

    // v1's stored priority (export column `priority`), for the queue's exact
    // AUTO/FILL order: `<out>/v1prio.col`, 8 bytes per id (av2_model::record::V1PRIO_FILE).
    let mut prio_map = if cols.has("priority") {
        std::fs::create_dir_all(&out_dir).unwrap_or_else(|e| die(&e.to_string()));
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(out_dir.join(av2_model::record::V1PRIO_FILE))
            .unwrap_or_else(|e| die(&e.to_string()));
        f.set_len((n as u64).max(1) * 8).unwrap_or_else(|e| die(&e.to_string()));
        Some(unsafe { memmap2::MmapMut::map_mut(&f) }.unwrap_or_else(|e| die(&e.to_string())))
    } else {
        None
    };
    let mut prio_nonzero = 0u64;

    // Pass 3: positions.
    let mut bl = BulkLoader::create(&out_dir, cfg, n as u64, edges.len() as u64).unwrap_or_else(|e| die(&e.to_string()));
    let mut rdr = export::reader(&pos_path).unwrap_or_else(|e| die(&e));
    let (mut row, mut bad_rows, mut exts, mut blobs) = (0usize, 0u64, 0u64, 0u64);
    while rdr.read_record(&mut rec).unwrap_or_else(|e| die(&e.to_string())) {
        let p = match export::parse_position(&cols, &rec) {
            Ok(p) => p,
            Err(e) => {
                bad_rows += 1;
                if !lenient {
                    die(&format!("position row {}: {e}", row + 2));
                }
                // Keep the position (its key and side to move) with default values.
                export::PosRow {
                    fp: fps[row],
                    core: Default::default(),
                    ext: Default::default(),
                    fen: None,
                    analysis: None,
                    passes: None,
                    won_line: None,
                }
            }
        };
        let ext = if p.needs_ext() {
            exts += 1;
            let mut e = p.ext;
            for (src, dst) in [(&p.analysis, &mut e.analysis), (&p.passes, &mut e.passes), (&p.won_line, &mut e.won_line)] {
                if let Some(t) = src {
                    *dst = bl.put_blob(t.as_bytes()).unwrap_or_else(|e| die(&e.to_string()));
                    blobs += 1;
                }
            }
            Some(e)
        } else {
            None
        };
        bl.set_position(id_of[row], p.fp, p.core, ext, p.fen.as_deref()).unwrap_or_else(|e| die(&e.to_string()));
        if let Some(m) = prio_map.as_mut() {
            let v = export::v1_priority(&cols, &rec).unwrap_or(0.0);
            if v != 0.0 {
                prio_nonzero += 1;
                let at = id_of[row] as usize * 8;
                m[at..at + 8].copy_from_slice(&v.to_le_bytes());
            }
        }
        row += 1;
    }
    drop(fps);
    if let Some(m) = prio_map.take() {
        m.flush().unwrap_or_else(|e| die(&e.to_string()));
    }
    let t_pos = t0.elapsed();

    // Out-edge blocks: by parent id, then edge id.
    let mut by_parent: Vec<(u64, u64, u64, Move)> =
        edges.iter().map(|&(id, p, c, mv)| (id_of[p as usize], id, id_of[c as usize], mv)).collect();
    by_parent.sort_unstable_by_key(|e| (e.0, e.1));
    let mut block: Vec<Edge> = Vec::new();
    let mut i = 0usize;
    let mut dup_moves = 0u64;
    while i < by_parent.len() {
        let p = by_parent[i].0;
        block.clear();
        while i < by_parent.len() && by_parent[i].0 == p {
            let e = Edge { child: PosId(by_parent[i].2), mv: by_parent[i].3 };
            if block.iter().any(|b| b.mv == e.mv) {
                dup_moves += 1;
            }
            block.push(e);
            i += 1;
        }
        bl.set_children(p, &block).unwrap_or_else(|e| die(&e.to_string()));
    }
    drop(by_parent);
    // Parent lists: by child id, then edge id; each parent once.
    let mut by_child: Vec<(u64, u64, u64)> = edges.iter().map(|&(id, p, c, _)| (id_of[c as usize], id, id_of[p as usize])).collect();
    drop(edges);
    by_child.sort_unstable_by_key(|e| (e.0, e.1));
    let mut seen: Vec<u64> = Vec::new();
    let mut multi_parent = 0u64;
    let mut i = 0usize;
    while i < by_child.len() {
        let c = by_child[i].0;
        seen.clear();
        while i < by_child.len() && by_child[i].0 == c {
            let p = by_child[i].2;
            if !seen.contains(&p) {
                seen.push(p);
                bl.add_parent(c, p).unwrap_or_else(|e| die(&e.to_string()));
            }
            i += 1;
        }
        if seen.len() > 1 {
            multi_parent += 1;
        }
    }
    let n_edges = by_child.len() as u64;
    drop(by_child);
    let blob_fens = bl.blob_fens;
    let t_edges_written = t0.elapsed();

    let meta = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let counts = [
        ("positions", n as u64),
        ("edges", n_edges),
        ("orphans", orphans as u64),
        ("dangling_edges", dangling),
        ("bad_edges", bad_edges),
        ("bad_rows", bad_rows),
        ("ext_records", exts),
        ("blobs", blobs),
        ("v1_priorities", prio_nonzero),
        ("blob_fens", blob_fens),
        ("duplicate_moves", dup_moves),
        ("multi_parent_children", multi_parent),
        ("position_csv_bytes", meta(&pos_path)),
        ("edge_csv_bytes", meta(&edge_path)),
    ];
    let genesis = Fact::Genesis(Genesis {
        source: "pg-export".into(),
        created_unix: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0),
        note: format!("av2-load {} {}", pos_path.display(), edge_path.display()),
        counts: counts.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
    });
    let store = bl.finish(&av2_facts::encode_all(&[genesis])).unwrap_or_else(|e| die(&e.to_string()));
    let t_done = t0.elapsed();
    let (_, live) = store.live_bytes();
    let log = store.log_bytes();
    drop(store);
    let mut j = String::from("{\"stage\":\"load\"");
    for (k, v) in counts {
        j.push_str(&format!(",\"{k}\":{v}"));
    }
    j.push_str(&format!(
        ",\"secs_keys\":{:.2},\"secs_edges_read\":{:.2},\"secs_positions\":{:.2},\"secs_edges_written\":{:.2},\"secs_total\":{:.2},\"graph_bytes\":{},\"bytes_per_position\":{:.1},\"log_bytes\":{}}}",
        t_keys.as_secs_f64(),
        t_edges.as_secs_f64(),
        t_pos.as_secs_f64(),
        t_edges_written.as_secs_f64(),
        t_done.as_secs_f64(),
        live,
        live as f64 / n.max(1) as f64,
        log
    ));
    emit(&out, &j);
}

mod pgload {
    use super::START_KEY;
    use av2_facts::{Fact, Genesis};
    use av2_model::{Core, Edge, Ext, Fingerprint, Move, PackedFen, PosId};
    use av2_store::Config;
    use av2_store::loader::BulkLoader;
    use av2_tools::pgdump::{Archive, TableRows};
    use av2_tools::{Args, die, emit, export};
    use std::io::{BufReader, BufWriter, Read, Write};
    use std::time::Instant;

    /// One v1 edge: its id, its two ends (rows, then ids) and its move.
    #[derive(Clone, Copy)]
    #[repr(C, packed)]
    struct E {
        id: u32,
        p: u32,
        c: u32,
        mv: u16,
    }

    /// Sorted `(fingerprint, row)` pairs with a 2^20-bucket prefix index.
    struct Keys {
        v: Vec<(Fingerprint, u32)>,
        top: Vec<u32>,
    }

    const TOP_BITS: u32 = 20;

    impl Keys {
        fn index(&mut self) {
            let mut top = vec![0u32; (1 << TOP_BITS) + 1];
            let mut j = 0usize;
            for (t, slot) in top.iter_mut().enumerate() {
                while j < self.v.len() && ((self.v[j].0.hi64() >> (64 - TOP_BITS)) as usize) < t {
                    j += 1;
                }
                *slot = j as u32;
            }
            self.top = top;
        }
        #[inline]
        fn find(&self, fp: &Fingerprint) -> Option<u32> {
            let t = (fp.hi64() >> (64 - TOP_BITS)) as usize;
            let (lo, hi) = (self.top[t] as usize, self.top[t + 1] as usize);
            self.v[lo..hi].binary_search_by(|k| k.0.cmp(fp)).ok().map(|i| self.v[lo + i].1)
        }
    }

    fn fp_of(b: &[u8]) -> Result<Fingerprint, String> {
        let s = std::str::from_utf8(b).map_err(|_| "key not UTF-8".to_string())?;
        Fingerprint::from_hex(s).map_err(|e| format!("key {s:?}: {e}"))
    }

    fn col(rows: &TableRows, name: &str) -> usize {
        rows.columns().iter().position(|c| c == name).unwrap_or_else(|| die(&format!("no column {name} in the dump")))
    }

    #[inline]
    fn field(line: &[u8], i: usize) -> &[u8] {
        line.split(|&c| c == b'\t').nth(i).unwrap_or(b"")
    }

    fn progress(what: &str, n: u64, t0: Instant) {
        if n.is_multiple_of(20_000_000) {
            eprintln!("{what}: {}M rows, {:.0} s", n / 1_000_000, t0.elapsed().as_secs_f64());
        }
    }

    const REC_EXT: u8 = 1;
    const REC_FEN: u8 = 2;

    pub fn run(a: &Args) {
        let dump = a.path("pgdump");
        let out_dir = a.path("out");
        let tmp = a.get("tmp").map(std::path::PathBuf::from).unwrap_or_else(|| out_dir.with_extension("load-tmp"));
        let out = a.get("json").map(std::path::PathBuf::from);
        let lenient = a.flag("lenient");
        let window = a.n("window", 16_000_000).max(1);
        let root = Fingerprint::from_hex(&a.s("root", START_KEY)).unwrap_or_else(|e| die(&e.to_string()));
        let cfg = Config { shard_bits: a.n("shard-bits", 14) as u32, durable: true, ..Config::default() };
        let t0 = Instant::now();
        let mut ar = Archive::open(&dump).unwrap_or_else(|e| die(&format!("{}: {e}", dump.display())));
        ar.locate().unwrap_or_else(|e| die(&e.to_string()));
        let t_locate = t0.elapsed();

        // Pass 1: position keys, in dump order.
        let mut keys = Keys { v: Vec::with_capacity(a.n("positions-hint", 0) as usize), top: Vec::new() };
        let mut rows = ar.rows("atomicdb_position").unwrap_or_else(|e| die(&e.to_string()));
        let kc = col(&rows, "key");
        while let Some(line) = rows.next_line().unwrap_or_else(|e| die(&e.to_string())) {
            let r = keys.v.len();
            let fp = fp_of(field(line, kc)).unwrap_or_else(|e| {
                die(&format!(
                    "position row {}: {e} (line of {} bytes: {:?})",
                    r + 1,
                    line.len(),
                    String::from_utf8_lossy(&line[..line.len().min(200)])
                ))
            });
            if r >= u32::MAX as usize {
                die("more than 2^32 positions");
            }
            keys.v.push((fp, r as u32));
            progress("keys", r as u64 + 1, t0);
        }
        let pos_text_bytes = rows.bytes;
        let blank_lines = rows.blank;
        drop(rows);
        let n = keys.v.len();
        keys.v.sort_unstable_by_key(|k| k.0);
        if let Some(w) = keys.v.windows(2).find(|w| w[0].0 == w[1].0) {
            die(&format!("duplicate key {} (rows {} and {})", w[0].0.to_hex(), w[0].1, w[1].1));
        }
        keys.index();
        let t_keys = t0.elapsed();
        eprintln!("keys: {n} positions, {:.0} s", t_keys.as_secs_f64());

        // Pass 2: edges, as (id, parent row, child row, move).
        let mut edges: Vec<E> = Vec::with_capacity(a.n("edges-hint", 0) as usize);
        let mut rows = ar.rows("atomicdb_edge").unwrap_or_else(|e| die(&e.to_string()));
        let (ci, cm, cc, cp) = (col(&rows, "id"), col(&rows, "move_uci"), col(&rows, "child_id"), col(&rows, "parent_id"));
        let (mut dangling, mut bad_edges, mut edge_rows) = (0u64, 0u64, 0u64);
        while let Some(line) = rows.next_line().unwrap_or_else(|e| die(&e.to_string())) {
            edge_rows += 1;
            progress("edges", edge_rows, t0);
            let mut f = [&b""[..]; 8];
            for (i, x) in line.split(|&c| c == b'\t').take(8).enumerate() {
                f[i] = x;
            }
            let parsed = (|| -> Result<(u32, Move, Fingerprint, Fingerprint), String> {
                let id: u64 = std::str::from_utf8(f[ci]).ok().and_then(|s| s.parse().ok()).ok_or("edge id")?;
                let id = u32::try_from(id).map_err(|_| format!("edge id {id} beyond 32 bits"))?;
                let mv = Move::parse(std::str::from_utf8(f[cm]).map_err(|_| "move")?).map_err(|e| e.to_string())?;
                Ok((id, mv, fp_of(f[cp])?, fp_of(f[cc])?))
            })();
            match parsed {
                Ok((id, mv, pf, cf)) => match (keys.find(&pf), keys.find(&cf)) {
                    (Some(p), Some(c)) => edges.push(E { id, p, c, mv: mv.0 }),
                    _ => dangling += 1,
                },
                Err(e) => {
                    bad_edges += 1;
                    if !lenient {
                        die(&format!("edge row {edge_rows}: {e}"));
                    }
                }
            }
        }
        let edge_text_bytes = rows.bytes;
        drop(rows);
        edges.sort_unstable_by_key(|e| e.id);
        if let Some(w) = edges.windows(2).find(|w| w[0].id == w[1].id) {
            die(&format!("duplicate edge id {}", { w[0].id }));
        }
        let t_edges = t0.elapsed();
        eprintln!("edges: {} kept, {dangling} dangling, {:.0} s", edges.len(), t_edges.as_secs_f64());

        // Ids in creation order (same rule as the CSV load): orphans first,
        // the root at 0 and the others in dump order, then every position
        // in the order of its first incoming edge.
        let mut has_in = vec![0u64; n.div_ceil(64)];
        for e in &edges {
            let c = e.c as usize;
            has_in[c >> 6] |= 1 << (c & 63);
        }
        let orphan = |r: usize| has_in[r >> 6] & (1 << (r & 63)) == 0;
        let mut id_of = vec![u32::MAX; n];
        let mut next = 0u32;
        if let Some(r) = keys.find(&root).map(|r| r as usize).filter(|&r| orphan(r)) {
            id_of[r] = 0;
            next = 1;
        }
        for (r, id) in id_of.iter_mut().enumerate() {
            if *id == u32::MAX && orphan(r) {
                *id = next;
                next += 1;
            }
        }
        let orphans = next as u64;
        drop(has_in);
        for e in &edges {
            let c = e.c as usize;
            if id_of[c] == u32::MAX {
                id_of[c] = next;
                next += 1;
            }
        }
        assert_eq!(next as usize, n, "every position gets an id");
        for e in edges.iter_mut() {
            e.p = id_of[e.p as usize];
            e.c = id_of[e.c as usize];
        }
        for k in keys.v.iter_mut() {
            k.1 = id_of[k.1 as usize];
        }

        // Edges first, so their memory is free for the position pass.
        let mut bl = BulkLoader::create(&out_dir, cfg, n as u64, edges.len() as u64).unwrap_or_else(|e| die(&e.to_string()));
        edges.sort_unstable_by_key(|e| (e.p, e.id));
        let mut block: Vec<Edge> = Vec::new();
        let (mut i, mut dup_moves) = (0usize, 0u64);
        while i < edges.len() {
            let p = edges[i].p;
            block.clear();
            while i < edges.len() && edges[i].p == p {
                let e = Edge { child: PosId(edges[i].c as u64), mv: Move(edges[i].mv) };
                if block.iter().any(|b| b.mv == e.mv) {
                    dup_moves += 1;
                }
                block.push(e);
                i += 1;
            }
            bl.set_children(p as u64, &block).unwrap_or_else(|e| die(&e.to_string()));
        }
        edges.sort_unstable_by_key(|e| (e.c, e.id));
        let (mut seen, mut multi_parent): (Vec<u32>, u64) = (Vec::new(), 0);
        let mut i = 0usize;
        while i < edges.len() {
            let c = edges[i].c;
            seen.clear();
            while i < edges.len() && edges[i].c == c {
                let p = edges[i].p;
                if !seen.contains(&p) {
                    seen.push(p);
                    bl.add_parent(c as u64, p as u64).unwrap_or_else(|e| die(&e.to_string()));
                }
                i += 1;
            }
            if seen.len() > 1 {
                multi_parent += 1;
            }
        }
        let n_edges = edges.len() as u64;
        drop(edges);
        bl.flush().unwrap_or_else(|e| die(&e.to_string()));
        let t_edges_written = t0.elapsed();
        eprintln!("edges written: {:.0} s", t_edges_written.as_secs_f64());

        // Pass 3: positions, into id-range buckets.  Blobs are appended
        // here, in dump order.
        std::fs::create_dir_all(&tmp).unwrap_or_else(|e| die(&format!("{}: {e}", tmp.display())));
        let nb = n.div_ceil(window as usize).max(1);
        let bucket_path = |b: usize| tmp.join(format!("bucket-{b:04}.bin"));
        let mut buckets: Vec<BufWriter<std::fs::File>> = (0..nb)
            .map(|b| BufWriter::with_capacity(4 << 20, std::fs::File::create(bucket_path(b)).unwrap_or_else(|e| die(&e.to_string()))))
            .collect();
        let mut rows = ar.rows("atomicdb_position").unwrap_or_else(|e| die(&e.to_string()));
        let cols = rows.cols();
        // v1's stored priority, for the queue's AUTO/FILL order and the
        // tombstones (docs/queue.md section 7): `<out>/v1prio.col`, 8 bytes
        // per id, only the non-zero values written (the file starts sparse).
        let mut prio = av2_tools::v1prio::Writer::create(&out_dir, n as u64).unwrap_or_else(|e| die(&e));
        let mut rec = csv::StringRecord::new();
        let (mut row, mut bad_rows, mut exts, mut blobs, mut tmp_bytes) = (0usize, 0u64, 0u64, 0u64, 0u64);
        let mut buf: Vec<u8> = Vec::with_capacity(256);
        while rows.next_record(&mut rec).unwrap_or_else(|e| die(&e.to_string())) {
            if row >= n {
                die("the position block has more rows on the second read");
            }
            let id = id_of[row];
            let p = match export::parse_position(&cols, &rec) {
                Ok(p) => p,
                Err(e) => {
                    bad_rows += 1;
                    if !lenient {
                        die(&format!("position row {}: {e}", row + 1));
                    }
                    let fp = fp_of(cols.get(&rec, "key").unwrap_or("").as_bytes()).unwrap_or_else(|e| die(&e));
                    export::PosRow {
                        fp,
                        core: Default::default(),
                        ext: Default::default(),
                        fen: None,
                        analysis: None,
                        passes: None,
                        won_line: None,
                    }
                }
            };
            if keys.find(&p.fp) != Some(id) {
                die(&format!("row {} ({}) does not match the first read of the dump", row + 1, p.fp.to_hex()));
            }
            prio.set(id as u64, export::v1_priority(&cols, &rec).unwrap_or(0.0));
            buf.clear();
            buf.extend_from_slice(&id.to_le_bytes());
            let ext = if p.needs_ext() {
                exts += 1;
                let mut e = p.ext;
                for (src, dst) in [(&p.analysis, &mut e.analysis), (&p.passes, &mut e.passes), (&p.won_line, &mut e.won_line)] {
                    if let Some(t) = src {
                        *dst = bl.put_blob(t.as_bytes()).unwrap_or_else(|e| die(&e.to_string()));
                        blobs += 1;
                    }
                }
                Some(e)
            } else {
                None
            };
            let fen = p.fen.as_deref().map(|f| bl.pack_fen(f).unwrap_or_else(|e| die(&e.to_string())));
            buf.push(if ext.is_some() { REC_EXT } else { 0 } | if fen.is_some() { REC_FEN } else { 0 });
            buf.extend_from_slice(&p.core.to_bytes());
            if let Some(f) = fen {
                buf.extend_from_slice(&f.0);
            }
            if let Some(e) = ext {
                buf.extend_from_slice(&e.to_bytes());
            }
            buckets[id as usize / window as usize].write_all(&buf).unwrap_or_else(|e| die(&e.to_string()));
            tmp_bytes += buf.len() as u64;
            row += 1;
            progress("positions", row as u64, t0);
        }
        drop(rows);
        if row != n {
            die(&format!("the position block has {row} rows on the second read, {n} on the first"));
        }
        let prio_nonzero = prio.finish().unwrap_or_else(|e| die(&e));
        drop(id_of);
        for b in buckets.iter_mut() {
            b.flush().unwrap_or_else(|e| die(&e.to_string()));
        }
        drop(buckets);
        let t_pos_read = t0.elapsed();
        eprintln!("positions read: {:.0} s, {:.1} GB of bucket files", t_pos_read.as_secs_f64(), tmp_bytes as f64 / 1e9);

        // Replay the buckets: each touches one window of the columns.
        let core_len = av2_model::record::CORE_SIZE;
        let ext_len = av2_model::record::EXT_SIZE;
        let fen_len = av2_model::fen::FEN_SIZE;
        for b in 0..nb {
            let path = bucket_path(b);
            let mut r = BufReader::with_capacity(8 << 20, std::fs::File::open(&path).unwrap_or_else(|e| die(&e.to_string())));
            let mut head = [0u8; 5];
            let mut body = vec![0u8; core_len + fen_len + ext_len];
            loop {
                match r.read_exact(&mut head) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => die(&e.to_string()),
                }
                let id = u32::from_le_bytes(head[..4].try_into().unwrap()) as u64;
                let flags = head[4];
                let len = core_len + if flags & REC_FEN != 0 { fen_len } else { 0 } + if flags & REC_EXT != 0 { ext_len } else { 0 };
                r.read_exact(&mut body[..len]).unwrap_or_else(|e| die(&e.to_string()));
                let core = Core::decode(&body[..core_len]);
                let mut o = core_len;
                let fen = (flags & REC_FEN != 0).then(|| {
                    let mut f = PackedFen([0u8; av2_model::fen::FEN_SIZE]);
                    f.0.copy_from_slice(&body[o..o + fen_len]);
                    o += fen_len;
                    f
                });
                let ext = (flags & REC_EXT != 0).then(|| Ext::decode(&body[o..o + ext_len]));
                bl.set_record(id, core, ext, fen).unwrap_or_else(|e| die(&e.to_string()));
            }
            drop(r);
            bl.flush().unwrap_or_else(|e| die(&e.to_string()));
            let _ = std::fs::remove_file(&path);
            eprintln!("bucket {}/{nb}: {:.0} s", b + 1, t0.elapsed().as_secs_f64());
        }
        let _ = std::fs::remove_dir(&tmp);
        let blob_fens = bl.blob_fens;
        let t_pos = t0.elapsed();

        let counts = [
            ("positions", n as u64),
            ("edges", n_edges),
            ("edge_rows", edge_rows),
            ("orphans", orphans),
            ("dangling_edges", dangling),
            ("bad_edges", bad_edges),
            ("bad_rows", bad_rows),
            ("ext_records", exts),
            ("blobs", blobs),
            ("v1_priorities", prio_nonzero),
            ("blob_fens", blob_fens),
            ("duplicate_moves", dup_moves),
            ("multi_parent_children", multi_parent),
            ("dump_bytes", std::fs::metadata(&dump).map(|m| m.len()).unwrap_or(0)),
            ("position_text_bytes", pos_text_bytes),
            ("edge_text_bytes", edge_text_bytes),
            ("bucket_bytes", tmp_bytes),
            ("blank_lines", blank_lines),
        ];
        let genesis = Fact::Genesis(Genesis {
            source: "pg-dump".into(),
            created_unix: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0),
            note: format!("av2-load --pgdump {}", dump.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default()),
            counts: counts.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        });
        let store = bl.finish_with_keys(&keys.v, &av2_facts::encode_all(&[genesis])).unwrap_or_else(|e| die(&e.to_string()));
        drop(keys);
        let t_done = t0.elapsed();
        let (_, live) = store.live_bytes();
        let log = store.log_bytes();
        drop(store);
        let mut j = String::from("{\"stage\":\"load_pgdump\"");
        for (k, v) in counts {
            j.push_str(&format!(",\"{k}\":{v}"));
        }
        j.push_str(&format!(
            ",\"secs_locate\":{:.1},\"secs_keys\":{:.1},\"secs_edges_read\":{:.1},\"secs_edges_written\":{:.1},\"secs_positions_read\":{:.1},\"secs_positions_written\":{:.1},\"secs_total\":{:.1},\"graph_bytes\":{live},\"bytes_per_position\":{:.1},\"log_bytes\":{log}}}",
            t_locate.as_secs_f64(),
            t_keys.as_secs_f64(),
            t_edges.as_secs_f64(),
            t_edges_written.as_secs_f64(),
            t_pos_read.as_secs_f64(),
            t_pos.as_secs_f64(),
            t_done.as_secs_f64(),
            live as f64 / n.max(1) as f64,
        ));
        emit(&out, &j);
    }
}
