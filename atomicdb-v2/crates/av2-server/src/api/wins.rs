//! Shown wins that workers try to prove (Max and jean_heibig, 30-Dec-2026).
//!
//! 2.4 million open positions show a win.  406,000 of them stand on top: a
//! line from the start reaches them past no other shown win, so a proof of one
//! also takes off the list what is only reached through it.  With
//! `AV2_PROVE_WINS="60 20"` one lease in 20 brings one of them to a worker
//! that can: provari gets 60 seconds of one thread beside the search, and a
//! proof comes in through `api/proof` like any other.  `api/prove-next` hands
//! them out too, to somebody signed in whose browser goes on from one to the
//! next ("Prove the next one", Max), and `api/prove-list` several at a time to
//! a trusted account's machine that does nothing else (`--provari-only`,
//! jean_heibig, 31-Dec-2026).
//!
//! `prove-wins/`, next to the store:
//! - `list.txt`: one position a line, its key and its group (what
//!   `av2-tree-sizes --tops` writes): Black is the one who wins in a group
//!   `b-…`.  Another file in its place starts from its top.
//! - `given.txt`: the key of every position given.  Those that stay open are
//!   what the next list leaves out, and what stands below them comes instead.
//! - `state.json`: how far the list is.

use super::ApiState;
use super::http::{Req, Resp, obj};
use av2_model::{GraphRead, PosId};
use av2_store::Reader;
use av2_view::json::Json;
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, UNIX_EPOCH};

/// Positions that wait for a lease, and how much of the list is read at once.
const READY: usize = 64;
const CHUNK: u64 = 8 * 1024;
/// The memory of a worker's provari for one of them.
const MEMORY_MB: i64 = 300;
/// The last ones given are kept: a worker whose answer got lost asks for the
/// same lease again.
const SENT_MOST: usize = 256;
/// A browser that asks again within this long, in milliseconds, without saying
/// that it is done with the last one gets the same one: an answer got lost.
const NEXT_MS: i64 = 5_000;
/// The most in one answer of `api/prove-list`.
const SEVERAL: usize = READY;

#[derive(Clone)]
struct Win {
    id: PosId,
    key: String,
    fen: String,
    /// Black is the one who wins.
    black: bool,
    /// The list goes on here after it.
    end: u64,
}

/// What `state.json` keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Place {
    /// Length and time of the list this belongs to.
    pub list: (u64, u64),
    /// It goes on at this byte.
    pub at: u64,
    pub given: u64,
}

#[derive(Default)]
struct State {
    ready: VecDeque<Win>,
    /// Lease token and task, and what went with them.
    sent: VecDeque<(String, u64, Win)>,
    /// Account and when, and what its browser got.
    browsers: VecDeque<(String, i64, Win)>,
    /// Read up to here.
    read: u64,
    place: Place,
    saved: Place,
    leases: u64,
}

pub struct Wins {
    dir: PathBuf,
    seconds: u32,
    /// One lease in this many.
    every: u64,
    state: Mutex<State>,
    given: Mutex<std::fs::File>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `AV2_PROVE_WINS`: seconds, and one lease in how many.
pub fn parse(said: &str) -> Option<(u32, u64)> {
    let (seconds, every) = said.trim().split_once(' ')?;
    let (seconds, every) = (seconds.parse().ok()?, every.trim().parse().ok()?);
    (seconds > 0 && every > 0).then_some((seconds, every))
}

/// Open, and an open position leads to it.
fn wanted(v: &dyn GraphRead, id: PosId, up: &mut Vec<PosId>) -> bool {
    if !v.core(id).is_open() {
        return false;
    }
    up.clear();
    v.parents(id, up);
    up.is_empty() || up.iter().any(|p| v.core(*p).is_open())
}

impl Wins {
    pub fn open(dir: &Path, (seconds, every): (u32, u64)) -> std::io::Result<Wins> {
        std::fs::create_dir_all(dir)?;
        let given = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("given.txt"))?;
        let place: Place = match std::fs::read_to_string(dir.join("state.json")) {
            Ok(raw) => serde_json::from_str(&raw).map_err(std::io::Error::other)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Place::default(),
            Err(e) => return Err(e),
        };
        let state = State { read: place.at, place, saved: place, ..State::default() };
        Ok(Wins { dir: dir.to_path_buf(), seconds, every, state: Mutex::new(state), given: Mutex::new(given) })
    }

