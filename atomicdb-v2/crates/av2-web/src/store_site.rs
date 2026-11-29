//! `SiteRead` over the real store (feature `store`): the explorer from
//! av2-store's lock-free reader, proof numbers from av2-proof, queue marks
//! and the live request from a read copy of av2-queue's state, legal moves
//! and SAN from av2-chess.
//!
//! What has no source in v2 yet (the relational projection of plan D7:
//! openings, contributors, snapshots, milestones, campaigns, notices) is
//! answered by the fixture handed in as `rest`, so every page renders; each
//! method says which.
//!
//! # Consistency
//!
//! Each explorer page is read inside ONE `Reader::read` call (a seqlock: the
//! closure re-runs if a batch was applied meanwhile), so a page never mixes
//! two commits.  The closure only copies records out; SAN and legal moves are
//! computed after it, from the FENs it copied.
//!
//! # Page version
//!
//! The explorer of a position is keyed on the largest `Core.version` (the
//! sequence number of the batch that last changed a record) among the
//! position and its children, plus the queue copy's generation: a commit
//! elsewhere in the graph leaves the page cached.

use crate::fixture::FixtureSite;
use crate::format::budget_label;
use crate::read::*;
use av2_model::{GraphRead, Key, PosId};
pub use av2_projection::MetaReader;
use av2_queue::{QueueState, TState};
use std::sync::{Arc, RwLock};

/// v1 `ingest.REQUEST_LADDER`.
const LADDER: [u64; 4] = [128_000_000, 512_000_000, 2_000_000_000, 10_000_000_000];
/// v1 `ingest.SUBTREE_TASK_CAP`.
const SUBTREE_CAP: u32 = 78;
/// v1 reads at most eight parents for the transpositions toggle.
const MAX_PARENTS: usize = 8;

/// A read copy of the writer's queue, published after each commit (see
/// `docs/web.md`, "Running inside av2-server"), with its generation.
#[derive(Default)]
pub struct QueueCopy {
    pub state: QueueState,
    pub generation: u64,
}

pub type SharedQueue = Arc<RwLock<QueueCopy>>;

/// The one thing `QueueState::searched_budget` / `completed_max_budget` read
/// of the graph: the rungs folded out of the queue into the position's
/// `Ext` (Q-6.2).  The page passes the `Ext` it copied in the same snapshot
/// as the rest of the page, so no second read of the store is needed.
struct ExtLadder<'a>(&'a av2_model::Ext);

impl av2_queue::QueueEnv for ExtLadder<'_> {
    fn pos(&self, _pos: u64) -> av2_queue::PosInfo {
        av2_queue::PosInfo::default()
    }
    fn children(&self, _pos: u64) -> Vec<(String, u64)> {
        Vec::new()
    }
    fn parents(&self, _pos: u64) -> Vec<u64> {
        Vec::new()
    }
    fn ladder(&self, _pos: u64) -> av2_queue::Ladder {
        av2_queue::Ladder::from_ext(self.0)
    }
}

pub struct StoreSite {
    reader: av2_store::Reader,
    proofs: Option<av2_proof::SharedProofs>,
    queue: Option<SharedQueue>,
    /// The relational projection (`meta.sqlite`, plan D7), once av2-server
    /// hands it over: the pages it answers stop reading the fixture.
    meta: Option<Arc<MetaReader>>,
    /// Sample data for what has no source yet, in development and tests only
    /// ([`StoreSite::with_fixture`]).  Without it such a page renders empty:
    /// production never shows sample rows.
    rest: Option<FixtureSite>,
    claims: Option<OpenClaims>,
    names: Option<Names>,
}

/// The opening names in force (catalogue + approved community names -
/// hides), as av2-server's `api::openings::Openings::current` hands them.
pub type Names = Arc<dyn Fn() -> Arc<av2_view::openings::Catalog> + Send + Sync>;

/// Where the explorer reads open `PendingClaim`s (v1 `_open_claims`): the
/// writer's claim book (av2-closure `ClaimBook::open_on`, D4), wired by the
/// server with [`StoreSite::with_claims`].  `Mate` wins over `Tb`.
pub type OpenClaims = Arc<dyn Fn(PosId) -> Option<av2_view::source::ClaimKind> + Send + Sync>;

/// Unix milliseconds now (the projection's helpers take the time as an
/// argument).
fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// `contributors.leaderboard` boards as the page's rows.
fn board_rows(boards: &[av2_projection::query::Board], window: &str) -> Vec<ContributorRow> {
    boards
        .iter()
        .find(|b| b.window == window)
        .map(|b| b.rows.iter().map(|s| ContributorRow { user: s.name.clone(), nodes: s.nodes, tasks: s.tasks, machines: 0 }).collect())
        .unwrap_or_default()
}

/// What one explorer read copies out of the store.
struct Raw {
    id: PosId,
    fen: String,
    core: av2_model::Core,
    ext: av2_model::Ext,
    analysis: Option<Vec<u8>>,
    won_line: Option<Vec<u8>>,
    /// The move table and header values, from the rules (`av2_view`): the
    /// same rows `api/query` prints, plus the page's words and marks.
    table: av2_view::explorer::ExplorerTable,
    parents: Vec<(PosId, String, av2_model::Core, String)>,
    line: Option<Vec<(String, String, String)>>,
}

impl StoreSite {
    pub fn new(reader: av2_store::Reader, proofs: Option<av2_proof::SharedProofs>, queue: Option<SharedQueue>) -> StoreSite {
        StoreSite { reader, proofs, queue, meta: None, rest: None, claims: None, names: None }
    }

    /// Answer what has no source yet from sample data (development, tests).
    pub fn with_fixture(mut self, rest: FixtureSite) -> StoreSite {
        self.rest = Some(rest);
        self
    }

    /// Name positions from `names` (the explorer's opening, the opening of
    /// a waiting request's line).
    pub fn with_names(mut self, names: Names) -> StoreSite {
        self.names = Some(names);
        self
    }

    /// v1 `_named_right_here`: the community name in force, else the
    /// catalogue's unless an approver hid it; the fixture's without names.
    fn opening_name(&self, key: &str) -> Option<String> {
        use av2_view::openings::OpeningNames;
        let Some(names) = &self.names else { return self.rest(|f| f.opening_of(key)) };
        let cat = names();
        if let Some(c) = av2_view::openings::in_force(&*cat, key) {
            return Some(c.name.clone());
        }
        if cat.hidden(key) { None } else { cat.catalog_name(key).map(str::to_string) }
    }

    /// `f` of the fixture, or the empty value without one.
    fn rest<T: Default>(&self, f: impl FnOnce(&FixtureSite) -> T) -> T {
        self.rest.as_ref().map(f).unwrap_or_default()
    }

    /// Read open claims from `claims` (unset: no row carries a claim mark).
    pub fn with_claims(mut self, claims: OpenClaims) -> StoreSite {
        self.claims = Some(claims);
        self
    }

    /// Read the relational pages from the projection.
    pub fn with_meta(mut self, meta: Arc<MetaReader>) -> StoreSite {
        self.meta = Some(meta);
        self
    }

    /// v1 `_suggest_pending_context` for an account: its newest PENDING
    /// suggestion on `key`, `(name, comment, move order)`.  The move order is
    /// given as v1's fallback, the UCI moves joined by spaces (the SAN form,
    /// `opening_routes.san_text`, is not ported yet).
    fn pending_suggestion(&self, key: &str, user: &str) -> Option<(String, String, String)> {
        let rows = self.meta.as_ref()?.suggestions("PENDING", 1000, false).ok()?;
        rows.into_iter()
            .filter(|r| r.key == key && r.suggested_by == user)
            .max_by_key(|r| (r.created, r.id))
            .map(|r| (r.proposed_name, r.comment, r.line.split(',').filter(|m| !m.is_empty()).collect::<Vec<_>>().join(" ")))
    }

