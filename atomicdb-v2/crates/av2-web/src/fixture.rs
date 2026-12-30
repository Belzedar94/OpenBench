//! `SiteRead` from sample data, until the store implements it.
//!
//! The data was read from production's public API on 28-Nov-2026
//! (`fixtures/build_fixture.py`, `fixtures/build_site_fixture.py`): the start
//! position, its 20 children and the 20 children of 1. Nf3 with their rows,
//! raw engine lines and legal moves; the roots page tables; the queue and the
//! contributor boards.  What the API does not expose is derived here the
//! simplest faithful way and says so (request ladder, summaries).

use crate::format::thousands;
use crate::pages::notes::{MAX_MEN, ending, men, own_tags};
use crate::read::*;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Deserialize)]
struct FxMove {
    uci: String,
    san: String,
    key: String,
    status: Status,
    closure: Option<String>,
    score: Option<i32>,
    point: Option<i32>,
    mate: Option<serde_json::Value>,
    backed_plies: Option<u32>,
    #[serde(default)]
    visits: u64,
    searched_nodes: Option<u64>,
    #[serde(default)]
    floor: bool,
    #[serde(default)]
    borrowed: bool,
    #[serde(default)]
    repetition: bool,
    #[serde(default)]
    returns: bool,
    enters_opening: Option<String>,
    pn_dn: Option<(String, String)>,
}

#[derive(Deserialize)]
struct FxLine {
    raw: String,
    prior: bool,
    #[serde(default)]
    net: Option<String>,
}

#[derive(Deserialize)]
struct FxPosition {
    fen: String,
    key: String,
    status: Status,
    closure: Option<String>,
    #[serde(default)]
    trust: Option<String>,
    score: Option<i32>,
    backed_plies: Option<u32>,
    best_move: Option<String>,
    #[serde(default)]
    visits: u64,
    #[serde(default)]
    nodes: u64,
    seconds: Option<f64>,
    #[serde(default)]
    analysis: Vec<FxLine>,
    #[serde(default)]
    legal: Vec<(String, String)>,
    #[serde(default)]
    moves: Vec<FxMove>,
    opening: Option<String>,
}

#[derive(Deserialize)]
struct FxExplorer {
    positions: Vec<FxPosition>,
}

#[derive(Deserialize)]
struct FxRoots {
    since: Option<String>,
    positions: Vec<RootRow>,
    openings: Vec<RootRow>,
}

#[derive(Deserialize)]
struct FxQueue {
    rows: Vec<QueueRow>,
    #[serde(default)]
    backlog: Vec<BacklogRow>,
    fleet_nodes_last_hour: u64,
}

#[derive(Deserialize)]
struct FxBoard {
    window: String,
    rows: Vec<ContributorRow>,
}

#[derive(Deserialize)]
struct FxSite {
    queue: FxQueue,
    boards: Vec<FxBoard>,
}

pub const EXPLORER_JSON: &str = include_str!("../fixtures/explorer.json");
pub const ROOTS_JSON: &str = include_str!("../fixtures/roots.json");
pub const SITE_JSON: &str = include_str!("../fixtures/site.json");
pub const HOME_JSON: &str = include_str!("../fixtures/home.json");
pub const ROOTS_EXTRA_JSON: &str = include_str!("../fixtures/roots_extra.json");
pub const MISC_JSON: &str = include_str!("../fixtures/misc.json");
pub const ACCOUNT_QUEUES_JSON: &str = include_str!("../fixtures/account_queues.json");
pub const PEOPLE_JSON: &str = include_str!("../fixtures/people.json");
/// Made-up sample data for the signed-in pages (settings, moderation): no
/// anonymous copy of them exists to read.
pub const ACCOUNT_JSON: &str = include_str!("../fixtures/account.json");

#[derive(Deserialize)]
struct FxAccount {
    settings: AccountSettings,
    suggestions: SuggestionsView,
}

/// The workers page, one contributor page and the node clubs
/// (`fixtures/build_people_fixture.py`).
#[derive(Deserialize)]
struct FxPeople {
    now: i64,
    workers: Vec<FleetWorker>,
    quiet: Vec<QuietPing>,
    contributors: Vec<ContributorView>,
    every_worker: HashMap<String, Vec<ProfileWorker>>,
    clubs: Vec<ClubView>,
}

#[derive(Deserialize)]
struct FxQueues {
    queues: Vec<AccountQueue>,
}