    pub fn place(&self) -> Place {
        locked(&self.state).place
    }

    /// A position for this lease, as the worker reads it, when it is its
    /// turn; a lease answered `again` gets what it got.
    pub fn take(&self, reader: &Reader, token: &str, task: u64, again: bool) -> Option<Json> {
        if again {
            let st = locked(&self.state);
            return st.sent.iter().find(|s| s.0 == token && s.1 == task).map(|s| self.said(&s.2));
        }
        let mut st = locked(&self.state);
        st.leases += 1;
        if !st.leases.is_multiple_of(self.every) {
            return None;
        }
        let win = self.next(reader, &mut st)?;
        st.sent.truncate(SENT_MOST - 1);
        st.sent.push_front((token.to_string(), task, win.clone()));
        Some(self.said(&win))
    }

    /// A position for the browser of an account, which is done with `after`.
    pub fn browse(&self, reader: &Reader, account: &str, after: &str, now: i64) -> Option<Json> {
        let mut st = locked(&self.state);
        if let Some((_, _, win)) = st.browsers.iter().find(|b| b.0 == account && b.2.key != after && now - b.1 < NEXT_MS) {
            return Some(self.said(win));
        }
        let win = self.next(reader, &mut st)?;
        st.browsers.retain(|b| b.0 != account);
        st.browsers.truncate(SENT_MOST - 1);
        st.browsers.push_front((account.to_string(), now, win.clone()));
        Some(self.said(&win))
    }

    /// Up to `n` of them, for a machine that does nothing else.
    pub fn several(&self, reader: &Reader, n: usize) -> Vec<Json> {
        let mut st = locked(&self.state);
        let wins: Vec<Win> = (0..n.min(SEVERAL)).map_while(|_| self.next(reader, &mut st)).collect();
        drop(st);
        wins.iter().map(|win| self.said(win)).collect()
    }

    /// The next one of the list, noted as given.
    fn next(&self, reader: &Reader, st: &mut State) -> Option<Win> {
        // Another proof may have closed it, or what led to it.
        let win = loop {
            let win = st.ready.pop_front()?;
            if reader.read(|v| wanted(v, win.id, &mut Vec::new())) {
                break win;
            }
        };
        st.place.at = win.end;
        st.place.given += 1;
        if let Err(e) = locked(&self.given).write_all(format!("{}\n", win.key).as_bytes()) {
            eprintln!("av2-server: wins to prove: given.txt: {e}");
        }
        Some(win)
    }

    fn said(&self, win: &Win) -> Json {
        obj(vec![
            ("key", Json::str(&win.key)),
            ("fen", Json::str(&win.fen)),
            ("attacker", Json::str(if win.black { "black" } else { "white" })),
            ("seconds", Json::Int(i64::from(self.seconds))),
            ("memory_mb", Json::Int(MEMORY_MB)),
        ])
    }

    /// Reads on in the list when few wait; whether it read something.
    pub fn step(&self, reader: &Reader) -> std::io::Result<bool> {
        let path = self.dir.join("list.txt");
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let written = meta.modified()?.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let list = (meta.len(), written);
        let from = {
            let mut st = locked(&self.state);
            if st.place.list != list {
                (st.place, st.read) = (Place { list, ..Place::default() }, 0);
                st.ready.clear();
            }
            if st.ready.len() >= READY || st.read >= meta.len() {
                return Ok(false);
            }
            st.read
        };
        let mut file = std::fs::File::open(&path)?;
        file.seek(SeekFrom::Start(from))?;
        let mut raw = Vec::new();
        file.take(CHUNK).read_to_end(&mut raw)?;
        // Whole lines only; the last one may have no end.
        let whole = raw.iter().rposition(|b| *b == b'\n').map_or(raw.len(), |n| n + 1);
        let mut lines = Vec::new();
        let mut at = from;
        for line in raw[..whole].split_inclusive(|b| *b == b'\n') {
            at += line.len() as u64;
            let mut words = std::str::from_utf8(line).unwrap_or("").split_whitespace();
            if let Some(key) = words.next() {
                lines.push((key.to_string(), words.next().is_some_and(|group| group.starts_with("b-")), at));
            }
        }
        let mut found = Vec::new();
        reader.read(|v| {
            found.clear();
            let mut up = Vec::new();
            for (key, black, end) in &lines {
                if let Some(id) = super::public::by_key(v, key)
                    && wanted(v, id, &mut up)
                    && let Some(fen) = v.fen(id)
                {
                    found.push(Win { id, key: key.clone(), fen, black: *black, end: *end });
                }
            }
        });
        let mut st = locked(&self.state);
        st.read = at;
        st.ready.extend(found);
        Ok(true)
    }

