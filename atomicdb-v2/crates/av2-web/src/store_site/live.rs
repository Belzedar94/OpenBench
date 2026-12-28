//! The pages that rendered empty in production after step 7, from their
//! real sources (`docs/web.md` section 2.14):
//!
//! - `workers/` (v1 `active_workers.present`): the pings, leases and lease
//!   heartbeats of the queue copy, the speeds of the projection;
//! - the home page's "Now analyzing" and "Up next" (v1 `views.home`): the
//!   same leases, and v1's stored priority (`v1prio.col`, the order the
//!   exact port leases AUTO/FILL rows by);
//! - the home's counters, progress, proof health, attribution and running
//!   campaign cards (v1 `metrics.tree_totals`, `_proof_health`,
//!   `attribution_windows`, `_campaign_context`): the projection's hourly
//!   `ProgressSnapshot` and closure events, and a census of the graph;
//! - `roots/` (v1 `roots.page_context`, `root_chart.measure`): the
//!   projection's watch list, records, snapshots, names and votes, the
//!   graph's current values, as `api/roots` builds its rows;
//! - a proposed campaign's reach (v1 `proposed_campaigns`: a capped walk of
//!   its subtree, measured by a timer) and its root's proof numbers.
//!
//! # What is measured off the request
//!
//! v1 keeps the expensive aggregates in a shared cache that a timer or the
//! selector's cycle refreshes (`metrics.shared_snapshot`).  [`Snap`] is that
//! cache: a value fresh for a while, an outdated one served while one
//! background thread rebuilds it, and a first value measured inline when v1
//! measures it inline (`required=True`).  The graph census reads the store in
//! short slices (each `Reader::read` is a seqlock that re-runs when a batch
//! lands), so it never holds the writer up and never starves.

use super::{StoreSite, is_private, label, now_ms};
use crate::read::*;
use av2_model::{GraphRead, Key, PosId};
use av2_queue::{Source, TState, Task};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// v1 `metrics.LIVE_SECONDS`.
const LIVE_MS: i64 = 180_000;
/// v1 `active_workers.QUIET_HOURS`.
const QUIET_MS: i64 = 24 * 3_600_000;
/// v1 `views.LEGACY_DISPLAY_MINUTES`: a tokenless lease (a build too old to
/// heartbeat its task) is shown this long.
const LEGACY_DISPLAY_MS: i64 = 60 * 60_000;
/// v1 `views.LEASE_MINUTES`.
const LEASE_MS: i64 = av2_queue::consts::LEASE_MINUTES;
/// v1 `views.MAX_REPORTED_THREADS`.
const MAX_THREADS: u32 = av2_queue::consts::MAX_REPORTED_THREADS;
/// v1 home: five leases shown, the top twelve priorities read, five shown.
const ANALYZING_SHOWN: usize = 5;
const UP_NEXT_READ: usize = 12;
const UP_NEXT_SHOWN: usize = 5;
/// v1 `Position.objects.filter(priority__gt=-1e8)`.
const PRIORITY_FLOOR: f64 = -1e8;
/// How many stored priorities the first scan keeps (doubled while the open
/// ones among them run out).
const PRIORITY_CANDIDATES: usize = 8192;
/// v1 `views.HOME_ACTIVE_CAMPAIGNS`.
const HOME_ACTIVE_CAMPAIGNS: usize = 2;
/// v1 `metrics.SEED_MAX_AGE_SECONDS`: the hourly capture's counters are used
/// while this recent.
const SEED_MAX_AGE_MS: i64 = 135 * 60_000;
/// v1 `metrics.PUBLIC_FRESH_SECONDS`.
const PUBLIC_FRESH: Duration = Duration::from_secs(90);
/// The census reads every position of the graph, tens of GB from the disk.
/// With [`PUBLIC_FRESH`] each visit of the home page started another pass,
/// and the pages and requests of everybody waited for the disk
/// (seaside_cliff, 27-Dec-2026).
const CENSUS_FRESH: Duration = Duration::from_secs(24 * 3600);
/// v1 `ingest.DN_REPAIR_FLOOR`.
const DN_REPAIR_FLOOR: u64 = av2_queue::consts::DN_REPAIR_FLOOR;
/// v1 `proposed_campaigns.MAX_NODES`, `EDGE_BATCH`, `COUNT_BATCH`.
const REACH_MAX_NODES: usize = 300_000;
const REACH_EDGE_BATCH: usize = 2000;
const REACH_COUNT_BATCH: usize = 5000;
/// v1 measures the proposed lines once a day (`measure_proposed_campaigns`).
const REACH_FRESH: Duration = Duration::from_secs(24 * 3600);
/// v1 `roots.PAGE_CACHE_SECONDS`.
const ROOTS_FRESH: Duration = Duration::from_secs(30);
/// The oldest copy of the roots page a visitor may get.  Few people open the
/// page, so without a limit the first one after a quiet hour saw the values
/// of the visit before (Eclipsia, 25-Dec: a best of 14.10 beside 16.16).
const ROOTS_OLDEST: Duration = crate::server::ROOTS_STALE_MAX;
/// v1 `roots.MAIN_LINE_MAX_PLIES`, `PLAY_LINK_MAX_PLIES`, `HISTORY_DAYS`.
const MAIN_LINE_MAX_PLIES: u32 = 120;
const PLAY_LINK_MAX_PLIES: usize = av2_view::lineage::PLAY_ROUTE_MAX_PLIES;
const _: () = assert!(PLAY_LINK_MAX_PLIES == crate::pages::roots::PLAY_LINK_MAX_PLIES);
const HISTORY_DAYS: u32 = 30;
/// v1 `roots._UNNAMED`.
const UNNAMED: &str = "Unnamed position";
/// Positions per `Reader::read` of the census.
const CENSUS_SLICE: u64 = 1 << 16;

// ------------------------------------------------------------------ Snap

/// A measured value and when it was measured.
type Slot<T> = Arc<Mutex<Option<(Instant, Arc<T>)>>>;

/// A value v1 keeps in its shared cache (`metrics.shared_snapshot`).
pub(super) struct Snap<T> {
    slot: Slot<T>,
    running: Arc<AtomicBool>,
}

impl<T> Default for Snap<T> {
    fn default() -> Self {
        Snap { slot: Arc::new(Mutex::new(None)), running: Arc::new(AtomicBool::new(false)) }
    }
}