#[derive(Deserialize)]
struct FxMisc {
    milestones: Vec<Milestone>,
    campaigns: Vec<CampaignRow>,
}

#[derive(Deserialize)]
struct FxMainLine {
    value: Option<i32>,
    plies: u32,
    end_text: Option<String>,
    at: String,
    san: String,
    end_key: Option<String>,
}

#[derive(Deserialize)]
struct FxRootsExtra {
    main_line: Option<FxMainLine>,
    #[serde(default)]
    history: Vec<HistoryDay>,
    chart: Option<RootChartData>,
}

/// The request ladder of v1 (`ingest.REQUEST_LADDER`), for the fixture's
/// "Request <next rung>" label.
const LADDER: [u64; 4] = [128_000_000, 512_000_000, 2_000_000_000, 10_000_000_000];

pub struct FixtureSite {
    root: String,
    positions: HashMap<String, FxPosition>,
    parents: HashMap<String, Vec<ParentLink>>,
    roots: FxRoots,
    site: FxSite,
    home: HomeView,
    roots_extra: FxRootsExtra,
    misc: FxMisc,
    queues: FxQueues,
    people: FxPeople,
    account: FxAccount,
    epoch: AtomicU64,
    /// Times the notices were read (tests).
    notices_read: AtomicU64,
    /// `AV2_ENDGAMES_DIR`, to look at the page.
    endings: Option<av2_tb::endings::Endings>,
}

/// The endgame of the sample, with the notes of two players.
fn sample_notes(fen: &str) -> Option<NotesView> {
    let row = |account: &str, result, sure, right, why: &str| NoteRow {
        account: account.into(),
        result,
        sure,
        tags: vec!["Pawn race".into()],
        why: why.into(),
        right: Some(right),
    };
    (men(fen) <= MAX_MEN).then(|| NotesView {
        ask: true,
        next: true,
        ending: ending(fen),
        tags: own_tags(fen),
        levels: Some([Status::Unknown, Status::Draw, Status::Draw]),
        flag: false,
        visitors: [3, 1, 0],
        rows: vec![
            row("Rookie", Status::Draw, 2, (14, 12), "Only ...h4 holds. Both sides get a queen, and every other move loses the race."),
            row("Fusebox", Status::WhiteWin, 1, (5, 3), "White gets the queen one move earlier."),
        ],
    })
}

impl FixtureSite {
    pub fn load() -> Result<FixtureSite, serde_json::Error> {
        Self::from_json(EXPLORER_JSON, ROOTS_JSON, SITE_JSON)
    }

    pub fn from_json(explorer: &str, roots: &str, site: &str) -> Result<FixtureSite, serde_json::Error> {
        let ex: FxExplorer = serde_json::from_str(explorer)?;
        let root = ex.positions.first().map(|p| p.key.clone()).unwrap_or_default();
        let mut parents: HashMap<String, Vec<ParentLink>> = HashMap::new();
        for p in &ex.positions {
            for m in &p.moves {
                parents.entry(m.key.clone()).or_default().push(ParentLink { key: p.key.clone(), uci: m.uci.clone(), san: m.san.clone() });
            }
        }
        Ok(FixtureSite {
            root,
            positions: ex.positions.into_iter().map(|p| (p.key.clone(), p)).collect(),
            parents,
            roots: serde_json::from_str(roots)?,
            site: serde_json::from_str(site)?,
            home: serde_json::from_str(HOME_JSON)?,
            roots_extra: serde_json::from_str(ROOTS_EXTRA_JSON)?,
            misc: serde_json::from_str(MISC_JSON)?,
            queues: serde_json::from_str(ACCOUNT_QUEUES_JSON)?,
            people: serde_json::from_str(PEOPLE_JSON)?,
            account: serde_json::from_str(ACCOUNT_JSON)?,
            epoch: AtomicU64::new(1),
            notices_read: AtomicU64::new(0),
            endings: av2_tb::endings::Endings::from_env(),
        })
    }

    /// The opening name of a position (catalogue or community), from the
    /// roots fixture: what the store adapter uses until the projection has
    /// the openings table.
    pub fn opening_of(&self, key: &str) -> Option<String> {
        self.roots.openings.iter().find(|o| o.key == key).map(|o| o.label.clone())
    }

