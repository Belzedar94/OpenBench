//! The conquest map (Max, 28-Dec-2026): two plies below a position as blocks,
//! filled as far as each one is done.  It reads the tree itself, not the
//! daily snapshot of `api/map/v1`.  Every value is from White's side.
//!
//! Once a day the bits of the positions near the start are kept in a file,
//! so that the map can show what the last seven days changed.

use crate::store_site::{StoreSite, core_value, is_private, san};
use av2_model::{GraphRead, Key, PosId, Status};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// One position of the map.  Fields that say nothing are left out: a page
/// has some four hundred of these.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct MapNode {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub uci: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub san: String,
    pub key: String,
    pub fen: String,
    /// `white`, `black` (who wins) or `draw`; empty while open.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub won: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cp: Option<i32>,
    /// The entropy: log2 of what is left.  None when nothing says it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bits: Option<f32>,
    /// The same, seven days ago.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bits_week: Option<f32>,
    /// Mate length, in moves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Searches running on it or below it.
    #[serde(skip_serializing_if = "is_zero")]
    pub busy: u32,
    /// Legal moves that are not in the tree yet.
    #[serde(skip_serializing_if = "is_zero")]
    pub missing: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kids: Vec<MapNode>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// The map from one position.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct MapView {
    #[serde(flatten)]
    pub at: MapNode,
    /// The legal moves that are not in the tree yet (the board of the home
    /// page lets the reader play them too).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub more: Vec<String>,
    /// The moves that lead here from the start, when the page gave them.
    pub line: Vec<LineMove>,
    /// The day the week is counted from, once one was kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LineMove {
    pub uci: String,
    pub san: String,
    pub key: String,
    /// The name of the position after it: one further on without a name of
    /// its own goes by the last of these.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The kept days, and the one in memory.
#[derive(Clone)]
pub struct Days {
    pub dir: PathBuf,
    loaded: Arc<Mutex<Option<(String, Arc<HashMap<u64, f32>>)>>>,
}

/// Days kept; the oldest shown is seven days old.
const KEEP_DAYS: i64 = 9;
/// How far from the start the bits are kept, and the most positions a day.
const KEEP_PLIES: usize = 6;
const KEEP_MAX: usize = 150_000;
/// White's moves followed further, the nearest to done first.
const KEEP_WIDTH: usize = 8;

fn day(unix: i64) -> String {
    crate::time::iso_minutes(unix)[..10].to_string()
}

fn short(key: &str) -> u64 {
    u64::from_str_radix(&key[..16.min(key.len())], 16).unwrap_or(0)
}

impl Days {
    pub fn new(dir: PathBuf) -> Days {
        Days { dir, loaded: Default::default() }
    }

    fn file(&self, day: &str) -> PathBuf {
        self.dir.join(format!("{day}.bits"))
    }

    /// The bits of a week before `now`: of that day, or the nearest one.
    pub fn week_ago(&self, now: i64) -> Option<(String, Arc<HashMap<u64, f32>>)> {
        let name = [7, 8, 6].iter().map(|d| day(now - d * 86_400)).find(|d| self.file(d).exists())?;
        let mut l = self.loaded.lock().ok()?;
        if let Some((d, m)) = &*l
            && *d == name
        {
            return Some((name, m.clone()));
        }
        let raw = std::fs::read(self.file(&name)).ok()?;
        let m: HashMap<u64, f32> = raw
            .chunks_exact(12)
            .map(|r| (u64::from_le_bytes(r[..8].try_into().unwrap_or_default()), f32::from_le_bytes(r[8..].try_into().unwrap_or_default())))
            .collect();
        let m = Arc::new(m);
        *l = Some((name.clone(), m.clone()));
        Some((name, m))
    }

    /// Write the file of `now`'s day (a solved position has 0 bits) and drop
    /// the old ones.
    pub fn save(&self, now: i64, bits: &[(u64, f32)]) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let raw: Vec<u8> = bits.iter().flat_map(|(k, b)| k.to_le_bytes().into_iter().chain(b.to_le_bytes())).collect();
        let part = self.dir.join("today.part");
        std::fs::write(&part, raw)?;
        std::fs::rename(&part, self.file(&day(now)))?;
        let oldest = day(now - KEEP_DAYS * 86_400);
        for e in std::fs::read_dir(&self.dir)?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            // Only this module's own files.
            if name.strip_suffix(".bits").is_some_and(|d| d.len() == 10 && d < oldest.as_str()) {
                std::fs::remove_file(e.path())?;
            }
        }
        Ok(())
    }

    fn has(&self, now: i64) -> bool {
        Path::exists(&self.file(&day(now)))
    }
}

