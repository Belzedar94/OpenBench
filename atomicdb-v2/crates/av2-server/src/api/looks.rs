//! A quick look at every reply nobody searched (Max and jean_heibig,
//! 29-Dec-2026).
//!
//! When a position with Black to move is searched, the worker also gives the
//! replies it did not list a few thousand nodes each (`AV2_LOOK_NODES`).  The
//! positions from before that have about 96 million replies without a search
//! under a position that is still open, and one in five is a short mate.
//! With `AV2_LOOK_BLOCKS=N` a worker gets N of them together with a big search
//! and sends back what it saw with that search's result: no request of its
//! own, and no row in the queue.
//!
//! What a look sees is kept beside the store ([`av2_store::looks`]), never in
//! it: no rule reads it.  The moves of every mate go to `mates.txt`
//! (`<position id> <move> <move>...`), checked to the end of the game, and
//! `crate::maintenance::look_mates` closes those positions from there.
//!
//! The first round takes the replies below positions whose own search already
//! shows a mate: more than half of those positions are solved by it, and
//! almost none of the others (Max, 29-Dec-2026).  Then the walk goes once
//! through the whole tree by id and follows its end.  A block nobody answers
//! is not given again until somebody starts a new round (`first` or `cursor` 0
//! in `state.json`).

use super::http::obj;
use av2_chess::mate::{Steps, verify_mate_pv};
use av2_model::{Edge, GraphRead, Move, PosId};
use av2_rules::bands;
use av2_store::Reader;
use av2_store::looks::{Look, Looks};
use av2_view::json::Json;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Room in the file: it is sparse, so this costs nothing.
const CAPACITY: u64 = 1 << 32;
/// Blocks made before somebody asks for them.
const READY: usize = 64;
/// Positions read at once, and in the first round, which looks at the
/// parents and passes over nearly all of them.
const STEP: u64 = 4_096;
const FIRST_STEP: u64 = 16_384;
/// How long an answer may take, and how many may be missing.
const OUT_MS: i64 = 60 * 60_000;
const OUT_MOST: usize = 8_192;
/// The newest positions wait: the search that made them looks at them itself.
const TAIL_MS: i64 = 10 * 60_000;
/// What a search saw of its replies waits for its landing to write them.
const LATER_MS: i64 = 60_000;
const LATER_MOST: usize = 20_000;
/// The largest answer, and the longest line of a mate, in moves of either side.
const MAX_BYTES: usize = 128 * 1024;
const MAX_LINE: usize = 60;
/// Positions entered to check the lines of one answer.
const CHECK_STEPS: u64 = 20_000;
/// A block only goes with a search at least this big.
pub const LEAST_BUDGET: u64 = 64_000_000;

struct Block {
    ids: Vec<u64>,
    fens: Vec<String>,
    /// Where its round goes on after it.
    end: u64,
    first: bool,
}

struct Out {
    at: i64,
    account: String,
    ids: Vec<u64>,
    fens: Vec<String>,
}

/// What `state.json` keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Counts {
    /// The first round goes on here; [`u64::MAX`]: its last block is given.
    pub first: u64,
    /// The walk goes on here.
    pub cursor: u64,
    /// Blocks given and answered.
    pub given: u64,
    pub answered: u64,
    /// Positions with a look, and those with a mate that checked.
    pub looked: u64,
    pub mates: u64,
}

#[derive(Default)]
struct State {
    ready: VecDeque<Block>,
    out: HashMap<u64, Out>,
    next: u64,
    later: VecDeque<(i64, u64, Vec<(Move, Look)>)>,
    counts: Counts,
    saved: Counts,
}

struct Walk {
    first: u64,
    /// What the first round took since the start: a position can be the reply
    /// of several, and the walk meets all of them again.
    firsts: HashSet<u64>,
    cursor: u64,
    ids: Vec<u64>,
    fens: Vec<String>,
    /// The tree's length at two moments at least [`TAIL_MS`] apart, the older
    /// one first, and the time of the newer.
    tail: Option<(u64, u64, i64)>,
}