    /// Pretend the graph committed something (tests of the page cache).
    pub fn bump_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    fn row(&self, m: &FxMove) -> ChildRow {
        let child = self.positions.get(&m.key);
        let mate_plies = m.mate.as_ref().and_then(|v| v.as_i64()).map(|n| if n > 0 { (2 * n - 1) as u32 } else { (2 * -n) as u32 });
        let own_search = match (m.point, child) {
            (Some(p), Some(c)) if c.nodes > 0 => Some((p, c.nodes)),
            (Some(p), None) => m.searched_nodes.map(|n| (p, n)),
            _ => None,
        };
        ChildRow {
            uci: m.uci.clone(),
            san: m.san.clone(),
            key: m.key.clone(),
            status: m.status,
            closure: m.closure.clone(),
            trust: child.and_then(|c| c.trust.clone()).filter(|_| m.status.is_closed()),
            unexplored: m.score.is_none() && m.visits == 0,
            score: m.score,
            mate_plies,
            backed: m.backed_plies.filter(|&p| p > 0).map(|plies| Backed { plies, light: false }),
            borrowed: m.borrowed,
            claim: None,
            repetition: m.repetition,
            blocked: false,
            returns: m.returns && !m.floor,
            own_search,
            proof: m.pn_dn.as_ref().and_then(|(p, d)| Some((p.parse().ok()?, d.parse().ok()?))),
            searched_nodes: m.searched_nodes.filter(|&n| n > 0),
            visits: m.visits,
            pending: None,
            enters_opening: m.enters_opening.clone(),
            ..Default::default()
        }
    }

    /// v1 `_numbered_line` over a route from the start position.
    fn line(&self, route: &[String]) -> Option<(Vec<LineStep>, String)> {
        let mut at = self.positions.get(&self.root)?;
        let mut steps = Vec::new();
        for (i, uci) in route.iter().enumerate() {
            let m = at.moves.iter().find(|m| &m.uci == uci)?;
            let white = at.fen.split(' ').nth(1) != Some("b");
            let fullmove = i / 2 + 1;
            let num = if white {
                format!("{fullmove}.")
            } else if i == 0 {
                format!("{fullmove}...")
            } else {
                String::new()
            };
            let play = route[..=i].join(",");
            steps.push(LineStep {
                num,
                san: m.san.clone(),
                uci: m.uci.clone(),
                key: m.key.clone(),
                url: format!("/atomicdb/explore/{}/?play={}", m.key, crate::format::query_value(&play)),
            });
            at = self.positions.get(&m.key)?;
        }
        Some((steps, at.key.clone()))
    }
}

impl FixtureSite {
    /// How often the notices were read.
    pub fn notices_read(&self) -> u64 {
        self.notices_read.load(Ordering::Relaxed)
    }
}

/// A month of made-up values for the graphs, ending at each row's own.
fn with_days(rows: &[RootRow]) -> Vec<RootRow> {
    let mut rows = rows.to_vec();
    for (i, r) in rows.iter_mut().enumerate().filter(|(i, _)| i % 5 != 4) {
        let Some(v) = r.value else { continue };
        let v = if r.status.is_some_and(Status::is_closed) { 900 } else { v };
        let i = i as i32;
        r.days = [
            (30, -60),
            (24, -45 + 9 * (i % 7)),
            (17, 25 - 12 * (i % 4)),
            (11, 35 - 19 * (i % 6)),
            (6, 30 - 14 * (i % 5)),
            (2, 8 * (i % 3) - 6),
        ]
        .map(|(day, d)| (day, v + d))
        .to_vec();
        r.days.push((0, r.value.unwrap_or(v)));
    }
    rows
}

impl SiteRead for FixtureSite {
    fn endings(&self) -> Option<&av2_tb::endings::Endings> {
        self.endings.as_ref()
    }
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    fn root_key(&self) -> String {
        self.root.clone()
    }

