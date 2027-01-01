//! av2-server: the writer service with stub rules and the metrics endpoint.
//!
//! ```text
//! av2-server --db DIR [--create] [--listen 127.0.0.1:9187] [--max-batch 256]
//!            [--bench-secs S --clients C [--rate R]] [--fsync-delay-ms D] [--serve] [--rules stub|pipeline|landing]
//!            [--backup-root DIR] [--perf-dir DIR] [--claims child|edge]
//! ```
//!
//! Without `--bench-secs` it serves `/metrics` until killed.  With it, `C`
//! client threads submit synthetic landings for `S` seconds (each as fast as
//! it is acknowledged, or `R` per second per client), then it prints the
//! throughput, the batch sizes group commit formed, submit-to-visible
//! quantiles and the per-stage means, and exits (or keeps serving with
//! `--serve`).
//!
//! `--rules pipeline` runs the real batch pipeline (`pipeline.rs`: av2-rules
//! with v1's loop rules, the queue, the proof numbers after the commit) on
//! synthetic prepared landings; `stub` (the default) the stub rules.
//!
//! `--meta FILE` (with `--rules pipeline` or `landing`) runs the relational
//! projection beside the writer: `meta.sqlite` follows the log, and its
//! gauges (`av2_projection_*`) are on `/metrics` (`projection.rs`).
//! `--measure` (with `--meta`, after the cut-over) also runs v1's hourly
//! capture and keeps the root extremes (`measure.rs`).
//! `--claims edge` switches the store to claims on edges (owner decision D4,
//! `docs/landing.md` section 5; one flag in the store's control block that
//! the writer and every reader follow), `--claims child` back to v1's.
//! `--rules landing` first re-lands the claims the queue accepted and that
//! had not landed when the process last stopped (`recovery`).
//!
//! Built with `--features web`, `--web ADDR` also serves the website from
//! this process (av2-web over the store's reader, the proof numbers and a
//! read copy of the queue published after each commit): `--site-root DIR`
//! (the assembled static site), `--origin URL`, and for signed-in visitors
//! `--django-db FILE --secret-file FILE` (docs/web.md).
//!
//! `--api ADDR` (implies `--rules pipeline`) serves the worker protocol and
//! the public JSON API (docs/api.md) from this process; with the same address
//! as `--web` both share one listener (`/atomicdb/api/...` to the API):
//!
//! ``text
//!   --django-db /opt/openbench/db.sqlite3 --secret-file /opt/openbench/Config/secret.key
//!   [--gate-policy FILE --engines-dir DIR] [--api-threads 4] [--tb-trusted a,b]
//!   [--land-threads 2 | --no-land]         (accepted searches land through stage (a), or are only logged)
//!   [--min-line-depth 6]                   (or AV2_MIN_LINE_DEPTH: lines searched to fewer plies write no value; 0 = off)
//!   [--meta meta.sqlite] [--openings atomicdb/data/atomic_openings_v1.json]   (roots, opening names)
//!   [--map-snapshot /opt/openbench/Media/atomicdb/conquest-map-v1.json.gz [--map-build-at 05:30]]   (api/map/v1)
//!   [--tb-paths "/opt/openbench/atomic-syzygy-345/;/opt/openbench/atomic-syzygy-6wdl/" --tb-server-max-men 6]
//!   [--fixture tests/golden/v1-20261128]   (with --create: load the api-golden rows first)
//!   [--test-accounts user:password,...]    (a throwaway Django-shaped account file, local tests only)
//!   AV2_PROVARI=1 AV2_PROVARI_BIN=... AV2_PROVARI_SHA256=...   (api/proof: provari proofs, off by default; api/proof.rs)
//!   AV2_PROOF_POSITIONS=0                  (accepted provari proofs do not write their positions; up to 4,000,000 of a proof are looked up by default)
//!   AV2_LOSER_OWN_MATE=0                   (a position's own search that mates its mover does not close it; on by default)
//!   AV2_LEFTOVER_CAP=0                     (a Black position's unsearched replies do not hold its value at its worst multipv line; on by default)
//!   AV2_AUTO_REBUY_GUARD=0                 (automatic searches may re-buy a budget already searched, as v1; on by default)
//!   AV2_COMPLETE_DISCREPANCIES=0           (a complete branch records no discrepancy, as v1; on by default)
//!   AV2_SMALL_FIRST=2-12                   (the first search of a position with 2 to 12 pieces is 8M nodes, not 64M; `all`: of every position; off by default)
//!   AV2_WHITE_LINES=1                      (searches with White to move go out with 2 lines from 128M on and 1 from 2B on; off by default)
//!   AV2_THREE_RULES=1                      (a position is worth its best move once every move has a number, its own search before; off by default)
//!   AV2_CONNECTION_PART=1                  (accounts that ask from the same connection share the turns of one account; off by default)
//!   AV2_LOOK_NODES=10000                   (after a search with Black to move the worker gives every reply it did not list this many nodes and sends the mates; off by default)
//!   AV2_LOOK_BLOCKS=256                    (a worker that can gets this many replies nobody searched with a big search and gives each AV2_LOOK_NODES nodes, 10000 without it; what it saw is kept in looks/, next to the store; off by default)
//!   AV2_LOOK_MATES=100                     (the mates that those looks saw close their positions once proven, at most this many a second; off by default)
//!   AV2_LEASE_BATCH=4                      (a worker that says it can hold them gets up to 4 searches of 8M nodes or less at once; off by default)
//!   AV2_MAIN_LINES_EVERY=20                (one lease in 20 takes a search of the list main-lines first, but not before a request the worker's account put first; off by default)
//!   AV2_NEW_NET_ONLY=1                     (a worker whose engine has a net from before 27-Dec-2026 gets no search; off by default)
//!   AV2_WORKER_PROVARI=10                  (after a search that ends with a win the site cannot check by itself, a worker that can gives provari this many seconds and sends the proof; off by default)
//!   AV2_PROOF_CACHE_GB=10                  ("Open the proof": how large proof-cache/, next to the store, may get; off by default)
//!   AV2_PROVE_WINS="60 20"                 (one lease in 20 brings a worker that can a shown win from prove-wins/list.txt, next to the store, and provari 60 seconds for it; off by default)
//!   AV2_WALKED_ONE_PLY=0                   (a walked value climbs any number of plies, as v1; on by default)
//!   AV2_REPLIES_SEARCHED=0                 (a Black position nobody searched is a floor even with every reply searched, as v1; on by default)
//!   AV2_PN_LOOPS=exact                     (a move that comes back is never the minimum of a proof number and costs nothing extra in a sum; off by default, as v1)
//!   AV2_LENGTHS_DIR=DIR                    (aiorla's `*.atomic.dtw.vbt` tables: a TB closure of so few men gets its mate length; off by default)
//!   AV2_ENDGAMES_DIR=DIR                   (the finished tables of endings that the page endgames/ shows, `.sure` and `.could`; none by default)
//!   AV2_ENDGAMES_SYZYGY=DIR[;DIR]          (the Syzygy tables of up to 5 men, for the captures on that page)
//!   AV2_OWN_TABLES_DIR=DIR                 (our own tables of endings with 7 to 10 men that `av2-sure` made: White's wins there close as TB; off by default)
//!   AV2_SUPPORTING_WINNERS=0               (a win's grade, move and distance come from every winning child, as v1; on by default)
//!   AV2_SERVER_DTZ=0                       (a TB closure's clock margin comes from the worker's DTZ as sent, as v1; on by default)
//!   AV2_MANIFEST_EVERY=240                 (checkpoints between two passes of the page checksums; 0 = never)
//!   AV2_PACK_BLOBS=1                       (write analyses packed; older builds then refuse the store)
//!   AV2_SHOWN_EVALS=FILE                  (pages and answers show the evals av2-shown keeps in FILE; the rules, the queue and the store keep theirs; off by default)
//! ``

// The release's allocator (feature mimalloc-override, docs/ops.md 11.2).
#[cfg(feature = "mimalloc-override")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Checkpoints between two passes of the page checksums (a checkpoint is
/// about 6 minutes in production: once a day).
const MANIFEST_EVERY: u64 = 240;

use av2_server::pipeline::{PipelineInput, PipelineRules};
use av2_server::stub::{StubInput, StubRules};
use av2_server::{Service, ServiceConfig, writer::STAGES};
use av2_store::{Config, Store};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

fn arg(name: &str) -> Option<String> {
    let v: Vec<String> = std::env::args().collect();
    v.iter().position(|a| a == name).and_then(|i| v.get(i + 1).cloned())
}
fn flag(name: &str) -> bool {
    std::env::args().any(|a| a == name)
}

/// The rules with the writer's restored state (`av2_server::restart`), the
/// claims to re-land, and the thread that keeps the snapshots current.
fn restored_rules(
    db: &std::path::Path,
    store: &Store,
    root: av2_model::PosId,
    projection: Option<&av2_server::projection::Projection>,
) -> (PipelineRules, av2_server::recovery::PendingLandings, std::thread::JoinHandle<()>) {
    fn empty_queue() -> av2_queue::QueueState {
        av2_queue::QueueState::new(av2_queue::QueueConfig::default())
    }
    let reader = store.reader();
    let lookup = av2_server::restart::key_lookup(&reader);
    let st = av2_server::restart::RestartState::load(db, empty_queue, &lookup).unwrap_or_else(|e| {
        eprintln!("error: restart state: {e}");
        std::process::exit(2)
    });
    eprintln!("av2-server: restart state at frame {}", st.seq);
    let pending = st.pending.clone();
    let mut rules = PipelineRules::with_defaults(root);
    st.install(&mut rules);
    // The people tables (trust, campaigns, moderation, watched keys, Alice
    // games): the projection's copy plus the frames after it.
    let meta = projection.map(|p| (p.reader(), p.status().applied_seq));
    let (people, frames) = av2_server::restart::restore_people(db, meta.as_ref().map(|(r, s)| (&**r, *s))).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2)
    });
    eprintln!("av2-server: people tables restored ({} frames replayed after the projection)", frames);
    *rules.people.write().unwrap() = people;
    // v1 `name_votes.min_votes()`: the review threshold of the name votes.
    rules.people.write().unwrap().names.min_votes =
        av2_server::moderation::min_votes_setting(std::env::var("ATOMICDB_NAME_REVIEW_MIN_VOTES").ok().as_deref());
    // The write depth threshold of the landings (owner, 6-Dec-2026).
    rules.min_line_depth =
        av2_landing::apply::min_line_depth_setting(arg("--min-line-depth").as_deref(), std::env::var("AV2_MIN_LINE_DEPTH").ok().as_deref());
    eprintln!("av2-server: lines below depth {} write no value (0 = off)", rules.min_line_depth);
    // The losing side's own mate (the 17-Dec-2026 poll): on unless `AV2_LOSER_OWN_MATE=0`.
    rules.own_mate = std::env::var("AV2_LOSER_OWN_MATE").map(|v| v.trim() != "0").unwrap_or(true);
    eprintln!("av2-server: the losing side's own mate closes the position: {}", rules.own_mate);
    rules.tables = server_tables();
    let every = Duration::from_secs(arg("--snapshot-secs").and_then(|v| v.parse().ok()).unwrap_or(600));
    let h = av2_server::restart::spawn_snapshotter(
        db.to_path_buf(),
        None,
        empty_queue,
        every,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        store.reader(),
    );
    (rules, pending, h)
}