    fn lookup(v: &dyn GraphRead, key: &str) -> Option<PosId> {
        let k = Key::from_hex(key).ok()?;
        let id = v.lookup(&k.fingerprint())?;
        // The fingerprint is 96 bits: confirm the hit on the full key.
        (Key::of_canonical_fen(&v.fen(id)?) == k).then_some(id)
    }

    fn read_raw(&self, key: &str, route: &[String]) -> Option<Raw> {
        let root = av2_chess::root_key().to_hex();
        let proofs = self.proofs.as_ref().and_then(|p| p.read().ok());
        let queue = self.queue.as_ref().and_then(|q| q.read().ok());
        self.reader.read(|v| {
            let id = Self::lookup(v, key)?;
            let core = v.core(id);
            let ext = av2_rules::read::ext_of(v, id);
            // v1 `explore`: the active route is the validated `?play=`, or
            // else the canonical line when it starts at the start position
            // (`_canonical_route`); the rows are valued on it and the moves
            // back onto it are blocked.
            let explicit = Self::lookup(v, &root)
                .and_then(|r| av2_view::explorer::route_from(v, r, route).ok())
                .filter(|ids| ids.last() == Some(&id) && !route.is_empty());
            let lineage =
                if explicit.is_none() { av2_view::lineage::line_to_root(v, id, av2_view::lineage::EXPLORER_LINE_PLIES) } else { None };
            let route_ids: Option<Vec<PosId>> = explicit.clone().or_else(|| {
                let l = lineage.as_ref().filter(|l| l.from_root())?;
                Some(std::iter::once(l.top).chain(l.steps.iter().map(|s| s.1)).collect())
            });
            let src = SiteSource { g: v, proofs: proofs.as_deref(), queue: queue.as_ref().map(|q| &q.state), claims: self.claims.as_ref() };
            let table =
                av2_view::explorer::explorer_table(&src, id, route_ids.as_deref(), None, &mut av2_view::lines::LineBudget::default());
            let mut ps = Vec::new();
            v.parents(id, &mut ps);
            let mut parents = Vec::new();
            for p in ps.into_iter().take(MAX_PARENTS) {
                let mut pe = Vec::new();
                v.children(p, &mut pe);
                if let Some(e) = pe.iter().find(|e| e.child == id) {
                    parents.push((p, e.mv.to_uci(), v.core(p), v.fen(p).unwrap_or_default()));
                }
            }
            // The route counts only if it leads here from the start position.
            let line = (|| {
                let mut at = Self::lookup(v, &root)?;
                let mut steps = Vec::new();
                for uci in route {
                    let fen = v.fen(at)?;
                    let mut es = Vec::new();
                    v.children(at, &mut es);
                    let e = es.iter().find(|e| &e.mv.to_uci() == uci)?;
                    steps.push((fen, uci.clone(), Key::of_canonical_fen(&v.fen(e.child)?).to_hex()));
                    at = e.child;
                }
                (at == id).then_some(steps)
            })()
            .filter(|_| explicit.is_some())
            .or_else(|| {
                // Without a route that leads here: the canonical line.
                let l = lineage.as_ref().filter(|l| l.from_root())?;
                let mut at = l.top;
                let mut steps = Vec::new();
                for (k, (mv, child)) in l.keys.iter().zip(&l.steps) {
                    steps.push((v.fen(at)?, mv.to_uci(), k.clone()));
                    at = *child;
                }
                Some(steps)
            });
            Some(Raw {
                id,
                fen: v.fen(id)?,
                core,
                analysis: (!ext.analysis.is_none()).then(|| v.blob(ext.analysis)).flatten(),
                won_line: (!ext.won_line.is_none()).then(|| v.blob(ext.won_line)).flatten(),
                ext,
                table,
                parents,
                line,
            })
        })
    }

    fn queue_read<R>(&self, f: impl FnOnce(&QueueState) -> R) -> Option<R> {
        let q = self.queue.as_ref()?.read().ok()?;
        Some(f(&q.state))
    }

    /// v1 `contributors._queue_rows` / `present_queue` rows, in one store
    /// snapshot: each line labelled ([`label`]), the waiting rows' place
    /// from the queue copy (`queue_ahead_pair` + 1), the opening of each line
    /// from `names` (empty without them).
    fn present_lists(
        &self,
        lists: &av2_projection::query::QueueLists,
        now_ms: i64,
    ) -> (Vec<ProfileTask>, Vec<ProfileTask>, Vec<ProfileTask>) {
        let now = now_ms / 1000;
        let ago = |ms: Option<i64>| ms.map(|t| crate::time::ago(t / 1000, now)).unwrap_or_default();
        let cat = self.names.as_ref().map(|n| n());
        self.reader.read(|v| {
            let q = self.queue.as_ref().and_then(|q| q.read().ok());
            let env = av2_queue::GraphEnv::new(v);
            let names = cat.as_deref().map(|c| c as &dyn av2_view::openings::OpeningNames);
            let base = |t: &av2_projection::query::TaskRow| {
                let key = t.key.clone().unwrap_or_default();
                let l = label(v, &key, &t.route, "the start position", names);
                ProfileTask {
                    key,
                    play: l.play,
                    san: l.san,
                    full: l.full,
                    opening: l.opening,
                    budget: t.budget_nodes,
                    task_id: t.id,
                    ..Default::default()
                }
            };
            let leased = lists
                .leased
                .iter()
                .map(|t| ProfileTask { machine: t.machine.clone(), since: ago(t.leased_at), quiet: t.quiet(now_ms), ..base(t) })
                .collect();
            let pending = lists
                .pending
                .iter()
                .map(|t| ProfileTask {
                    place: q.as_ref().and_then(|q| q.state.queue_ahead(t.id, now_ms, &env)).map(|(ahead, _)| ahead as u32 + 1),
                    when: ago(Some(t.request_time())),
                    backers: t.backers,
                    background: t.background,
                    ..base(t)
                })
                .collect();
            let done = lists.done.iter().map(|t| ProfileTask { nodes: t.nodes_searched, when: ago(t.completed), ..base(t) }).collect();
            (leased, pending, done)
        })
    }
}

/// v1 `views.MILESTONES_SHOWN`.
const MILESTONES_SHOWN: usize = 12;
/// v1 `views.HOME_PROPOSED_CAMPAIGNS`.
const HOME_PROPOSED_CAMPAIGNS: usize = 6;

/// v1 `_friendly_events` for one event: `Solved: <status> via <closure>`,
/// `Campaign <n> SOLVED: <status>` (no line), else the kind; the line of
/// the payload's `key` labelled (`_line_labels`).
fn milestone(v: &dyn GraphRead, e: &av2_projection::query::Event) -> Milestone {
    let field = |k: &str| match e.payload.get(k) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Null) => "None".into(),
        None => "?".into(),
        Some(other) => other.to_string(),
    };
    let mut key = e.payload.get("key").and_then(|k| k.as_str()).unwrap_or("").to_string();
    let (san, full) = if key.is_empty() {
        (String::new(), String::new())
    } else {
        StoreSite::lookup(v, &key).map(|id| av2_view::lineage::line_labels(v, id, av2_view::lineage::PREVIEW_PLIES)).unwrap_or_default()
    };
    let text = match e.kind.as_str() {
        "NODE_CLOSED" => format!("Solved: {} via {}", field("status"), field("closure")),
        "CAMPAIGN_CLOSED" => {
            key.clear();
            format!("Campaign {} SOLVED: {}", field("campaign"), field("status"))
        }
        k => k.to_string(),
    };
    Milestone {
        ts: e.ts / 1000,
        text,
        san: (!san.is_empty()).then_some(san),
        full: (!full.is_empty()).then_some(full),
        key: (!key.is_empty()).then_some(key),
    }
}