    fn explorer(&self, key: &str, route: &[String]) -> Option<ExplorerView> {
        let p = self.positions.get(key)?;
        let rows: Vec<ChildRow> = p.moves.iter().map(|m| self.row(m)).collect();
        let searched = rows.iter().filter(|r| r.searched_nodes.is_some()).count() as u64;
        let from_lines = rows.iter().filter(|r| r.searched_nodes.is_none() && r.score.is_some()).count() as u64;
        let mut summary = vec![];
        if searched > 0 {
            summary.push(format!("{} searched", thousands(searched)));
        }
        if from_lines > 0 {
            summary.push(format!("{} from lines only", thousands(from_lines)));
        }
        let pos = PositionView {
            key: p.key.clone(),
            fen: p.fen.clone(),
            status: p.status,
            closure: p.closure.clone(),
            trust: p.trust.clone().filter(|_| p.status.is_closed()),
            score: if p.status.is_closed() { None } else { p.score },
            backed: p.backed_plies.filter(|&n| n > 0).map(|plies| Backed { plies, light: false }),
            held: None,
            limit: None,
            walked: false,
            mate_in: None,
            won_line: vec![],
            won_line_san: String::new(),
            best_move: p.best_move.clone(),
            visits: p.visits,
            nodes_invested: p.nodes,
            time_invested: p.seconds.unwrap_or(0.0),
            analysis: p
                .analysis
                .iter()
                .map(|l| RawLine { raw: l.raw.clone(), prior: l.prior, net: l.net.clone(), divided: None })
                .collect(),
            moves_summary: summary.join(" \u{b7} "),
        };
        // The route counts only if it leads here from the start position.
        let (line, line_from_root) = match self.line(route) {
            Some((steps, end)) if end == key => (steps, true),
            _ => (vec![], key == self.root),
        };
        let deepest = rows.iter().filter_map(|r| r.searched_nodes).max().unwrap_or(0).max(p.nodes.min(LADDER[3]));
        let next = LADDER.iter().find(|&&n| n > deepest).copied();
        let unexplored = rows.iter().filter(|r| r.unexplored).count() as u32;
        let pv_verify_lines: Vec<(u32, String)> = p
            .analysis
            .iter()
            .filter(|l| !l.prior)
            .enumerate()
            .filter_map(|(i, l)| {
                let first = l.raw.split(" pv ").nth(1)?.split(' ').next()?;
                let san = p.legal.iter().find(|(u, _)| u == first).map(|(_, s)| s.clone()).unwrap_or_else(|| first.to_string());
                Some((i as u32 + 1, san))
            })
            .collect();
        Some(ExplorerView {
            notes: sample_notes(&p.fen),
            proof_file: None,
            proof_above: None,
            best_line: vec![],
            description: None,
            opening: p.opening.as_ref().map(|name| Opening { name: name.clone(), position_key: Some(p.key.clone()), ..Default::default() }),
            parents: self.parents.get(key).cloned().unwrap_or_default(),
            legal: if p.closure.as_deref() == Some("TERMINAL") {
                vec![]
            } else {
                p.legal.iter().map(|(u, s)| LegalMove { uci: u.clone(), san: s.clone() }).collect()
            },
            line_top_key: None,
            entropy_attacker: None,
            line,
            line_from_root,
            request: RequestState {
                due_label: next.map(crate::format::budget_label).unwrap_or_else(|| "128M".into()),
                frontier_exhausted: next.is_none(),
                subtree_cap: 78,
                unexplored_count: unexplored,
                pv_verify_lines,
                pv_verify_losses: crate::read::line_losses(p.analysis.iter().filter(|l| !l.prior).map(|l| l.raw.as_str())),
            },
            live: None,
            rows,
            pos,
        })
    }

    /// One ply of the map (the home page's board), of the positions here.
    fn conquest(&self, key: &str, route: &[String]) -> Option<serde_json::Value> {
        let (line, end) = self.line(route)?;
        let p = self.positions.get(if key == "line" { end.as_str() } else { key })?;
        let side = if p.fen.split(' ').nth(1) == Some("b") { -1 } else { 1 };
        let won = |s: Status| match s {
            Status::Unknown => "",
            Status::WhiteWin => "white",
            Status::BlackWin => "black",
            Status::Draw => "draw",
        };
        let kid = |m: &FxMove| {
            Some(HomeNode {
                uci: m.uci.clone(),
                san: m.san.clone(),
                key: m.key.clone(),
                fen: self.positions.get(&m.key)?.fen.clone(),
                won: won(m.status).into(),
                cp: m.score.filter(|_| !m.status.is_closed()).map(|s| s * side),
                mate: m.mate.as_ref().and_then(|v| v.as_i64()).map(|n| n.unsigned_abs() as u32),
                name: self.opening_of(&m.key),
                ..Default::default()
            })
        };
        let at = HomeNode {
            key: p.key.clone(),
            fen: p.fen.clone(),
            won: won(p.status).into(),
            cp: p.score.filter(|_| !p.status.is_closed()).map(|s| s * side),
            name: self.opening_of(&p.key),
            kids: p.moves.iter().filter_map(kid).collect(),
            ..Default::default()
        };
        let mut v = serde_json::to_value(at).ok()?;
        let step = |s: &LineStep| serde_json::json!({"uci": s.uci, "san": s.san, "key": s.key, "name": self.opening_of(&s.key)});
        v["line"] = line.iter().map(step).collect();
        Some(v)
    }