impl<T: Send + Sync + 'static> Snap<T> {
    /// The value: fresh for `fresh`; an outdated one is served while one
    /// background thread rebuilds it; without one, `required` measures it
    /// inline and otherwise the caller gets `None` until the thread is done.
    /// `background = false` (tests) measures every miss inline.
    fn get(&self, fresh: Duration, required: bool, background: bool, build: impl FnOnce() -> T + Send + 'static) -> Option<Arc<T>> {
        self.get_within(fresh, Duration::MAX, required, background, build)
    }

    /// [`Snap::get`], but a value older than `oldest` is not served: it counts
    /// as missing.
    fn get_within(
        &self,
        fresh: Duration,
        oldest: Duration,
        required: bool,
        background: bool,
        build: impl FnOnce() -> T + Send + 'static,
    ) -> Option<Arc<T>> {
        let current = self.slot.lock().ok().and_then(|s| s.clone()).filter(|(at, _)| at.elapsed() < oldest);
        match current {
            Some((at, v)) if at.elapsed() < fresh => Some(v),
            Some((_, v)) if background => {
                self.spawn(build);
                Some(v)
            }
            None if background && !required => {
                self.spawn(build);
                None
            }
            _ => {
                let v = Arc::new(build());
                if let Ok(mut s) = self.slot.lock() {
                    *s = Some((Instant::now(), v.clone()));
                }
                Some(v)
            }
        }
    }

    fn spawn(&self, build: impl FnOnce() -> T + Send + 'static) {
        if self.running.swap(true, Ordering::AcqRel) {
            return;
        }
        let (slot, running) = (self.slot.clone(), self.running.clone());
        let spawned = std::thread::Builder::new().name("av2-web-snap".into()).spawn(move || {
            let v = Arc::new(build());
            if let Ok(mut s) = slot.lock() {
                *s = Some((Instant::now(), v));
            }
            running.store(false, Ordering::Release);
        });
        if spawned.is_err() {
            self.running.store(false, Ordering::Release);
        }
    }
}

/// The census of the graph: v1's `Position` aggregates (`tree_totals` and
/// the grouped count of `campaign_progress`), in one pass.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Census {
    pub total: u64,
    pub closed: u64,
    pub nodes: u64,
    /// Campaign label -> `(positions, explored, solved)`.
    pub campaigns: HashMap<u32, (u64, u64, u64)>,
    pub at_ms: i64,
}

/// One pass over every position, in slices.
pub fn measure_census(reader: &av2_store::Reader) -> Census {
    let n = reader.read(|v| v.len());
    let mut c = Census { at_ms: now_ms(), ..Default::default() };
    let mut start = 0;
    while start < n {
        let end = (start + CENSUS_SLICE).min(n);
        let part = reader.read(|v| {
            let mut p = Census::default();
            for i in start..end.min(v.len()) {
                let id = PosId(i);
                let core = v.core(id);
                let ext = v.ext(id).unwrap_or_default();
                let closed = core.status() != av2_model::Status::Unknown;
                p.total += 1;
                p.closed += u64::from(closed);
                p.nodes = p.nodes.saturating_add(ext.nodes_invested);
                if ext.campaign != 0 {
                    let e = p.campaigns.entry(ext.campaign).or_default();
                    e.0 += 1;
                    e.1 += u64::from(ext.nodes_invested > 0);
                    e.2 += u64::from(closed);
                }
            }
            p
        });
        c.total += part.total;
        c.closed += part.closed;
        c.nodes = c.nodes.saturating_add(part.nodes);
        for (k, (t, e, r)) in part.campaigns {
            let x = c.campaigns.entry(k).or_default();
            x.0 += t;
            x.1 += e;
            x.2 += r;
        }
        start = end;
    }
    c
}

/// The highest stored priorities, best first, ties by id (D3).
#[derive(Clone, Debug, Default)]
pub struct PriorityTop {
    pub ranked: Vec<(f64, u64)>,
    /// How many were asked for: fewer came back when the store has fewer.
    pub k: usize,
}

/// The best `k` of `prio` over the positions `0..n` above v1's floor.
pub fn top_priorities(prio: &dyn av2_queue::StoredPriority, n: u64, k: usize) -> PriorityTop {
    struct Item(f64, std::cmp::Reverse<u64>);
    impl PartialEq for Item {
        fn eq(&self, o: &Self) -> bool {
            self.cmp(o).is_eq()
        }
    }
    impl Eq for Item {}
    impl PartialOrd for Item {
        fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(o))
        }
    }
    impl Ord for Item {
        fn cmp(&self, o: &Self) -> std::cmp::Ordering {
            self.0.total_cmp(&o.0).then(self.1.cmp(&o.1))
        }
    }
    let mut heap: BinaryHeap<std::cmp::Reverse<Item>> = BinaryHeap::with_capacity(k + 1);
    for id in 0..n {
        let p = prio.get(id);
        if p.is_nan() || p <= PRIORITY_FLOOR {
            continue;
        }
        let item = Item(p, std::cmp::Reverse(id));
        if heap.len() < k {
            heap.push(std::cmp::Reverse(item));
        } else if heap.peek().is_some_and(|w| item > w.0) {
            heap.pop();
            heap.push(std::cmp::Reverse(item));
        }
    }
    let mut ranked: Vec<(f64, u64)> = heap.into_iter().map(|r| (r.0.0, r.0.1.0)).collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    PriorityTop { ranked, k }
}

/// What a proposed line reaches (v1 `proposed_campaigns.measure_campaign`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReachRow {
    pub total: u64,
    pub explored: u64,
    pub resolved: u64,
    pub capped: bool,
    pub at_ms: i64,
}

/// v1 `proposed_campaigns.walk_subtree` + `count_positions`: a BFS from
/// `root` over the edges, a batch of parents per read, that does not go
/// below a solved position and stops at `cap` positions (the totals are then
/// lower bounds); transpositions count once.
pub fn measure_reach(reader: &av2_store::Reader, root: PosId, cap: usize) -> ReachRow {
    let mut seen: HashSet<u64> = HashSet::from([root.0]);
    let mut order: Vec<u64> = vec![root.0];
    let open = reader.read(|v| root.0 < v.len() && v.core(root).status() == av2_model::Status::Unknown);
    let mut frontier: Vec<u64> = if open { vec![root.0] } else { vec![] };
    let mut capped = false;
    while !frontier.is_empty() && !capped {
        let mut next = Vec::new();
        for batch in frontier.chunks(REACH_EDGE_BATCH) {
            let found: Vec<(u64, bool)> = reader.read(|v| {
                let mut out = Vec::new();
                let mut edges = Vec::new();
                for &p in batch {
                    edges.clear();
                    v.children(PosId(p), &mut edges);
                    out.extend(edges.iter().map(|e| (e.child.0, v.core(e.child).status() == av2_model::Status::Unknown)));
                }
                out
            });
            for (child, child_open) in found {
                if seen.contains(&child) {
                    continue;
                }
                if seen.len() >= cap {
                    capped = true;
                    break;
                }
                seen.insert(child);
                order.push(child);
                if child_open {
                    next.push(child);
                }
            }
            if capped {
                break;
            }
        }
        frontier = next;
    }
    let mut row = ReachRow { capped, at_ms: now_ms(), ..Default::default() };
    for batch in order.chunks(REACH_COUNT_BATCH) {
        let (t, e, r) = reader.read(|v| {
            let (mut t, mut e, mut r) = (0u64, 0u64, 0u64);
            for &id in batch {
                if id >= v.len() {
                    continue;
                }
                t += 1;
                e += u64::from(v.ext(PosId(id)).is_some_and(|x| x.nodes_invested > 0));
                r += u64::from(v.core(PosId(id)).status() != av2_model::Status::Unknown);
            }
            (t, e, r)
        });
        row.total += t;
        row.explored += e;
        row.resolved += r;
    }
    row
}