impl StoreSite {
    /// v1 `lanes.measure_queue`: per account, the USER rows the queue
    /// charges (PENDING or LEASED on a position still open: `CHARGED`,
    /// `SERVEABLE`) from the queue copy, and the nodes delivered in the last
    /// hour from the projection (`served_by_requester`); busiest first.
    fn queue_rows(&self, m: &MetaReader, queue: &SharedQueue) -> Vec<QueueRow> {
        use av2_queue::QueueEnv;
        use std::collections::BTreeMap;
        let now = now_ms();
        let served = m.served_by_requester(now).unwrap_or_default();
        let mut rows: BTreeMap<String, QueueRow> = BTreeMap::new();
        self.reader.read(|v| {
            rows.clear();
            let Ok(q) = queue.read() else { return };
            let env = av2_queue::GraphEnv::new(v);
            for t in q.state.tasks() {
                if t.source != av2_queue::Source::User
                    || !matches!(t.state, TState::Pending | TState::Leased)
                    || env.status(t.pos) != av2_model::Status::Unknown
                {
                    continue;
                }
                let e =
                    rows.entry(t.requested_by.clone()).or_insert_with(|| QueueRow { user: t.requested_by.clone(), ..Default::default() });
                e.nodes += t.budget;
                if t.state == TState::Pending {
                    e.waiting += 1;
                    let age = ((now - t.requested_at.unwrap_or(t.created)).max(0) / 1000) as u64;
                    e.oldest_seconds = Some(e.oldest_seconds.map_or(age, |o| o.max(age)));
                } else {
                    e.running += 1;
                }
            }
        });
        for (who, nodes) in &served {
            rows.entry(who.clone()).or_insert_with(|| QueueRow { user: who.clone(), ..Default::default() }).served += nodes;
        }
        let total: u64 = rows.values().map(|r| r.served).sum();
        let mut rows: Vec<QueueRow> = rows
            .into_values()
            .map(|mut r| {
                r.share = if total > 0 { (1000.0 * r.served as f64 / total as f64).round() / 10.0 } else { 0.0 };
                r
            })
            .collect();
        // v1: `(-waiting, -nodes, account or '~')`.
        rows.sort_by(|a, b| {
            let name = |r: &QueueRow| if r.user.is_empty() { "~".to_string() } else { r.user.clone() };
            b.waiting.cmp(&a.waiting).then(b.nodes.cmp(&a.nodes)).then_with(|| name(a).cmp(&name(b)))
        });
        rows
    }
}

/// A line's labels as v1 `_presented` gives them: the declared route when
/// it still validates (and then `play` carries it), else the canonical line
/// (`av2_view::lineage`); `fallback` when neither has a move.
struct Label {
    play: String,
    san: String,
    full: String,
    /// The last named opening on the line (`names` given), else empty.
    opening: String,
}

fn label(v: &dyn GraphRead, key: &str, route: &str, fallback: &str, names: Option<&dyn av2_view::openings::OpeningNames>) -> Label {
    use av2_view::lineage::{PREVIEW_PLIES, line_reading, route_reading};
    if let Some(r) = route_reading(v, route, key, PREVIEW_PLIES, names).filter(|r| !r.preview.is_empty()) {
        return Label { play: route.to_string(), san: r.preview, full: r.full, opening: r.opening };
    }
    match StoreSite::lookup(v, key).and_then(|id| line_reading(v, id, PREVIEW_PLIES, names)).filter(|r| !r.preview.is_empty()) {
        Some(r) => Label { play: String::new(), san: r.preview, full: r.full, opening: r.opening },
        None => Label { play: String::new(), san: fallback.to_string(), full: fallback.to_string(), opening: String::new() },
    }
}

impl StoreSite {}

/// What the rules read besides the graph (`av2_view::source::ViewSource`):
/// the deepest search from the queue copy, pn/dn of the active campaign,
/// work in flight from the queue copy.  v1's `writing` mark (a delivered
/// result waiting in the ingest queue) has no v2 counterpart: group commit
/// applies a submit with its batch.  Open claims (`PendingClaim`) have no v2
/// source yet.
struct SiteSource<'a> {
    g: &'a dyn GraphRead,
    proofs: Option<&'a av2_proof::Proofs>,
    queue: Option<&'a QueueState>,
    claims: Option<&'a OpenClaims>,
}

impl av2_view::source::ViewSource for SiteSource<'_> {
    fn graph(&self) -> &dyn GraphRead {
        self.g
    }
    fn searched_budget(&self, id: PosId) -> Option<u64> {
        self.queue.and_then(|q| q.searched_budget(id.0, &av2_queue::GraphEnv::new(self.g)))
    }
    fn proof_numbers(&self, id: PosId) -> Option<(u64, u64)> {
        self.proofs.and_then(|p| p.numbers_for(&[id]).into_iter().next().flatten())
    }
    fn open_claim(&self, id: PosId) -> Option<av2_view::source::ClaimKind> {
        self.claims.and_then(|f| f(id))
    }
    fn pending(&self, id: PosId) -> av2_view::source::PendingSet {
        let mut s = av2_view::source::PendingSet::default();
        if let Some(q) = self.queue {
            for t in q.live_tasks_of(id.0) {
                if t.state == TState::Leased {
                    s.running = true;
                } else {
                    s.queued = true;
                }
            }
        }
        s
    }
}

fn status_of(c: &av2_model::Core) -> Status {
    c.status().into()
}

fn closure_of(c: &av2_model::Core) -> Option<String> {
    let s = c.closure().v1();
    (!s.is_empty()).then(|| s.to_string())
}

/// White-side value to the side to move of the position that shows it.
fn for_mover(white_value: Option<i32>, mover_white: bool) -> Option<i32> {
    white_value.map(|v| if mover_white { v } else { -v })
}

fn san(fen: &str, uci: &str) -> String {
    av2_chess::san(fen, uci).unwrap_or_else(|_| uci.to_string())
}

/// v1 `_numbered_line` numbering.
fn numbered(steps: &[(String, String, String)]) -> Vec<LineStep> {
    let mut out = Vec::new();
    let mut route = Vec::new();
    for (i, (fen, uci, key)) in steps.iter().enumerate() {
        let white = fen.split(' ').nth(1) != Some("b");
        let full = fen.split(' ').nth(5).and_then(|n| n.parse::<usize>().ok()).unwrap_or(i / 2 + 1).max(i / 2 + 1);
        let num = if white {
            format!("{full}.")
        } else if i == 0 {
            format!("{full}...")
        } else {
            String::new()
        };
        route.push(uci.clone());
        out.push(LineStep {
            num,
            san: san(fen, uci),
            uci: uci.clone(),
            key: key.clone(),
            url: format!("/atomicdb/explore/{key}/?play={}", crate::format::query_value(&route.join(","))),
        });
    }
    out
}

