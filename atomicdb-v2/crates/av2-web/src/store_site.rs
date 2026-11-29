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
    rest: FixtureSite,
    claims: Option<OpenClaims>,
}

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
    pub fn new(
        reader: av2_store::Reader,
        proofs: Option<av2_proof::SharedProofs>,
        queue: Option<SharedQueue>,
        rest: FixtureSite,
    ) -> StoreSite {
        StoreSite { reader, proofs, queue, meta: None, rest, claims: None }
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
}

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
                    enters_opening: if r.blocked { None } else { self.rest.opening_of(&m.key) },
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
            opening: self.rest.opening_of(key).map(|name| Opening { name, position_key: Some(key.to_string()), ..Default::default() }),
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
        self.rest.roots()
    }

    /// The queue table needs the lanes aggregate (av2-queue Q-5.9, marked
    /// "projection"): fixture until then.
    fn queue(&self) -> QueueView {
        self.rest.queue()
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
            _ => self.rest.leaderboard(),
        }
    }

    fn workers(&self) -> WorkersView {
        self.rest.workers()
    }

    fn totals(&self) -> TreeTotals {
        let mut t = self.rest.totals();
        t.positions = self.reader.read(|v| v.len());
        t
    }

    fn home(&self) -> HomeView {
        let mut h = self.rest.home();
        h.total = Some(self.reader.read(|v| v.len()));
        if let Some(p) = &self.proofs
            && let Ok(p) = p.read()
        {
            let (pn, dn) = self.reader.read(|v| p.headline_numbers(v));
            h.root_pn = pn;
            h.root_dn = dn;
        }
        h
    }

    fn milestones(&self) -> Vec<Milestone> {
        self.rest.milestones()
    }

    fn campaigns(&self) -> Vec<CampaignRow> {
        self.rest.campaigns()
    }

    fn notices(&self, user_id: i64) -> Notices {
        self.rest.notices(user_id)
    }

    /// TODO: from the queue copy (`Task.requested_by`/`also`,`queue_ahead`); fixture until the wording of v1's present_queue is ported.
    fn account_queue(&self, user: &str) -> Option<AccountQueue> {
        self.rest.account_queue(user)
    }

    fn live_request(&self, key: &str) -> Option<LiveRequest> {
        self.explorer(key, &[])?.live
    }

    /// Projection (D7: `MetaReader::contributor`, labels from the graph).
    fn contributor(&self, user: &str, every_worker: bool) -> Option<ContributorView> {
        self.rest.contributor(user, every_worker)
    }

    fn account_named_any_case(&self, user: &str) -> Option<String> {
        self.rest.account_named_any_case(user)
    }

    /// Projection (`MetaReader::clubs`, v1 `contributors._measure_clubs`).
    fn clubs(&self) -> Vec<ClubView> {
        match self.meta.as_ref().map(|m| m.clubs(now_ms())) {
            Some(Ok(clubs)) => {
                clubs.into_iter().map(|c| ClubView { slug: c.slug, label: c.label.to_string(), members: c.members }).collect()
            }
            _ => self.rest.clubs(),
        }
    }

    /// Queue copy (`Pref`, `Serving`, pings) + projection (`notify_ready`).
    fn account_settings(&self, user: &str) -> AccountSettings {
        self.rest.account_settings(user)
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

    /// Projection (D7: suggestions, flags, hidden names, routes).
    fn suggestions(&self) -> SuggestionsView {
        self.rest.suggestions()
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
        let site = StoreSite::new(s.reader(), None, None, FixtureSite::load().unwrap());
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
        let site: Arc<dyn SiteRead> = Arc::new(StoreSite::new(s.reader(), None, None, FixtureSite::load().unwrap()));
        let e = site.explorer(&site.root_key(), &[]).unwrap();
        let page = crate::pages::explore::render(e, &[]);
        assert!(page.body.contains("<strong data-uci=\"g1f3\" title=\"g1f3\">Nf3</strong>"));
        assert!(site.home().total.unwrap() >= 21);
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
        let site = StoreSite::new(s.reader(), None, None, FixtureSite::load().unwrap()).with_meta(meta);
        // The fixture has boards and club members; the empty projection none.
        let lb = site.leaderboard();
        assert!(lb.today.is_empty() && lb.last_24h.is_empty() && lb.all_time.is_empty());
        let clubs = site.clubs();
        assert_eq!(clubs.iter().map(|c| c.slug.as_str()).collect::<Vec<_>>(), ["100t", "10t", "1t", "100b", "10b", "1b"]);
        assert!(clubs.iter().all(|c| c.members.is_empty()));
        let page = crate::pages::clubs::render(clubs, Some("1t")).unwrap();
        assert!(page.body.contains("Nobody has reached the 1T club yet."));
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }
}