/// Every snapshot the live pages keep, and where the stored priority is.
#[derive(Default)]
pub(super) struct Live {
    census: Snap<Census>,
    /// v1 `metrics.activity_totals` (`PUBLIC_ACTIVITY_KEY`): a day of
    /// closure events and of completed searches, counted once a cycle.
    activity: Snap<av2_projection::query::Activity>,
    /// v1 `metrics.attribution_windows` (`ATTRIBUTION_KEY`): a week of
    /// closure events grouped by source.
    attribution: Snap<Option<av2_projection::query::Attribution>>,
    priority_top: Snap<PriorityTop>,
    reach: Snap<HashMap<u64, ReachRow>>,
    roots: Snap<RootsView>,
}

/// One catalogue entry in catalogue order (`roots._catalogue_rows`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CatalogueEntry {
    pub key: String,
    pub name: String,
    pub line: Vec<String>,
    pub line_san: String,
}

/// The catalogue's entries (`atomic_openings_v1.json`) in order.
pub fn catalogue_entries(text: &str) -> Result<Vec<CatalogueEntry>, String> {
    let doc: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("catalogue: {e}"))?;
    let entries = doc.get("entries").and_then(|e| e.as_array()).ok_or("catalogue: no entries")?;
    Ok(entries
        .iter()
        .filter_map(|e| {
            Some(CatalogueEntry {
                key: e.get("position_key")?.as_str()?.to_string(),
                name: e.get("name")?.as_str()?.to_string(),
                line: e
                    .get("reference_line_uci")
                    .and_then(|l| l.as_array())
                    .map(|l| l.iter().filter_map(|m| m.as_str()).map(str::to_string).collect())
                    .unwrap_or_default(),
                line_san: e.get("reference_line_san").and_then(|s| s.as_str()).unwrap_or("").to_string(),
            })
        })
        .collect())
}

// ------------------------------------------------------------------ helpers

fn status_of(s: &str) -> Status {
    match s {
        "WHITE_WIN" => Status::WhiteWin,
        "BLACK_WIN" => Status::BlackWin,
        "DRAW" => Status::Draw,
        _ => Status::Unknown,
    }
}

/// Python `isoformat()` of a UTC time in Unix ms, to the second.
fn iso_ms(ms: i64) -> String {
    let (y, m, d, hh, mm, ss) = crate::time::civil(ms.div_euclid(1000));
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}+00:00")
}

/// Python `round(x, 1)` for the percentages v1 prints.
fn round1(x: f64) -> f64 {
    (x * 10.0).round_ties_even() / 10.0
}

/// v1 `views._human_seconds`: `4200 -> '1.2h'`.
pub fn human_seconds(value: i64) -> String {
    let v = value.max(0);
    if v >= 86_400 {
        format!("{:.1}d", v as f64 / 86_400.0)
    } else if v >= 3_600 {
        format!("{:.1}h", v as f64 / 3_600.0)
    } else if v >= 60 {
        format!("{:.1}m", v as f64 / 60.0)
    } else {
        format!("{v}s")
    }
}

/// The lease is current (v1's three-way filter of `views.home` and
/// `active_workers.current_tasks`): a tokenless lease leased in the last
/// hour, or a token lease heartbeated (else leased) within `LEASE_MINUTES`.
fn current_lease(t: &Task, now: i64) -> bool {
    if t.state != TState::Leased {
        return false;
    }
    let leased = t.leased_at.unwrap_or(i64::MIN);
    if t.token.is_empty() {
        leased >= now - LEGACY_DISPLAY_MS
    } else {
        match t.heartbeat_at {
            Some(h) => h >= now - LEASE_MS,
            None => leased >= now - LEASE_MS,
        }
    }
}

/// v1 `active_workers._requester`.
fn requester(t: &Task) -> (String, String, u32, String) {
    if t.source != Source::User {
        let reason = match t.arm.as_str() {
            av2_queue::consts::ARM_REPAIR => "repair",
            av2_queue::consts::ARM_SWEEP16 => "sweep",
            _ => "",
        };
        return ("server".into(), String::new(), 0, reason.into());
    }
    if t.requested_by.is_empty() {
        return ("anonymous".into(), String::new(), 0, String::new());
    }
    ("account".into(), t.requested_by.clone(), t.also.len() as u32, String::new())
}

fn key_of(v: &dyn GraphRead, pos: u64) -> String {
    if pos >= v.len() {
        return String::new();
    }
    v.fen(PosId(pos)).map(|f| Key::of_canonical_fen(&f).to_hex()).unwrap_or_default()
}

/// One ping of the queue copy.
struct PingRow {
    machine: String,
    user: String,
    p: av2_queue::Ping,
}

impl StoreSite {
    /// Read open-ended snapshots inline (tests): every miss is measured at once.
    #[cfg(test)]
    pub(super) fn inline_snapshots(mut self) -> StoreSite {
        self.background = false;
        self
    }

    /// The census; `required` measures it inline the first time.
    fn census(&self, required: bool) -> Option<Arc<Census>> {
        let r = self.reader.clone();
        self.live.census.get(CENSUS_FRESH, required, self.background, move || measure_census(&r))
    }

    /// v1 `metrics.activity_totals` minus `requested` (the queue copy's):
    /// shared, measured inline the first time.
    pub(super) fn activity(&self) -> av2_projection::query::Activity {
        let Some(m) = self.meta.clone() else { return Default::default() };
        self.live
            .activity
            .get(PUBLIC_FRESH, true, self.background, move || m.activity(now_ms()).unwrap_or_default())
            .map(|a| (*a).clone())
            .unwrap_or_default()
    }

    /// v1 `metrics.tree_totals`: `(total, closed, nodes, measured at ms)`
    /// from the hourly capture while it is recent, else the census.
    pub(super) fn tree_totals(&self) -> Option<(u64, u64, u64, i64)> {
        let now = now_ms();
        if let Some(row) = self.meta.as_ref().and_then(|m| m.progress_latest().ok().flatten()) {
            let n = |k: &str| row.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
            if let Some(bucket) = row.get("bucket_start").and_then(|v| v.as_i64())
                && now - bucket < SEED_MAX_AGE_MS
            {
                return Some((n("positions_total"), n("positions_closed"), n("engine_nodes_total"), bucket));
            }
        }
        self.census(true).map(|c| (c.total, c.closed, c.nodes, c.at_ms))
    }