/// Raw engine lines from the stored `last_analysis` JSON (v1
/// `_analysis_lines_for_display`): its `raw` text, `prior_pass` marking the
/// earlier wider pass.
fn analysis_lines(blob: &[u8]) -> Vec<RawLine> {
    let Ok(serde_json::Value::Array(lines)) = serde_json::from_slice::<serde_json::Value>(blob) else { return vec![] };
    lines
        .iter()
        .filter_map(|l| {
            let raw = l.get("raw").and_then(|r| r.as_str())?.to_string();
            Some(RawLine { raw, prior: l.get("prior_pass").and_then(|p| p.as_bool()).unwrap_or(false) })
        })
        .collect()
}

impl SiteRead for StoreSite {
    fn epoch(&self) -> u64 {
        self.reader.applied_seq()
    }

    fn root_key(&self) -> String {
        av2_chess::root_key().to_hex()
    }

    fn page_version(&self, kind: PageKind, key: Option<&str>) -> u64 {
        let qgen = self.queue.as_ref().and_then(|q| q.read().ok().map(|c| c.generation)).unwrap_or(0);
        match (kind, key) {
            (PageKind::Explorer | PageKind::Home, Some(k)) => {
                let v = self.reader.read(|v| {
                    let id = Self::lookup(v, k)?;
                    let mut edges = Vec::new();
                    v.children(id, &mut edges);
                    Some(edges.iter().map(|e| v.core(e.child).version).fold(v.core(id).version, u64::max))
                });
                // Shift the record versions up so the queue generation still counts.
                v.unwrap_or(0).wrapping_mul(1 << 20) ^ qgen
            }
            (PageKind::Static, _) => 0,
            _ => self.epoch() ^ (qgen << 40),
        }
    }

    fn explorer(&self, key: &str, route: &[String]) -> Option<ExplorerView> {
        let raw = self.read_raw(key, route)?;
        let core = raw.core;
        let mover_white = !core.black_to_move();
        let closed = !core.is_open();
        let walked = raw.ext.nodes_invested == 0 && raw.ext.backed_nodes == 0;
        let backed = |c: &av2_model::Core, e: &av2_model::Ext| {
            (c.backed().is_some() && c.backed_plies > 0)
                .then_some(Backed { plies: u32::from(c.backed_plies), light: e.nodes_invested == 0 && e.backed_nodes == 0 })
        };
        let won_line: Vec<String> = raw
            .won_line
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        let mut won_san = Vec::new();
        let mut at = raw.fen.clone();
        for m in &won_line {
            won_san.push(san(&at, m));
            match av2_chess::apply_move(&at, m) {
                Ok(next) => at = next,
                Err(_) => break,
            }
        }
        // The rows come from the rules (`av2_view::explorer`, v1
        // `_child_moves` + `_with_search_depth` + `_with_pending_marks`): the
        // same values, flags and order `api/query` serves.
        let t = &raw.table;
        let rows: Vec<ChildRow> = t
            .rows
            .iter()
            .map(|r| {
                let m = &r.row;
                ChildRow {
                    uci: m.uci.clone(),
                    san: r.san.clone(),
                    key: m.key.clone(),
                    status: m.status.into(),
                    closure: (!m.closure.v1().is_empty()).then(|| m.closure.v1().to_string()),
                    unexplored: m.unexplored,
                    score: m.score,
                    // v1 shows `M{n}` with n = (plies + 1) // 2; ChildRow
                    // carries plies, so the n of the rules goes back as 2n - 1.
                    mate_plies: m.mate.map(|n| (2 * n.unsigned_abs()).saturating_sub(1) as u32),
                    backed: r.backed.then_some(Backed { plies: m.backed_plies as u32, light: r.backed_light }),
                    borrowed: m.borrowed,
                    claim: r.claim.clone(),
                    repetition: m.repetition,
                    blocked: r.blocked,
                    returns: m.returns,
                    own_search: (m.nodes_invested > 0).then_some(m.point.map(|p| (p, m.nodes_invested))).flatten(),
                    proof: r.pn.zip(r.dn),
                    searched_nodes: m.searched_nodes,
                    visits: m.visits.max(0) as u64,
                    pending: r.pending.map(|(label, tip)| Pending { label: label.into(), tip: tip.into() }),
                    enters_opening: if r.blocked { None } else { self.opening_name(&m.key) },
                    line_value: m.line_value,
                    returning: r.returning.as_ref().map(|w| ReturningChip {
                        lead: w.lead.to_string(),
                        short_san: w.short_san.clone(),
                        short_uci: w.short_uci.clone(),
                        full_san: w.full_san.clone(),
                        plies: w.plies as u32,
                        exit: w.exit.as_ref().map(|x| (x.side.to_string(), x.san.clone(), x.pawns.clone())),
                    }),
                    claim_mark: r.claim_mark.map(|(l, t)| (l.to_string(), t.to_string())),
                    arrow: t.arrow.as_deref() == Some(m.uci.as_str()),
                }
            })
            .collect();
        let legal: Vec<LegalMove> = t.playable.iter().map(|(u, s)| LegalMove { uci: u.clone(), san: s.clone() }).collect();
        let searched_here =
            self.queue_read(|q| q.completed_max_budget(raw.id.0, &ExtLadder(&raw.ext))).flatten().unwrap_or(raw.ext.nodes_invested);
        let next = LADDER.iter().find(|&&n| n > searched_here).copied();
        let analysis = raw.analysis.as_deref().map(analysis_lines).unwrap_or_default();
        let pv_verify_lines = analysis
            .iter()
            .filter(|l| !l.prior)
            .enumerate()
            .filter_map(|(i, l)| {
                let first = l.raw.split(" pv ").nth(1)?.split(' ').next()?;
                Some((i as u32 + 1, san(&raw.fen, first)))
            })
            .collect();
        let live = self
            .queue_read(|q| {
                q.live_tasks_of(raw.id.0).first().map(|t| {
                    let nodes = crate::format::human(t.budget);
                    match (t.state, t.machine.as_str()) {
                        (TState::Leased, m) if !m.is_empty() => {
                            LiveRequest { text: format!("Searching now on {m} \u{b7} {nodes} nodes"), chip: "hot".into() }
                        }
                        _ => LiveRequest { text: format!("Waiting for a worker \u{b7} {nodes} nodes"), chip: "cold".into() },
                    }
                })
            })
            .flatten();
        let unexplored_count = rows.iter().filter(|r| r.unexplored).count() as u32;
        // v1 `_moves_summary`, without its "Moves here: " prefix.
        let summary = t.moves_summary.strip_prefix("Moves here: ").unwrap_or(&t.moves_summary).to_string();
        let (line, line_from_root) = match &raw.line {
            Some(steps) => (numbered(steps), true),
            None => (vec![], key == self.root_key()),
        };
        Some(ExplorerView {
            pos: PositionView {
                key: key.to_string(),
                fen: raw.fen.clone(),
                status: status_of(&core),
                closure: closure_of(&core),
                score: if closed { None } else { for_mover(av2_rules::conv::best_known_eval(&core), mover_white) },
                backed: backed(&core, &raw.ext),
                walked: walked && core.backed().is_some(),
                mate_in: closed.then(|| core.mate().map(u32::from)).flatten(),
                won_line_san: won_san.join(" "),
                won_line,
                best_move: raw.table.arrow.clone(),
                visits: raw.ext.visits.max(0) as u64,
                nodes_invested: raw.ext.nodes_invested,
                time_invested: raw.ext.time_invested,
                analysis,
                moves_summary: summary,
            },
            legal,
            line,
            line_from_root,
            line_top_key: None,
            opening: self.opening_name(key).map(|name| Opening { name, position_key: Some(key.to_string()), ..Default::default() }),
            parents: raw
                .parents
                .iter()
                .map(|(_, uci, _, fen)| ParentLink { key: Key::of_canonical_fen(fen).to_hex(), san: san(fen, uci), uci: uci.clone() })
                .collect(),
            request: RequestState {
                due_label: next.map(budget_label).unwrap_or_else(|| "128M".into()),
                frontier_exhausted: next.is_none(),
                subtree_cap: SUBTREE_CAP,
                unexplored_count,
                pv_verify_lines,
            },
            live,
            rows,
        })
    }