pub struct LookBlocks {
    dir: PathBuf,
    looks: Looks,
    size: usize,
    nodes: u32,
    state: Mutex<State>,
    walk: Mutex<Walk>,
    mates: Mutex<std::fs::File>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Open, White to move and never searched.
fn fresh(v: &dyn GraphRead, id: PosId) -> bool {
    let c = v.core(id);
    c.is_open() && !c.black_to_move() && c.eval().is_none() && !v.ext(id).is_some_and(|x| x.visits > 0 || x.nodes_invested > 0)
}

/// Black to move, open, and its own search shows that White mates.
fn nearly_won(v: &dyn GraphRead, id: PosId) -> bool {
    let c = v.core(id);
    c.black_to_move() && c.is_open() && c.eval().is_some_and(|e| i32::from(e) > bands::TB_TOP)
}

/// A position a look is for: below a position that is still open.
fn wanted(v: &dyn GraphRead, id: PosId, up: &mut Vec<PosId>) -> bool {
    if !fresh(v, id) {
        return false;
    }
    up.clear();
    v.parents(id, up);
    up.iter().any(|p| v.core(*p).is_open())
}

/// What a worker says about one position: centipawns from White's side, or
/// the moves of a mate to the end of the game.  `None`: nothing.
fn seen(fen: &str, said: &Value, steps: &mut Steps) -> Option<(Look, Option<String>)> {
    if let Some(cp) = said.as_i64() {
        return (cp.abs() <= 10_000).then_some((Look::Eval(cp as i16), None));
    }
    let line: Vec<&str> = said.as_str()?.split_whitespace().collect();
    if line.is_empty() || line.len() > MAX_LINE || line.iter().any(|m| Move::parse(m).is_err()) {
        return None;
    }
    // The last move is the winner's.
    let white = (fen.split_whitespace().nth(1) == Some("w")) == (line.len() % 2 == 1);
    if !verify_mate_pv(fen, &line, white, steps).unwrap_or(false) {
        return None;
    }
    let moves = line.len().div_ceil(2) as i16;
    Some((Look::Mate(if white { moves } else { -moves }), Some(line.join(" "))))
}

/// Blocks are numbered from here: a search goes on over a restart, and its
/// answer must not be taken for that of a block given after it.
fn first_number() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64) << 12
}