    /// v1 `views._proof_health` (frontier and visitor-close numbers of the
    /// latest hourly capture) and `metrics.attribution_windows`.
    pub(super) fn proof_health(&self) -> (Option<ProofHealth>, Option<Attribution>) {
        let Some(m) = &self.meta else { return (None, None) };
        // Shared and not required: until it is first measured the block is
        // hidden rather than showing zeros (v1).
        let windows = {
            let m = m.clone();
            self.live.attribution.get(PUBLIC_FRESH, false, self.background, move || m.attribution(now_ms()).ok())
        };
        let attribution = windows.and_then(|w| (*w).clone()).filter(|a| a.week.stamped > 0).map(|a| {
            let rows = |w: &av2_projection::query::AttributionWindow| -> Vec<Share> {
                w.sources
                    .iter()
                    .map(|&(source, count)| Share {
                        source: source.to_string(),
                        count,
                        pct: if w.stamped > 0 { round1(100.0 * count as f64 / w.stamped as f64) } else { 0.0 },
                    })
                    .collect()
            };
            Attribution {
                stamped_24h: a.day.stamped,
                total_24h: a.day.total,
                rows_24h: rows(&a.day),
                stamped_7d: a.week.stamped,
                total_7d: a.week.total,
                rows_7d: rows(&a.week),
            }
        });
        let health = m.progress_latest().ok().flatten().map(|row| {
            let n = |k: &str| row.get(k).and_then(|v| v.as_u64());
            let and_nodes = n("frontier_and_nodes").unwrap_or(0);
            let thin = n("frontier_dn_thin").unwrap_or(0);
            let samples = n("human_close_samples").unwrap_or(0);
            let close = row.get("human_close_median_seconds").and_then(|v| v.as_f64()).unwrap_or(0.0) as i64;
            ProofHealth {
                dn_median: n("frontier_dn_median"),
                and_nodes,
                thin,
                thin_pct: if and_nodes > 0 { round1(100.0 * thin as f64 / and_nodes as f64) } else { 0.0 },
                dn_floor: DN_REPAIR_FLOOR,
                saturated: n("frontier_saturated").unwrap_or(0),
                human_close: (samples > 0).then(|| human_seconds(close)),
                human_close_samples: samples,
                at: row.get("bucket_start").and_then(|v| v.as_i64()).map(|b| crate::time::ymd_hm(b / 1000)).unwrap_or_default(),
            }
        });
        (health, attribution)
    }

    /// v1 `_campaign_context` cards: the ACTIVE campaigns, most voted first
    /// (two shown), with the census's counts of their tagged positions: zeros,
    /// which the card leaves out, until the first census is done.
    pub(super) fn campaign_cards(&self) -> Vec<CampaignCard> {
        let Some(m) = &self.meta else { return vec![] };
        let mut active = m.campaigns("ACTIVE").unwrap_or_default();
        active.sort_by(|a, b| b.votes.cmp(&a.votes).then(a.id.cmp(&b.id)));
        active.truncate(HOME_ACTIVE_CAMPAIGNS);
        if active.is_empty() {
            return vec![];
        }
        let census = self.census(false);
        active
            .into_iter()
            .map(|c| {
                let (total, explored, resolved) =
                    census.as_ref().and_then(|s| s.campaigns.get(&(c.id as u32)).copied()).unwrap_or_default();
                let (line_shown, proposed_by) = identity(&c);
                CampaignCard {
                    id: c.id,
                    root_key: c.root_key,
                    title: c.name,
                    line_shown,
                    votes: c.votes,
                    explored,
                    total,
                    resolved,
                    solved_pct: if total > 0 { round1(100.0 * resolved as f64 / total as f64) } else { 0.0 },
                    proposed_by,
                }
            })
            .collect()
    }

    /// v1 `views.campaigns` rows: the open campaigns (proposed or paused),
    /// most voted first then the newest, with the stored reach of each line
    /// and the proof numbers of its root.
    pub(super) fn campaign_rows(&self) -> Vec<CampaignRow> {
        let Some(m) = &self.meta else { return self.rest(|f| f.campaigns()) };
        // v1 `WAITING_CAMPAIGN_STATES`, `order_by('-votes', '-created')`.
        let mut waiting: Vec<av2_projection::query::Campaign> =
            ["PROPOSED", "PAUSED"].iter().filter_map(|s| m.campaigns(s).ok()).flatten().collect();
        waiting.sort_by(|a, b| b.votes.cmp(&a.votes).then(b.created.cmp(&a.created)).then(b.id.cmp(&a.id)));
        let reach = self.reach();
        let roots: Vec<Option<PosId>> = self.reader.read(|v| waiting.iter().map(|c| StoreSite::lookup(v, &c.root_key)).collect());
        let numbers: Vec<Option<(u64, u64)>> = match self.proofs.as_ref().and_then(|p| p.read().ok()) {
            Some(p) => roots.iter().map(|id| id.and_then(|id| p.numbers_for(&[id]).into_iter().next().flatten())).collect(),
            None => vec![None; roots.len()],
        };
        let now = now_ms();
        waiting
            .into_iter()
            .zip(numbers)
            .map(|(c, pn)| {
                let (line_shown, proposed_by) = identity(&c);
                CampaignRow {
                    reach: reach.as_ref().and_then(|r| r.get(&c.id)).map(|r| Reach {
                        capped: r.capped,
                        total: r.total,
                        explored: r.explored,
                        resolved: r.resolved,
                        solved_pct: if r.total > 0 { round1(100.0 * r.resolved as f64 / r.total as f64) } else { 0.0 },
                        measured_ago: Some(crate::time::timesince_depth(r.at_ms / 1000, now / 1000, 2)),
                    }),
                    proof: pn.map(|(pn, dn)| CampaignProof { proven: pn == 0, refuted: dn == 0, pn: Some(pn), dn: Some(dn) }),
                    id: c.id,
                    root_key: c.root_key,
                    title: c.name,
                    line_shown,
                    proposed_by,
                    votes: c.votes,
                }
            })
            .collect()
    }

    /// The stored reach of every waiting campaign (v1 `proposed_campaigns.
    /// stored`): measured off the request once a day, `None` until the first
    /// measure lands (the rows then show no reach, as in v1).
    fn reach(&self) -> Option<Arc<HashMap<u64, ReachRow>>> {
        let meta = self.meta.clone()?;
        let reader = self.reader.clone();
        self.live.reach.get(REACH_FRESH, false, self.background, move || {
            let mut waiting: Vec<av2_projection::query::Campaign> =
                ["PROPOSED", "PAUSED"].iter().filter_map(|s| meta.campaigns(s).ok()).flatten().collect();
            waiting.sort_by_key(|c| c.id);
            let mut out = HashMap::new();
            for c in waiting {
                if let Some(root) = reader.read(|v| StoreSite::lookup(v, &c.root_key)) {
                    out.insert(c.id, measure_reach(&reader, root, REACH_MAX_NODES));
                }
            }
            out
        })
    }

    // -------------------------------------------------------------- workers