/// What is left of a position, in bits; 0 when it is solved.  A position
/// where no proof is expected (`+inf`) has none.
fn bits_of(v: &dyn GraphRead, proofs: Option<&av2_proof::Proofs>, id: PosId, won: Status) -> Option<f32> {
    match won {
        Status::WhiteWin => Some(0.0),
        Status::Unknown => proofs.and_then(|p| p.entropy_for(v, id)).filter(|h| h.is_finite()).map(|h| (h * 100.0).round() as f32 / 100.0),
        _ => None,
    }
}

/// How many running searches go through `path`, by the moves that lead to
/// them from the start.
fn through(routes: &[Vec<String>], path: &[String]) -> u32 {
    routes.iter().filter(|r| r.starts_with(path)).count() as u32
}

impl StoreSite {
    /// The map below `key`, two plies.  `route` (moves from the start) names
    /// the line and finds the searches that run below each block.
    pub fn map_below(&self, key: &str, route: &[String]) -> Option<MapView> {
        let now = crate::store_site::now_ms() / 1000;
        let week = self.map_days.as_ref().and_then(|d| d.week_ago(now));
        let start = self.reader.read(|v| StoreSite::lookup(v, &av2_chess::root_key().to_hex()));
        let line = self.reader.read(|v| {
            let mut at = start?;
            let mut out = Vec::new();
            for uci in route {
                let mut es = Vec::new();
                v.children(at, &mut es);
                let e = es.iter().find(|e| &e.mv.to_uci() == uci)?;
                out.push(LineMove {
                    san: san(&v.fen(at)?, uci),
                    uci: uci.clone(),
                    key: Key::of_canonical_fen(&v.fen(e.child)?).to_hex(),
                    name: None,
                });
                at = e.child;
            }
            Some(out)
        });
        // `line`: the position that the moves lead to.
        let root = av2_chess::root_key().to_hex();
        let key = match (key, &line) {
            ("line", Some(l)) => l.last().map_or(root.as_str(), |m| m.key.as_str()).to_string(),
            ("line", None) => return None,
            _ => key.to_string(),
        };
        let key = key.as_str();
        let from_start = key == root;
        let line = line.filter(|l| l.last().map_or(from_start, |m| m.key == key));
        // The searches that run now, by the moves that lead to them; a
        // discreet account's are not told.  Without a line from the start the
        // moves below cannot be compared with theirs: then only the searches
        // of the position itself count.
        let routed = line.is_some();
        let discreet = self.discreet_set();
        let mut routes: Vec<Vec<String>> = Vec::new();
        let mut on: HashMap<u64, u32> = HashMap::new();
        self.queue_read(|q| {
            for t in q.leased_tasks().filter(|t| !is_private(t, &discreet)) {
                let r: Vec<String> = t.route.split([',', ' ']).filter(|m| !m.is_empty()).map(str::to_string).collect();
                if r.is_empty() || !routed { *on.entry(t.pos).or_default() += 1 } else { routes.push(r) }
            }
        });
        let proofs = self.proofs.as_ref().and_then(|p| p.read().ok());
        let mut view = self.reader.read(|v| {
            let id = StoreSite::lookup(v, key)?;
            let node = |id: PosId, uci: String, before: &str, path: &[String]| -> Option<MapNode> {
                let c = v.core(id);
                let fen = v.fen(id)?;
                Some(MapNode {
                    san: if uci.is_empty() { String::new() } else { san(before, &uci) },
                    uci,
                    key: Key::of_canonical_fen(&fen).to_hex(),
                    won: match c.status() {
                        Status::Unknown => "",
                        Status::WhiteWin => "white",
                        Status::BlackWin => "black",
                        Status::Draw => "draw",
                    },
                    cp: core_value(&c).filter(|_| c.is_open()),
                    bits: bits_of(v, proofs.as_deref(), id, c.status()),
                    mate: c.mate().filter(|_| !c.is_open()).map(|p| u32::from(p).div_ceil(2)),
                    busy: through(&routes, path) + on.get(&id.0).copied().unwrap_or(0),
                    fen,
                    ..Default::default()
                })
            };
            let kids = |parent: &mut MapNode, id: PosId, path: &[String], deeper: bool| -> Vec<(PosId, Vec<String>)> {
                let mut es = Vec::new();
                v.children(id, &mut es);
                let legal = av2_chess::legal_moves(&parent.fen).map_or(es.len(), |m| m.len());
                parent.missing = legal.saturating_sub(es.len()) as u32;
                let mut ids = Vec::new();
                for e in es {
                    let mut p = path.to_vec();
                    p.push(e.mv.to_uci());
                    if let Some(n) = node(e.child, e.mv.to_uci(), &parent.fen, &p) {
                        parent.kids.push(n);
                        ids.push((e.child, p));
                    }
                }
                if deeper { ids } else { Vec::new() }
            };
            let path: Vec<String> = line.iter().flatten().map(|m| m.uci.clone()).collect();
            let mut at = node(id, String::new(), "", &path)?;
            for (i, (kid, p)) in kids(&mut at, id, &path, true).into_iter().enumerate() {
                if at.kids[i].won.is_empty() {
                    kids(&mut at.kids[i], kid, &p, false);
                }
            }
            let mut more = Vec::new();
            if at.missing > 0 {
                more = av2_chess::legal_moves(&at.fen).unwrap_or_default();
                more.retain(|m| at.kids.iter().all(|k| k.uci != *m));
            }
            Some(MapView { at, more, line: Vec::new(), since: None })
        })?;
        drop(proofs);
        // Names and the week do not need the tree.
        let dress = |n: &mut MapNode| {
            n.name = self.opening_name(&n.key);
            n.bits_week = week.as_ref().and_then(|(_, m)| m.get(&short(&n.key)).copied()).filter(|b| Some(*b) != n.bits);
        };
        dress(&mut view.at);
        for n in &mut view.at.kids {
            dress(n);
            n.kids.iter_mut().for_each(dress);
        }
        view.line = line.unwrap_or_default();
        view.line.iter_mut().for_each(|m| m.name = self.opening_name(&m.key));
        view.since = week.map(|(d, _)| d);
        Some(view)
    }