    /// Writes `state.json` when something changed.
    pub fn save(&self) -> std::io::Result<()> {
        let place = {
            let mut st = locked(&self.state);
            if st.place == st.saved {
                return Ok(());
            }
            st.saved = st.place;
            st.place
        };
        let (path, tmp) = (self.dir.join("state.json"), self.dir.join("state.tmp"));
        std::fs::write(&tmp, serde_json::to_string(&place).expect("numbers"))?;
        std::fs::rename(&tmp, &path)
    }
}

/// `POST /atomicdb/api/prove-next`: the next one for the browser of somebody
/// signed in, `{}` when none waits.  `after` is the key of the one it had.
pub fn next(st: &ApiState, req: &Req) -> Resp {
    let Some(wins) = &st.wins else { return Resp::error(404, "there is no list of wins to prove") };
    if req.method != "POST" {
        return Resp::error(405, "POST only");
    }
    if let Some(refused) = super::site::csrf_check(st, req) {
        return refused;
    }
    match super::site::session_user(st, req) {
        Some(user) => {
            let f = req.form();
            let win = wins.browse(&st.reader, &user.username, f.get("after").unwrap_or(""), st.now());
            Resp::json(200, &win.unwrap_or_else(|| obj(Vec::new())))
        }
        None => Resp::error(403, "sign in first"),
    }
}

/// `POST /atomicdb/api/prove-list`: up to `n` of them in `wins`, for a worker
/// that only runs provari.  What it takes it should try: no other gets it.
pub fn list(st: &ApiState, req: &Req) -> Resp {
    let Some(wins) = &st.wins else { return Resp::error(404, "there is no list of wins to prove") };
    if req.method != "POST" {
        return Resp::error(405, "POST only");
    }
    let f = req.form();
    let Some(user) = st.auth(f.str("username"), f.str("password")) else { return Resp::error(403, "bad credentials") };
    if !st.trusts(&user) {
        return Resp::error(403, "only trusted accounts can take from this list: ask on Discord");
    }
    let n = f.str("n").parse().unwrap_or(1);
    Resp::json(200, &obj(vec![("wins", Json::Arr(wins.several(&st.reader, n)))]))
}

/// The thread that reads the list and keeps its place.
pub fn spawn(wins: Arc<Wins>, reader: Reader) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("av2-wins".into()).spawn(move || {
        for second in 0u64.. {
            let kept = if second.is_multiple_of(60) { wins.save() } else { Ok(()) };
            if let Err(e) = wins.step(&reader).and(kept) {
                eprintln!("av2-server: wins to prove: {e}");
                std::thread::sleep(Duration::from_secs(60));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::{Closure, Proof, Status};
    use av2_rules::testkit::Fixture;

    #[test]
    fn only_open_positions_that_an_open_one_leads_to() {
        let mut f = Fixture::new();
        let start = f.pos("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1");
        let below = f.child(start, "g1f3");
        let last = f.child(below, "f7f6");
        let all = |f: &Fixture| [start, below, last].map(|id| wanted(&f.g, id, &mut Vec::new()));
        assert_eq!(all(&f), [true; 3]);
        f.close(below, Status::WhiteWin, Closure::Solve, Proof::Provari);
        assert_eq!(all(&f), [true, false, false]);
    }

    #[test]
    fn the_setting() {
        assert_eq!(parse("60 20"), Some((60, 20)));
        assert_eq!([parse("60"), parse("0 20"), parse("60 0"), parse("")], [None; 4]);
    }
}