    /// v1 `active_workers.present`'s inputs (the grouping is the page's).
    pub(super) fn workers_view(&self) -> WorkersView {
        let now = now_ms();
        let mut out = WorkersView { now: now / 1000, ..Default::default() };
        let Some(queue) = &self.queue else { return out };
        // Copy what the page needs out of the queue copy, then let it go.
        let (live, quiet, leases) = {
            let Ok(q) = queue.read() else { return out };
            let mut live: Vec<PingRow> = q
                .state
                .pings()
                .filter(|(_, p)| p.last_seen >= now - LIVE_MS)
                .map(|((machine, user), p)| PingRow { machine: machine.clone(), user: user.clone(), p: p.clone() })
                .collect();
            live.sort_by_cached_key(|r| {
                (r.user.to_lowercase(), r.user.clone(), crate::pages::workers::natural(&r.machine), r.machine.clone())
            });
            let owners: HashSet<&str> = live.iter().map(|r| r.user.as_str()).collect();
            let quiet: Vec<QuietPing> = q
                .state
                .pings()
                .filter(|((_, user), p)| owners.contains(user.as_str()) && p.last_seen >= now - QUIET_MS && p.last_seen < now - LIVE_MS)
                .map(|((machine, user), p)| QuietPing { owner: user.clone(), machine: machine.clone(), seen: p.last_seen / 1000 })
                .collect();
            let machines: HashSet<&str> = live.iter().map(|r| r.machine.as_str()).collect();
            let mut leases: Vec<Task> =
                q.state.leased_tasks().filter(|t| machines.contains(t.machine.as_str()) && current_lease(t, now)).cloned().collect();
            leases.sort_by(|a, b| (&a.machine, a.leased_at, a.id).cmp(&(&b.machine, b.leased_at, b.id)));
            (live, quiet, leases)
        };
        // v1 `current_tasks`: the exact task of each ping first, then the
        // machine's tokenless lease for builds too old to publish one; a
        // task goes to one ping at most.
        let by_id: HashMap<u64, &Task> = leases.iter().map(|t| (t.id, t)).collect();
        let mut legacy: HashMap<&str, &Task> = HashMap::new();
        for t in leases.iter().filter(|t| t.token.is_empty()) {
            legacy.entry(t.machine.as_str()).or_insert(t);
        }
        let mut current: Vec<Option<&Task>> = vec![None; live.len()];
        let mut taken: HashSet<u64> = HashSet::new();
        for exact in [true, false] {
            for (i, r) in live.iter().enumerate() {
                if current[i].is_some() {
                    continue;
                }
                let t =
                    if exact { r.p.current_task.and_then(|id| by_id.get(&id).copied()) } else { legacy.get(r.machine.as_str()).copied() };
                if let Some(t) = t
                    && taken.insert(t.id)
                {
                    current[i] = Some(t);
                }
            }
        }
        let machines: Vec<String> = {
            let mut m: Vec<String> = live.iter().map(|r| r.machine.clone()).collect();
            m.sort();
            m.dedup();
            m
        };
        let speed = self.meta.as_ref().and_then(|m| m.speeds(&machines, now).ok()).unwrap_or_default();
        let discreet = self.discreet_set();
        out.workers = self.reader.read(|v| {
            live.iter()
                .zip(&current)
                .map(|(r, t)| {
                    let (nps, searches) = speed.get(&(r.user.clone(), r.machine.clone())).copied().unwrap_or((0.0, 0));
                    FleetWorker {
                        machine: r.machine.clone(),
                        owner: r.user.clone(),
                        threads: r.p.threads.min(MAX_THREADS),
                        hash_mb: r.p.hash_mb,
                        os: r.p.os.clone(),
                        build: r.p.worker_build,
                        task: t.map(|t| {
                            let since = t.leased_at.map(|at| crate::time::ago(at / 1000, now / 1000)).unwrap_or_default();
                            // The row is the machine, and the machine's name
                            // carries its owner's: neither line nor requester.
                            if is_private(t, &discreet) {
                                return FleetTask {
                                    budget: t.budget,
                                    source: t.source.v1().to_string(),
                                    since,
                                    requester: "account".into(),
                                    more: t.also.len() as u32,
                                    private: true,
                                    ..Default::default()
                                };
                            }
                            let key = key_of(v, t.pos);
                            let l = self.label_cached(v, &key, &t.route, "start position");
                            let (requester, requested_by, more, reason) = requester(t);
                            FleetTask {
                                key,
                                play: l.play,
                                san: l.san,
                                full: l.full,
                                budget: t.budget,
                                source: t.source.v1().to_string(),
                                since,
                                requester,
                                requested_by,
                                more,
                                reason,
                                private: false,
                            }
                        }),
                        nps: nps.round_ties_even() as u64,
                        searches,
                    }
                })
                .collect()
        });
        out.quiet = quiet;
        out
    }

    // -------------------------------------------------------------- home feeds

    /// v1 `views.home` "Now analyzing" and "Up next".
    pub(super) fn home_feeds(&self) -> (Vec<FeedRow>, Vec<FeedRow>) {
        let Some(queue) = &self.queue else { return (vec![], vec![]) };
        let now = now_ms();
        let cat = self.names.as_ref().map(|n| n());
        let names = cat.as_deref().map(|c| c as &dyn av2_view::openings::OpeningNames);
        let (leased, on) = {
            let Ok(q) = queue.read() else { return (vec![], vec![]) };
            let mut live: Vec<(&String, &av2_queue::Ping)> =
                q.state.pings().filter(|(_, p)| p.last_seen >= now - LIVE_MS).map(|((m, _), p)| (m, p)).collect();
            live.sort_by(|a, b| a.0.cmp(b.0));
            let mut candidates: Vec<&Task> = q.state.leased_tasks().filter(|t| current_lease(t, now)).collect();
            candidates.sort_by(|a, b| (&a.machine, a.leased_at, a.id).cmp(&(&b.machine, b.leased_at, b.id)));
            let by_id: HashMap<u64, &Task> = candidates.iter().map(|t| (t.id, *t)).collect();
            let mut legacy: HashMap<&str, &Task> = HashMap::new();
            for t in candidates.iter().copied().filter(|t| t.token.is_empty()) {
                legacy.entry(t.machine.as_str()).or_insert(t);
            }
            // The exact task of a fresh worker, else the tokenless lease of
            // its machine; then the other tokenless leases, one per machine.
            let mut leased: Vec<Task> = Vec::new();
            let (mut ids, mut machines) = (HashSet::new(), HashSet::new());
            for (machine, p) in &live {
                let t = p.current_task.and_then(|id| by_id.get(&id).copied()).or_else(|| legacy.get(machine.as_str()).copied());
                if let Some(t) = t {
                    leased.push(t.clone());
                    ids.insert(t.id);
                    machines.insert(t.machine.clone());
                }
            }
            for t in &candidates {
                if !t.token.is_empty() || ids.contains(&t.id) || machines.contains(&t.machine) {
                    continue;
                }
                leased.push((*t).clone());
                machines.insert(t.machine.clone());
            }
            leased.truncate(ANALYZING_SHOWN);
            // The machine with its account when the name does not carry it.
            let on: Vec<String> = leased.iter().map(|t| av2_queue::machine_label(&t.machine, q.state.lease_account(t))).collect();
            (leased, on)
        };
        let leased_pos: HashSet<u64> = leased.iter().map(|t| t.pos).collect();
        let top = self.up_next_ids(&leased_pos);
        let discreet = self.discreet_set();
        // The first PENDING row of each up-next position (by generation):
        // its source, the route its line is labelled by, and whether it is
        // a discreet account's request.
        let pending: Vec<Option<(String, String, bool)>> = match queue.read() {
            Ok(q) => top
                .iter()
                .map(|&pos| {
                    q.state
                        .live_tasks_of(pos)
                        .into_iter()
                        .filter(|t| t.state == TState::Pending)
                        .min_by_key(|t| (t.generation, t.id))
                        .map(|t| (t.source.v1().to_string(), t.route.clone(), is_private(t, &discreet)))
                })
                .collect(),
            Err(_) => vec![None; top.len()],
        };
        self.reader.read(|v| {
            let analyzing = leased
                .iter()
                .zip(&on)
                .map(|(t, on)| {
                    // A discreet account's request: the machine, no line.
                    if is_private(t, &discreet) {
                        return FeedRow {
                            source: Some(t.source.v1().to_string()),
                            budget: Some(t.budget),
                            machine: Some(on.clone()),
                            private: true,
                            ..Default::default()
                        };
                    }
                    let key = key_of(v, t.pos);
                    let l = label(v, &key, &t.route, "start position", names);
                    FeedRow {
                        key,
                        play: l.play,
                        san: l.san,
                        full: l.full,
                        source: Some(t.source.v1().to_string()),
                        opening: (!l.opening.is_empty()).then_some(l.opening),
                        budget: Some(t.budget),
                        machine: Some(on.clone()),
                        private: false,
                    }
                })
                .collect();
            let upnext = top
                .iter()
                .zip(&pending)
                .map(|(&pos, p)| {
                    if let Some((source, _, true)) = p {
                        return FeedRow { source: Some(source.clone()), private: true, ..Default::default() };
                    }
                    let key = key_of(v, pos);
                    let route = p.as_ref().map(|p| p.1.as_str()).unwrap_or("");
                    let l = label(v, &key, route, "start position", names);
                    FeedRow {
                        key,
                        play: l.play,
                        san: l.san,
                        full: l.full,
                        source: p.as_ref().map(|p| p.0.clone()),
                        opening: (!l.opening.is_empty()).then_some(l.opening),
                        budget: None,
                        machine: None,
                        private: false,
                    }
                })
                .collect();
            (analyzing, upnext)
        })
    }