    fn roots(&self) -> RootsView {
        RootsView {
            since: self.roots.since.clone(),
            positions: with_days(&self.roots.positions),
            openings: with_days(&self.roots.openings),
            main_line: self.roots_extra.main_line.as_ref().map(|m| MainLine {
                value: m.value,
                status: Some(Status::Unknown),
                plies: m.plies,
                san: m.san.clone(),
                end_text: m.end_text.clone(),
                end_key: m.end_key.clone(),
                end_play: String::new(),
                at: m.at.clone(),
            }),
            chart: self.roots_extra.chart.clone(),
            history: self.roots_extra.history.clone(),
            history_days: 30,
            max_plies: 120,
            name_min_votes: 4,
        }
    }

    fn queue(&self) -> QueueView {
        QueueView {
            rows: self.site.queue.rows.clone(),
            backlog: self.site.queue.backlog.clone(),
            ingest_pending: 0,
            ingest_oldest_seconds: None,
            propagation_backlog: 0,
            fleet_nodes_last_hour: self.site.queue.fleet_nodes_last_hour,
            looked_mates: 332,
            pace: None,
        }
    }

    fn leaderboard(&self) -> Leaderboard {
        let pick = |w: &str| self.site.boards.iter().find(|b| b.window.starts_with(w)).map(|b| b.rows.clone()).unwrap_or_default();
        Leaderboard { last_24h: pick("Last 24"), week: pick("Last 24"), all_time: pick("All time") }
    }

    fn solved(&self, _since: &str) -> SolvedBoard {
        let row = |(i, r): (usize, &ContributorRow)| {
            let best = BestSolve { key: self.root_key(), name: "Lesha Spam".into(), mate: 25u64.saturating_sub(i as u64).max(2) };
            (r.user.clone(), SolvedRow { n: 11 * r.tasks, best: Some(best) })
        };
        SolvedBoard { by: self.leaderboard().all_time.iter().enumerate().map(row).collect(), note: None }
    }

    fn workers(&self) -> WorkersView {
        WorkersView { workers: self.people.workers.clone(), quiet: self.people.quiet.clone(), now: self.people.now }
    }

    fn totals(&self) -> TreeTotals {
        TreeTotals {
            positions: 204_000_000,
            closed: 0,
            nodes: self.site.queue.fleet_nodes_last_hour,
            analyses_24h: 0,
            closed_24h: 0,
            workers: 0,
            cores: 0,
        }
    }

    fn home(&self) -> HomeView {
        let mut h = self.home.clone();
        h.start = HomeNode::start(self);
        h.set_solved(&self.roots.openings);
        let r = self.roots();
        h.today = TodayNews::pick(r.positions.iter().chain(&r.openings));
        if let Some(t) = &mut h.today {
            t.opening.fen = self.positions.get(&t.opening.key).map(|p| p.fen.clone()).unwrap_or_default();
        }
        h.top = self.leaderboard().last_24h.into_iter().take(HOME_TOP).collect();
        h
    }

    fn milestones(&self) -> Vec<Milestone> {
        self.misc.milestones.clone()
    }

    fn campaigns(&self) -> Vec<CampaignRow> {
        self.misc.campaigns.clone()
    }