fn main() {
    // The display-only entropy sums a defender's replies over its whole
    // legal move list (materialised or not): give it the move generator.
    av2_proof::entropy::set_legal_count(|fen| av2_chess::legal_moves(fen).ok().map(|m| m.len()));
    // math_god's leftover-replies rule (the 16-Dec-2026 poll): on unless
    // `AV2_LEFTOVER_CAP=0`.  Set before anything decides a value.
    let leftover = std::env::var("AV2_LEFTOVER_CAP").map(|v| v.trim() != "0").unwrap_or(true);
    av2_rules::config::set_leftover_cap(leftover);
    eprintln!("av2-server: a Black position's unsearched replies count at its worst multipv line: {leftover}");
    // The three rules (proposed 23-Dec-2026, off until approved);
    // `AV2_THREE_RULES=1`.  Set before anything decides a value.
    let three = std::env::var("AV2_THREE_RULES").is_ok_and(|v| v.trim() == "1");
    av2_rules::config::set_three_rules(three);
    eprintln!("av2-server: only the three simple rules decide a value: {three}");
    // jean, 20-Dec-2026: no automatic search re-buys a budget already
    // searched; `AV2_AUTO_REBUY_GUARD=0` restores the visit ladder alone.
    let rebuy = std::env::var("AV2_AUTO_REBUY_GUARD").map(|v| v.trim() != "0").unwrap_or(true);
    av2_queue::budget::set_rebuy_guard(rebuy);
    eprintln!("av2-server: automatic searches step past the budget already searched: {rebuy}");
    // jean, 28-Dec-2026: a smaller first search, by number of pieces.
    let small = av2_queue::budget::parse_small_first(&std::env::var("AV2_SMALL_FIRST").unwrap_or_default()).unwrap_or_else(|e| {
        eprintln!("av2-server: {e}; off");
        None
    });
    av2_queue::budget::set_small_first(small);
    eprintln!("av2-server: numbers of pieces whose first search is 8M: {small:?}");
    // math_god, 31-Dec-2026: fewer lines for the big searches with White to move.
    let lines = std::env::var("AV2_WHITE_LINES").is_ok_and(|v| v.trim() == "1");
    av2_queue::budget::set_white_lines(lines);
    eprintln!("av2-server: two lines from 128M and one from 2B with White to move: {lines}");
    // MoKy / jean, 20-Dec-2026 (BKD-5.6): a complete branch records its
    // discrepancies too, only to buy the child; `AV2_COMPLETE_DISCREPANCIES=0`.
    let complete = std::env::var("AV2_COMPLETE_DISCREPANCIES").map(|v| v.trim() != "0").unwrap_or(true);
    av2_rules::config::set_complete_discrepancies(complete);
    eprintln!("av2-server: a complete branch records its discrepancies: {complete}");
    // Eclipsia / jean, 20-Dec-2026 (BKD-1.4): a walked value counts for one
    // ply; `AV2_WALKED_ONE_PLY=0` lets it climb as v1 did.  Set before
    // anything decides a value.
    let walked = std::env::var("AV2_WALKED_ONE_PLY").map(|v| v.trim() != "0").unwrap_or(true);
    av2_rules::config::set_walked_one_ply(walked);
    eprintln!("av2-server: a walked value counts for one ply: {walked}");
    // jean, 22-Dec-2026 (BKD-3.5): a Black position whose every reply is
    // searched needs no search of its own; `AV2_REPLIES_SEARCHED=0`.
    let replies = std::env::var("AV2_REPLIES_SEARCHED").map(|v| v.trim() != "0").unwrap_or(true);
    av2_rules::config::set_replies_searched(replies);
    eprintln!("av2-server: a Black position with every reply searched counts as searched: {replies}");
    // Second opinion, finding 1 (approved by jean, 21-Dec-2026): a win takes
    // its grade, move and distance only from the winners that support it.
    // `AV2_SUPPORTING_WINNERS=0` reads every winning child, as v1.
    let supporting = std::env::var("AV2_SUPPORTING_WINNERS").map(|v| v.trim() != "0").unwrap_or(true);
    av2_rules::config::set_supporting_winners(supporting);
    eprintln!("av2-server: a win speaks only through the winners that support it: {supporting}");
    let db = std::path::PathBuf::from(arg("--db").expect("--db DIR"));
    let cfg = Config {
        // Simulation of a slower disk (production: 16 ms per fdatasync).
        fsync_delay: Duration::from_secs_f64(arg("--fsync-delay-ms").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 1e3),
        // The page checksums are for a scrub of this store;
        // backups do not carry them.  At every checkpoint they re-read about
        // 21 GB of changed chunks, 12 TB in 58 hours (22-Dec-2026).
        manifest_every: std::env::var("AV2_MANIFEST_EVERY").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(MANIFEST_EVERY),
        // Off until a release that reads packed text has run for a while:
        // after the first packed write an older build cannot open the graph.
        pack_blobs: std::env::var("AV2_PACK_BLOBS").is_ok_and(|v| v.trim() == "1"),
        ..Config::default()
    };
    eprintln!("av2-server: page checksums every {} checkpoints (0: never)", cfg.manifest_every);
    eprintln!("av2-server: new analyses are written packed: {}", cfg.pack_blobs);
    let fresh = flag("--create") && !db.join("graph").join("ctl").exists();
    #[allow(unused_mut)]
    let mut store = if fresh { Store::create(&db, cfg) } else { Store::open(&db, cfg) }.unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2)
    });
    #[cfg(feature = "api")]
    let mut fixture_searched = None;
    #[cfg(feature = "api")]
    if let Some(dir) = arg("--fixture").filter(|_| fresh) {
        let loaded = av2_server::api::fixture::load_store(&mut store, std::path::Path::new(&dir)).unwrap_or_else(|e| {
            eprintln!("error: fixture: {e}");
            std::process::exit(2)
        });
        eprintln!("av2-server: fixture loaded: {} positions, {} edges", loaded.positions, loaded.edges);
        fixture_searched = Some(loaded.searched);
    }
    if let Some(mode) = arg("--claims") {
        let on = match mode.as_str() {
            "edge" => true,
            "child" => false,
            other => {
                eprintln!("error: --claims {other}: child or edge");
                std::process::exit(2)
            }
        };
        let mut b = store.batch();
        av2_model::GraphWrite::set_claims_on_edges(&mut b, on).expect("claim mode");
        if !b.is_empty() {
            store.commit(b, &[]).expect("switch the claim mode");
            eprintln!("av2-server: claims on edges = {on}");
        }
    }
    let scfg = ServiceConfig {
        max_batch: arg("--max-batch").and_then(|v| v.parse().ok()).unwrap_or(256),
        metrics_addr: Some(arg("--listen").unwrap_or_else(|| "127.0.0.1:9187".into())),
        backup_root: arg("--backup-root").map(std::path::PathBuf::from),
        perf_dir: arg("--perf-dir").map(std::path::PathBuf::from),
    };
    if arg("--rules").as_deref() == Some("landing") {
        // The default campaign's root: the start position by key (`start_root`).
        let root = store.reader().read(|v| av2_server::pipeline::start_root(v));
        eprintln!("av2-server: campaign root (start position) is id {}", root.0);
        // Restart sequence (`av2_server::restart`): the writer's state outside
        // the graph from the newest snapshot plus the frames after it.
        let _projection = open_projection(&store, &db);
        let (rules, pending, _snapshots) = restored_rules(&db, &store, root, _projection.as_deref());
        let svc: Arc<Service<PipelineInput, av2_server::pipeline::PipelineOutput>> =
            Service::start_classified(store, rules, scfg, |i| !matches!(i, PipelineInput::Queue(_))).expect("start");
        register_projection(&svc, _projection.as_ref());
        // Restart safety: what the queue accepted and did not land.
        if !pending.pending.is_empty() {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
            let done = av2_server::landing::Lander::new(svc.reader()).recover(&svc, &pending, now);
            eprintln!("av2-server: re-landed {} accepted claims ({} failed)", done.len(), done.iter().filter(|d| d.1.is_err()).count());
        }
        run_landing(svc);
    } else if arg("--rules").as_deref() == Some("pipeline") || arg("--api").is_some() {
        // The default campaign's root: the start position by key (`start_root`).
        let root = store.reader().read(|v| av2_server::pipeline::start_root(v));
        eprintln!("av2-server: campaign root (start position) is id {}", root.0);
        #[allow(unused_mut)]
        let _projection = open_projection(&store, &db);
        let (mut rules, pending, _snapshots) = restored_rules(&db, &store, root, _projection.as_deref());
        #[cfg(feature = "web")]
        let web = web::prepare(&mut rules);
        #[cfg(feature = "web")]
        let people = rules.people.clone();
        #[cfg(feature = "api")]
        if let Some(s) = &fixture_searched {
            av2_server::api::fixture::import_searched(&mut rules.queue, s);
        }
        #[cfg(feature = "api")]
        let api = api_main::prepare(&mut rules);
        let (proofs, people_state) = (rules.proofs.clone(), rules.people.clone());
        let trust_people = rules.people.clone();
        let line_counts = rules.line_counts.clone();
        #[cfg(feature = "api")]
        let lander_people = rules.people.clone();
        // The selector (PRI-4.3/4.4, `selector.rs`): the lease's refill and
        // the pool mint through the pn selector; v1's stored priorities order
        // AUTO/FILL leases.  `--no-selector` leaves both off.
        let selector_on = !flag("--no-selector");
        rules.selector = selector_on;
        #[cfg(any(feature = "web", feature = "api"))]
        {
            rules.bell = shown_evals().map(|s| Arc::new(av2_server::bell::Bell::new(s)));
        }
        let bell = rules.bell.clone();
        // The "improve distance" request (owner, 1-Dec-2026), off by default.
        rules.improve_distance = flag("--improve-distance") || std::env::var("AV2_IMPROVE_DISTANCE").is_ok_and(|v| v == "1");
        if rules.improve_distance {
            eprintln!("av2-server: improve-distance requests on");
        }
        // Accounts on one connection share one account's turns (community
        // vote, 28-Dec-2026).
        if std::env::var("AV2_CONNECTION_PART").is_ok_and(|v| v == "1") {
            let c = av2_server::connections::Connections::open(&db.join("connections.json"), av2_server::measure::now_ms());
            rules.queue.set_connections(c.shared());
            rules.connections = Some(c);
            eprintln!("av2-server: accounts on one connection share the turns of one account");
        }
        // The startup rebuild of the proof tables, in the background (`proof_rebuild`).
        let rebuild_slot = (!flag("--no-proof-rebuild")).then(|| {
            let s: av2_server::proof_rebuild::SharedRebuild = Default::default();
            rules.rebuild = Some(s.clone());
            s
        });
        match av2_queue::V1Priority::open(&db) {
            Ok(p) if db.join(av2_model::record::V1PRIO_FILE).exists() => rules.v1prio = Some(Arc::new(p)),
            Ok(_) => eprintln!("av2-server: no v1prio.col: AUTO/FILL leases ordered without v1's stored priorities"),
            Err(e) => eprintln!("av2-server: v1prio.col: {e}"),
        }
        let svc: Arc<Service<PipelineInput, av2_server::pipeline::PipelineOutput>> =
            Service::start_classified(store, rules, scfg, |i| !matches!(i, PipelineInput::Queue(_) | PipelineInput::Maint(_)))
                .expect("start");
        register_projection(&svc, _projection.as_ref());
        // The trusted-account list (`trust_admin.rs`): `POST /admin/trust-add`
        // and `/admin/trust-remove` on the listener; with `--django-db` an
        // add is checked against the active accounts.
        {
            #[cfg(feature = "api")]
            let accounts = arg("--django-db").map(av2_server::api::django::accounts_look);
            #[cfg(not(feature = "api"))]
            let accounts = None;
            av2_server::trust_admin::register(&svc, trust_people, accounts);
            svc.add_metrics(Box::new(move || line_counts.metrics_text()));
        }
        // Doors that read a list from `<store>/../ladder-backfill/`:
        // `POST /admin/new-net` and `POST /admin/absorb-covered`.
        {
            let dir = db.parent().map(|p| p.join("ladder-backfill")).unwrap_or_else(|| db.join("ladder-backfill"));
            let now_ms = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
            let (weak, d) = (Arc::downgrade(&svc), dir.clone());
            svc.add_admin(
                "/admin/new-net",
                Box::new(move |q: &str| {
                    let Some(s) = weak.upgrade() else { return Err((503, "stopping".into())) };
                    av2_server::new_net::admin(&s, &d, q)
                }),
            );
            let weak = Arc::downgrade(&svc);
            svc.add_admin(
                "/admin/absorb-covered",
                Box::new(move |q: &str| {
                    let Some(s) = weak.upgrade() else { return Err((503, "stopping".into())) };
                    av2_server::admin_file::admin_absorb(&s, &dir, q, now_ms() as _)
                }),
            );
        }
        // Display only, a one-off: `POST /admin/entropy-recompute?from=ID&count=N`
        // recomputes the stored entropy of one chunk of rows on the committed
        // graph (`Proofs::recompute_entropy`) and answers where to continue.
        {
            let (reader, p) = (svc.reader(), proofs.clone());
            svc.add_admin(
                "/admin/entropy-recompute",
                Box::new(move |q: &str| av2_server::proof_rebuild::admin_entropy_recompute(&reader, &p, q)),
            );
        }
        let keep = std::env::var("AV2_KEEP_PROOF_TABLE").map(|v| v.trim() != "0").unwrap_or(true);
        eprintln!("av2-server: the proof tables are kept over a restart: {keep}");
        let saved = keep.then(|| db.join(av2_server::proof_rebuild::SAVED_FILE));
        let _rebuild =
            rebuild_slot.as_ref().map(|s| av2_server::proof_rebuild::spawn(svc.reader(), proofs.clone(), s.clone(), saved.clone()));
        // What a stop in order does last, with the writer ended.
        #[cfg(feature = "api")]
        let at_stop: Option<Box<dyn FnOnce() + Send>> = saved.zip(rebuild_slot).map(|(path, slot)| {
            let (weak, proofs) = (Arc::downgrade(&svc), proofs.clone());
            Box::new(move || {
                let Some(svc) = weak.upgrade() else { return };
                let t = Instant::now();
                if !svc.stop_writer(Duration::from_secs(10)) || svc.failure().is_some() {
                    eprintln!("av2-server: the writer did not end in order: the next start calculates the proof tables");
                    return;
                }
                match av2_server::proof_rebuild::save(&path, &svc.reader(), &proofs, &slot) {
                    Ok(bytes) => eprintln!("av2-server: proof tables saved ({bytes} bytes) in {:.1} s", t.elapsed().as_secs_f64()),
                    Err(e) => eprintln!("av2-server: proof tables not saved: {e}"),
                }
            }) as Box<dyn FnOnce() + Send>
        });
        let _selector = selector_on.then(|| {
            let d = av2_server::selector::SelectorConfig::default();
            let secs = |name: &str, dflt: Duration| arg(name).and_then(|v| v.parse::<u64>().ok()).map(Duration::from_secs).unwrap_or(dflt);
            let cfg = av2_server::selector::SelectorConfig {
                interval: secs("--selector-interval", d.interval),
                tick_every: secs("--selector-tick", d.tick_every),
                pool_target: arg("--pool-target").and_then(|v| v.parse().ok()).unwrap_or(d.pool_target),
                sweep16: !flag("--no-sweep16"),
                backfill_every: secs("--backfill-every", d.backfill_every),
                debt: !flag("--no-debt"),
                debt_slice: arg("--debt-slice").and_then(|v| v.parse().ok()).unwrap_or(d.debt_slice),
                debt_budget: arg("--debt-scan-budget").and_then(|v| v.parse().ok()).unwrap_or(d.debt_budget),
                repair_backlog: !flag("--no-repair-backlog"),
                backlog_top_up_every: (!flag("--no-backlog-top-up"))
                    .then(|| secs("--backlog-top-up-every", d.backlog_top_up_every.unwrap_or(Duration::from_secs(300)))),
                backlog_top_up_first: d.backlog_top_up_first,
                house_lists: std::env::var("AV2_HOUSE_LISTS").map(|v| v.split_whitespace().map(String::from).collect()).unwrap_or_default(),
                house_waiting: std::env::var("AV2_HOUSE_WAITING").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d.house_waiting),
            };
            eprintln!("av2-server: selector on: {cfg:?}");
            // What the arms read besides the queue (`selector::ArmSources`).
            #[cfg(feature = "api")]
            let (queue, accounts) =
                (api.as_ref().map(|(q, _)| av2_server::api::queue_look(q)), arg("--django-db").map(av2_server::api::django::accounts_look));
            #[cfg(not(feature = "api"))]
            let (queue, accounts) = (None, None);
            let sources =
                av2_server::selector::ArmSources::production(svc.reader(), queue, _projection.as_ref().map(|p| p.reader()), accounts);
            eprintln!("av2-server: selector arms: {}", sources.describe());
            let stats = Arc::new(av2_server::selector::SelectorStats::default());
            let weak = Arc::downgrade(&stats);
            svc.add_metrics(Box::new(move || weak.upgrade().map(|s| s.metrics_text()).unwrap_or_default()));
            let arms = av2_server::selector::Arms::new(sources);
            (av2_server::selector::spawn_with(svc.clone(), cfg, stats.clone(), arms, Arc::new(AtomicBool::new(false))), stats)
        });
        let _measure = flag("--measure").then(|| start_measurer(&svc, _projection.as_ref(), proofs.clone(), people_state));
        let _campaigns = flag("--rotate-campaigns").then(|| start_campaign_rotation(&svc));
        #[cfg(any(feature = "web", feature = "api"))]
        let shown_reader = svc.reader().showing(shown_evals());
        #[cfg(not(any(feature = "web", feature = "api")))]
        let shown_reader = svc.reader();
        let _bell = start_bell(&svc, bell, _projection.as_ref().map(|p| p.reader()), shown_reader.clone());
        // v1's scheduled maintenance (maintenance.rs): not in a benchmark.
        // The backlog refill reads the queue through the API's published copy.
        #[cfg(feature = "api")]
        let maint_queue = api.as_ref().map(|(q, _)| av2_server::api::queue_look(q));
        #[cfg(not(feature = "api"))]
        let maint_queue = None;
        // The operator stops the waiting requests of an account (`queue_clear.rs`).
        #[cfg(feature = "api")]
        if let Some(look) = maint_queue.clone() {
            let weak = Arc::downgrade(&svc);
            svc.add_admin(
                "/admin/clear-queue",
                Box::new(move |q: &str| {
                    let Some(s) = weak.upgrade() else { return Err((503, "stopping".into())) };
                    av2_server::queue_clear::admin(&s, &look, q)
                }),
            );
        }
        let _maintenance = (!flag("--no-maint") && arg("--bench-secs").is_none())
            .then(|| start_maintenance(&svc, _projection.as_ref(), maint_queue, shown_reader));
        // Restart safety: the accepted submits that had not landed are
        // re-landed by the API's lander before it serves (`api_main::start`).
        #[cfg(feature = "api")]
        let _shared =
            api_main::start(svc.clone(), api, _projection.as_ref().map(|p| p.reader()), &pending, lander_people, proofs.clone(), at_stop);
        #[cfg(not(feature = "api"))]
        if !pending.pending.is_empty() {
            eprintln!("av2-server: {} accepted claims pending; built without the API, they stay pending", pending.pending.len());
        }
        #[cfg(any(feature = "web", feature = "api"))]
        if let Some(s) = shown_evals() {
            svc.add_metrics(Box::new(move || shown_metrics(&s)));
        }
        #[cfg(feature = "web")]
        let writer = web::writer(&svc, &web, Some(people));
        #[cfg(all(feature = "web", feature = "api"))]
        web::start(svc.reader().showing(shown_evals()), web, _shared, _projection.as_ref().map(|p| p.reader()), writer);
        #[cfg(all(feature = "web", not(feature = "api")))]
        web::start(svc.reader().showing(shown_evals()), web, None, _projection.as_ref().map(|p| p.reader()), writer);
        // Logical time: a millisecond per input, from a fixed origin.
        run(svc, |seed| PipelineInput::Synthetic { seed, now: 1_800_000_000_000 + (seed & 0xFF_FFFF_FFFF) as i64 }, "pipeline");
    } else {
        let svc: Arc<Service<StubInput, ()>> =
            Service::start_classified(store, StubRules, scfg, |i| matches!(i, StubInput::Landing { .. })).expect("start");
        #[cfg(feature = "web")]
        web::start(svc.reader(), (None, None), None, None, None);
        run(svc, |seed| StubInput::Landing { seed }, "stub");
    }
}