    /// v1 home's up-next keys: the twelve open positions of highest stored
    /// priority above the floor (`Position.priority`, as the lease reads it:
    /// a tombstone at `DEAD`, a revived one at 0), the leased ones skipped,
    /// five kept.
    fn up_next_ids(&self, leased: &HashSet<u64>) -> Vec<u64> {
        let Some(prio) = self.priority.clone() else { return vec![] };
        let Some(queue) = &self.queue else { return vec![] };
        let mut k = PRIORITY_CANDIDATES;
        loop {
            let (r, p) = (self.reader.clone(), prio.clone());
            let top = if k == PRIORITY_CANDIDATES {
                // The stored values never change while the process runs: one
                // scan, kept (rescanned only when its open rows run out).
                self.live.priority_top.get(Duration::MAX, true, self.background, move || {
                    let n = r.read(|v| v.len());
                    top_priorities(&*p, n, k)
                })
            } else {
                let n = r.read(|v| v.len());
                Some(Arc::new(top_priorities(&*p, n, k)))
            };
            let Some(top) = top else { return vec![] };
            // A tombstone ranks at `DEAD` and a revived one at 0.0 (v1 wrote
            // those values): neither keeps its stored place.
            let unmarked: Vec<u64> = match queue.read() {
                Ok(q) => top.ranked.iter().map(|&(_, id)| id).filter(|&id| !q.state.is_dead(id) && !q.state.is_revived(id)).collect(),
                Err(_) => return vec![],
            };
            let open: Vec<u64> = self.reader.read(|v| {
                unmarked
                    .iter()
                    .copied()
                    .filter(|&id| id < v.len() && v.core(PosId(id)).status() == av2_model::Status::Unknown)
                    .take(UP_NEXT_READ)
                    .collect()
            });
            if open.len() < UP_NEXT_READ && top.ranked.len() == top.k {
                k *= 2;
                continue;
            }
            return open.into_iter().filter(|id| !leased.contains(id)).take(UP_NEXT_SHOWN).collect();
        }
    }

    // -------------------------------------------------------------- roots

    /// v1 `roots.page_context` + `root_chart.measure`, kept 30 s.
    pub(super) fn roots_view(&self) -> RootsView {
        if self.meta.is_none() {
            return self.rest(|f| f.roots());
        }
        let site = RootsInputs {
            reader: self.reader.clone(),
            meta: self.meta.clone(),
            names: self.names.as_ref().map(|n| n()),
            catalogue: self.catalogue.clone(),
            min_votes: self.min_votes,
        };
        self.live
            .roots
            .get_within(ROOTS_FRESH, ROOTS_OLDEST, true, self.background, move || site.build())
            .map(|r| (*r).clone())
            .unwrap_or_default()
    }
}

/// v1 `_campaign_identity`: the line shown only when it says something the
/// title does not, and the credit never blank.
fn identity(c: &av2_projection::query::Campaign) -> (String, String) {
    let line_shown = if c.line_san == c.name { String::new() } else { c.line_san.clone() };
    let by = if c.proposed_by.is_empty() { "anonymous".to_string() } else { c.proposed_by.clone() };
    (line_shown, by)
}

/// What the roots page reads, owned so a background thread can rebuild it.
struct RootsInputs {
    reader: av2_store::Reader,
    meta: Option<Arc<av2_projection::MetaReader>>,
    names: Option<Arc<av2_view::openings::Catalog>>,
    catalogue: Arc<Vec<CatalogueEntry>>,
    min_votes: u32,
}

/// `roots._records` of one watched key.
struct Record {
    source: String,
    present: bool,
    value: Option<i32>,
    status: Status,
    mate: Option<u32>,
    extreme: Option<av2_projection::query::Extreme>,
}

/// One of the Best and Worst cells.
#[derive(Debug, Default, PartialEq)]
struct Cell {
    value: Option<i32>,
    status: Option<Status>,
    at: Option<String>,
    mate: Option<u32>,
}

/// What the Best and Worst columns show.  An open position: the highest and
/// lowest value it has had.  A solved one: only its mates, best for White
/// first, so the shortest is the best of a White win and the longest the
/// best of a Black win; without a known length, the verdict and when it
/// came.  The values from before the proof stay in the record.
fn best_and_worst(x: &av2_projection::query::Extreme) -> (Cell, Cell) {
    let cell = |value: i64, status: &str, at: i64, mate: Option<i64>| Cell {
        value: Some(value as i32),
        status: Some(status_of(status)),
        at: (at != 0).then(|| iso_ms(at)),
        mate: mate.and_then(|m| u32::try_from(m).ok()),
    };
    let last = |at: i64, mate: Option<i64>| cell(x.last_value, &x.last_status, at, mate);
    match status_of(&x.last_status) {
        Status::Unknown => (cell(x.best_value, &x.best_status, x.best_at, None), cell(x.worst_value, &x.worst_status, x.worst_at, None)),
        _ if x.short_mate.is_none() || x.long_mate.is_none() => (last(x.changed_at, None), last(x.changed_at, None)),
        Status::BlackWin => (last(x.long_at, x.long_mate), last(x.short_at, x.short_mate)),
        _ => (last(x.short_at, x.short_mate), last(x.long_at, x.long_mate)),
    }
}

