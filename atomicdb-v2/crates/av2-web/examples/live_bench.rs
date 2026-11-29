//! Timings of the pages `docs/web.md` section 2.14 backs with real sources:
//! the workers page, the home's live sections, the roots page and the
//! campaigns' reach, over a synthetic store, queue copy and projection of
//! production's shape (280 live workers, 500 watched positions, a month of
//! hourly snapshots, an hour of searches, a week of closure events).
//!
//! ```text
//! cargo run --release -p av2-web --features store --example live_bench -- \
//!     --dir D:\scratch\live-bench [--n 1000000] [--events 1000000] [--catalogue ../atomicdb/data/atomic_openings_v1.json]
//! ```
//!
//! Prints the building blocks (census, priority scan, reach walk, each
//! source) and then each page through the router, as `av2-web bench` does:
//! the first request (render and compression) and cached hits.

use av2_model::{Core, Edge, Ext, Fingerprint, GraphRead, GraphWrite, Move, PosId};
use av2_queue::{Ping, QueueState, Source, TState, Task};
use av2_web::read::SiteRead;
use av2_web::store_site::*;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Instant;

struct VecPrio(Vec<f64>);

impl av2_queue::StoredPriority for VecPrio {
    fn get(&self, pos: u64) -> f64 {
        self.0.get(pos as usize).copied().unwrap_or(0.0)
    }
}

fn arg(name: &str) -> Option<String> {
    let mut it = std::env::args();
    while let Some(a) = it.next() {
        if a == name {
            return it.next();
        }
    }
    None
}

/// A filler fingerprint that no real position has.
fn fp(i: u64) -> Fingerprint {
    let mut f = [0xA5u8; 12];
    f[..8].copy_from_slice(&i.to_le_bytes());
    Fingerprint(f)
}

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