    /// Projection (D7) pages: from the fixture until `meta.sqlite` exists.
    fn roots(&self) -> RootsView {
        self.rest(|f| f.roots())
    }

    /// The queue table needs the lanes aggregate (av2-queue Q-5.9, marked
    /// "projection"): fixture until then.
    /// The backlog box from the queue copy (`backlog_counts`, v1
    /// `backlog.boxes`); the fleet's last hour from the projection.  The
    /// per-account table needs the lanes aggregate (av2-queue Q-5.9), not
    /// read here yet: the fixture's in development, empty otherwise.
    fn queue(&self) -> QueueView {
        let mut v = self.rest(|f| f.queue());
        if let Some(counts) = self.queue_read(|q| q.backlog_counts()) {
            v.backlog = crate::pages::backlog::BACKLOGS
                .iter()
                .map(|&(name, title, about, _)| {
                    let (open, adopted, adopters, held) = counts.get(name).copied().unwrap_or_default();
                    BacklogRow {
                        name: name.into(),
                        title: title.into(),
                        about: about.into(),
                        open: open as u64,
                        held: held as u64,
                        adopted: adopted as u64,
                        adopters: adopters as u64,
                        sizes: crate::pages::backlog::sizes_of(name),
                        fully_adopted: open == 0 && adopted > 0,
                    }
                })
                .collect();
        }
        if let Some(Ok(n)) = self.meta.as_ref().map(|m| m.fleet_nodes_last_hour(now_ms())) {
            v.fleet_nodes_last_hour = n;
        }
        if let (Some(m), Some(queue)) = (&self.meta, &self.queue) {
            v.rows = self.queue_rows(m, queue);
        }
        v
    }

    /// The account's subscriptions and `adopted_waiting`, from the queue copy.
    fn backlog_viewer(&self, user: &str) -> BacklogViewer {
        let Some(queue) = self.queue.as_ref() else { return BacklogViewer::default() };
        self.reader.read(|v| {
            let Ok(q) = queue.read() else { return BacklogViewer::default() };
            let env = av2_queue::GraphEnv::new(v);
            BacklogViewer {
                subs: q
                    .state
                    .backlog_subs()
                    .filter(|s| s.username == user)
                    .map(|s| BacklogSub {
                        backlog: s.backlog.clone(),
                        active: s.active,
                        batch_size: s.batch_size,
                        last_status: s.last_status.clone(),
                    })
                    .collect(),
                waiting_adopted: q.state.adopted_waiting(user, &env),
            }
        })
    }

    /// Projection (`MetaReader::leaderboard`, v1 `contributors.leaderboard`
    /// as the contributors page asks it: ten rows a board, 500 all time,
    /// today included); the fixture without one.
    fn leaderboard(&self) -> Leaderboard {
        use av2_projection::query::{FULL_LEADERBOARD_ROWS, LEADERBOARD_ROWS};
        match self.meta.as_ref().map(|m| m.leaderboard(now_ms(), LEADERBOARD_ROWS, Some(FULL_LEADERBOARD_ROWS), true)) {
            Some(Ok(b)) => Leaderboard {
                today: board_rows(&b, "Today (UTC)"),
                last_24h: board_rows(&b, "Last 24 hours"),
                all_time: board_rows(&b, "All time"),
            },
            _ => self.rest(|f| f.leaderboard()),
        }
    }

    fn workers(&self) -> WorkersView {
        self.rest(|f| f.workers())
    }

    fn totals(&self) -> TreeTotals {
        let mut t = self.rest(|f| f.totals());
        t.positions = self.reader.read(|v| v.len());
        t
    }

    fn home(&self) -> HomeView {
        let mut h = self.rest(|f| f.home());
        h.total = Some(self.reader.read(|v| v.len()));
        if let Some(p) = &self.proofs
            && let Ok(p) = p.read()
        {
            let (pn, dn) = self.reader.read(|v| p.headline_numbers(v));
            h.root_pn = pn;
            h.root_dn = dn;
        }
        // The live meters (v1 `metrics._compute`) and the open campaigns
        // (`_campaign_context`: six shown, the rest counted).
        if let Some(m) = &self.meta {
            if let Ok(a) = m.activity(now_ms()) {
                h.analyses = Some(a.analyses);
            }
            if let Ok(w) = m.worker_metrics(now_ms()) {
                h.workers = Some(w.workers);
                h.cores = Some(w.cores);
                h.nps = Some(w.nps);
                h.positions_pm = Some(w.positions_per_minute.round() as u64);
            }
            let waiting = self.campaigns();
            h.campaigns_proposed_total = waiting.len();
            h.campaigns_proposed = waiting.into_iter().take(HOME_PROPOSED_CAMPAIGNS).collect();
        }
        // "in queue" (`activity_totals['requested']`): PENDING USER rows on
        // positions still open.
        if let Some(queue) = &self.queue {
            use av2_queue::QueueEnv;
            h.requested = self.reader.read(|v| {
                let q = queue.read().ok()?;
                let env = av2_queue::GraphEnv::new(v);
                Some(
                    q.state
                        .tasks()
                        .filter(|t| {
                            t.state == TState::Pending
                                && t.source == av2_queue::Source::User
                                && env.status(t.pos) == av2_model::Status::Unknown
                        })
                        .count() as u64,
                )
            });
        }
        h
    }

    /// Projection (`MetaReader::milestones`, the hidden kinds already left
    /// out), worded as v1 `_friendly_events`, each line labelled from the
    /// graph.
    fn milestones(&self) -> Vec<Milestone> {
        let Some(m) = &self.meta else { return self.rest(|f| f.milestones()) };
        let events = m.milestones(MILESTONES_SHOWN).unwrap_or_default();
        self.reader.read(|v| events.iter().map(|e| milestone(v, e)).collect())
    }

    /// Projection: the open campaigns (proposed or paused), most voted first,
    /// then the newest (v1 `views.campaigns`).
    /// The reach and the root's proof numbers (v1 `proposed_campaigns.stored`)
    /// are a walk of the campaign's subtree: not measured here yet, so the
    /// rows render without them.
    fn campaigns(&self) -> Vec<CampaignRow> {
        let Some(m) = &self.meta else { return self.rest(|f| f.campaigns()) };
        // v1 `WAITING_CAMPAIGN_STATES`, `order_by('-votes', '-created')`.
        let mut waiting: Vec<av2_projection::query::Campaign> =
            ["PROPOSED", "PAUSED"].iter().filter_map(|s| m.campaigns(s).ok()).flatten().collect();
        waiting.sort_by(|a, b| b.votes.cmp(&a.votes).then(b.created.cmp(&a.created)).then(b.id.cmp(&a.id)));
        waiting
            .into_iter()
            .map(|c| CampaignRow {
                id: c.id,
                root_key: c.root_key,
                title: c.name,
                line_shown: c.line_san,
                proposed_by: c.proposed_by,
                votes: c.votes,
                reach: None,
                proof: None,
            })
            .collect()
    }