impl RootsInputs {
    fn build(&self) -> RootsView {
        let Some(m) = &self.meta else { return RootsView::default() };
        let now = now_ms();
        let watched = m.watched_keys().unwrap_or_default();
        let extremes = m.root_extremes().unwrap_or_default();
        let today = now / 86_400_000;
        let days = m.root_days(today - i64::from(crate::pages::roots::GRAPH_DAYS)).unwrap_or_default();
        let mut records: HashMap<String, Record> = self.reader.read(|v| {
            watched
                .iter()
                .map(|(key, source, _)| {
                    let (present, value, status, mate) = match StoreSite::lookup(v, key) {
                        Some(id) => {
                            let c = v.core(id);
                            (
                                true,
                                av2_view::roots::value_of(c.status(), c.backed().map(i32::from), c.eval().map(i32::from)),
                                c.status().into(),
                                av2_view::roots::mate_of(c.status(), c.mate()).map(u32::from),
                            )
                        }
                        None => (false, None, Status::Unknown, None),
                    };
                    (key.clone(), Record { source: source.clone(), present, value, status, mate, extreme: None })
                })
                .collect()
        });
        for (k, r) in records.iter_mut() {
            r.extreme = extremes.get(k).cloned();
        }
        let row = |key: &str, label: String, kind: &str, line: &[String], line_san: &str| -> RootRow {
            let r = records.get(key);
            let x = r.and_then(|r| r.extreme.as_ref());
            let (best, worst) = x.map(best_and_worst).unwrap_or_default();
            RootRow {
                key: key.to_string(),
                label,
                kind: kind.to_string(),
                line_san: line_san.to_string(),
                present: r.is_some_and(|r| r.present),
                value: r.and_then(|r| r.value),
                status: Some(r.map(|r| r.status).unwrap_or_default()),
                best_value: best.value,
                best_status: best.status,
                best_at: best.at,
                worst_value: worst.value,
                worst_status: worst.status,
                worst_at: worst.at,
                mate: r.and_then(|r| r.mate),
                best_mate: best.mate,
                worst_mate: worst.mate,
                changes: x.map(|x| x.changes.max(0) as u64),
                days: days
                    .get(key)
                    .map(|d| d.iter().map(|&(day, value, _)| ((today - day).max(0) as u32, value as i32)).collect())
                    .unwrap_or_default(),
                route: line.to_vec(),
                ..Default::default()
            }
        };
        // The first table: start, the first moves best first, each with its
        // replies Black's best first.
        let first = av2_view::roots::first_table();
        let value = |k: &str| records.get(k).and_then(|r| r.value);
        let positions: Vec<RootRow> = av2_view::roots::order_first_table(&first, &value)
            .into_iter()
            .map(|w| row(&w.key, w.label.clone(), w.kind, &w.line, &w.line_san))
            .collect();
        let since = first.iter().filter_map(|w| records.get(&w.key)?.extreme.as_ref().map(|x| x.since)).filter(|&s| s != 0).min();
        // The openings: the catalogue's, then the positions only the
        // community names, each linking through its declared line.
        let empty = av2_view::openings::Catalog::default();
        let names: &av2_view::openings::Catalog = self.names.as_deref().unwrap_or(&empty);
        let declared: HashMap<String, Vec<String>> = m
            .routes()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| !r.line.is_empty())
            .map(|r| (r.key, r.line.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect()))
            .collect();
        let route_san = |line: &[String]| -> String {
            // `opening_routes.san_text`: the numbered SAN from the start, or ''.
            let mut fen = av2_chess::start_fen();
            let mut sans = Vec::new();
            for mv in line {
                sans.push(av2_view::san::san(&fen, mv, None));
                match av2_chess::apply_move(&fen, mv) {
                    Ok(next) => fen = next,
                    Err(_) => return String::new(),
                }
            }
            av2_view::roots::numbered(&sans.iter().map(String::as_str).collect::<Vec<_>>())
        };
        let mut openings: Vec<RootRow> = Vec::new();
        let mut catalogued: HashSet<&str> = HashSet::new();
        let opening_row = |key: &str,
                           label: String,
                           line: &[String],
                           line_san: &str,
                           entry: Option<&av2_view::openings::CommunityName>,
                           route: Option<&Vec<String>>| {
            let mut r = row(key, label, "opening", line, line_san);
            r.community = entry.is_some();
            r.named_by = entry.map(av2_view::openings::credit);
            if let Some(route) = route {
                r.route = route.clone();
                r.route_san = Some(route_san(route));
            }
            r
        };
        for w in self.catalogue.iter() {
            catalogued.insert(&w.key);
            if names.hidden.contains(&w.key) {
                continue;
            }
            let entry = av2_view::openings::in_force(names, &w.key);
            let label = entry.map(|c| c.name.clone()).unwrap_or_else(|| w.name.clone());
            openings.push(opening_row(&w.key, label, &w.line, &w.line_san, entry, declared.get(&w.key)));
        }
        let mut community: Vec<&String> =
            records.keys().filter(|k| !catalogued.contains(k.as_str()) && !names.hidden.contains(*k)).collect();
        community.sort();
        for key in community {
            let entry = av2_view::openings::in_force(names, key);
            if entry.is_none() && records[key].source != "COMMUNITY" {
                continue;
            }
            let label = entry.map(|c| c.name.clone()).unwrap_or_else(|| UNNAMED.to_string());
            let route = if entry.is_some() { declared.get(key) } else { None };
            openings.push(opening_row(key, label, &[], "", entry, route));
        }
        // `_attach_votes`: on the rows with a name of their own.
        let tallies = m.name_tallies().unwrap_or_default();
        let flags = m.open_flags().unwrap_or_default();
        for r in openings.iter_mut() {
            if r.label == UNNAMED {
                continue;
            }
            let (up, down) = tallies.get(&(r.key.clone(), r.label.clone())).copied().unwrap_or((0, 0));
            r.votes_up = Some(up.min(u64::from(u32::MAX)) as u32);
            r.votes_down = Some(down.min(u64::from(u32::MAX)) as u32);
            r.under_review = Some(flags.iter().any(|f| f.key == r.key && f.name == r.label));
        }
        openings.sort_by_cached_key(|r| (r.label.to_lowercase(), r.line_san.clone()));
        // The milestones page shows the solved ones with a board and the day they were first solved.
        let solved = |r: &RootRow| r.status.is_some_and(Status::is_closed);
        self.reader.read(|v| {
            for r in openings.iter_mut().filter(|r| solved(r)) {
                r.fen = StoreSite::lookup(v, &r.key).and_then(|id| v.fen(id));
            }
        });
        for r in openings.iter_mut().filter(|r| solved(r)) {
            let events = m.events_of(&r.key, 50).unwrap_or_default();
            r.solved_at = events.iter().rfind(|e| e.kind == "NODE_CLOSED").map(|e| e.ts.div_euclid(1000));
        }
        RootsView {
            since: since.map(iso_ms),
            chart: self.chart(m, now),
            history: self.history(m, now),
            history_days: HISTORY_DAYS,
            positions,
            openings,
            main_line: m.main_line_latest().ok().flatten().map(|s| main_line(&s)),
            max_plies: MAIN_LINE_MAX_PLIES,
            name_min_votes: self.min_votes,
        }
    }

    /// v1 `root_chart.measure`'s inputs: the start position's records and
    /// the cumulative engine nodes of the hourly captures since the first.
    fn chart(&self, m: &av2_projection::MetaReader, now: i64) -> Option<RootChartData> {
        let start = av2_chess::root_key().to_hex();
        let records: Vec<(i64, i32, Status)> = m
            .root_records(&start)
            .ok()?
            .into_iter()
            .map(|(at, value, status)| (at.div_euclid(1000), value as i32, status_of(&status)))
            .collect();
        let first = records.first()?.0;
        let nodes = m
            .progress_since(first * 1000)
            .unwrap_or_default()
            .iter()
            .filter_map(|row| Some((row.get("bucket_start")?.as_i64()?.div_euclid(1000), row.get("engine_nodes_total")?.as_u64()?)))
            .collect();
        Some(RootChartData { records, nodes, end: now / 1000 })
    }

    /// v1 `roots._daily_history`: the last recording of each UTC day of the
    /// last `HISTORY_DAYS` days, newest first.
    fn history(&self, m: &av2_projection::MetaReader, now: i64) -> Vec<HistoryDay> {
        let since = now - i64::from(HISTORY_DAYS) * 86_400_000;
        m.main_line_by_day(HISTORY_DAYS as usize + 1)
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.bucket_start >= since)
            .map(|s| HistoryDay {
                day: crate::time::ymd(s.bucket_start.div_euclid(1000)),
                value: s.value.map(|v| v as i32),
                status: Some(status_of(&s.status)),
                plies: s.plies.max(0) as u32,
                san: numbered_tokens(&s),
            })
            .collect()
    }
}