    /// Made-up proofs, to look at the page.
    fn proofs(&self, user: Option<&str>, sort: &str, page: usize) -> Vec<ProofUpload> {
        let key = self.positions.keys().next().cloned();
        let mut rows: Vec<ProofUpload> = [
            ("Zukertort Opening", "r1bqkbnr/pp1p2p1/2p4p/1B2pp2/1n1PP3/N1P2N2/PP3PPP/R1BQ1RK1 b kq - 0 1", 51, 3_659_741, "someone"),
            ("Two Knights", "2k5/pp5p/2np2pB/5b2/1PPP4/8/P4PPP/2K5 w - - 0 1", 14, 118, "someone else"),
            ("", "r4knr/1p4Np/3pppp1/8/P3P3/2PP4/5PPP/RNBKn2R b - - 0 1", 377, 48_210, "someone"),
            ("Zukertort Opening, Leg Trap", "8/1p2k2p/1bp3p1/8/1P5P/3B1P2/P1P5/R3K2R w KQ - 0 1", 28, 1_168, ""),
            ("Two Knights", "3kb3/pp6/3P2p1/1PP4p/P4P2/3n4/6PP/1K6 b - - 0 1", 0, 906, "someone"),
        ]
        .iter()
        .cycle()
        .take(23)
        .enumerate()
        .map(|(i, r)| ProofUpload {
            id: i as u64 + 1,
            now: Some(13).filter(|_| r.2 == 377 && i != 7),
            more: (0..if i % 6 == 1 { 3 } else { 0 })
                .map(|n| ProofUpload {
                    id: 100 + n,
                    ts: 1_798_300_000 - 90_000 * n as i64,
                    user: r.4.into(),
                    key: key.clone(),
                    accepted: true,
                    mate: Some(r.2 + 2 * n),
                    size: Some(2 * r.3 + 911 * n),
                    ..Default::default()
                })
                .collect(),
            ts: 1_798_524_733 - 7_000 * i as i64,
            user: r.4.into(),
            key: key.clone(),
            full: "1. Nf3 f6 2. e3 d5 3. Bb5+ c6 4. Ne5 Qa5".into(),
            opening: r.0.into(),
            fen: Some(r.1.into()),
            accepted: i != 7,
            mate: Some(r.2).filter(|m| *m > 0 && i != 7),
            size: Some(r.3 + 13 * i as u64).filter(|_| i != 7),
            text: if i == 7 {
                "a move is not legal".into()
            } else {
                format!("The position closed: White wins, mate in at most {} moves.", r.2)
            },
        })
        .filter(|p| user.is_none_or(|u| p.user == u))
        .collect();
        let number = |p: &ProofUpload| if sort.ends_with("size") { p.size } else { p.mate };
        if !sort.is_empty() {
            rows.sort_by_key(|p| (number(p).is_none(), if sort.starts_with('-') { number(p) } else { number(p).map(|n| u64::MAX - n) }));
        }
        rows.into_iter().skip(page * PROOFS_A_PAGE).take(PROOFS_A_PAGE).collect()
    }

    /// The fixture has no accounts' notices: one sample, so the bell and
    /// the page have something to show.
    fn notices(&self, _user_id: i64, _username: &str, _limit: usize) -> Notices {
        self.notices_read.fetch_add(1, Ordering::Relaxed);
        let root = self.root.clone();
        let nf3 = self.positions.get(&root).and_then(|p| p.moves.first()).map(|m| m.key.clone()).unwrap_or_default();
        Notices {
            unseen: 4,
            rows: vec![
                Notice {
                    key: nf3.clone(),
                    play: "g1f3".into(),
                    san: "1. Nf3 f6 2. e3 d5".into(),
                    full: "1. Nf3 f6 2. e3 d5".into(),
                    opening: "Zukertort Opening".into(),
                    what: "Sweep done: 480 searches, 163 solved".into(),
                    ago: "1\u{a0}minute ago".into(),
                    ..Default::default()
                },
                Notice {
                    key: nf3.clone(),
                    play: "g1f3".into(),
                    san: "1. Nf3 f6 2. e3 d5 3. Bb5+ c6".into(),
                    full: "1. Nf3 f6 2. e3 d5 3. Bb5+ c6".into(),
                    opening: "Zukertort Opening".into(),
                    what: "White wins".into(),
                    ago: "3\u{a0}minutes ago".into(),
                    ..Default::default()
                },
                Notice {
                    key: nf3,
                    play: "g1f3".into(),
                    san: "1. Nf3 f6 2. Nd4".into(),
                    full: "1. Nf3 f6 2. Nd4".into(),
                    opening: "Zukertort Opening".into(),
                    what: "+1.20 \u{2192} +3.45".into(),
                    ago: "20\u{a0}minutes ago".into(),
                    ..Default::default()
                },
                Notice {
                    what: "38 analyses are ready".into(),
                    full: "1. Nf3 f6 2. e3".into(),
                    opening: "Zukertort Opening".into(),
                    ago: "1\u{a0}hour ago".into(),
                    ..Default::default()
                },
            ],
        }
    }