fn main() {
    let dir = std::path::PathBuf::from(arg("--dir").expect("--dir DIR (scratch, deleted at the end)"));
    let n: u64 = arg("--n").and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
    let events: u64 = arg("--events").and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
    let catalogue = arg("--catalogue").unwrap_or_else(|| "../atomicdb/data/atomic_openings_v1.json".into());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let now = now_ms();
    let mut rng = Lcg(29);

    // ---------------------------------------------------------- the store
    let t = Instant::now();
    let cfg = av2_store::Config { durable: false, initial_positions: n + 100_000, ..Default::default() };
    let mut s = av2_store::Store::create(&dir.join("store"), cfg).unwrap();
    let key = |fen: &str| av2_chess::key_of(fen).fingerprint();
    let mut b = s.batch();
    let start = av2_chess::start_fen();
    let mut rc = Core { eval_cp: 1262, best_move: Move::parse("g1f3").unwrap(), ..Default::default() };
    rc.set_flag(av2_model::record::F_EXPANDED, true);
    let root = b.create(key(&start), Some(&av2_chess::canonical_fen(&start)), rc).unwrap();
    // Real lines from the start position (the leases and up-next rows are
    // labelled by walking them): 400 random games of 30 plies.
    let mut by_fen: HashMap<String, PosId> = HashMap::from([(av2_chess::canonical_fen(&start), root)]);
    let mut children: HashMap<PosId, Vec<Edge>> = HashMap::new();
    let mut line_ends: Vec<(PosId, Vec<String>)> = Vec::new();
    for _ in 0..400 {
        let (mut fen, mut at, mut moves) = (start.clone(), root, Vec::new());
        for _ in 0..30 {
            let legal = av2_chess::legal_moves(&fen).unwrap_or_default();
            if legal.is_empty() {
                break;
            }
            let mv = legal[rng.next() as usize % legal.len()].clone();
            let Ok(next) = av2_chess::apply_move(&fen, &mv) else { break };
            let canon = av2_chess::canonical_fen(&next);
            let id = match by_fen.get(&canon) {
                Some(&id) => id,
                None => {
                    let mut c = Core { eval_cp: (rng.next() % 2000) as i16 - 1000, ..Default::default() };
                    c.set_flag(av2_model::record::F_BLACK_TO_MOVE, next.split(' ').nth(1) == Some("b"));
                    let id = b.create(key(&next), Some(&canon), c).unwrap();
                    by_fen.insert(canon, id);
                    id
                }
            };
            let es = children.entry(at).or_default();
            if !es.iter().any(|e| e.child == id) {
                es.push(Edge { child: id, mv: Move::parse(&mv).unwrap() });
            }
            moves.push(mv);
            fen = next;
            at = id;
        }
        line_ends.push((at, moves));
    }
    for (p, es) in &children {
        b.set_children(*p, es).unwrap();
    }
    s.commit(b, &[]).unwrap();
    let real = by_fen.len() as u64;
    // Fillers: a 4-ary tree under the first child of the start position (the
    // reach walk), a quarter solved, half searched, a tenth in campaign 7.
    let first_child = children[&root][0].child;
    let base = s.reader().read(|v| v.len());
    let mut made = 0u64;
    while made < n {
        let mut b = s.batch();
        let upto = (made + 100_000).min(n);
        for i in made..upto {
            let mut c = Core { eval_cp: (rng.next() % 600) as i16, ..Default::default() };
            // A quarter solved, never the subtree's own root.
            if i % 4 == 3 {
                c.set_status(av2_model::Status::Draw, av2_model::Closure::Minimax, av2_model::record::Proof::None);
            }
            let id = b.create(fp(i), None, c).unwrap();
            if i % 2 == 0 || i % 10 == 0 {
                b.put_ext(
                    id,
                    Ext {
                        nodes_invested: if i % 2 == 0 { 128_000_000 } else { 0 },
                        campaign: if i % 10 == 0 { 7 } else { 0 },
                        ..Default::default()
                    },
                )
                .unwrap();
            }
        }
        // Parent i's children are 4i+1..4i+4 (filler indexes).
        let parents: Vec<u64> = (made / 4..upto.div_ceil(4)).collect();
        for p in parents {
            let kids: Vec<Edge> = (4 * p + 1..=4 * p + 4)
                .filter(|&c| c < upto)
                .map(|c| Edge { child: PosId(base + c), mv: Move::parse("a2a3").unwrap() })
                .collect();
            if p < upto && !kids.is_empty() {
                b.set_children(PosId(base + p), &kids).unwrap();
            }
        }
        if made == 0 {
            let mut es = children[&first_child].clone();
            es.push(Edge { child: PosId(base), mv: Move::parse("h2h3").unwrap() });
            b.set_children(first_child, &es).unwrap();
        }
        s.commit(b, &[]).unwrap();
        made = upto;
    }
    let reader = s.reader();
    let positions = reader.read(|v| v.len());
    println!("store: {positions} positions ({real} on real lines) built in {:.1} s", t.elapsed().as_secs_f64());

    // ---------------------------------------------------------- queue copy
    let mut q = QueueState::default();
    let accounts = ["jeanHeibig", "BManBJ", "Torom", "cz_eclipsia", "rhaxier", "Wolfram"];
    let mut id = 1u64;
    for w in 0..280u64 {
        let owner = accounts[(w % 6) as usize];
        let machine = format!("{owner}-box{}#{}", w % 7, w);
        let (pos, moves) = &line_ends[w as usize % line_ends.len()];
        let mut t = Task::new(id, pos.0, 0, 512_000_000, now - 600_000);
        t.state = TState::Leased;
        t.source = Source::User;
        t.requested_by = owner.into();
        t.machine = machine.clone();
        t.leased_at = Some(now - 120_000);
        t.heartbeat_at = Some(now - 5_000);
        t.token = format!("tok{w}");
        if w % 3 == 0 {
            t.route = moves.join(",");
        }
        q.import_task(t);
        q.import_ping(
            &machine,
            owner,
            Ping { threads: 1, hash_mb: 512, os: "Linux".into(), last_seen: now - 2_000, current_task: Some(id), ..Default::default() },
        );
        id += 1;
    }
    for i in 0..10_000u64 {
        let mut t = Task::new(id, base + (i * 37) % n, 0, 128_000_000, now - 3_600_000);
        t.source = Source::User;
        t.requested_by = accounts[(i % 6) as usize].into();
        q.import_task(t);
        id += 1;
    }
    let queue: SharedQueue = Arc::new(RwLock::new(QueueCopy { state: q, generation: 1 }));
    let mut prio = vec![0.0; positions as usize];
    for (i, p) in prio.iter_mut().enumerate() {
        *p = (rng.next() % 1_000_000) as f64 / 10.0 - if i % 3 == 0 { 1e9 } else { 0.0 };
    }
    for (pos, _) in line_ends.iter().take(50) {
        prio[pos.0 as usize] = 1e6;
    }

    // ---------------------------------------------------------- projection
    let t = Instant::now();
    let db = dir.join("meta.sqlite");
    drop(av2_projection::Projector::open(&db, Box::new(av2_projection::NoResolver)).unwrap());
    let mut c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = OFF;").unwrap();
    let text = std::fs::read_to_string(&catalogue).unwrap_or_else(|_| r#"{"entries": []}"#.into());
    let entries = catalogue_entries(&text).unwrap_or_default();
    let tx = c.transaction().unwrap();
    {
        let mut watch = tx.prepare("INSERT OR IGNORE INTO watched_key (key, source, added) VALUES (?1, ?2, 1)").unwrap();
        let mut ext = tx
            .prepare(
                "INSERT OR IGNORE INTO root_extreme VALUES (?1, 1300, 'UNKNOWN', ?2, 709, 'UNKNOWN', ?2, 1262, 'UNKNOWN', ?2, 13804, ?3)",
            )
            .unwrap();
        let mut keys: Vec<(String, &str)> = av2_view::roots::first_table().into_iter().map(|w| (w.key, "ROOT")).collect();
        keys.extend(entries.iter().map(|e| (e.key.clone(), "OPENING")));
        keys.extend((0..100).map(|i| (format!("{:064x}", 0xC0FFEE + i), "COMMUNITY")));
        for (k, source) in &keys {
            watch.execute(rusqlite::params![k, source]).unwrap();
            ext.execute(rusqlite::params![k, now - 86_400_000, now - 30 * 86_400_000]).unwrap();
        }
        let mut snap = tx.prepare("INSERT INTO progress_snapshot (bucket_start, row) VALUES (?1, ?2)").unwrap();
        let mut line = tx
            .prepare(
                "INSERT INTO main_line_snapshot (bucket_start, captured_at, value, status, plies, moves, san, end_key, end_reason)
                 VALUES (?1, ?1, 1214, 'UNKNOWN', ?2, ?3, '', ?4, 'NO_MOVE')",
            )
            .unwrap();
        let hour = now - now.rem_euclid(3_600_000);
        let (end, moves) = &line_ends[0];
        let end_key = reader.read(|v| av2_model::Key::of_canonical_fen(&v.fen(*end).unwrap()).to_hex());
        for h in 0..720i64 {
            let b = hour - h * 3_600_000;
            let row = format!(
                r#"{{"bucket_start": {b}, "positions_total": {positions}, "positions_closed": {}, "engine_nodes_total": {},
                    "frontier_and_nodes": 227, "frontier_dn_median": 76, "frontier_dn_thin": 48, "frontier_saturated": 0,
                    "human_close_median_seconds": 3198, "human_close_samples": 501}}"#,
                positions / 4,
                847_000_000_000_000i64 - h * 1_000_000_000_000
            );
            snap.execute(rusqlite::params![b, row]).unwrap();
            line.execute(rusqlite::params![b, moves.len() as i64, moves.join(" "), end_key]).unwrap();
        }
        let start_key = av2_chess::root_key().to_hex();
        let mut rec = tx.prepare("INSERT INTO root_record (key, value, status, at) VALUES (?1, ?2, 'UNKNOWN', ?3)").unwrap();
        for i in 0..44i64 {
            rec.execute(rusqlite::params![start_key, 1250 + i, now - (44 - i) * 15 * 3_600_000]).unwrap();
        }
        let mut task = tx
            .prepare(
                "INSERT INTO task (id, state, source, requested_by, delivered_by, machine, nodes_searched, elapsed_seconds, created, completed)
                 VALUES (?1, 'COMPLETED', 'USER', ?2, ?2, ?3, 512000000, 420.0, ?4, ?4)",
            )
            .unwrap();
        for i in 0..14_000i64 {
            let w = i % 280;
            let owner = accounts[(w % 6) as usize];
            task.execute(rusqlite::params![i + 1, owner, format!("{owner}-box{}#{}", w % 7, w), now - (i * 257) % 3_600_000]).unwrap();
        }
        let mut ev = tx.prepare("INSERT INTO db_event (ts, kind, source) VALUES (?1, 'NODE_CLOSED', ?2)").unwrap();
        for i in 0..events as i64 {
            ev.execute(rusqlite::params![now - (i * 604_799_000 / events as i64), if i % 100 == 0 { "NONE" } else { "USER" }]).unwrap();
        }
        tx.execute(
            "INSERT INTO campaign (id, name, root_key, line_san, state, votes, proposed_by) VALUES
                (7, 'Should be easiest proof for nf3 e5', ?1, '1. Nf3 e5 2. e4', 'ACTIVE', 18, 'quasa')",
            [reader.read(|v| av2_model::Key::of_canonical_fen(&v.fen(first_child).unwrap()).to_hex())],
        )
        .unwrap();
        for i in 0..7 {
            let (end, _) = &line_ends[10 + i];
            let k = reader.read(|v| av2_model::Key::of_canonical_fen(&v.fen(*end).unwrap()).to_hex());
            tx.execute(
                "INSERT INTO campaign (id, name, root_key, line_san, state, votes, proposed_by) VALUES (?1, ?2, ?3, '1. Nf3 f6 2. e4', 'PROPOSED', ?4, 'Wolfram')",
                rusqlite::params![20 + i as i64, format!("proposal {i}"), k, 8 - i as i64],
            )
            .unwrap();
        }
    }
    tx.commit().unwrap();
    drop(c);
    let meta = Arc::new(MetaReader::open(&db).unwrap());
    println!("projection built in {:.1} s ({events} closure events)", t.elapsed().as_secs_f64());

    // ---------------------------------------------------------- blocks
    let t = Instant::now();
    let census = measure_census(&reader);
    let census_ms = ms(t);
    println!(
        "census: {census_ms:.0} ms for {} positions ({:.2} s per 100M); closed {}, campaign 7 {:?}",
        census.total,
        census_ms / census.total as f64 * 1e8 / 1e3,
        census.closed,
        census.campaigns.get(&7)
    );
    let t = Instant::now();
    let top = top_priorities(&VecPrio(prio.clone()), positions, 8192);
    let scan_ms = ms(t);
    println!(
        "priority scan: {scan_ms:.0} ms for {positions} positions ({:.2} s per 100M), kept {}",
        scan_ms / positions as f64 * 1e8 / 1e3,
        top.ranked.len()
    );
    let t = Instant::now();
    let r = measure_reach(&reader, first_child, 300_000);
    println!("reach walk (cap 300k): {:.0} ms, {} positions, capped {}", ms(t), r.total, r.capped);
    let t = Instant::now();
    let a = meta.attribution(now).unwrap();
    println!("attribution query: {:.0} ms over {} events of the week", ms(t), a.week.total);
    let t = Instant::now();
    let act = meta.activity(now).unwrap();
    println!("activity query: {:.0} ms ({} closures in 24 h)", ms(t), act.closed_24h);

    // ---------------------------------------------------------- pages
    let cat = av2_view::openings::Catalog::parse(&text).unwrap_or_default();
    let cat = Arc::new(cat);
    let names: Names = Arc::new(move || cat.clone());
    let site = StoreSite::new(reader.clone(), None, Some(queue))
        .with_meta(meta)
        .with_priority(Arc::new(VecPrio(prio)))
        .with_catalogue(entries)
        .with_names(names);
    let site: Arc<dyn SiteRead> = Arc::new(site);
    for (what, f) in [
        ("workers()", Box::new(|| drop(site.workers())) as Box<dyn Fn()>),
        ("home() cold (census inline)", Box::new(|| drop(site.home()))),
        ("home() warm", Box::new(|| drop(site.home()))),
        ("roots() cold", Box::new(|| drop(site.roots()))),
        ("roots() cached", Box::new(|| drop(site.roots()))),
        ("campaigns()", Box::new(|| drop(site.campaigns()))),
    ] {
        let t = Instant::now();
        f();
        println!("{what:<32} {:>8.1} ms", ms(t));
    }
    let h = site.home();
    println!(
        "home: {} analyzing, {} up next, progress {:?}, {} campaign cards",
        h.analyzing.len(),
        h.upnext.len(),
        h.progress.as_ref().map(|p| (p.solved_first, p.n_first, p.solved_pct)),
        h.campaign_cards.len()
    );
    let state = av2_web::server::state(site.clone(), Arc::new(av2_web::auth::NoSessions), &dir.join("site"), "http://localhost");
    let app = av2_web::server::router(state);
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    println!("{:<24} {:>10} {:>9} {:>9} {:>9} {:>9}", "page", "first ms", "html B", "br B", "hit p50us", "hit p99us");
    for uri in ["/atomicdb/workers/", "/atomicdb/", "/atomicdb/roots/", "/atomicdb/campaigns/"] {
        rt.block_on(async {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;
            let req = |enc: &str| Request::builder().uri(uri).header("accept-encoding", enc).body(Body::empty()).unwrap();
            let t = Instant::now();
            let first = app.clone().oneshot(req("identity")).await.unwrap();
            let first_ms = ms(t);
            let raw = axum::body::to_bytes(first.into_body(), 1 << 26).await.unwrap().len();
            let br = axum::body::to_bytes(app.clone().oneshot(req("br")).await.unwrap().into_body(), 1 << 26).await.unwrap().len();
            let mut times = Vec::new();
            for _ in 0..2000 {
                let t = Instant::now();
                let r = app.clone().oneshot(req("br")).await.unwrap();
                let _ = axum::body::to_bytes(r.into_body(), 1 << 26).await.unwrap();
                times.push(t.elapsed().as_nanos() as u64);
            }
            times.sort_unstable();
            let p = |q: f64| times[((times.len() as f64 - 1.0) * q) as usize] as f64 / 1000.0;
            println!("{uri:<24} {first_ms:>10.1} {raw:>9} {br:>9} {:>9.1} {:>9.1}", p(0.5), p(0.99));
        });
    }
    drop(app);
    drop(site);
    drop(reader);
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
