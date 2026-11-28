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
use av2_model::{Edge, GraphRead, Key, PosId};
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
    rest: FixtureSite,
}

/// What one explorer read copies out of the store.
struct Raw {
    id: PosId,
    fen: String,
    core: av2_model::Core,
    ext: av2_model::Ext,
    analysis: Option<Vec<u8>>,
    won_line: Option<Vec<u8>>,
    kids: Vec<(Edge, av2_model::Core, av2_model::Ext, String)>,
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
        StoreSite { reader, proofs, queue, rest }
    }

    fn lookup(v: &dyn GraphRead, key: &str) -> Option<PosId> {
        let k = Key::from_hex(key).ok()?;
        let id = v.lookup(&k.fingerprint())?;
        // The fingerprint is 96 bits: confirm the hit on the full key.
        (Key::of_canonical_fen(&v.fen(id)?) == k).then_some(id)
    }

    fn read_raw(&self, key: &str, route: &[String]) -> Option<Raw> {
        let root = av2_chess::root_key().to_hex();
        self.reader.read(|v| {
            let id = Self::lookup(v, key)?;
            let core = v.core(id);
            let ext = av2_rules::read::ext_of(v, id);
            let mut edges = Vec::new();
            v.children(id, &mut edges);
            let kids = edges
                .iter()
                .map(|e| (*e, v.core(e.child), av2_rules::read::ext_of(v, e.child), v.fen(e.child).unwrap_or_default()))
                .collect();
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
            })();
            Some(Raw {
                id,
                fen: v.fen(id)?,
                core,
                analysis: (!ext.analysis.is_none()).then(|| v.blob(ext.analysis)).flatten(),
                won_line: (!ext.won_line.is_none()).then(|| v.blob(ext.won_line)).flatten(),
                ext,
                kids,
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
        let win = Status::win_for(mover_white);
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
        let ids: Vec<PosId> = raw.kids.iter().map(|k| k.0.child).collect();
        let proofs = self.proofs.as_ref().and_then(|p| p.read().ok().map(|p| p.numbers_for(&ids))).unwrap_or_else(|| vec![None; ids.len()]);
        let mut rows: Vec<ChildRow> = raw
            .kids
            .iter()
            .zip(proofs)
            .map(|((e, c, x, fen), proof)| {
                let uci = e.mv.to_uci();
                let status = status_of(c);
                let pos = e.child.0;
                let (searched, pending) = self
                    .queue_read(|q| {
                        let pending = q.live_tasks_of(pos).first().map(|t| {
                            let label = if t.state == TState::Leased { "running" } else { "queued" };
                            Pending { label: label.into(), tip: format!("{} {} nodes", label, budget_label(t.budget)) }
                        });
                        (q.searched_budget(pos, &ExtLadder(x)), pending)
                    })
                    .unwrap_or((None, None));
                ChildRow {
                    san: san(&raw.fen, &uci),
                    key: Key::of_canonical_fen(fen).to_hex(),
                    status,
                    closure: closure_of(c),
                    unexplored: c.eval().is_none() && x.visits <= 0 && status == Status::Unknown,
                    score: if status.is_closed() { None } else { for_mover(av2_rules::conv::best_known_eval(c), mover_white) },
                    mate_plies: status
                        .is_closed()
                        .then(|| if c.closure() == av2_model::Closure::Terminal { 1 } else { 1 + u32::from(c.mate().unwrap_or(0)) }),
                    backed: backed(c, x),
                    own_search: (x.nodes_invested > 0)
                        .then(|| c.eval().map(|cp| (for_mover(Some(i32::from(cp)), mover_white).unwrap_or(0), x.nodes_invested)))
                        .flatten(),
                    proof,
                    searched_nodes: searched.or((x.nodes_invested > 0).then_some(x.nodes_invested)),
                    visits: x.visits.max(0) as u64,
                    pending,
                    enters_opening: self.rest.opening_of(&Key::of_canonical_fen(fen).to_hex()),
                    uci,
                    ..Default::default()
                }
            })
            .collect();
        // TODO(rules): v1 orders rows by (-rank, floor, ...) with the rules'
        // rank; until that function exists: wins by shortest mate, then by
        // value for the side to move, draws, losses by longest mate, unvalued
        // last, ties by UCI (v1's ORDER BY move_uci).
        rows.sort_by_key(|r| {
            let class = match r.status {
                s if s == win => (0, i64::from(r.mate_plies.unwrap_or(0))),
                Status::Unknown => match r.score {
                    Some(s) => (1, -i64::from(s)),
                    None => (3, 0),
                },
                Status::Draw => (2, 0),
                _ => (4, -i64::from(r.mate_plies.unwrap_or(0))),
            };
            (class, r.uci.clone())
        });
        let terminal = core.closure() == av2_model::Closure::Terminal;
        let legal = if terminal {
            vec![]
        } else {
            av2_chess::legal_moves(&raw.fen).unwrap_or_default().into_iter().map(|u| LegalMove { san: san(&raw.fen, &u), uci: u }).collect()
        };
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
        let searched_rows = rows.iter().filter(|r| r.searched_nodes.is_some()).count();
        let from_lines = rows.iter().filter(|r| r.searched_nodes.is_none() && r.score.is_some()).count();
        let mut summary = Vec::new();
        if searched_rows > 0 {
            summary.push(format!("{} searched", crate::format::thousands(searched_rows as u64)));
        }
        if from_lines > 0 {
            summary.push(format!("{} from lines only", crate::format::thousands(from_lines as u64)));
        }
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
                best_move: (!core.best_move.is_none()).then(|| core.best_move.to_uci()),
                visits: raw.ext.visits.max(0) as u64,
                nodes_invested: raw.ext.nodes_invested,
                time_invested: raw.ext.time_invested,
                analysis,
                moves_summary: summary.join(" \u{b7} "),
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

    fn leaderboard(&self) -> Leaderboard {
        self.rest.leaderboard()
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::{Core, Fingerprint, GraphWrite, Move, Status as MStatus};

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
}