/// `AV2_SHOWN_EVALS=FILE`: the evals pages and answers show in place of the
/// stored ones (`av2_store::shown`).  Without the file, or before it is
/// complete, the stored ones.
#[cfg(any(feature = "web", feature = "api"))]
fn shown_evals() -> Option<Arc<av2_store::shown::Shown>> {
    static ONE: std::sync::OnceLock<Option<Arc<av2_store::shown::Shown>>> = std::sync::OnceLock::new();
    ONE.get_or_init(|| {
        let file = std::env::var("AV2_SHOWN_EVALS").ok().filter(|f| !f.is_empty())?;
        match av2_store::shown::Shown::open(file.as_ref()) {
            Ok(s) => {
                eprintln!(
                    "av2-server: pages and answers show the evals of {file} (last frame {}, unix time {})",
                    s.stamped().0,
                    s.stamped().1
                );
                let s = Arc::new(s);
                // `av2-shown` puts another file there when its rule changes.
                let told = |s: &av2_store::shown::Shown| {
                    eprintln!("av2-server: another file of shown evals (an old net's eval counts as {})", s.old_counts());
                };
                if let Err(e) = s.follow(file.as_ref(), std::time::Duration::from_secs(5), told) {
                    eprintln!("av2-server: nobody looks for another file of shown evals: {e}");
                }
                Some(s)
            }
            Err(e) => {
                eprintln!("av2-server: AV2_SHOWN_EVALS {file}: {e}; pages and answers show the stored evals");
                None
            }
        }
    })
    .clone()
}

/// How old the shown evals are: `av2-shown` stamps the file with every frame it
/// has placed, so this grows only while that program is stopped or behind.
#[cfg(any(feature = "web", feature = "api"))]
fn shown_metrics(s: &av2_store::shown::Shown) -> String {
    use av2_server::metrics::{Family, render};
    let (frame, unix) = s.now().stamped();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    render(&[
        Family::Gauge {
            name: "av2_shown_evals_frame",
            help: "Last log frame in the evals shown on the site",
            samples: vec![(String::new(), frame as f64)],
        },
        Family::Gauge {
            name: "av2_shown_evals_age_seconds",
            help: "Seconds since that frame was placed",
            samples: vec![(String::new(), now.saturating_sub(unix) as f64)],
        },
    ])
}

/// `--meta FILE`: the relational projection (`meta.sqlite`), started on the
/// store before the writer and caught up with the log, so that the people
/// tables can be restored from it (`restart::restore_people`).
fn open_projection(store: &Store, db: &std::path::Path) -> Option<Arc<av2_server::projection::Projection>> {
    use av2_server::projection::{Projection, ProjectionConfig};
    let meta = arg("--meta")?;
    let p = Projection::start(ProjectionConfig::new(meta.clone().into(), db.to_path_buf()), store.reader()).unwrap_or_else(|e| {
        eprintln!("error: --meta {meta}: {e}");
        std::process::exit(2)
    });
    let upto = store.reader().applied_seq();
    if !p.wait_for(upto, Duration::from_secs(1800)) {
        eprintln!("error: --meta {meta}: the projection did not catch up with frame {upto}");
        std::process::exit(2)
    }
    eprintln!("av2-server: projection {meta} caught up (applied frame {})", p.status().applied_seq);
    Some(Arc::new(p))
}

/// `--measure`: v1's hourly capture and the root extremes (`measure.rs`),
/// handed to the writer as people-door ops.  Needs `--meta`.  Only after the
/// cut-over: while the v1 follower mirrors v1's own rows, nothing else may
/// write them.
fn start_measurer(
    svc: &Arc<Service<PipelineInput, av2_server::pipeline::PipelineOutput>>,
    projection: Option<&Arc<av2_server::projection::Projection>>,
    proofs: av2_proof::SharedProofs,
    people: av2_server::people::SharedPeople,
) -> std::thread::JoinHandle<()> {
    use av2_server::measure::{Measurer, spawn};
    use av2_server::pipeline::PipelineOutput;
    let Some(p) = projection else {
        eprintln!("error: --measure needs --meta");
        std::process::exit(2)
    };
    let weak = Arc::downgrade(svc);
    let submit = Box::new(move |i: av2_server::people::PeopleInput| -> Result<av2_server::people::PeopleOutput, String> {
        let s = weak.upgrade().ok_or("service stopped")?;
        match s.submit_wait(PipelineInput::People(Box::new(i)))?.output {
            PipelineOutput::People(o) => Ok(o),
            other => Err(format!("unexpected output {other:?}")),
        }
    });
    let m = Arc::new(Measurer::new(svc.reader(), p.reader(), proofs, people, submit));
    eprintln!("av2-server: measuring the hourly capture and the root extremes");
    spawn(m, Arc::new(AtomicBool::new(false))).expect("measure thread")
}

/// `--rotate-campaigns`: v1's `atomicdb-community-campaign.timer` (Q-11.3,
/// `campaign_rotation.rs`), a writer input every `--rotate-campaigns-secs`
/// (default 600).  Only once v2 owns the campaign table (after the cut-over):
/// while the v1 follower mirrors v1's rows, v1's own timer rotates.
fn start_campaign_rotation(svc: &Arc<Service<PipelineInput, av2_server::pipeline::PipelineOutput>>) -> std::thread::JoinHandle<()> {
    use av2_server::campaign_rotation::{ROTATE_EVERY, spawn};
    use av2_server::pipeline::PipelineOutput;
    let weak = Arc::downgrade(svc);
    let submit = Box::new(move |i: av2_server::people::PeopleInput| -> Result<av2_server::people::PeopleOutput, String> {
        let s = weak.upgrade().ok_or("service stopped")?;
        match s.submit_wait(PipelineInput::People(Box::new(i)))?.output {
            PipelineOutput::People(o) => Ok(o),
            other => Err(format!("unexpected output {other:?}")),
        }
    });
    let every = arg("--rotate-campaigns-secs").and_then(|v| v.parse().ok()).map_or(ROTATE_EVERY, Duration::from_secs);
    let clock = Arc::new(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0));
    eprintln!("av2-server: rotating the community campaign every {} s", every.as_secs());
    spawn(submit, clock, every, Arc::new(AtomicBool::new(false))).expect("campaign rotation thread")
}

/// The bell's news, in the evals the pages show (`bell.rs`).
fn start_bell(
    svc: &Arc<Service<PipelineInput, av2_server::pipeline::PipelineOutput>>,
    bell: Option<Arc<av2_server::bell::Bell>>,
    meta: Option<Arc<av2_projection::MetaReader>>,
    reader: av2_store::Reader,
) -> std::thread::JoinHandle<()> {
    let weak = Arc::downgrade(svc);
    let submit = Box::new(move |i| {
        if let Some(s) = weak.upgrade() {
            drop(s.submit(PipelineInput::People(Box::new(i))));
        }
    });
    let clock = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    av2_server::bell::spawn(bell, meta, reader, submit, clock, Arc::new(AtomicBool::new(false))).expect("bell thread")
}

/// The mate length tables of `AV2_LENGTHS_DIR`, opened once; the rules then
/// take a length they gave as final.
fn table_lengths() -> Option<Arc<av2_tb::varibases::Lengths>> {
    static TABLES: std::sync::OnceLock<Option<Arc<av2_tb::varibases::Lengths>>> = std::sync::OnceLock::new();
    TABLES
        .get_or_init(|| {
            let dir = std::env::var("AV2_LENGTHS_DIR").ok().filter(|d| !d.trim().is_empty())?;
            let t =
                av2_tb::varibases::Lengths::open(std::path::Path::new(dir.trim())).map_err(|e| eprintln!("av2-server: {dir}: {e}")).ok()?;
            eprintln!("av2-server: mate length tables: {}, every ending of up to {} men", t.len(), t.men());
            if t.men() == 0 {
                return None;
            }
            av2_rules::config::set_table_length_men(t.men());
            Some(Arc::new(t))
        })
        .clone()
}

/// Our own tables of endings (`AV2_OWN_TABLES_DIR`), opened once, and their
/// directory.
fn own_tables() -> Option<(Arc<av2_tb::sure::SureSet>, std::path::PathBuf)> {
    static TABLES: std::sync::OnceLock<Option<(Arc<av2_tb::sure::SureSet>, std::path::PathBuf)>> = std::sync::OnceLock::new();
    TABLES
        .get_or_init(|| {
            let dir = std::path::PathBuf::from(std::env::var("AV2_OWN_TABLES_DIR").ok().filter(|d| !d.trim().is_empty())?.trim());
            let t = av2_tb::sure::SureSet::open(&dir).map_err(|e| eprintln!("av2-server: {}: {e}", dir.display())).ok()?;
            eprintln!("av2-server: our own tables of endings: {}", t.len());
            (!t.is_empty()).then(|| (Arc::new(t), dir))
        })
        .clone()
}

/// The tables that a provari proof may end in, opened once, as the door of the
/// proofs reads them (`api::proof`): Syzygy's and our own pawn tables.
fn proof_tables() -> Option<Arc<av2_prepare::tb::ProofTables>> {
    static TABLES: std::sync::OnceLock<Option<Arc<av2_prepare::tb::ProofTables>>> = std::sync::OnceLock::new();
    TABLES
        .get_or_init(|| {
            let syzygy = av2_tb::Tablebases::open_list_with(&arg("--tb-paths")?, av2_tb::Access::Mmap);
            let mut own = Vec::new();
            for dir in std::env::var("AV2_PROVARI_OWN_TABLES").unwrap_or_default().split(';').map(str::trim).filter(|d| !d.is_empty()) {
                match av2_tb::sure::SureSet::open(std::path::Path::new(dir)) {
                    Ok(t) => own.push(t),
                    Err(e) => eprintln!("error: the positions of proofs that end in our own tables wait: {dir}: {e}"),
                }
            }
            Some(Arc::new(av2_prepare::tb::ProofTables { syzygy, own }))
        })
        .clone()
}