    /// The bits of the positions near the start, for the file of the day.
    /// One short read per position: the writer is never held up.
    fn bits_near_the_start(&self) -> Vec<(u64, f32)> {
        let mut out: HashMap<u64, f32> = HashMap::new();
        let Some(start) = self.reader.read(|v| StoreSite::lookup(v, &av2_chess::root_key().to_hex())) else { return Vec::new() };
        let mut seen: std::collections::HashSet<u64> = [start.0].into();
        let mut level = vec![start];
        for _ in 0..KEEP_PLIES {
            let mut next = Vec::new();
            for id in std::mem::take(&mut level) {
                let proofs = self.proofs.as_ref().and_then(|p| p.read().ok());
                let (black, mut kids) = self.reader.read(|v| {
                    let mut es = Vec::new();
                    v.children(id, &mut es);
                    let kids: Vec<(PosId, Option<u64>, Option<f32>, bool)> = es
                        .iter()
                        .map(|e| {
                            let c = v.core(e.child);
                            let key = v.fen(e.child).map(|f| short(&Key::of_canonical_fen(&f).to_hex()));
                            (e.child, key, bits_of(v, proofs.as_deref(), e.child, c.status()), c.is_open())
                        })
                        .collect();
                    (v.core(id).black_to_move(), kids)
                });
                out.extend(kids.iter().filter_map(|k| Some((k.1?, k.2?))));
                if out.len() >= KEEP_MAX {
                    return out.into_iter().collect();
                }
                kids.retain(|k| k.3);
                if !black {
                    kids.sort_by(|a, b| a.2.unwrap_or(f32::MAX).total_cmp(&b.2.unwrap_or(f32::MAX)));
                    kids.truncate(KEEP_WIDTH);
                }
                next.extend(kids.into_iter().map(|k| k.0).filter(|id| seen.insert(id.0)));
            }
            level = next;
        }
        out.into_iter().collect()
    }

    /// Keep today's bits, if no file has them yet.  `Some` says how many.
    pub fn keep_map_day(&self, now: i64) -> Option<std::io::Result<usize>> {
        let days = self.map_days.as_ref().filter(|d| !d.has(now))?;
        let bits = self.bits_near_the_start();
        Some(days.save(now, &bits).map(|()| bits.len()))
    }
}