impl LookBlocks {
    /// `size` positions a block, `nodes` each.
    pub fn open(dir: &Path, size: usize, nodes: u32) -> std::io::Result<LookBlocks> {
        std::fs::create_dir_all(dir)?;
        let looks = Looks::create(&dir.join("looks.bin"), CAPACITY)?;
        let mates = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("mates.txt"))?;
        let counts: Counts = match std::fs::read_to_string(dir.join("state.json")) {
            Ok(raw) => serde_json::from_str(&raw).map_err(std::io::Error::other)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Counts::default(),
            Err(e) => return Err(e),
        };
        Ok(LookBlocks {
            dir: dir.to_path_buf(),
            looks,
            size: size.clamp(1, 1_024),
            nodes,
            state: Mutex::new(State { counts, saved: counts, next: first_number(), ..State::default() }),
            walk: Mutex::new(Walk {
                first: counts.first,
                firsts: HashSet::new(),
                cursor: counts.cursor,
                ids: Vec::new(),
                fens: Vec::new(),
                tail: None,
            }),
            mates: Mutex::new(mates),
        })
    }

    pub fn looks(&self) -> &Looks {
        &self.looks
    }

    pub fn counts(&self) -> Counts {
        locked(&self.state).counts
    }

    /// A block for `account`, as the worker reads it.
    pub fn take(&self, account: &str, now: i64) -> Option<Json> {
        let mut st = locked(&self.state);
        if st.out.len() >= OUT_MOST {
            st.out.retain(|_, o| now - o.at < OUT_MS);
            if st.out.len() >= OUT_MOST {
                return None;
            }
        }
        let b = st.ready.pop_front()?;
        st.next += 1;
        let id = st.next;
        st.counts.given += 1;
        let at = if b.first { &mut st.counts.first } else { &mut st.counts.cursor };
        *at = (*at).max(b.end);
        let said = obj(vec![
            ("block", Json::Int(id as i64)),
            ("nodes", Json::Int(i64::from(self.nodes))),
            ("fens", Json::Arr(b.fens.iter().map(Json::str).collect())),
        ]);
        st.out.insert(id, Out { at: now, account: account.to_string(), ids: b.ids, fens: b.fens });
        Some(said)
    }

    /// The answer to a block: `{"block": 7, "seen": [735, "d1d7", null, ...]}`,
    /// one entry a position in the block's order.  Anything else, and a block
    /// that is not this account's, is dropped.
    pub fn answer(&self, account: &str, raw: &str) -> bool {
        if raw.is_empty() || raw.len() > MAX_BYTES {
            return false;
        }
        let Ok(v) = serde_json::from_str::<Value>(raw) else { return false };
        let (Some(id), Some(said)) = (v["block"].as_u64(), v["seen"].as_array()) else { return false };
        let out = {
            let mut st = locked(&self.state);
            match st.out.get(&id) {
                Some(o) if o.account == account && o.ids.len() == said.len() => st.out.remove(&id).expect("just seen"),
                _ => return false,
            }
        };
        let mut steps = Steps::new(CHECK_STEPS);
        let (mut looked, mut mates, mut lines) = (0, 0, String::new());
        for ((pos, fen), s) in out.ids.iter().zip(&out.fens).zip(said) {
            let Some((look, line)) = seen(fen, s, &mut steps) else { continue };
            if !self.looks.put(*pos, look) {
                continue;
            }
            looked += 1;
            if let Some(line) = line {
                mates += 1;
                lines.push_str(&format!("{pos} {line}\n"));
            }
        }
        if !lines.is_empty()
            && let Err(e) = locked(&self.mates).write_all(lines.as_bytes())
        {
            eprintln!("av2-server: looks: mates.txt: {e}");
        }
        let mut st = locked(&self.state);
        st.counts.answered += 1;
        st.counts.looked += looked;
        st.counts.mates += mates;
        true
    }

    /// What the quick look after a search of `pos` saw of its replies:
    /// `[[move, "cp" | "mate", value from White's side], ...]`.
    pub fn after_search(&self, pos: u64, evals: &[Value], now: i64) {
        let one = |r: &Value| {
            let (mv, value) = (Move::parse(r[0].as_str()?).ok()?, r[2].as_i64()?);
            // A mate here has no line that was checked: a very good eval.
            let cp = if r[1] == "mate" { value.signum() * (10_000 - value.abs().min(1_000)) } else { value.clamp(-10_000, 10_000) };
            Some((mv, Look::Eval(cp as i16)))
        };
        let all: Vec<(Move, Look)> = evals.iter().filter_map(one).collect();
        let mut st = locked(&self.state);
        if !all.is_empty() && st.later.len() < LATER_MOST {
            st.later.push_back((now + LATER_MS, pos, all));
        }
    }

    /// The looks of searches whose landing is over.
    fn write_later(&self, reader: &Reader, now: i64) {
        let due: Vec<(i64, u64, Vec<(Move, Look)>)> = {
            let mut st = locked(&self.state);
            let n = st.later.iter().take_while(|l| l.0 <= now).take(256).count();
            st.later.drain(..n).collect()
        };
        if due.is_empty() {
            return;
        }
        let mut found: Vec<(u64, Look)> = Vec::new();
        reader.read(|v| {
            found.clear();
            let mut kids = Vec::new();
            for (_, pos, all) in &due {
                if *pos >= v.len() {
                    continue;
                }
                kids.clear();
                v.children(PosId(*pos), &mut kids);
                found.extend(all.iter().filter_map(|(mv, look)| kids.iter().find(|e| e.mv == *mv).map(|e| (e.child.0, *look))));
            }
        });
        let n = found.iter().filter(|(id, look)| self.looks.put(*id, *look)).count();
        locked(&self.state).counts.looked += n as u64;
    }

    /// One step of the walk; whether it read something.
    pub fn step(&self, reader: &Reader, now: i64) -> bool {
        self.write_later(reader, now);
        if locked(&self.state).ready.len() >= READY {
            return false;
        }
        let mut w = locked(&self.walk);
        let len = reader.read(|v| v.len());
        let limit = match w.tail {
            Some((old, _, at)) if now - at < TAIL_MS => old,
            Some((_, newer, _)) => {
                w.tail = Some((newer, len, now));
                newer
            }
            // The first time everything there is counts as old enough.
            None => {
                w.tail = Some((len, len, now));
                len
            }
        };
        if w.first < limit {
            self.first_step(reader, &mut w, limit);
            return true;
        }
        if w.first != u64::MAX {
            // The round is over for `state.json` when its last block is given.
            w.first = u64::MAX;
            let mut st = locked(&self.state);
            if !w.ids.is_empty() {
                st.ready.push_back(Block {
                    ids: std::mem::take(&mut w.ids),
                    fens: std::mem::take(&mut w.fens),
                    end: u64::MAX,
                    first: true,
                });
            } else if let Some(b) = st.ready.back_mut() {
                b.end = u64::MAX;
            } else {
                st.counts.first = u64::MAX;
            }
        }
        if w.cursor >= limit {
            return false;
        }
        let (from, to) = (w.cursor, (w.cursor + STEP).min(limit));
        let mut found: Vec<(u64, String)> = Vec::new();
        reader.read(|v| {
            found.clear();
            let mut up = Vec::new();
            for id in from..to {
                if self.looks.get(id).is_none()
                    && !w.firsts.contains(&id)
                    && wanted(v, PosId(id), &mut up)
                    && let Some(fen) = v.fen(PosId(id))
                {
                    found.push((id, fen));
                }
            }
        });
        w.cursor = to;
        self.pack(&mut w, found.into_iter().map(|(id, fen)| (id, fen, id + 1)), false);
        true
    }

    /// One step of the first round.
    fn first_step(&self, reader: &Reader, w: &mut Walk, limit: u64) {
        let (from, to) = (w.first, (w.first + FIRST_STEP).min(limit));
        let mut found: Vec<(u64, String, u64)> = Vec::new();
        reader.read(|v| {
            found.clear();
            let mut kids: Vec<Edge> = Vec::new();
            for id in from..to {
                if !nearly_won(v, PosId(id)) {
                    continue;
                }
                kids.clear();
                v.children(PosId(id), &mut kids);
                for e in &kids {
                    if self.looks.get(e.child.0).is_none()
                        && !w.firsts.contains(&e.child.0)
                        && !found.iter().any(|f| f.0 == e.child.0)
                        && fresh(v, e.child)
                        && let Some(fen) = v.fen(e.child)
                    {
                        // A block may end between two of its replies, so the
                        // round goes on at the position itself.
                        found.push((e.child.0, fen, id));
                    }
                }
            }
        });
        w.first = to;
        w.firsts.extend(found.iter().map(|f| f.0));
        self.pack(w, found.into_iter(), true);
    }

    /// Makes whole blocks of `found`: position, FEN, where its round goes on.
    fn pack(&self, w: &mut Walk, found: impl Iterator<Item = (u64, String, u64)>, first: bool) {
        let mut made = Vec::new();
        for (id, fen, end) in found {
            w.ids.push(id);
            w.fens.push(fen);
            if w.ids.len() == self.size {
                made.push(Block { ids: std::mem::take(&mut w.ids), fens: std::mem::take(&mut w.fens), end, first });
            }
        }
        locked(&self.state).ready.extend(made);
    }

    /// Writes `state.json` when something changed.
    pub fn save(&self) {
        let counts = {
            let mut st = locked(&self.state);
            if st.counts == st.saved {
                return;
            }
            st.saved = st.counts;
            st.counts
        };
        let (path, tmp) = (self.dir.join("state.json"), self.dir.join("state.tmp"));
        let text = serde_json::to_string(&counts).expect("numbers");
        if let Err(e) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &path)) {
            eprintln!("av2-server: looks: {}: {e}", path.display());
        }
    }
}

/// The thread that walks the tree: at most [`STEP`] positions every 20 ms, and
/// only while blocks are missing.
pub fn spawn(blocks: Arc<LookBlocks>, reader: Reader, clock: super::line_sweep::Clock) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("av2-looks".into()).spawn(move || {
        let mut saved = clock();
        loop {
            let more = blocks.step(&reader, clock());
            if clock() - saved >= 60_000 {
                blocks.save();
                saved = clock();
            }
            std::thread::sleep(Duration::from_millis(if more { 20 } else { 1_000 }));
        }
    })
}