/// The proof cache (`av2_prepare::provari_walk::pack`; math_god,
/// 31-Dec-2026), and the tables a proof may end in: `proof-cache/`, next to
/// the store; off until AV2_PROOF_CACHE_GB says how large it may get.
#[cfg(feature = "web")]
#[allow(clippy::type_complexity)]
fn proof_cache() -> Option<(Arc<av2_prepare::provari_walk::pack::Packs>, Option<Arc<av2_prepare::tb::ProofTables>>)> {
    use av2_prepare::provari_walk::pack::Packs;
    static CACHE: std::sync::OnceLock<Option<(Arc<Packs>, Option<Arc<av2_prepare::tb::ProofTables>>)>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let gb: f64 = std::env::var("AV2_PROOF_CACHE_GB").ok()?.trim().parse().ok().filter(|g| *g > 0.0)?;
            let dir = std::path::PathBuf::from(arg("--db")?).with_file_name("proof-cache");
            // A walk counts a position met with two counters twice.
            let most = 2 * av2_web::read::PROOF_OPENS_MOST as usize;
            match Packs::new(&dir, (gb * 1e9) as u64, most) {
                Ok(p) => {
                    println!("av2-server: proof cache: up to {gb} GB in {}", dir.display());
                    Some((Arc::new(p), proof_tables()))
                }
                Err(e) => {
                    eprintln!("av2-server: no proof cache: {}: {e}", dir.display());
                    None
                }
            }
        })
        .clone()
}

/// The server's own tables (TB-2.2, TB-2.3), memory-mapped and opened once:
/// v1's ATOMICDB_TB_PATHS (`;`-separated) and ATOMICDB_TB_SERVER_MAX_MEN.
/// The landings' preparers probe them, and the writer at the end of a line
/// that ends in them (MPV-5.4).
fn server_tables() -> Option<Arc<av2_prepare::tb::ServerTables>> {
    static TABLES: std::sync::OnceLock<Option<Arc<av2_prepare::tb::ServerTables>>> = std::sync::OnceLock::new();
    TABLES
        .get_or_init(|| {
            let tb = av2_tb::Tablebases::open_list_with(&arg("--tb-paths")?, av2_tb::Access::Mmap);
            let max_men = arg("--tb-server-max-men").and_then(|v| v.parse().ok()).unwrap_or(6);
            eprintln!("av2-server: tablebases: {} files, server max men {max_men}", tb.files());
            // Second opinion, finding 2(a) (approved by jean, 21-Dec-2026):
            // a TB closure's clock margin comes from the server's own DTZ
            // tables up to five men, and is none beyond them.
            // `AV2_SERVER_DTZ=0` takes the worker's DTZ as sent, as v1.
            let server_dtz = std::env::var("AV2_SERVER_DTZ").map(|v| v.trim() != "0").unwrap_or(true);
            eprintln!(
                "av2-server: a tablebase margin comes from the server's own DTZ tables (up to {} men): {server_dtz}",
                av2_prepare::tb::SERVER_DTZ_MEN
            );
            if !tb.is_open() {
                return None;
            }
            let tables = av2_prepare::tb::ServerTables::new(tb, max_men);
            let tables = if server_dtz { tables } else { tables.with_worker_dtz() };
            Some(Arc::new(tables.with_lengths(table_lengths()).with_own(own_tables().map(|t| t.0))))
        })
        .clone()
}

/// v1's scheduled maintenance jobs (`maintenance.rs`, docs/ops.md 15), each
/// on its own thread, on v1's schedule.  On by default: the stale-backed
/// sweep (every 15 min; `--no-maint-sweep`) and `recertify_mates` (03:10
/// UTC; `--no-maint-recertify`).  Off by default, as v1 has had them stopped
/// since 5-Oct-2026: `--maint-reachable` (03:30 UTC) and `--maint-recascade`
/// (04:30 UTC).  `--no-maint` turns them all off.
///
/// The community backlogs' refill (`maintenance::backlog`), off by default:
/// `--maint-backlog` runs it every `--maint-backlog-every-secs` (3600), the
/// first `--maint-backlog-first-secs` (900) after the start, at most
/// `--maint-backlog-max-writes` (50,000) rows and `--maint-backlog-scan-steps`
/// (5,000) steps per scan per run, no input inside `--maint-backlog-quiet`
/// (`04:30-07:15` UTC, or `off`); `--maint-backlog-below-mate` is v1's
/// `load-deep-wins --below-mate`; `--maint-backlog-held-every-secs` (86400,
/// 0 = off) is how often the list of unsearched replies is made again, and
/// `AV2_MAIN_LINES` (off; "3600 200": every hour, up to 200 centipawns given
/// away on a line) the one of the main lines that still end in evals of the
/// old net.  With it on, `POST /admin/backlog-refill`
/// starts a run now and `?dry_run=1` says what one would write.
///
/// The mate lengths of the positions the tables closed before
/// (`maintenance::table_lengths`), by hand only: `POST /admin/table-lengths`,
/// `?dry_run=1` counts, `?status=1` returns the last run's summary.
///
/// The mate lengths of the positions provari proofs closed, where a shorter
/// mate is known (`maintenance::proof_lengths`): `POST /admin/proof-lengths`,
/// the same way.
///
/// The one-off own-mate pass (`maintenance::own_mate`), by hand only: `POST
/// /admin/own-mate-pass` starts it, `?dry_run=1` reports what it would close,
/// `?inconclusive=1` also closes on an unsettled proof, `?limit=N` stops after
/// N closures, `?status=1` returns the last run's summary.
fn start_maintenance(
    svc: &Arc<Service<PipelineInput, av2_server::pipeline::PipelineOutput>>,
    projection: Option<&Arc<av2_server::projection::Projection>>,
    queue: Option<av2_server::selector::QueueLook>,
    shown: av2_store::Reader,
) -> Arc<AtomicBool> {
    use av2_server::maintenance::{self as m, Cadence, Job};
    let secs = |name: &str, default: u64| Duration::from_secs(arg(name).and_then(|v| v.parse().ok()).unwrap_or(default));
    let daily = |name: &str, default: &str| {
        let at = arg(name).unwrap_or_else(|| default.into());
        Cadence::daily(&at).unwrap_or_else(|| {
            eprintln!("error: {name} wants HH:MM (UTC), got {at}");
            std::process::exit(2)
        })
    };
    let mut jobs = Vec::new();
    if !flag("--no-maint-sweep") {
        // The recompute after a change of rule (D2, the rule diet):
        // `--maint-sweep-boost-until 2026-12-02T06:00Z` reads the whole
        // table every `--maint-sweep-boost-days` (default 1) and repairs up
        // to `--maint-sweep-boost-max-changes` (default 50,000) rows per run
        // until then, with the stale-fraction valve off; then the default
        // sweep again, without a restart.
        let boost = arg("--maint-sweep-boost-until").map(|at| {
            let until_ms = m::sweep::parse_utc_ms(&at).unwrap_or_else(|| {
                eprintln!("error: --maint-sweep-boost-until wants YYYY-MM-DDTHH:MMZ (UTC), got {at}");
                std::process::exit(2)
            });
            m::sweep::SweepBoost {
                until_ms,
                rotation_days: arg("--maint-sweep-boost-days").and_then(|v| v.parse().ok()).unwrap_or(1.0),
                max_changes: arg("--maint-sweep-boost-max-changes").and_then(|v| v.parse().ok()).unwrap_or(50_000),
            }
        });
        if let Some(b) = &boost {
            eprintln!(
                "av2-server: sweep boost until {} ms: whole table every {} days, up to {} repairs per run",
                b.until_ms, b.rotation_days, b.max_changes
            );
        }
        let recheck = arg("--db").map(|d| std::path::PathBuf::from(d).join(m::sweep::RECHECK_FILE));
        let cfg = m::sweep::SweepConfig { dry_run: flag("--maint-sweep-dry-run"), boost, recheck, ..Default::default() };
        let mut sweep = m::sweep::Sweep::new(cfg);
        let cadence = Cadence::Every { first: secs("--maint-sweep-first-secs", 600), every: secs("--maint-sweep-every-secs", 900) };
        jobs.push(Job::new("sweep_stale_backed", cadence, move |ctx| sweep.run(ctx)));
    }
    if !flag("--no-maint-recertify") {
        let cfg = m::recertify::RecertifyConfig {
            budget_positions: arg("--maint-recertify-budget").and_then(|v| v.parse().ok()),
            limit: arg("--maint-recertify-limit").and_then(|v| v.parse().ok()),
            include_missing: flag("--maint-recertify-include-missing"),
            revoke_unwitnessed: flag("--maint-recertify-revoke-unwitnessed"),
            ..Default::default()
        };
        let mut job = m::recertify::Recertify::new(cfg, m::recertify::engine_prover());
        jobs.push(Job::new("recertify_mates", daily("--maint-recertify-at", "03:10"), move |ctx| job.run(ctx)));
    }
    if flag("--maint-reachable") {
        let cfg = m::reachable::ReachableConfig::default();
        jobs.push(Job::new("backfill_reachable", daily("--maint-reachable-at", "03:30"), move |ctx| m::reachable::run(&cfg, ctx)));
    }
    if flag("--maint-recascade") {
        let cfg = m::recascade::RecascadeConfig::default();
        jobs.push(Job::new("recascade_backed", daily("--maint-recascade-at", "04:30"), move |ctx| m::recascade::run(&cfg, ctx)));
    }
    // The positions of the accepted provari proofs (jean, 27-Dec-2026): the
    // most looked up of a proof, counted with the winner to move; 0 is off.
    let most = std::env::var("AV2_PROOF_POSITIONS").ok().and_then(|v| v.trim().parse().ok());
    let cfg = m::proof_positions::Config::default();
    let cfg = m::proof_positions::Config { most: most.unwrap_or(cfg.most), at_once: 6, ..cfg };
    eprintln!("av2-server: a provari proof writes the positions the tree has and its longest line, out of up to {}", cfg.most);
    if cfg.most > 0 {
        let mut job = m::proof_positions::ProofPositions::new(cfg, proof_tables());
        let men = arg("--tb-server-max-men").and_then(|v| v.parse().ok()).unwrap_or(6);
        match av2_server::api::proof::released_checker(&|k| std::env::var(k).ok(), arg("--tb-paths").as_deref(), men) {
            Ok(c) => job.line = Some(Box::new(move |blob: &[u8]| c.line(blob, m::proof_positions::LINE_WALL))),
            Err(why) => eprintln!("av2-server: a proof too large to read writes nothing: {why}"),
        }
        let every = Duration::from_secs(60);
        jobs.push(Job::new("proof_positions", Cadence::Every { first: every, every }, move |ctx| job.run(ctx)));
    }
    let host: Arc<dyn m::Host> = Arc::new(m::ServiceHost::new(svc, projection.map(|p| p.reader())));
    let stop = Arc::new(AtomicBool::new(false));
    if flag("--maint-backlog") {
        use m::backlog as b;
        let db = std::path::PathBuf::from(arg("--db").unwrap_or_default());
        let quiet = b::parse_quiet(&arg("--maint-backlog-quiet").unwrap_or_else(|| b::DEFAULT_QUIET.into())).unwrap_or_else(|e| {
            eprintln!("error: --maint-backlog-quiet: {e}");
            std::process::exit(2)
        });
        let d = av2_queue::backlog_refill::RefillConfig::default();
        let main_lines: Vec<i64> =
            std::env::var("AV2_MAIN_LINES").map(|v| v.split_whitespace().filter_map(|n| n.parse().ok()).collect()).unwrap_or_default();
        let cfg = b::BacklogRefillConfig {
            refill: av2_queue::backlog_refill::RefillConfig {
                max_writes: arg("--maint-backlog-max-writes").and_then(|v| v.parse().ok()).unwrap_or(d.max_writes),
                scan_steps: arg("--maint-backlog-scan-steps").and_then(|v| v.parse().ok()).unwrap_or(d.scan_steps),
                below_mate: flag("--maint-backlog-below-mate"),
                held_every: arg("--maint-backlog-held-every-secs").and_then(|v| v.parse::<i64>().ok()).map_or(d.held_every, |s| s * 1000),
                main_every: main_lines.first().map_or(d.main_every, |s| s * 1000),
                main_total: main_lines.get(1).copied().unwrap_or(d.main_total),
                ..d
            },
            quiet,
            state_path: db.join(b::STATE_FILE),
        };
        if queue.is_none() {
            eprintln!("av2-server: backlog refill without a queue copy (no --api): its runs will fail");
        }
        let history = projection.map(|p| av2_server::selector::history_from_meta(p.reader(), svc.reader()));
        let prio = match av2_queue::V1Priority::open(&db) {
            Ok(p) => Some(Arc::new(p)),
            Err(e) => {
                eprintln!("av2-server: backlog refill: v1prio.col: {e}");
                None
            }
        };
        eprintln!("av2-server: backlog refill on: {:?}", cfg);
        let refill = Arc::new(b::BacklogRefill::new(cfg, queue, history, prio).showing(shown));
        let cadence = Cadence::Every { first: secs("--maint-backlog-first-secs", 900), every: secs("--maint-backlog-every-secs", 3600) };
        let r = refill.clone();
        let job = Job::new("backlog_refill", cadence, move |ctx| r.run(ctx));
        let (h, s, metrics) = (host.clone(), stop.clone(), job.metrics.clone());
        svc.add_admin("/admin/backlog-refill", Box::new(move |q: &str| b::admin(&refill, &h, &s, &metrics, q)));
        jobs.push(job);
    }
    {
        // The one-off pass of the losing side's own mate (jean, 20-Dec-2026),
        // by hand only: `POST /admin/own-mate-pass[?dry_run=1]`.
        let min_line_depth = av2_landing::apply::min_line_depth_setting(
            arg("--min-line-depth").as_deref(),
            std::env::var("AV2_MIN_LINE_DEPTH").ok().as_deref(),
        );
        let dir = std::path::PathBuf::from(arg("--db").unwrap_or_default()).with_file_name("ladder-backfill");
        let pass = Arc::new(m::own_mate::OwnMatePass::new(m::own_mate::OwnMateConfig { min_line_depth, dir, ..Default::default() }));
        let metrics = Arc::new(m::JobMetrics::default());
        let (h, s, mm) = (host.clone(), stop.clone(), metrics.clone());
        svc.add_admin("/admin/own-mate-pass", Box::new(move |q: &str| m::own_mate::admin(&pass, &h, &s, &mm, q)));
        svc.add_metrics(Box::new(move || m::metrics_text(&[("own_mate_pass", metrics.clone())])));
    }
    if let Some(tables) = table_lengths() {
        let (job, metrics) = (Arc::new(m::table_lengths::TableLengths::new(tables)), Arc::new(m::JobMetrics::default()));
        let (h, s, mm) = (host.clone(), stop.clone(), metrics.clone());
        svc.add_admin("/admin/table-lengths", Box::new(move |q: &str| m::table_lengths::admin(&job, &h, &s, &mm, q)));
        svc.add_metrics(Box::new(move || m::metrics_text(&[("table_lengths", metrics.clone())])));
    }
    if let Some((own, dir)) = own_tables() {
        // Beyond Syzygy's 6 men only our own tables answer.
        let tables = av2_prepare::tb::ServerTables::new(|_: &str, _: usize| None, 6).with_own(Some(own));
        let job = Arc::new(m::own_tables::OwnTables::new(Arc::new(tables), dir.join(m::own_tables::LIST)));
        let metrics = Arc::new(m::JobMetrics::default());
        let (h, s, mm) = (host.clone(), stop.clone(), metrics.clone());
        svc.add_admin("/admin/own-tables", Box::new(move |q: &str| m::own_tables::admin(&job, &h, &s, &mm, q)));
        svc.add_metrics(Box::new(move || m::metrics_text(&[("own_tables", metrics.clone())])));
    }
    {
        let (job, metrics) = (m::proof_lengths::ProofLengths::default(), Arc::new(m::JobMetrics::default()));
        let (h, s, mm) = (host.clone(), stop.clone(), metrics.clone());
        svc.add_admin("/admin/proof-lengths", Box::new(move |q: &str| m::proof_lengths::admin(&job, &h, &s, &mm, q)));
        svc.add_metrics(Box::new(move || m::metrics_text(&[("proof_lengths", metrics.clone())])));
    }
    // The mates of the quick looks (`api/looks.rs` writes them, next to the store).
    let a_second: u64 = std::env::var("AV2_LOOK_MATES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    if a_second > 0
        && let Some(db) = arg("--db").map(std::path::PathBuf::from)
    {
        let dir = db.with_file_name("looks");
        let metrics = Arc::new(m::JobMetrics::default());
        match m::look_mates::LookMates::open(&dir)
            .and_then(|job| m::look_mates::spawn(job, host.clone(), stop.clone(), metrics.clone(), a_second))
        {
            Ok(_) => svc.add_metrics(Box::new(move || m::metrics_text(&[("look_mates", metrics.clone())]))),
            Err(e) => eprintln!("av2-server: look mates: {}: {e}", dir.display()),
        }
    }
    let names: Vec<&str> = jobs.iter().map(|j| j.name).collect();
    if projection.is_none() {
        eprintln!("av2-server: maintenance without --meta: no event history (guard frontiers, sweep cursors, recertifications)");
    }
    // When each job last ran, so a daily slot missed by a restart is caught up.
    let record = Arc::new(m::RunLog::open(std::path::PathBuf::from(arg("--db").unwrap_or_default()).join("maint-runs.json")));
    let (_threads, metrics) = m::spawn_with(host, jobs, stop.clone(), record).expect("maintenance threads");
    svc.add_metrics(Box::new(move || m::metrics_text(&metrics)));
    eprintln!("av2-server: maintenance jobs: {}", if names.is_empty() { "none".into() } else { names.join(", ") });
    stop
}

/// The projection's gauges on `/metrics` (`projection.rs`).
fn register_projection<I: Send + 'static, O: Send + Clone + 'static>(
    svc: &Arc<Service<I, O>>,
    p: Option<&Arc<av2_server::projection::Projection>>,
) {
    if let Some(p) = p {
        let weak = Arc::downgrade(p);
        svc.add_metrics(Box::new(move || weak.upgrade().map(|p| p.metrics_text()).unwrap_or_default()));
    }
}
/// A worker's search of `fen`, made up: up to 5 legal moves with random
/// evals, each with a legal PV of up to 12 plies.
fn fake_search(fen: &str, rng: &mut av2_model::Rng) -> Vec<serde_json::Value> {
    let Ok(moves) = av2_chess::legal_moves(fen) else { return Vec::new() };
    let mut picked: Vec<String> = Vec::new();
    while picked.len() < moves.len().min(5) {
        let m = &moves[rng.below(moves.len() as u64) as usize];
        if !picked.contains(m) {
            picked.push(m.clone());
        }
    }
    let base = rng.below(400) as i64 - 200;
    picked
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mut pv = vec![m.clone()];
            let mut cur = av2_chess::apply_move(fen, m).unwrap_or_default();
            for _ in 0..rng.below(12) {
                let Ok(next) = av2_chess::legal_moves(&cur) else { break };
                if next.is_empty() {
                    break;
                }
                let n = next[rng.below(next.len() as u64) as usize].clone();
                cur = av2_chess::apply_move(&cur, &n).unwrap_or_default();
                pv.push(n);
            }
            serde_json::json!({"move": m, "eval_cp": base - 10 * i as i64, "mate": null, "pv": pv,
                               "raw": format!("info depth 20 seldepth 30 multipv {} score cp {} nodes 128000000 pv {}", i + 1, base - 10 * i as i64, pv.join(" "))})
        })
        .collect()
}