    /// Projection (`MetaReader::notices`), each row labelled from its route
    /// or the canonical line (v1 `notifications.presented`).
    fn notices(&self, user_id: i64, username: &str, limit: usize) -> Notices {
        let Some(m) = &self.meta else { return self.rest(|f| f.notices(user_id, username, limit)) };
        let Ok(n) = m.notices(username, limit) else { return Notices::default() };
        let now = now_ms() / 1000;
        let rows = self.reader.read(|v| {
            n.rows
                .iter()
                .map(|r| {
                    let l = label(v, &r.key, &r.route, "the start position", None);
                    Notice {
                        key: r.key.clone(),
                        play: l.play,
                        san: l.san,
                        full: l.full,
                        ago: crate::time::ago(r.created / 1000, now),
                        seen: r.seen,
                    }
                })
                .collect()
        });
        Notices { unseen: n.unseen.min(u64::from(u32::MAX)) as u32, rows }
    }

    /// Projection (`MetaReader::account_queue` / `anonymous_queue`) worded as
    /// v1's `present_queue` / `present_anonymous`, the places in the queue
    /// from the queue copy.
    fn account_queue(&self, user: &str) -> Option<AccountQueue> {
        let Some(m) = &self.meta else { return self.rest(|f| f.account_queue(user)) };
        let now_ms = now_ms();
        let (lists, served_hour) = if user.is_empty() {
            (m.anonymous_queue(now_ms).ok()?, None)
        } else {
            if !m.has_activity(user).ok()? {
                return None;
            }
            let q = m.account_queue(user, now_ms).ok()?;
            (q.queue, Some(q.served_hour))
        };
        let (leased, pending, done) = self.present_lists(&lists, now_ms);
        let detail = |t: &ProfileTask, kind: u8| -> String {
            match kind {
                0 => {
                    let mut s = format!("{} nodes on {}", crate::format::human(t.budget), t.machine);
                    if !t.since.is_empty() {
                        s.push_str(&format!(" \u{b7} started {}", t.since));
                    }
                    if t.quiet {
                        s.push_str(" \u{b7} no recent heartbeat");
                    }
                    s
                }
                1 => {
                    let mut s = format!("{} nodes", crate::format::human(t.budget));
                    if !t.opening.is_empty() {
                        s.push_str(&format!(" \u{b7} {}", t.opening));
                    }
                    if !t.when.is_empty() {
                        s.push_str(&format!(" \u{b7} asked {}", t.when));
                    }
                    if t.backers > 0 {
                        s.push_str(&format!(
                            " \u{b7} {} more {} asked for this",
                            t.backers,
                            if t.backers == 1 { "person" } else { "people" }
                        ));
                    }
                    if t.background {
                        s.push_str(" \u{b7} background");
                    }
                    s
                }
                _ => {
                    let when = if t.when.is_empty() { String::new() } else { format!(" \u{b7} {}", t.when) };
                    format!("{} nodes{when}", crate::format::human(t.nodes))
                }
            }
        };
        let item = |t: &ProfileTask, kind: u8| QueueItem {
            key: t.key.clone(),
            play: t.play.clone(),
            san: t.san.clone(),
            full: t.full.clone(),
            place: if kind == 1 { t.place } else { None },
            detail: detail(t, kind),
        };
        let h = crate::format::human;
        Some(AccountQueue {
            user: user.to_string(),
            waiting: Some(h(lists.waiting_total())),
            running: Some(h(lists.running_total)),
            served_hour: served_hour.map(h),
            served_total: Some(h(lists.served_total())),
            leased: leased.iter().map(|t| item(t, 0)).collect(),
            pending: pending.iter().map(|t| item(t, 1)).collect(),
            done: done.iter().map(|t| item(t, 2)).collect(),
        })
    }

    fn live_request(&self, key: &str) -> Option<LiveRequest> {
        self.explorer(key, &[])?.live
    }

    /// Projection (`MetaReader::contributor`, v1 `contributors.present`),
    /// labels from the graph (`av2_view::lineage`), places from the queue.
    fn contributor(&self, user: &str, every_worker: bool) -> Option<ContributorView> {
        let Some(m) = &self.meta else { return self.rest(|f| f.contributor(user, every_worker)) };
        if !m.has_activity(user).ok()? {
            return None;
        }
        let now_ms = now_ms();
        let now = now_ms / 1000;
        let c = m.contributor(user, now_ms, every_worker).ok()?;
        let (leased, pending, done) = self.present_lists(&c.queue, now_ms);
        let (workers, suggestions) = self.reader.read(|v| {
            let workers = c
                .workers
                .iter()
                .map(|w| ProfileWorker {
                    machine: w.ping.machine.clone(),
                    threads: w.ping.threads,
                    hash_mb: w.ping.hash_mb,
                    os: w.ping.os.clone(),
                    build: w.ping.worker_build,
                    online: w.online,
                    seen: crate::time::ago(w.ping.last_seen / 1000, now),
                    nodes_24h: w.nodes_24h,
                    tasks_24h: w.tasks_24h,
                    nodes_all: w.nodes_all,
                    tasks_all: w.tasks_all,
                    nps: w.nps,
                    searches: w.searches,
                    searching: w.searching.as_ref().map(|t| {
                        let l = label(v, t.key.as_deref().unwrap_or(""), &t.route, "the start position", None);
                        Searching { key: t.key.clone().unwrap_or_default(), play: l.play, san: l.san, full: l.full, budget: t.budget_nodes }
                    }),
                })
                .collect::<Vec<_>>();
            let suggestions = c
                .suggestions
                .iter()
                .map(|s| {
                    let l = label(v, &s.key, "", "the start position", None);
                    ProfileSuggestion {
                        name: s.proposed_name.clone(),
                        previous: s.previous_name.clone(),
                        edit: s.kind == "EDIT",
                        status: s.status.to_lowercase(),
                        key: s.key.clone(),
                        san: l.san,
                        full: l.full,
                        when: crate::time::ago(s.created / 1000, now),
                    }
                })
                .collect::<Vec<_>>();
            (workers, suggestions)
        });
        Some(ContributorView {
            user: c.username.clone(),
            requests_total: c.requests_total,
            running_total: c.queue.running_total,
            pending_more: c.queue.pending_more,
            done_more: c.queue.done_more,
            leased,
            pending,
            done,
            workers,
            workers_more: c.workers_more,
            workers_total: c.workers_total,
            nodes_24h: c.nodes_24h,
            nodes_all: c.nodes_all,
            tasks_all: c.tasks_all,
            fleet_nodes_24h: c.fleet_nodes_24h,
            fleet_share: c.fleet_share,
            rank_24h: c.rank_24h.map(|r| Rank { rank: r.rank, of: r.of }),
            rank_all: c.rank_all.map(|r| Rank { rank: r.rank, of: r.of }),
            suggestions,
            suggestions_more: c.suggestions_more,
            first_at: c.first_at.map(|t| t / 1000),
            spark: c.spark.iter().map(|&(day, n)| (day / 1000, n)).collect(),
        })
    }

    fn account_named_any_case(&self, user: &str) -> Option<String> {
        self.rest(|f| f.account_named_any_case(user))
    }