/// `roots.numbered(_tokens(snapshot))`.
fn numbered_tokens(s: &av2_projection::query::MainLineRow) -> String {
    let text = if s.san.is_empty() { &s.moves } else { &s.san };
    av2_view::roots::numbered(&text.split_whitespace().collect::<Vec<_>>())
}

/// v1 `roots._line_context`.
fn main_line(s: &av2_projection::query::MainLineRow) -> MainLine {
    let end_text = match s.end_reason.as_str() {
        "PROVEN" => match s.end_status.as_str() {
            "WHITE_WIN" => "ends in a position solved as a White win".to_string(),
            "BLACK_WIN" => "ends in a position solved as a Black win".to_string(),
            "DRAW" => "ends in a position solved as a draw".to_string(),
            _ => "ends in a solved position".to_string(),
        },
        "LIMIT" => format!("stops at {MAIN_LINE_MAX_PLIES} plies, the length recorded"),
        "NO_MOVE" => "ends at a position not analysed yet".to_string(),
        "NO_EDGE" => "stops where the next move is not in the tree yet".to_string(),
        "REPEAT" => "stops where the next move would repeat a position".to_string(),
        _ => String::new(),
    };
    let moves: Vec<&str> = s.moves.split_whitespace().collect();
    MainLine {
        value: s.value.map(|v| v as i32),
        status: Some(status_of(&s.status)),
        plies: s.plies.max(0) as u32,
        san: numbered_tokens(s),
        end_text: (!end_text.is_empty()).then_some(end_text),
        end_key: (!s.end_key.is_empty()).then(|| s.end_key.clone()),
        end_play: if !moves.is_empty() && moves.len() <= PLAY_LINK_MAX_PLIES { moves.join(",") } else { String::new() },
        at: iso_ms(s.bucket_start),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_older_than_the_limit_is_measured_again() {
        let s: Snap<u32> = Snap::default();
        let ms = Duration::from_millis;
        assert_eq!(s.get_within(ms(0), ms(40), true, true, || 1).as_deref(), Some(&1));
        // Outdated but young: served, and measured again behind the scenes.
        assert_eq!(s.get_within(ms(0), Duration::from_secs(60), true, true, || 2).as_deref(), Some(&1));
        while s.running.load(Ordering::Acquire) {
            std::thread::sleep(ms(1));
        }
        std::thread::sleep(ms(50));
        // Too old: this visitor gets the new value.
        assert_eq!(s.get_within(ms(0), ms(40), true, true, || 3).as_deref(), Some(&3));
    }

    #[test]
    fn human_seconds_like_v1() {
        assert_eq!(human_seconds(4200), "1.2h");
        assert_eq!(human_seconds(90), "1.5m");
        assert_eq!(human_seconds(0), "0s");
        assert_eq!(human_seconds(10_440), "2.9h");
        assert_eq!(human_seconds(200_000), "2.3d");
    }

    #[test]
    fn top_priorities_best_first_ties_by_id() {
        let mut p: HashMap<u64, f64> = HashMap::new();
        for (id, v) in [(1, 5.0), (2, 9.0), (3, 5.0), (4, -1e9), (5, 7.0), (6, 5.0)] {
            p.insert(id, v);
        }
        let t = top_priorities(&p, 8, 4);
        assert_eq!(t.ranked, [(9.0, 2), (7.0, 5), (5.0, 1), (5.0, 3)]);
        // Zero (the default of every other position) is above the floor.
        let t = top_priorities(&p, 8, 8);
        assert_eq!(t.ranked.len(), 7, "the tombstone stays out: {:?}", t.ranked);
        assert_eq!(&t.ranked[5..], [(0.0, 0), (0.0, 7)]);
    }

    #[test]
    fn main_line_words() {
        let s = av2_projection::query::MainLineRow {
            bucket_start: 1_795_852_800_000,
            value: Some(1184),
            status: "UNKNOWN".into(),
            plies: 3,
            moves: "g1f3 f7f6 b1c3".into(),
            san: "Nf3 f6 Nc3".into(),
            end_key: "ab".into(),
            end_reason: "NO_EDGE".into(),
            ..Default::default()
        };
        let l = main_line(&s);
        assert_eq!(l.san, "1. Nf3 f6 2. Nc3");
        assert_eq!(l.end_text.as_deref(), Some("stops where the next move is not in the tree yet"));
        assert_eq!(l.end_play, "g1f3,f7f6,b1c3");
        assert_eq!(l.at, "2026-11-28T08:00:00+00:00");
    }
}