/// `--rules landing`: clients land made-up searches of real positions
/// through the whole of stage (a) (preparer on the client thread, writer
/// apply, climb, commit), growing a tree from the start position.
fn run_landing(svc: Arc<Service<PipelineInput, av2_server::pipeline::PipelineOutput>>) {
    use av2_landing::{Search, TaskContext};
    use av2_model::{GraphRead, PosId};
    use av2_server::landing::{Door, Lander};
    eprintln!("av2-server: metrics on http://{}/metrics", svc.metrics_addr().unwrap());
    let lander = Lander::new(svc.reader());
    if svc.reader().read(|v| v.is_empty()) {
        let start = av2_chess::start_fen();
        let new = av2_expand::NewPosition::from_fen(&start).unwrap();
        svc.submit_wait(PipelineInput::Door(Box::new(Door::Create { now: 1, new, campaign: None, moves: Vec::new() }))).expect("root");
    }
    let secs: f64 = arg("--bench-secs").and_then(|v| v.parse().ok()).unwrap_or(10.0);
    let clients: u64 = arg("--clients").and_then(|v| v.parse().ok()).unwrap_or(32);
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let prep_us = Arc::new(AtomicU64::new(0));
    let created = Arc::new(AtomicU64::new(0));
    let t0 = Instant::now();
    let hs: Vec<_> = (0..clients)
        .map(|c| {
            let (svc, stop, done, prep_us, created, lander) =
                (svc.clone(), stop.clone(), done.clone(), prep_us.clone(), created.clone(), lander.clone());
            std::thread::spawn(move || {
                let mut rng = av2_model::Rng::new(0x1A4D ^ (c << 32));
                let mut k = 0i64;
                while !stop.load(Ordering::Relaxed) {
                    // Walk down from the start position to an open, unexpanded node.
                    let target = svc.reader().read(|v| {
                        let mut p = PosId(0);
                        let mut kids = Vec::new();
                        for _ in 0..64 {
                            let core = v.core(p);
                            if !core.is_open() {
                                return None;
                            }
                            if !core.expanded() {
                                return Some((p, v.fen(p)));
                            }
                            kids.clear();
                            v.children(p, &mut kids);
                            if kids.is_empty() {
                                return None;
                            }
                            p = kids[rng.below(kids.len() as u64) as usize].child;
                        }
                        None
                    });
                    let Some((pos, Some(fen))) = target else { continue };
                    let lines = fake_search(&fen, &mut rng);
                    let search = Search {
                        lines,
                        nodes: 128_000_000,
                        elapsed: 30.0,
                        machine: format!("bench-{c}"),
                        username: "bench".into(),
                        ..Search::default()
                    };
                    let task = TaskContext {
                        task: Some((c << 32) | k as u64),
                        source: Some("AUTO".into()),
                        budget_nodes: Some(128_000_000),
                        ..TaskContext::default()
                    };
                    k += 1;
                    let t = Instant::now();
                    let now = 1_800_000_000_000 + (c as i64) * 1_000_000 + k;
                    let Ok(p) = lander.prepare(pos, &search, &task, now) else { continue };
                    prep_us.fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                    if let Ok(ack) = svc.submit_wait(PipelineInput::Search(Box::new(p))) {
                        done.fetch_add(1, Ordering::Relaxed);
                        if let av2_server::pipeline::PipelineOutput::Searched(s) = ack.output {
                            created.fetch_add(s.created as u64, Ordering::Relaxed);
                        }
                    }
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs_f64(secs));
    stop.store(true, Ordering::Relaxed);
    for h in hs {
        let _ = h.join();
    }
    let el = t0.elapsed().as_secs_f64();
    let m = svc.writer_metrics();
    let n = done.load(Ordering::Relaxed);
    let stage_means: Vec<String> = STAGES
        .iter()
        .zip(&m.stage)
        .map(|(s, h)| format!("\"{s}\":{:.3}", if h.count() > 0 { h.sum() / h.count() as f64 * 1e3 } else { 0.0 }))
        .collect();
    println!(
        "{{\"stage\":\"landing_bench\",\"fsync_delay_ms\":{},\"clients\":{clients},\"secs\":{el:.1},\"landings\":{n},\"landings_per_sec\":{:.0},\"positions_created\":{},\"prepare_us_mean\":{:.0},\"batches\":{},\"mean_batch\":{:.1},\"submit_to_visible_ms\":{{\"p50_le\":{},\"p99_le\":{},\"mean\":{:.3}}},\"stage_mean_ms\":{{{}}}}}",
        arg("--fsync-delay-ms").unwrap_or_else(|| "0".into()),
        n as f64 / el,
        created.load(Ordering::Relaxed),
        prep_us.load(Ordering::Relaxed) as f64 / n.max(1) as f64,
        m.batches.get(),
        m.inputs.get() as f64 / m.batches.get().max(1) as f64,
        m.submit_to_visible.quantile_bound(0.5) * 1e3,
        m.submit_to_visible.quantile_bound(0.99) * 1e3,
        m.submit_to_visible.sum() / m.submit_to_visible.count().max(1) as f64 * 1e3,
        stage_means.join(",")
    );
}

fn run<I: Send + 'static, O: Send + Clone + 'static>(svc: Arc<Service<I, O>>, mk: fn(u64) -> I, rules: &str) {
    eprintln!("av2-server: metrics on http://{}/metrics", svc.metrics_addr().unwrap());
    if let Some(secs) = arg("--bench-secs").and_then(|v| v.parse::<f64>().ok()) {
        let clients: u64 = arg("--clients").and_then(|v| v.parse().ok()).unwrap_or(32);
        let rate: f64 = arg("--rate").and_then(|v| v.parse().ok()).unwrap_or(0.0);
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicU64::new(0));
        let t0 = Instant::now();
        let hs: Vec<_> = (0..clients)
            .map(|c| {
                let (svc, stop, done) = (svc.clone(), stop.clone(), done.clone());
                std::thread::spawn(move || {
                    let mut k = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let t = Instant::now();
                        if svc.submit_wait(mk((c << 40) | k)).is_ok() {
                            done.fetch_add(1, Ordering::Relaxed);
                        }
                        k += 1;
                        if rate > 0.0 {
                            let gap = Duration::from_secs_f64(1.0 / rate);
                            if let Some(rest) = gap.checked_sub(t.elapsed()) {
                                std::thread::sleep(rest);
                            }
                        }
                    }
                })
            })
            .collect();
        std::thread::sleep(Duration::from_secs_f64(secs));
        stop.store(true, Ordering::Relaxed);
        for h in hs {
            let _ = h.join();
        }
        let el = t0.elapsed().as_secs_f64();
        let m = svc.writer_metrics();
        let stage_means: Vec<String> = STAGES
            .iter()
            .zip(&m.stage)
            .map(|(s, h)| format!("\"{s}\":{:.3}", if h.count() > 0 { h.sum() / h.count() as f64 * 1e3 } else { 0.0 }))
            .collect();
        println!(
            "{{\"stage\":\"service_bench\",\"rules\":\"{rules}\",\"fsync_delay_ms\":{},\"clients\":{clients},\"rate_per_client\":{rate},\"secs\":{el:.1},\"inputs\":{},\"inputs_per_sec\":{:.0},\"batches\":{},\"mean_batch\":{:.1},\"submit_to_visible_ms\":{{\"p50_le\":{},\"p99_le\":{},\"mean\":{:.3}}},\"post_commit_ms_mean\":{:.3},\"stage_mean_ms\":{{{}}}}}",
            arg("--fsync-delay-ms").unwrap_or_else(|| "0".into()),
            done.load(Ordering::Relaxed),
            done.load(Ordering::Relaxed) as f64 / el,
            m.batches.get(),
            m.inputs.get() as f64 / m.batches.get().max(1) as f64,
            m.submit_to_visible.quantile_bound(0.5) * 1e3,
            m.submit_to_visible.quantile_bound(0.99) * 1e3,
            m.submit_to_visible.sum() / m.submit_to_visible.count().max(1) as f64 * 1e3,
            m.post_commit.sum() / m.post_commit.count().max(1) as f64 * 1e3,
            stage_means.join(",")
        );
        std::thread::sleep(Duration::from_millis(600));
        for l in svc.metrics_text().lines() {
            if l.starts_with("av2_archive_bytes_total")
                || l.starts_with("av2_checkpoints_total")
                || l.starts_with("av2_fsync_wait_seconds_sum")
                || l.starts_with("av2_fsync_wait_seconds_count")
            {
                println!("{l}");
            }
        }
        if !flag("--serve") {
            return;
        }
    }
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// The website in this process (feature `web`, flag `--web ADDR`).
#[cfg(feature = "web")]
mod web {
    use super::{PipelineRules, arg};
    use av2_web::store_site::{QueueCopy, SharedQueue, StoreSite};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// How often the queue copy is refreshed at most (a clone of the queue
    /// per commit would cost the writer; pages accept a second of lag).
    const PUBLISH_EVERY: Duration = Duration::from_secs(1);

    /// `PUBLISH_EVERY`, or `AV2_QUEUE_PUBLISH_MS` when set (the same knob as
    /// the API's copy, `api::publish_every`: each refresh is a full clone of
    /// the queue on the writer thread).
    fn publish_every() -> Duration {
        static EVERY: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
        *EVERY.get_or_init(|| match std::env::var("AV2_QUEUE_PUBLISH_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
            Some(ms) if ms >= 100 => Duration::from_millis(ms),
            _ => PUBLISH_EVERY,
        })
    }

    /// The website's state once `start` built it: the request doors of the
    /// API (built first) render their HTML pages in its shell.
    static SHELL: std::sync::OnceLock<av2_web::server::Shared> = std::sync::OnceLock::new();

    /// `api::site::SitePages` over the website's shell (v1 `missing.html`
    /// and `opening_search.html` inside `base.html`); a plain page until the
    /// website is up.
    #[cfg(feature = "api")]
    pub struct ShellPages;

    #[cfg(feature = "api")]
    impl av2_server::api::site::SitePages for ShellPages {
        fn render(
            &self,
            req: &av2_server::api::http::Req,
            page: &av2_server::api::site::SitePage,
            status: u16,
        ) -> av2_server::api::http::Resp {
            use av2_server::api::site::{page_content, plain_page};
            let Some(state) = SHELL.get() else { return plain_page(page, status) };
            let (title, body) = page_content(page);
            let html = av2_web::server::shell_page(state, &title, body, req.header("cookie"), &req.path);
            av2_server::api::http::Resp {
                status,
                content_type: "text/html; charset=utf-8".into(),
                headers: vec![("Cache-Control".into(), "private, no-store".into())],
                body: html.into_bytes(),
            }
        }
    }

    /// The shell for the API's doors, when this process serves the website.
    #[cfg(feature = "api")]
    pub fn pages() -> Option<Arc<dyn av2_server::api::site::SitePages>> {
        arg("--web").map(|_| Arc::new(ShellPages) as Arc<dyn av2_server::api::site::SitePages>)
    }

    /// Before the service starts: keep the proof numbers and install the
    /// queue publisher.
    pub fn prepare(rules: &mut PipelineRules) -> (Option<av2_proof::SharedProofs>, Option<SharedQueue>) {
        if arg("--web").is_none() {
            return (None, None);
        }
        let queue: SharedQueue = Arc::new(av2_queue::Published::new(QueueCopy::default()));
        let copy = queue.clone();
        let mut last: Option<Instant> = None;
        rules.publish = Some(Box::new(move |q, seq| {
            if last.is_some_and(|t| t.elapsed() < publish_every()) {
                return;
            }
            last = Some(Instant::now());
            copy.set(QueueCopy { state: q.clone(), generation: seq });
        }));
        (Some(rules.proofs.clone()), Some(queue))
    }

    type Svc = Arc<av2_server::Service<av2_server::pipeline::PipelineInput, av2_server::pipeline::PipelineOutput>>;

    /// The website's own write doors as writer inputs (owner decision: page
    /// views that write are log inputs): the queue buttons of the account
    /// page and the explorer.
    pub struct ServiceWrite {
        svc: Svc,
        /// The queue copy, for the account's current `Pref` (`SetPref`
        /// replaces the whole row; a form changes some fields of it).
        queue: Option<SharedQueue>,
        /// The writer-owned people tables (campaign votes, for the answer).
        people: Option<av2_server::people::SharedPeople>,
    }

    fn now_ms() -> i64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
    }

    impl ServiceWrite {
        fn pref(&self, account: &str) -> av2_queue::Pref {
            self.queue.as_ref().and_then(|q| q.read().ok().map(|c| c.state.pref(account))).unwrap_or_default()
        }

        /// The machine's override row as the queue holds it (keyed like
        /// `SetServing`: the slot-free base, at most 64 chars).
        fn serving(&self, account: &str, machine: &str) -> av2_queue::Serving {
            let base: String = av2_queue::machine_base(machine).chars().take(64).collect();
            self.queue
                .as_ref()
                .and_then(|q| {
                    q.read().ok().and_then(|c| c.state.servings().find(|((a, m), _)| a == account && *m == base).map(|(_, s)| s.clone()))
                })
                .unwrap_or_default()
        }

        /// "Clear my queue": `ClearQueue` inputs of `CLEAR_CHUNK` each
        /// (`av2_server::queue_clear`).  `Busy` only when the first one
        /// fails; a later failure comes back as a partial `Cleared`.
        fn clear_queue(&self, account: &str) -> Result<av2_web::write::QueueAnswer, av2_web::write::WriteError> {
            use av2_server::pipeline::{PipelineInput, PipelineOutput};
            let r = av2_server::queue_clear::clear_in_chunks(account, av2_queue::CLEAR_CHUNK, now_ms, |input| {
                match self.svc.submit_wait(PipelineInput::Queue(Box::new(input))).map_err(|e| e.to_string())?.output {
                    PipelineOutput::Queue(o) => Ok(o),
                    other => Err(format!("unexpected writer output {other:?}")),
                }
            })
            .map_err(av2_web::write::WriteError::Busy)?;
            Ok(av2_web::write::QueueAnswer::Cleared { withdrawn: r.withdrawn, handed: r.handed, left: r.left, error: r.error })
        }
    }

    impl ServiceWrite {
        /// A whole batch, one input per request, [`av2_server::queue_clear::batch`].
        fn batch(&self, account: &str, tasks: &[u64], front: bool) -> Result<av2_web::write::QueueAnswer, av2_web::write::WriteError> {
            use av2_server::pipeline::{PipelineInput, PipelineOutput};
            let r = av2_server::queue_clear::batch(account, tasks, front, now_ms, |inputs| {
                let sent: Vec<_> = inputs.into_iter().map(|i| self.svc.submit(PipelineInput::Queue(Box::new(i)))).collect();
                sent.into_iter()
                    .map(|rx| match rx.recv().map_err(|e| e.to_string())?.map_err(|e| e.to_string())?.output {
                        PipelineOutput::Queue(o) => Ok(o),
                        other => Err(format!("unexpected writer output {other:?}")),
                    })
                    .collect()
            })
            .map_err(av2_web::write::WriteError::Busy)?;
            Ok(if front {
                av2_web::write::QueueAnswer::Front(r.front)
            } else {
                av2_web::write::QueueAnswer::Cleared { withdrawn: r.withdrawn, handed: r.handed, left: r.left, error: r.error }
            })
        }
    }

    impl av2_web::write::SiteWrite for ServiceWrite {
        fn queue(&self, account: &str, w: av2_web::write::QueueWrite) -> Result<av2_web::write::QueueAnswer, av2_web::write::WriteError> {
            use av2_queue::{Input, Output, ServeOrder, Serving, WorkerMode};
            use av2_web::write::{QueueAnswer, QueueWrite, WriteError};
            let (now, account) = (now_ms(), account.to_string());
            let input = match w {
                QueueWrite::Bump(task) => Input::Bump { now, account, task, lift: true },
                QueueWrite::Withdraw(task) => Input::Withdraw { now, account, task },
                QueueWrite::Undo(task) => Input::Undo { now, account, task },
                // In chunks: one input for a whole queue can outgrow a log frame.
                QueueWrite::Clear => return self.clear_queue(&account),
                QueueWrite::Batch { tasks, front } => return self.batch(&account, &tasks, front),
                QueueWrite::Lifo(on) => {
                    let mut pref = self.pref(&account);
                    pref.lifo_queue = on;
                    Input::SetPref { now, account, pref }
                }
                QueueWrite::Prefs(change) => {
                    let mut pref = self.pref(&account);
                    if let Some(on) = change.lifo {
                        pref.lifo_queue = on;
                    }
                    if let Some(order) = change.serve_order {
                        pref.serve_order = match order.as_str() {
                            "queue" => ServeOrder::Queue,
                            "others" => ServeOrder::Others,
                            _ => ServeOrder::Own,
                        };
                        pref.mine_before_shared = order == "mine";
                    }
                    if let Some(names) = change.serve_for {
                        pref.serve_for = names;
                    }
                    if let Some(c) = change.serve_campaign {
                        pref.serve_campaign = c;
                    }
                    Input::SetPref { now, account, pref }
                }
                QueueWrite::Serving { machine, mode, campaign, serve_for } => {
                    let mode = WorkerMode::from_form(&mode);
                    // A form without the share field keeps the machine's list.
                    let serve_for = serve_for.unwrap_or_else(|| self.serving(&account, &machine).serve_for);
                    Input::SetServing { now, account, machine, serving: Serving { mode, campaign, serve_for } }
                }
                QueueWrite::Adopt { backlog, size } => Input::BacklogAdopt { now, account, backlog, size },
                QueueWrite::Subscribe { backlog, size } => Input::BacklogSubscribe { now, account, backlog, size },
                QueueWrite::Unsubscribe { backlog } => Input::BacklogUnsubscribe { now, account, backlog },
            };
            let ack = self
                .svc
                .submit_wait(av2_server::pipeline::PipelineInput::Queue(Box::new(input)))
                .map_err(|e| WriteError::Busy(e.to_string()))?;
            Ok(match ack.output {
                av2_server::pipeline::PipelineOutput::Queue(Output::Status { status }) => QueueAnswer::Status(status),
                av2_server::pipeline::PipelineOutput::Queue(Output::Cleared { withdrawn, handed, remaining }) => {
                    QueueAnswer::Cleared { withdrawn: withdrawn as u64, handed: handed as u64, left: remaining as u64, error: None }
                }
                av2_server::pipeline::PipelineOutput::Queue(Output::Adoption(a)) => {
                    QueueAnswer::Adopted { status: a.status, adopted: a.adopted as u64, dropped: a.dropped as u64 }
                }
                _ => QueueAnswer::Ok,
            })
        }

        /// The people door (`PipelineInput::People`, #411).  A notice seen on
        /// visit is not waited for (the page being served does not depend on
        /// it); the other ops are, for their status word.
        fn meta(&self, w: av2_web::write::MetaWrite) -> Result<String, av2_web::write::WriteError> {
            use av2_facts::meta::MetaOp;
            use av2_server::people::PeopleInput;
            use av2_web::write::{MetaWrite, WriteError};
            let now = now_ms();
            let input = match w {
                MetaWrite::NoticesSeen { username, key } => {
                    let input = PeopleInput::notices_seen(now, &username, key.as_deref());
                    drop(self.svc.submit(av2_server::pipeline::PipelineInput::People(Box::new(input))));
                    return Ok("ok".into());
                }
                MetaWrite::NoticePref { account, prefs: p } => PeopleInput::Meta {
                    now,
                    op: MetaOp::NoticePref {
                        account,
                        mate: p.mate,
                        eval: p.eval,
                        eval_cp: p.eval_cp,
                        batch: p.batch,
                        single: p.single,
                        workers: p.workers,
                        mate_min: p.mate_min,
                    },
                },
                MetaWrite::RequestDefault { account, unanalysed } => {
                    PeopleInput::Meta { now, op: MetaOp::RequestDefault { account, unanalysed } }
                }
                MetaWrite::Discreet { account, discreet } => PeopleInput::Meta { now, op: MetaOp::Discreet { account, discreet } },
                MetaWrite::Follow { account, key, route, value, status, on } => {
                    PeopleInput::Meta { now, op: MetaOp::Follow { account, key, route, value, status, on } }
                }
                MetaWrite::Note { account, key, result, sure, tags, why } => {
                    PeopleInput::Meta { now, op: MetaOp::Note { account, key, result, sure, tags, why } }
                }
                MetaWrite::NoteGone { account, key } => PeopleInput::Meta { now, op: MetaOp::NoteGone { account, key } },
                MetaWrite::CampaignVote { campaign, token, name } => {
                    PeopleInput::Meta { now, op: MetaOp::CampaignVote { campaign, token, name } }
                }
            };
            let ack = self
                .svc
                .submit_wait(av2_server::pipeline::PipelineInput::People(Box::new(input)))
                .map_err(|e| WriteError::Busy(e.to_string()))?;
            Ok(match ack.output {
                av2_server::pipeline::PipelineOutput::People(o) => o.status.to_string(),
                _ => "ok".to_string(),
            })
        }

        fn campaign_votes(&self, campaign: u64) -> Option<u64> {
            self.people.as_ref()?.read().ok()?.votes().get(&campaign).copied()
        }

        /// The Alice Atomic game API: one people-door input (`alice.rs`).
        fn alice(&self, r: av2_alice::Request) -> Result<av2_alice::Answer, av2_web::write::WriteError> {
            use av2_web::write::WriteError;
            let ack = self
                .svc
                .submit_wait(av2_server::pipeline::PipelineInput::People(Box::new(av2_server::people::PeopleInput::Alice(Box::new(r)))))
                .map_err(|e| WriteError::Busy(e.to_string()))?;
            match ack.output {
                av2_server::pipeline::PipelineOutput::People(o) => av2_server::alice::answer_of(&o).ok_or(WriteError::Unsupported),
                _ => Err(WriteError::Unsupported),
            }
        }

        /// A game as the writer holds it (the state poll, the game page).
        fn alice_game(&self, token: &str) -> Option<(av2_alice::Game, char)> {
            let people = self.people.as_ref()?.read().ok()?;
            people.alice.find(token).map(|(g, c)| (g.clone(), c))
        }

        /// The moderation and campaign doors (`av2_server::web_people`).
        fn people(&self, w: av2_web::write::PeopleWrite) -> Result<av2_web::write::PeopleAnswer, av2_web::write::WriteError> {
            av2_server::web_people::people(&self.svc, self.people.as_ref(), w, now_ms())
        }
    }

    /// The writer behind the site's write doors, with `--web-writes` (off by
    /// default: until nginx routes those POSTs to v2, Django serves them).
    pub fn writer(
        svc: &Svc,
        web: &(Option<av2_proof::SharedProofs>, Option<SharedQueue>),
        people: Option<av2_server::people::SharedPeople>,
    ) -> Option<Arc<dyn av2_web::write::SiteWrite>> {
        if !super::flag("--web-writes") {
            return None;
        }
        // The moderation doors decide against the opening catalogue (a NEW
        // name never covers a catalogue name, `resolve_suggestion`): the same
        // file the API reads (`--openings`).
        if let Some(p) = &people {
            let path = arg("--openings").unwrap_or_else(|| "/opt/openbench/atomicdb/data/atomic_openings_v1.json".into());
            match std::fs::read_to_string(&path).map(|t| av2_view::openings::Catalog::parse(&t)) {
                Ok(Ok(c)) => {
                    if let Ok(mut s) = p.write() {
                        s.names.catalog = Arc::new(c);
                    }
                }
                Ok(Err(e)) => eprintln!("av2-server: --openings {path}: {e}: the moderation doors see no catalogue"),
                Err(e) => eprintln!("av2-server: --openings {path}: {e}: the moderation doors see no catalogue"),
            }
        }
        Some(Arc::new(ServiceWrite { svc: svc.clone(), queue: web.1.clone(), people }))
    }
    /// `api`: the API's router when it shares this listener (same address);
    /// `meta`: the projection's reader (`--meta FILE`), for the relational
    /// pages (without it they read the fixture).
    pub fn start(
        reader: av2_store::Reader,
        (proofs, queue): (Option<av2_proof::SharedProofs>, Option<SharedQueue>),
        api: Option<axum::Router>,
        meta: Option<Arc<av2_web::store_site::MetaReader>>,
        writer: Option<Arc<dyn av2_web::write::SiteWrite>>,
    ) {
        let Some(addr) = arg("--web") else { return };
        let site_root = std::path::PathBuf::from(arg("--site-root").unwrap_or_else(|| "target/site".into()));
        let origin = arg("--origin").unwrap_or_else(|| format!("http://{addr}"));
        let sessions: Arc<dyn av2_web::auth::Sessions> = match (arg("--django-db"), arg("--secret-file")) {
            (Some(db), Some(secret)) => {
                let key = std::fs::read_to_string(secret).expect("secret file").trim().to_string();
                Arc::new(av2_web::auth::DjangoSqliteSessions::open(&db, key).expect("open the Django database read-only"))
            }
            _ => Arc::new(av2_web::auth::NoSessions),
        };
        // No sample data in this process: what has no source yet renders
        // empty (`StoreSite::with_fixture` is for development and tests).
        let mut site = StoreSite::new(reader, proofs, queue);
        // Opening names: the committed catalogue (--openings), plus the
        // projection's community layer when the API's refresher is built in.
        let catalogue = arg("--openings").unwrap_or_else(|| "/opt/openbench/atomicdb/data/atomic_openings_v1.json".into());
        let text = std::fs::read_to_string(&catalogue).map_err(|e| e.to_string());
        // The roots page lists the catalogue in its own order.
        if let Ok(entries) = text.clone().and_then(|t| av2_web::store_site::catalogue_entries(&t)) {
            site = site.with_catalogue(entries);
        }
        match text.and_then(|t| av2_view::openings::Catalog::parse(&t)) {
            Ok(cat) => {
                #[cfg(feature = "api")]
                {
                    let o = Arc::new(av2_server::api::openings::Openings::new(cat, meta.clone()));
                    let e = o.clone();
                    // A name decision rebuilds the pages that show names
                    // (v1 `invalidate_names`).
                    site = site.with_names(Arc::new(move || o.current())).with_names_epoch(Arc::new(move || e.epoch()));
                }
                #[cfg(not(feature = "api"))]
                {
                    let cat = Arc::new(cat);
                    site = site.with_names(Arc::new(move || cat.clone()));
                }
            }
            Err(e) => eprintln!("av2-server: website without opening names ({catalogue}: {e})"),
        }
        // The relational projection (--meta FILE): the people pages,
        // leaderboards, clubs, milestones and campaigns.
        if let Some(meta) = meta {
            // The first count reads every proof upload: not while somebody waits.
            let count = meta.clone();
            std::thread::spawn(move || count.proof_upload_counts("").map(|_| ()));
            site = site.with_meta(meta);
        }
        if let Some(endings) = av2_tb::endings::Endings::from_env() {
            println!("av2-server: {} tables of endings on the site", endings.list.len());
            site = site.with_endings(endings);
        }
        if let Some((packs, tables)) = super::proof_cache() {
            site = site.with_proof_cache(packs, tables);
        }
        // Notes on endgames (jean_heibig, 29-Dec-2026): `AV2_NOTES` names the
        // accounts whose notes come before all others; the file next to the
        // store, the positions "Next one" goes through.
        let first: std::collections::HashSet<String> =
            std::env::var("AV2_NOTES").unwrap_or_default().split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect();
        if !first.is_empty() {
            let file = arg("--db").and_then(|db| std::fs::read_to_string(std::path::Path::new(&db).with_file_name("notes-next.keys")).ok());
            let next: Vec<String> = file.unwrap_or_default().split_whitespace().map(str::to_string).collect();
            println!("av2-server: notes on endgames, {} accounts come first, {} positions wait", first.len(), next.len());
            site = site.with_notes(av2_web::store_site::NoteRules { first, next });
        }
        let min_votes = av2_server::moderation::min_votes_setting(std::env::var("ATOMICDB_NAME_REVIEW_MIN_VOTES").ok().as_deref());
        site = site.with_min_votes(u32::try_from(min_votes).unwrap_or(u32::MAX));
        if let Some(db) = arg("--db").map(std::path::PathBuf::from) {
            site = site.with_looks(db.with_file_name("trails").join("look-today.json"));
            site = site.with_map_days(db.with_file_name("map-days"));
            // The API opened it before, if the quick looks are on.
            if std::env::var("AV2_LOOK_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0usize) > 0 {
                match av2_store::looks::Looks::open(&db.with_file_name("looks").join("looks.bin")) {
                    Ok(looks) => site = site.with_quick_looks(Arc::new(looks)),
                    Err(e) => eprintln!("av2-server: website without the quick looks ({e})"),
                }
            }
        }
        let site = Arc::new(site);
        av2_web::conquest::keep_days(site.clone());
        let state = av2_web::server::state_with_writer(site, sessions, writer, &site_root, &origin);
        let _ = SHELL.set(state.clone());
        std::thread::Builder::new()
            .name("av2-web".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().expect("runtime");
                rt.block_on(async move {
                    let (listener, kept) = av2_server::listen::listen(&addr).expect("bind --web");
                    listener.set_nonblocking(true).expect("--web");
                    let listener = tokio::net::TcpListener::from_std(listener).expect("--web");
                    let how = if kept { ", its port open since before the restart" } else { "" };
                    eprintln!("av2-server: website on http://{addr}/atomicdb/{how}");
                    let site = av2_web::server::router(state);
                    tokio::spawn(av2_web::server::keep_ready(site.clone()));
                    let app = match api {
                        Some(api) => {
                            #[allow(unused_mut)]
                            // axum 0.8 refuses a `Router` in `route_service` (it panics at
                            // startup); a method router wrapping it keeps the prefix.
                            let mount = |api: &axum::Router| axum::routing::any_service(api.clone());
                            let mut app = axum::Router::new().route("/atomicdb/api/{*rest}", mount(&api));
                            // The site's request doors (`api/site.rs`): the
                            // API's handler answers them on this listener.
                            #[cfg(feature = "api")]
                            for door in av2_server::api::site::DOOR_PREFIXES {
                                app = if door == "fen" {
                                    app.route("/atomicdb/fen/", mount(&api))
                                } else {
                                    app.route(&format!("/atomicdb/{door}/{{*rest}}"), mount(&api))
                                };
                            }
                            app.fallback_service(site)
                        }
                        None => site,
                    };
                    axum::serve(listener, app).await.expect("serve");
                });
            })
            .expect("web thread");
    }
}

/// The HTTP layer in this process (feature `api`, flag `--api ADDR`).
#[cfg(feature = "api")]
mod api_main {
    use super::{PipelineRules, arg};
    use av2_server::api::{self, ApiState, SharedQueue, django};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    type Prepared = Option<(SharedQueue, Arc<AtomicBool>)>;

    /// Before the service starts: the queue's read copy.
    pub fn prepare(rules: &mut PipelineRules) -> Prepared {
        arg("--api")?;
        Some(api::install_publisher(rules))
    }

    /// `build_conquest_map` on a daily timer: at `at` (`HH:MM`, UTC) build a
    /// bounded snapshot of the store and publish it over `--map-snapshot`.
    fn start_map_builder(svc: Arc<api::Svc>, queue: SharedQueue, service: Arc<api::map::MapService>, at: &str) {
        let Some((h, m)) = at.split_once(':').and_then(|(h, m)| Some((h.parse::<i64>().ok()?, m.parse::<i64>().ok()?))) else {
            eprintln!("av2-server: --map-build-at wants HH:MM (UTC), got {at}");
            return;
        };
        let store_dir = std::path::PathBuf::from(arg("--db").unwrap_or_default());
        let _ = std::thread::Builder::new().name("av2-map-build".into()).spawn(move || {
            loop {
                let now = api::time::now_ms() / 1000;
                let target = (h * 3600 + m * 60).rem_euclid(86_400);
                // A build that ends within its own slot's second waits for
                // tomorrow's slot, not one second (one build per slot).
                let wait = match (target - now.rem_euclid(86_400)).rem_euclid(86_400) {
                    0 => 86_400,
                    w => w,
                };
                std::thread::sleep(std::time::Duration::from_secs(wait as u64));
                let priority = match av2_queue::env::V1Priority::open(&store_dir) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("av2-server: map build: v1prio.col: {e}");
                        continue;
                    }
                };
                let generated_at = av2_map::build::format_generated_at(api::time::now_ms() * 1000);
                // One build, one publish per slot: never inside `Reader::read`,
                // whose retry re-ran (and re-published) the build for hours
                // while the writer committed (6-Dec-2026).
                match service.build_once_and_publish(&svc.reader(), &queue, &priority, &generated_at, None) {
                    Ok(b) => eprintln!(
                        "av2-server: map snapshot published in {:.1} s (consistent view: {}): {}",
                        b.secs, b.consistent, b.receipt
                    ),
                    Err(e) => eprintln!("av2-server: map build failed (the published snapshot stays): {e}"),
                }
            }
        });
    }

    /// SIGTERM / SIGINT (a deploy's `systemctl restart`): stop taking worker
    /// submits, wait for every accepted one to land (at most `--drain-secs`,
    /// default `api::landing::DRAIN_SECS`), then exit.  Without this the
    /// signal's default action killed the process with accepted results
    /// still in the landers' channel (4-Dec-2026).  Whatever is left at the
    /// deadline is re-landed by the next start (`recovery`).
    fn spawn_shutdown(
        drain: Arc<api::landing::Drain>,
        landings: Arc<dyn api::landing::Landings>,
        at_stop: Option<Box<dyn FnOnce() + Send>>,
    ) {
        let secs = arg("--drain-secs").and_then(|v| v.parse::<u64>().ok()).unwrap_or(api::landing::DRAIN_SECS);
        let spawned = std::thread::Builder::new().name("av2-shutdown".into()).spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("av2-server: no signal handler ({e}): a stop kills the process without a drain");
                    return;
                }
            };
            let what = match rt.block_on(stop_signal()) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("av2-server: no signal handler ({e}): a stop kills the process without a drain");
                    return;
                }
            };
            eprintln!("av2-server: {what}: refusing new submits, draining the accepted ones (at most {secs} s)");
            let r = drain.wait(&*landings, std::time::Duration::from_secs(secs));
            if r.drained {
                eprintln!("av2-server: drained in {:.2} s; exiting", r.elapsed.as_secs_f64());
            } else {
                eprintln!(
                    "av2-server: drain deadline after {:.2} s ({} submits in flight, {} landings not settled: the next start re-lands them); exiting",
                    r.elapsed.as_secs_f64(),
                    r.submits,
                    r.outstanding
                );
            }
            if let Some(f) = at_stop {
                f();
            }
            std::process::exit(0);
        });
        if let Err(e) = spawned {
            eprintln!("av2-server: no shutdown thread ({e}): a stop kills the process without a drain");
        }
    }

    /// The first stop signal, by name.
    #[cfg(unix)]
    async fn stop_signal() -> std::io::Result<&'static str> {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        Ok(tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = int.recv() => "SIGINT",
        })
    }

    #[cfg(not(unix))]
    async fn stop_signal() -> std::io::Result<&'static str> {
        tokio::signal::ctrl_c().await.map(|_| "Ctrl-C")
    }

    /// Start the API; with the same address as `--web` it is not bound here and
    /// its router is returned for the website's listener.
    pub fn start(
        svc: Arc<api::Svc>,
        prepared: Prepared,
        meta: Option<Arc<av2_projection::MetaReader>>,
        pending: &av2_server::recovery::PendingLandings,
        people: av2_server::people::SharedPeople,
        proofs: av2_proof::SharedProofs,
        at_stop: Option<Box<dyn FnOnce() + Send>>,
    ) -> Option<axum::Router> {
        let (Some(addr), Some((queue, stale))) = (arg("--api"), prepared) else {
            if !pending.pending.is_empty() {
                eprintln!("av2-server: {} accepted claims pending; no --api, they stay pending", pending.pending.len());
            }
            return None;
        };
        let mut st = ApiState::new(svc.clone(), queue);
        st.reader = svc.reader().showing(super::shown_evals());
        // my-queue's `max_queue_tasks`: the trusted accounts the writer's cap reads.
        st.look_nodes = std::env::var("AV2_LOOK_NODES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        st.lease_batch = std::env::var("AV2_LEASE_BATCH").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1).max(1);
        st.prove_seconds = std::env::var("AV2_WORKER_PROVARI").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        eprintln!("av2-server: small searches in one lease: up to {}", st.lease_batch);
        st.main_lines_every = std::env::var("AV2_MAIN_LINES_EVERY").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        eprintln!("av2-server: one lease in so many for the main lines: {}", st.main_lines_every);
        st.new_net_only = std::env::var("AV2_NEW_NET_ONLY").is_ok_and(|v| v.trim() == "1");
        eprintln!("av2-server: searches only for the new net: {}", st.new_net_only);
        st.people = Some(people.clone());
        // The display-only proof entropy of `api/query` (est_proof_mn, entropy_bits).
        st.proofs = Some(proofs);
        // Opening names (query?opening=1, roots): the committed catalogue plus
        // the projection's community layer (--meta).
        let catalogue = arg("--openings").unwrap_or_else(|| "/opt/openbench/atomicdb/data/atomic_openings_v1.json".into());
        match std::fs::read_to_string(&catalogue) {
            Ok(text) => match av2_view::openings::Catalog::parse(&text) {
                Ok(cat) => {
                    st.catalogue = api::roots::catalogue_rows(&text).unwrap_or_default();
                    // The position box's opening search (`api/site.rs`).
                    st.opening_index = api::site::OpeningIndex::parse(&text).ok().map(Arc::new);
                    st.openings = Some(Arc::new(api::openings::Openings::new(cat, meta.clone())));
                }
                Err(e) => eprintln!("av2-server: --openings {catalogue}: {e}"),
            },
            Err(e) => eprintln!("av2-server: no opening catalogue ({catalogue}: {e}): query?opening=1 names nothing"),
        }
        st.meta = meta;
        // The doors' HTML pages in the website's shell (same process).
        #[cfg(feature = "web")]
        {
            st.pages = super::web::pages();
        }
        // Django's CSRF check of the site doors compares Origin/Referer with this.
        st.origin = arg("--origin").unwrap_or_default();
        // api/map/v1: the published move-tree snapshot (v1's
        // ATOMICDB_MAP_SNAPSHOT_PATH); `--map-build-at HH:MM` rebuilds it
        // from the store every day at that UTC time (v1's timer: 05:30).
        if let Some(path) = arg("--map-snapshot") {
            let sha = std::fs::read_to_string(&catalogue)
                .ok()
                .and_then(|t| av2_map::render::MapCatalog::parse(&t).ok())
                .map(|c| c.sha256)
                .unwrap_or_default();
            let service = Arc::new(api::map::MapService::new(path.into(), sha));
            st.map = Some(service.clone());
            if let Some(at) = arg("--map-build-at") {
                start_map_builder(svc.clone(), st.queue.clone(), service, &at);
            }
        }
        match (arg("--django-db"), arg("--secret-file"), arg("--test-accounts")) {
            (Some(db), Some(secret), _) => {
                let key = std::fs::read_to_string(&secret).expect("--secret-file").trim_end_matches(['\r', '\n']).to_string();
                st.accounts = Arc::new(django::DjangoAccounts::open(&db, key.clone()).expect("open the Django database read-only"));
                // The explorer's signed opening anchors (goto/).
                st.secret = key.clone();
                st.sessions = Arc::new(django::DjangoSessions::open(&db, key).expect("open the Django database read-only"));
            }
            (_, _, Some(list)) => {
                // A throwaway account file next to the store: local tests only.
                let path = std::path::Path::new(&arg("--db").unwrap_or_default()).join("test-accounts.sqlite3");
                let _ = std::fs::remove_file(&path);
                let pairs: Vec<(String, String)> =
                    list.split(',').filter_map(|p| p.split_once(':')).map(|(u, p)| (u.to_string(), p.to_string())).collect();
                let users: Vec<(&str, &str, bool, bool)> = pairs.iter().map(|(u, p)| (u.as_str(), p.as_str(), true, false)).collect();
                let path = path.to_string_lossy().into_owned();
                django::create_test_database(&path, &users).expect("test accounts");
                st.accounts = Arc::new(django::DjangoAccounts::open(&path, "av2-test-secret".into()).expect("test accounts"));
                eprintln!("av2-server: test accounts {:?}", pairs.iter().map(|(u, _)| u).collect::<Vec<_>>());
            }
            _ => eprintln!("av2-server: no --django-db: every credential is refused"),
        }
        if let Some(policy) = arg("--gate-policy") {
            st.gate = av2_queue::gate::GateFiles::new(
                policy,
                arg("--engines-dir").unwrap_or_else(|| av2_queue::gate::DEFAULT_ENGINES_DIR.into()),
            );
        }
        if let Some(list) = arg("--tb-trusted") {
            st.tb_trusted = list.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
        }
        // Provari proofs (docs/specs/provari-certificates.md, phase 1): the
        // door opens only with AV2_PROVARI=1 and the pinned binary.
        st.provari = api::proof::ProvariDoor::from_env(
            &|k| std::env::var(k).ok(),
            arg("--tb-paths").as_deref(),
            arg("--tb-server-max-men").and_then(|v| v.parse().ok()).unwrap_or(6),
        );
        // The trails of the searches (`api/trails.rs`): `trails/`, next to the
        // store; off until AV2_TRAILS=1.
        if std::env::var("AV2_TRAILS").is_ok_and(|v| v == "1")
            && let Some(db) = arg("--db").map(std::path::PathBuf::from)
        {
            let dir = db.with_file_name("trails");
            match api::trails::Trails::open(dir.clone()) {
                Ok(t) => st.trails = Some(t),
                Err(e) => eprintln!("av2-server: trails: {}: {e}", dir.display()),
            }
        }
        // Quick looks at the replies nobody searched (`api/looks.rs`):
        // `looks/`, next to the store; off until AV2_LOOK_BLOCKS says how many
        // positions go together.
        let block = std::env::var("AV2_LOOK_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        if block > 0
            && let Some(db) = arg("--db").map(std::path::PathBuf::from)
        {
            let dir = db.with_file_name("looks");
            let nodes = if st.look_nodes > 0 { st.look_nodes } else { 10_000 };
            match api::looks::LookBlocks::open(&dir, block, nodes) {
                Ok(b) => {
                    let b = Arc::new(b);
                    match api::looks::spawn(b.clone(), svc.reader(), Arc::new(api::time::now_ms)) {
                        Ok(_) => st.look_blocks = Some(b),
                        Err(e) => eprintln!("av2-server: no thread for the quick looks ({e})"),
                    }
                }
                Err(e) => eprintln!("av2-server: quick looks: {}: {e}", dir.display()),
            }
        }
        // Shown wins that the workers' provari tries to prove (`api/wins.rs`):
        #[cfg(feature = "web")]
        {
            st.packs = super::proof_cache().map(|(p, _)| p);
        }
        // `prove-wins/`, next to the store; off until AV2_PROVE_WINS says for
        // how long and how often.
        if let Some(said) = std::env::var("AV2_PROVE_WINS").ok().and_then(|v| api::wins::parse(&v))
            && let Some(db) = arg("--db").map(std::path::PathBuf::from)
        {
            let dir = db.with_file_name("prove-wins");
            match api::wins::Wins::open(&dir, said).map(Arc::new) {
                Ok(w) => match api::wins::spawn(w.clone(), svc.reader()) {
                    Ok(_) => st.wins = Some(w),
                    Err(e) => eprintln!("av2-server: no thread for the wins to prove ({e})"),
                },
                Err(e) => eprintln!("av2-server: wins to prove: {}: {e}", dir.display()),
            }
        }
        // "Verify PV" one move at a time with Black to move
        // (`api/verify_steps.rs`): `verify-steps/`, next to the store; off
        // until AV2_VERIFY_STEPS=1.
        if std::env::var("AV2_VERIFY_STEPS").is_ok_and(|v| v == "1")
            && let Some(db) = arg("--db").map(std::path::PathBuf::from)
        {
            let dir = db.with_file_name("verify-steps");
            let clock: api::line_sweep::Clock = Arc::new(api::time::now_ms);
            match api::verify_steps::Steps::open(&dir, svc.clone(), st.reader.clone(), st.queue.clone(), clock) {
                Ok(s) => {
                    let s = Arc::new(s);
                    match api::verify_steps::spawn(s.clone(), std::time::Duration::from_secs(5)) {
                        Ok(_) => st.steps = Some(s),
                        Err(e) => eprintln!("av2-server: no verify steps thread ({e})"),
                    }
                }
                Err(e) => eprintln!("av2-server: verify steps: {}: {e}", dir.display()),
            }
        }
        // The line sweeps people run (`api/line_sweep.rs`): `line-sweeps/`,
        // next to the store; off until AV2_LINE_SWEEP=1.
        if std::env::var("AV2_LINE_SWEEP").is_ok_and(|v| v == "1")
            && let Some(db) = arg("--db").map(std::path::PathBuf::from)
        {
            let dir = db.with_file_name("line-sweeps");
            let clock: api::line_sweep::Clock = Arc::new(api::time::now_ms);
            match api::line_sweep::Sweeper::open(&dir, svc.clone(), st.reader.clone(), st.queue.clone(), st.people.clone(), clock) {
                Ok(s) => {
                    let s = Arc::new(s);
                    match api::line_sweep::spawn(s.clone(), std::time::Duration::from_secs(5)) {
                        Ok(_) => st.sweeps = Some(s),
                        Err(e) => eprintln!("av2-server: no line sweep thread ({e})"),
                    }
                }
                Err(e) => eprintln!("av2-server: line sweeps: {}: {e}", dir.display()),
            }
        }
        // The operator's own proof files: `proof-files/`, next to the store.
        if let (Some(door), Some(db)) = (st.provari.clone(), arg("--db").map(std::path::PathBuf::from)) {
            let (weak, dir) = (Arc::downgrade(&svc), db.with_file_name("proof-files"));
            svc.add_admin(
                "/admin/proof-file",
                Box::new(move |q: &str| {
                    let Some(s) = weak.upgrade() else { return Err((503, "stopping".into())) };
                    api::proof::admin_files(&door, &s, &dir, q, api::time::now_ms())
                }),
            );
        }
        if !super::flag("--no-land") {
            let threads = arg("--land-threads").and_then(|v| v.parse().ok()).unwrap_or(2);
            // REV-2.1 / TB-2.2 trust from the writer's people tables, read at
            // every preparation (a trust change is seen by the next landing).
            let mut lander = av2_server::landing::Lander::new(svc.reader()).with_people(people);
            lander.tables = super::server_tables();
            // A search writes the positions of its best line (MoKy's idea,
            // approved by jean, 22-Dec-2026, as a trial below one position):
            // off unless `AV2_WRITE_LINES_BELOW` names that position's FEN
            // (`line_trial.rs`).
            match av2_server::line_trial::LineTrial::from_env(&|k| std::env::var(k).ok()) {
                Ok(t) => lander.line_trial = t.map(Arc::new),
                Err(e) => eprintln!("av2-server: ignored: {e}"),
            }
            eprintln!(
                "av2-server: searches write the positions of their line: {}, half of them: {}",
                lander.line_trial.is_some(),
                lander.line_trial.as_ref().is_some_and(|t| t.half)
            );
            if let Some(t) = lander.line_trial.clone() {
                svc.add_admin("/admin/write-lines", Box::new(move |q: &str| t.admin(q)));
            }
            // `--tb-trusted` adds to the people tables' staff and TB-trusted.
            let (trusted, people_tb) = (st.tb_trusted.clone(), lander.tb_trusted.clone());
            lander.tb_trusted = Arc::new(move |u: &str| trusted.contains(u) || people_tb(u));
            // The one-off repair of results accepted and never landed before
            // the door logged them for recovery (`reland.rs`, docs/ops.md).
            if let Some(meta) = st.meta.clone() {
                let (weak, relander) = (Arc::downgrade(&svc), lander.clone());
                let dir = std::path::PathBuf::from(arg("--db").unwrap_or_default());
                svc.add_admin(
                    "/admin/reland-lost",
                    Box::new(move |q: &str| {
                        let Some(s) = weak.upgrade() else { return Err((503, "stopping".into())) };
                        av2_server::reland::admin(&s, &relander, &meta, &dir, q, api::time::now_ms())
                    }),
                );
            }
            // A result of a line sweep wakes it up.
            let tell = st.sweeps.clone().map(|s| -> api::landing::Landed { Arc::new(move |pos| s.result(pos)) });
            let landings = Arc::new(api::landing::LanderLandings::start_and_tell(svc.clone(), lander, threads, tell));
            // Restart safety (landing.md section 8): what the queue accepted
            // and did not land or fail before the stop goes to the landers like
            // any new submit, in task order, and the API opens at once.  Until
            // 8-Dec-2026 this ran serially before the API served: 103k pending
            // claims at ~3.7/s meant hours with the site down.  A claim is
            // settled (SEARCH_LANDED / LANDING_FAILED) as it lands, so a stop
            // in the middle leaves only the rest pending for the next start.
            if !pending.pending.is_empty() {
                use api::landing::Landings as _;
                let now = api::time::now_ms();
                let claims = pending.claims();
                eprintln!("av2-server: re-landing {} accepted claims in the background on {threads} landers", claims.len());
                for claim in claims {
                    landings.accepted(api::landing::AcceptedSearch { job: claim.task, seq: 0, received: now, fen: String::new(), claim });
                }
            }
            st.landings = landings;
        } else if !pending.pending.is_empty() {
            eprintln!("av2-server: {} accepted claims pending; --no-land, they stay pending", pending.pending.len());
        }
        spawn_shutdown(st.drain.clone(), st.landings.clone(), at_stop);
        api::start_flusher(svc, stale);
        if arg("--web").as_deref() == Some(addr.as_str()) {
            eprintln!("av2-server: API on the website's listener, /atomicdb/api/");
            return Some(api::shared_router(Arc::new(st)));
        }
        let threads = arg("--api-threads").and_then(|v| v.parse().ok()).unwrap_or(4);
        match api::start(Arc::new(st), &addr, threads) {
            Ok(local) => eprintln!("av2-server: API on http://{local}/atomicdb/api/"),
            Err(e) => {
                eprintln!("error: --api {addr}: {e}");
                std::process::exit(2);
            }
        }
        None
    }
}