/// One thread that keeps a file a day, ten minutes after midnight or after
/// the server starts.
pub fn keep_days(site: Arc<StoreSite>) {
    let run = move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(600));
            let started = std::time::Instant::now();
            match site.keep_map_day(crate::store_site::now_ms() / 1000) {
                Some(Ok(n)) => eprintln!("av2-web: map: kept the bits of {n} positions in {:.1} s", started.elapsed().as_secs_f64()),
                Some(Err(e)) => eprintln!("av2-web: map: the bits of the day were not kept: {e}"),
                None => {}
            }
        }
    };
    let _ = std::thread::Builder::new().name("av2-map-days".into()).spawn(run);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_map_reads_the_tree() {
        let (s, dir) = crate::store_site::tests::store();
        let site = StoreSite::new(s.reader(), None, None);
        let root = av2_chess::root_key().to_hex();
        let m = site.map_below(&root, &[]).expect("start");
        assert_eq!((m.at.kids.len(), m.at.missing, m.line.len()), (20, 0, 0));
        let nf3 = m.at.kids.iter().find(|k| k.uci == "g1f3").unwrap();
        assert_eq!((nf3.san.as_str(), nf3.cp, nf3.won, nf3.missing, nf3.kids.len()), ("Nf3", Some(541), "", 20, 0));
        let drawn = m.at.kids.iter().find(|k| k.won == "draw").expect("one is a draw");
        assert_eq!((drawn.cp, drawn.bits), (None, None));
        // Below a move: its line, by name; a line that leads elsewhere is not shown.
        let below = site.map_below(&nf3.key, &["g1f3".into()]).unwrap();
        assert_eq!(below.line.iter().map(|l| l.san.as_str()).collect::<Vec<_>>(), ["Nf3"]);
        // Moves that nobody searched can be played on the home page's board.
        assert_eq!((m.more.len(), below.at.kids.len(), below.more.len()), (0, 0, 20));
        assert!(below.more.contains(&"f7f6".to_string()));
        assert!(site.map_below(&nf3.key, &["e2e3".into()]).unwrap().line.is_empty());
        assert!(site.map_below(&"0".repeat(64), &[]).is_none());
        assert_eq!(site.map_below("line", &["g1f3".into()]).unwrap().at.key, nf3.key);
        assert_eq!(site.map_below("line", &[]).unwrap().at.kids.len(), 20);
        assert!(site.map_below("line", &["e2e5".into()]).is_none());
        // The moves of the line carry their names (Max, 29-Dec-2026): a
        // position without one goes by the last of them.
        assert_eq!(below.line[0].name, None);
        let mut cat = av2_view::openings::Catalog::default();
        cat.names.insert(nf3.key.clone(), "King's Knight Opening".into());
        let cat = Arc::new(cat);
        let site = site.with_names(Arc::new(move || cat.clone()));
        assert_eq!(site.map_below("line", &["g1f3".into()]).unwrap().line[0].name.as_deref(), Some("King's Knight Opening"));
        drop(site);
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_search_counts_for_the_moves_it_goes_through() {
        let line = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        let routes = [line("e2e4 e7e5 g1f3"), line("e2e4 e7e5"), line("g1f3")];
        assert_eq!(through(&routes, &line("e2e4 e7e5")), 2);
        assert_eq!(through(&routes, &line("e7e5")), 0);
        assert_eq!(through(&routes, &[]), 3);
    }

    #[test]
    fn a_day_is_kept_and_read_a_week_later() {
        let dir = std::env::temp_dir().join(format!("av2-map-days-{}", std::process::id()));
        let days = Days::new(dir.clone());
        let t = 1_798_459_200; // 28-Dec-2026
        assert!(!days.has(t) && days.week_ago(t).is_none());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "not ours").unwrap();
        days.save(t, &[(5, 32.5), (9, 0.0)]).unwrap();
        assert!(days.has(t) && days.week_ago(t + 5 * 86_400).is_none());
        for later in [6, 7, 8] {
            let (d, m) = days.week_ago(t + later * 86_400).expect("near enough");
            assert_eq!((d, m.get(&5), m.get(&9), m.get(&1)), (day(t), Some(&32.5), Some(&0.0), None));
        }
        days.save(t + 10 * 86_400, &[(5, 30.0)]).unwrap();
        assert!(!days.has(t) && dir.join("notes.txt").exists(), "old days go, and nothing else");
        let _ = std::fs::remove_dir_all(dir);
    }
}