    /// Projection (`MetaReader::clubs`, v1 `contributors._measure_clubs`).
    fn clubs(&self) -> Vec<ClubView> {
        match self.meta.as_ref().map(|m| m.clubs(now_ms())) {
            Some(Ok(clubs)) => {
                clubs.into_iter().map(|c| ClubView { slug: c.slug, label: c.label.to_string(), members: c.members }).collect()
            }
            _ => self.rest(|f| f.clubs()),
        }
    }

    /// Queue copy (`Pref`, `Serving`, pings) + projection (`notify_ready`,
    /// the campaigns a worker can follow), v1 `notification_settings` GET.
    fn account_settings(&self, user: &str) -> AccountSettings {
        let (Some(m), Some(queue)) = (&self.meta, &self.queue) else { return self.rest(|f| f.account_settings(user)) };
        let Ok(q) = queue.read() else { return self.rest(|f| f.account_settings(user)) };
        let q = &q.state;
        let pref = q.pref(user);
        let now = now_ms();
        // `_worker_pings`: the account's machines (slot-free), most recently
        // seen first, at most 30; then configured machines not seen lately.
        let mut pings: Vec<(String, i64)> = q
            .pings()
            .filter(|((_, u), _)| u == user)
            .map(|((machine, _), p)| (av2_queue::machine_base(machine).to_string(), p.last_seen))
            .collect();
        pings.sort_by_key(|p| std::cmp::Reverse(p.1));
        let mut machines: Vec<(String, Option<i64>)> = Vec::new();
        for (base, seen) in pings {
            if !base.is_empty() && !machines.iter().any(|(m, _)| *m == base) && machines.len() < 30 {
                machines.push((base, Some(seen)));
            }
        }
        let mut configured: Vec<(String, av2_queue::Serving)> =
            q.servings().filter(|((a, _), _)| a == user).map(|((_, machine), s)| (machine.clone(), s.clone())).collect();
        configured.sort_by(|a, b| a.0.cmp(&b.0));
        for (machine, _) in &configured {
            if !machines.iter().any(|(m, _)| m == machine) {
                machines.push((machine.clone(), None));
            }
        }
        let recent_after = now - i64::from(crate::pages::settings::RECENT_DAYS) * 86_400_000;
        let workers = machines
            .into_iter()
            .map(|(machine, seen)| {
                let row = configured.iter().find(|(m, _)| *m == machine).map(|(_, s)| s);
                SettingsWorker {
                    mode: match row.map(|s| s.mode) {
                        Some(av2_queue::WorkerMode::Server) => "server".into(),
                        Some(av2_queue::WorkerMode::Personal) => "personal".into(),
                        _ => String::new(),
                    },
                    campaign: row.and_then(|s| s.campaign).map(|c| c.to_string()).unwrap_or_default(),
                    seen: seen.map(|t| crate::time::ago(t / 1000, now / 1000)).unwrap_or_default(),
                    recent: seen.is_some_and(|t| t >= recent_after),
                    machine,
                }
            })
            .collect();
        // `_campaign_choices`: the open campaigns, most voted first (the
        // unsolved-root filter of v1 needs the graph's status of each root).
        let mut campaigns: Vec<av2_projection::query::Campaign> =
            ["ACTIVE", "PAUSED"].iter().filter_map(|st| m.campaigns(st).ok()).flatten().collect();
        campaigns.sort_by(|a, b| b.votes.cmp(&a.votes).then(a.id.cmp(&b.id)));
        campaigns.truncate(50);
        AccountSettings {
            user: user.to_string(),
            notify_ready: m.notify_ready(user).unwrap_or(true),
            lifo: pref.lifo_queue,
            serve_order: match pref.serve_order {
                av2_queue::ServeOrder::Queue => "queue".into(),
                av2_queue::ServeOrder::Others => "others".into(),
                av2_queue::ServeOrder::Own => "own".into(),
            },
            serve_for: pref.serve_for.join(", "),
            serve_campaign: pref.serve_campaign.filter(|&c| c > 0),
            campaigns: campaigns.into_iter().map(|c| (c.id as i64, c.name)).collect(),
            workers,
        }
    }

    /// The signed-in parts of the explorer, from the queue copy, read in one
    /// store snapshot (the place in the queue reads the positions' status).
    fn viewer(&self, key: &str, user: &str, is_staff: bool) -> ViewerExplorer {
        let Some(queue) = self.queue.as_ref() else { return ViewerExplorer { may_choose: is_staff, ..Default::default() } };
        let now = now_ms();
        self.reader
            .read(|v| {
                let id = Self::lookup(v, key)?;
                let ext = av2_rules::read::ext_of(v, id);
                let q = queue.read().ok()?;
                let q = &q.state;
                let completed_max = q.completed_max_budget(id.0, &ExtLadder(&ext));
                // v1 `request_ladder_state`: the first rung above what this
                // position completed.
                let due = LADDER[..3].iter().copied().find(|&r| completed_max.is_none_or(|c| r > c)).unwrap_or(LADDER[2]);
                let live = q.live_tasks_of(id.0);
                let first = live.first().map(|t| (t.id, t.state));
                let own = live
                    .iter()
                    .find(|t| t.state == TState::Pending && t.source == av2_queue::Source::User && t.requested_by == user)
                    .map(|t| {
                        let said = first == Some((t.id, TState::Pending));
                        let env = av2_queue::GraphEnv::new(v);
                        let place = if said { None } else { q.queue_ahead(t.id, now, &env).map(|(ahead, _)| ahead as u32 + 1) };
                        OwnRequest { task_id: t.id, can_move: q.front_of_own_queue(t.id).is_some(), place, backers: t.also.len() as u32 }
                    });
                Some(ViewerExplorer {
                    // `Profile.enabled` is the accounts' half of v1 `may_choose`
                    // (`depth.may_choose`): not checked here yet.
                    may_choose: is_staff || q.ran_a_worker(user, now),
                    due,
                    completed_max,
                    own,
                    suggestion: None,
                })
            })
            .map(|mut out| {
                out.suggestion = self.pending_suggestion(key, user);
                out
            })
            .unwrap_or_default()
    }

    /// Projection (`pending_suggestions_count`); the fixture's without one.
    fn suggestions_pending(&self) -> u64 {
        match &self.meta {
            Some(m) => m.pending_suggestions_count().unwrap_or(0),
            None => self.rest(|f| f.suggestions().pending_total),
        }
    }