    fn account_queue(&self, user: &str) -> Option<AccountQueue> {
        let mut q = self
            .queues
            .queues
            .iter()
            .find(|q| q.user.eq_ignore_ascii_case(user))
            // The accounts of the tests and of the local preview.
            .or_else(|| self.queues.queues.iter().find(|q| !q.user.is_empty() && matches!(user, "belzedar" | "someone")))?
            .clone();
        if !q.user.is_empty() {
            q.user = user.into();
            let of = |rows: &mut Vec<QueueItem>, lines: [(u64, &str); 4]| {
                rows.truncate(lines.len());
                for (r, (batch, line)) in rows.iter_mut().zip(lines) {
                    (r.batch, r.full, r.san, r.opening) = (batch, line.into(), line.into(), String::new());
                }
            };
            of(
                &mut q.leased,
                [
                    (7, "1. Nf3 f6 2. e3 d5 3. Bb5+ c6"),
                    (7, "1. Nf3 f6 2. e3 d5 3. Nd4 e5"),
                    (7, "1. Nf3 f6 2. e3 d5 3. d4 Bg4"),
                    (8, "1. Nf3 e5 2. e4 Nc6"),
                ],
            );
            of(
                &mut q.pending,
                [
                    (7, "1. Nf3 f6 2. e3 d5 3. c4 e6"),
                    (7, "1. Nf3 f6 2. e3 d5 3. Nc3 c6"),
                    (8, "1. Nf3 e5 2. Nc3 Nf6"),
                    (8, "1. Nf3 e5 2. d4 e4"),
                ],
            );
            (q.running, q.waiting) = (Some("4".into()), Some("29".into()));
            let one = |id, opening: &str, (full, fen): (&str, &str), (done, running, waiting), when: &str| QueueBatch {
                id,
                key: self.root.clone(),
                opening: opening.into(),
                full: full.into(),
                fen: Some(fen.into()),
                done,
                running,
                waiting,
                when: when.into(),
                ..Default::default()
            };
            q.batches = vec![
                one(
                    7,
                    "Zukertort Opening",
                    ("1. Nf3 f6 2. e3 d5", "rnbqkbnr/ppp1p1pp/5p2/3p4/8/4PN2/PPPP1PPP/RNBQKB1R w KQkq - 0 3"),
                    (15, 3, 20),
                    "12\u{a0}minutes ago",
                ),
                one(
                    8,
                    "King's Knight Opening",
                    ("1. Nf3 e5", "rnbqkbnr/pppp1ppp/8/4p3/8/5N2/PPPPPPPP/RNBQKB1R w KQkq - 0 2"),
                    (2, 1, 9),
                    "1\u{a0}hour ago",
                ),
            ];
        }
        Some(q)
    }

    fn batch_waiting(&self, _user: &str, _batch: u64) -> Vec<u64> {
        vec![70, 71, 72]
    }

    fn live_request(&self, _key: &str) -> Option<LiveRequest> {
        None
    }

    fn contributor(&self, user: &str, every_worker: bool) -> Option<ContributorView> {
        let mut c = self.people.contributors.iter().find(|c| c.user == user)?.clone();
        if every_worker && let Some(all) = self.people.every_worker.get(user) {
            c.workers = all.clone();
            c.workers_more = 0;
        }
        Some(c)
    }

    fn account_named_any_case(&self, user: &str) -> Option<String> {
        let names: Vec<&String> = self.people.contributors.iter().map(|c| &c.user).filter(|u| u.eq_ignore_ascii_case(user)).collect();
        (names.len() == 1).then(|| names[0].clone())
    }

    fn accounts_like(&self, q: &str) -> Vec<String> {
        let want = crate::format::loose_name(q);
        if want.is_empty() {
            return Vec::new();
        }
        self.people.contributors.iter().map(|c| c.user.clone()).filter(|u| crate::format::loose_name(u) == want).collect()
    }

    fn clubs(&self) -> Vec<ClubView> {
        self.people.clubs.clone()
    }

    /// The sample account's settings, under the asked name.
    fn account_settings(&self, user: &str) -> AccountSettings {
        AccountSettings { user: user.to_string(), ..self.account.settings.clone() }
    }

    fn suggestions(&self) -> SuggestionsView {
        self.account.suggestions.clone()
    }