    /// Projection (D7: suggestions, flags, hidden names, routes).
    fn suggestions(&self) -> SuggestionsView {
        self.rest(|f| f.suggestions())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::{Core, Edge, Fingerprint, GraphWrite, Move, Status as MStatus};

    /// A store with the start position and its children, two of them valued.
    fn store() -> (av2_store::Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "av2-web-store-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let cfg = av2_store::Config { durable: false, ..Default::default() };
        let mut s = av2_store::Store::create(&dir, cfg).unwrap();
        let mut b = s.batch();
        let root_fen = av2_chess::start_fen();
        let fp = |fen: &str| -> Fingerprint { av2_chess::key_of(fen).fingerprint() };
        let mut rc = Core { eval_cp: 545, best_move: Move::parse("g1f3").unwrap(), ..Default::default() };
        rc.set_flag(av2_model::record::F_EXPANDED, true);
        let root = b.create(fp(&root_fen), Some(&av2_chess::canonical_fen(&root_fen)), rc).unwrap();
        let mut edges = Vec::new();
        for (i, c) in av2_chess::expansion(&root_fen).unwrap().into_iter().enumerate() {
            let mut cc = Core::default();
            cc.set_flag(av2_model::record::F_BLACK_TO_MOVE, true);
            match c.uci.as_str() {
                "g1f3" => cc.eval_cp = 541,
                "e2e3" => cc.eval_cp = 412,
                _ => {}
            }
            if i == 19 {
                cc.set_status(MStatus::Draw, av2_model::Closure::Minimax, av2_model::record::Proof::None);
            }
            let id = b.create(fp(&c.fen), Some(&c.fen), cc).unwrap();
            edges.push(Edge { child: id, mv: Move::parse(&c.uci).unwrap() });
        }
        b.set_children(root, &edges).unwrap();
        s.commit(b, &[]).unwrap();
        (s, dir)
    }

    #[test]
    fn explorer_from_the_store() {
        let (s, dir) = store();
        let site = StoreSite::new(s.reader(), None, None).with_fixture(FixtureSite::load().unwrap());
        let root = site.root_key();
        let e = site.explorer(&root, &[]).expect("root");
        assert_eq!(e.legal.len(), 20);
        assert_eq!(e.rows.len(), 20);
        assert_eq!((e.rows[0].uci.as_str(), e.rows[0].san.as_str(), e.rows[0].score), ("g1f3", "Nf3", Some(541)));
        assert_eq!(e.rows[1].uci, "e2e3");
        assert_eq!(e.pos.score, Some(545));
        assert_eq!(e.pos.best_move.as_deref(), Some("g1f3"));
        assert!(e.line_from_root && e.line.is_empty());
        let nf3 = e.rows[0].key.clone();
        let child = site.explorer(&nf3, &["g1f3".into()]).expect("child");
        assert_eq!(child.line.len(), 1);
        assert_eq!(child.line[0].san, "Nf3");
        assert_eq!(child.parents.len(), 1);
        assert!(child.legal.iter().any(|m| m.san == "Nf6"));
        // Versions: a commit that does not touch the page keeps its version.
        let v1 = site.page_version(PageKind::Explorer, Some(&root));
        assert_eq!(v1, site.page_version(PageKind::Explorer, Some(&root)));
        assert!(site.explorer(&"0".repeat(64), &[]).is_none());
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pages_render_over_the_store() {
        let (s, dir) = store();
        let site: Arc<dyn SiteRead> = Arc::new(StoreSite::new(s.reader(), None, None).with_fixture(FixtureSite::load().unwrap()));
        let e = site.explorer(&site.root_key(), &[]).unwrap();
        let page = crate::pages::explore::render(e, &[]);
        assert!(page.body.contains("<strong data-uci=\"g1f3\" title=\"g1f3\">Nf3</strong>"));
        assert!(site.home().total.unwrap() >= 21);
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Without the fixture (production) a page with no source yet is empty,
    /// never sample rows; the explorer and the queue's backlog box still come
    /// from the store and the queue copy.
    #[test]
    fn no_sample_rows_without_the_fixture() {
        let (s, dir) = store();
        let queue: SharedQueue = Arc::new(RwLock::new(QueueCopy::default()));
        let site = StoreSite::new(s.reader(), None, Some(queue));
        assert!(site.explorer(&site.root_key(), &[]).is_some());
        assert!(site.roots().openings.is_empty() && site.roots().positions.is_empty());
        assert!(site.workers().workers.is_empty());
        assert!(site.milestones().is_empty() && site.campaigns().is_empty());
        assert_eq!(site.suggestions(), SuggestionsView::default());
        assert!(site.contributor("Torom", false).is_none() && site.account_queue("Torom").is_none());
        let q = site.queue();
        assert!(q.rows.is_empty());
        assert_eq!(
            q.backlog.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(),
            ["lost-lines", "shallow", "clear-wins", "deep-wins", "best-line"]
        );
        assert!(q.backlog.iter().all(|b| b.open == 0 && !b.fully_adopted));
        let page = crate::pages::queue::render(q, None, BacklogViewer::default(), Default::default());
        assert!(page.body.contains("Community backlog") && page.body.contains("Deep wins"));
        assert_eq!(site.backlog_viewer("eve"), BacklogViewer::default());
        assert!(crate::pages::feeds::milestones(site.milestones()).body.contains("No events yet."));
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn relational_pages_from_the_projection() {
        let (s, dir) = store();
        let db = dir.join("meta.sqlite");
        // An empty projection: the schema, no rows.
        drop(av2_projection::Projector::open(&db, Box::new(av2_projection::NoResolver)).unwrap());
        let meta = Arc::new(MetaReader::open(&db).unwrap());
        let site = StoreSite::new(s.reader(), None, None).with_fixture(FixtureSite::load().unwrap()).with_meta(meta);
        // The fixture has boards and club members; the empty projection none.
        let lb = site.leaderboard();
        assert!(lb.today.is_empty() && lb.last_24h.is_empty() && lb.all_time.is_empty());
        let clubs = site.clubs();
        assert_eq!(clubs.iter().map(|c| c.slug.as_str()).collect::<Vec<_>>(), ["100t", "10t", "1t", "100b", "10b", "1b"]);
        assert!(clubs.iter().all(|c| c.members.is_empty()));
        let page = crate::pages::clubs::render(clubs, Some("1t")).unwrap();
        assert!(page.body.contains("Nobody has reached the 1T club yet."));
        // The people pages: nobody has activity, no notice, no campaign.
        assert!(site.contributor("Torom", false).is_none());
        assert!(site.account_queue("Torom").is_none());
        let anon = site.account_queue("").unwrap();
        assert!(anon.leased.is_empty() && anon.pending.is_empty() && anon.done.is_empty());
        assert_eq!(site.notices(1, "Torom", 10), Notices::default());
        assert!(site.campaigns().is_empty());
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Campaign rows come from the projection, most voted first.
    #[test]
    fn campaigns_from_the_projection() {
        use av2_facts::meta::{Meta, MetaOp};
        let (s, dir) = store();
        let db = dir.join("meta.sqlite");
        let mut p = av2_projection::Projector::open(&db, Box::new(av2_projection::NoResolver)).unwrap();
        let root = av2_chess::root_key().to_hex();
        let t0 = 1_795_856_400_000_i64;
        let propose = |id: u64, name: &str| {
            Meta::new(
                t0,
                MetaOp::CampaignPropose {
                    id,
                    name: name.into(),
                    root: root.clone(),
                    line_san: "1.Nf3".into(),
                    state: "PROPOSED".into(),
                    proposed_by: "eve".into(),
                    proposed_token: "tok".into(),
                    proposed_ip: String::new(),
                },
            )
            .to_fact()
        };
        let vote =
            |c: u64, tok: &str| Meta::new(t0 + 1, MetaOp::CampaignVote { campaign: c, token: tok.into(), name: String::new() }).to_fact();
        p.apply_frame(1, &[propose(7, "Nf3 line"), propose(8, "Nc3 line")]).unwrap();
        p.apply_frame(2, &[vote(8, "a"), vote(8, "b"), vote(7, "a")]).unwrap();
        p.commit().unwrap();
        drop(p);
        let site = StoreSite::new(s.reader(), None, None)
            .with_fixture(FixtureSite::load().unwrap())
            .with_meta(Arc::new(MetaReader::open(&db).unwrap()));
        let rows = site.campaigns();
        assert_eq!(rows.iter().map(|c| (c.id, c.title.as_str(), c.votes)).collect::<Vec<_>>(), [(8, "Nc3 line", 2), (7, "Nf3 line", 1)]);
        assert_eq!((rows[0].root_key.as_str(), rows[0].line_shown.as_str(), rows[0].proposed_by.as_str()), (root.as_str(), "1.Nf3", "eve"));
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }
}