    /// Sample signed-in parts: staff may choose a rung; the sample account
    /// `belzedar` has a waiting request and a pending name on the start
    /// position.
    fn viewer(&self, key: &str, user: &str, is_staff: bool) -> ViewerExplorer {
        let mine = user == "belzedar" && key == self.root;
        ViewerExplorer {
            may_choose: is_staff,
            due: 512_000_000,
            improve: 512_000_000,
            completed_max: Some(128_000_000),
            own: mine.then_some(OwnRequest {
                task_id: 4242,
                can_move: true,
                place: Some(3),
                backers: 1,
                joined: false,
                pace: Some((12, 38)),
            }),
            suggestion: mine.then(|| ("Starting position".to_string(), "the usual name".to_string(), String::new())),
            description: None,
            unanalysed: None,
            following: false,
        }
    }

    fn follows(&self, _user: &str) -> Vec<Followed> {
        let start = &self.positions[&self.root];
        let one = |i: usize, full: &str, opening: &str| -> Option<Followed> {
            let m = start.moves.get(i)?;
            let p = self.positions.get(&m.key)?;
            Some(Followed {
                key: m.key.clone(),
                play: m.uci.clone(),
                full: full.into(),
                opening: opening.into(),
                fen: p.fen.clone(),
                value: Some(241),
                was: (Some(120), Status::Unknown),
                since: "3\u{a0}days ago".into(),
                ..Default::default()
            })
        };
        let mut rows: Vec<Followed> = one(0, "1. Nf3 f6 2. e3 d5 3. Bb5+ c6", "Zukertort Opening").into_iter().collect();
        let fens = [
            "rnbqkbnr/pp2p1pp/2p2p2/1B1p4/8/4PN2/PPPP1PPP/RNBQK2R w KQkq - 0 4",
            "rnbqkbnr/ppppp1pp/5p2/8/3N4/8/PPPPPPPP/RNBQKB1R b KQkq - 1 2",
            "rnbqkbnr/pppp1ppp/8/4p3/8/5N2/PPPPPPPP/RNBQKB1R w KQkq - 0 2",
        ];
        if let Some(r) = rows.first().cloned() {
            rows.push(Followed {
                status: Status::WhiteWin,
                value: Some(10_000),
                mate: Some(23),
                full: "1. Nf3 f6 2. Nd4".into(),
                ..r.clone()
            });
            rows.push(Followed { value: Some(-35), was: (Some(20), Status::Unknown), full: "1. Nf3 e5".into(), ..r });
        }
        for (r, f) in rows.iter_mut().zip(fens) {
            r.fen = f.into();
        }
        rows
    }

    fn takes_note(&self, key: &str) -> bool {
        self.positions.get(key).is_some_and(|p| !p.status.is_closed() && men(&p.fen) <= MAX_MEN)
    }

    fn noted(&self, _key: &str, account: &str) -> bool {
        account == "t:oldvisitor-0123456789"
    }

    fn next_note(&self, after: &str, _user: &str) -> Option<String> {
        self.positions.keys().find(|k| *k != after && self.takes_note(k)).cloned()
    }

    fn note_flags(&self) -> Vec<(String, String)> {
        let shown = self.positions.iter().filter(|(k, _)| crate::pages::notes::on() && self.takes_note(k));
        shown.take(1).map(|(k, p)| (k.clone(), ending(&p.fen))).collect()
    }

    fn shown_value(&self, key: &str) -> Option<(Option<i32>, Status)> {
        self.positions.get(key).map(|p| (p.score, p.status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_loads_and_walks() {
        let f = FixtureSite::load().unwrap();
        let root = f.root_key();
        assert_eq!(root, "b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879");
        let e = f.explorer(&root, &[]).unwrap();
        assert_eq!(e.rows.len(), 20);
        assert_eq!(e.legal.len(), 20);
        assert!(e.line_from_root && e.line.is_empty());
        let nf3 = &e.rows[0];
        assert_eq!((nf3.uci.as_str(), nf3.san.as_str()), ("g1f3", "Nf3"));
        let child = f.explorer(&nf3.key, &["g1f3".into()]).unwrap();
        assert_eq!(child.line.len(), 1);
        assert_eq!(child.line[0].num, "1.");
        assert!(child.parents.iter().any(|p| p.key == root));
        // A wrong route is dropped, not trusted.
        let lost = f.explorer(&nf3.key, &["e2e4".into()]).unwrap();
        assert!(lost.line.is_empty() && !lost.line_from_root);
        assert!(f.roots().openings.len() > 100);
        assert!(!f.queue().rows.is_empty());
        assert!(!f.leaderboard().all_time.is_empty());
    }
}
