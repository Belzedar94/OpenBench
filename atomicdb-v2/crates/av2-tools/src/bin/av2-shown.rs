//! av2-shown: the evals by the approved minimax (jean, 24-Dec-2026), kept
//! exact on the live tree's real changes, beside the writer.
//!
//! ```text
//! av2-shown --db DIR [--values FILE] [--hours 24] [--check-hours 6] [--json OUT] [--old-counts 100]
//! ```
//!
//! It reads the tree once, then follows the log: every frame names the
//! positions it wrote, and [`Live::refresh`] reads those again.  With
//! `--values` it keeps every eval in that file (`av2_store::shown`), which the
//! pages can show in place of the stored ones.  Every `--check-hours` it reads
//! the whole tree from nothing and compares every eval, those of the file too.
//! `--old-counts 120`: an eval that only the old net gave counts divided by 1.2
//! (`av2_store::old_net`); the file says so to its readers.
//! It never writes the database, and ends after `--hours` (0: never).

use av2_model::{BlobRef, Claim, Core, Edge, Ext, Fingerprint, GraphRead, Key, PosId};
use av2_projection::LogTail;
use av2_projection::tail::TailError;
use av2_store::layout::F_CORE;
use av2_store::mapped::Maps;
use av2_store::old_net::OldNet;
use av2_store::shown::Shown;
use av2_store::view::View;
use av2_tools::minimax::{Live, NONE, around, load_ready};
use av2_tools::{Args, die, emit};
use serde_json::json;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CORE_SIZE: u64 = av2_model::record::CORE_SIZE as u64;

/// A frame: its number and the positions it wrote.
type Frame = (u64, Vec<u64>);

/// The frames of the live log, from the newest segment on.
fn follow(db: PathBuf) -> Receiver<Result<Frame, String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let run = || -> Result<(), TailError> {
            let first = av2_store::log::scan(&db.join("log"))?.last().map_or(1, |s| s.first);
            let (mut tail, mut after) = (LogTail::redo(&db), first.saturating_sub(1));
            loop {
                let from = after;
                let n = tail.read::<TailError>(from, u64::MAX, usize::MAX, |seq, redo| {
                    let mut ids = BTreeSet::new();
                    for r in av2_store::log::redo_records(redo) {
                        let (file, off, bytes) = r.map_err(|e| TailError::Corrupt(e.to_string()))?;
                        if file == F_CORE && !bytes.is_empty() {
                            ids.extend(off / CORE_SIZE..=(off + bytes.len() as u64 - 1) / CORE_SIZE);
                        }
                    }
                    after = seq;
                    tx.send(Ok((seq, ids.into_iter().collect()))).map_err(|_| TailError::Corrupt("nobody listens".into()))
                })?;
                if n == 0 {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        };
        if let Err(e) = run() {
            let _ = tx.send(Err(e.to_string()));
        }
    });
    rx
}

/// Every frame that has arrived.
fn arrived(rx: &Receiver<Result<Frame, String>>) -> Vec<Frame> {
    let mut v = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(Ok(f)) => v.push(f),
            Ok(Err(e)) => die(&format!("the log: {e}")),
            Err(TryRecvError::Empty) => return v,
            Err(TryRecvError::Disconnected) => die("the log reader stopped"),
        }
    }
}

/// The frames that have arrived and may not be whole in the files yet.
///
/// The writer puts a frame into the files record by record: the positions
/// first, then their searches, claims, moves and parents.  So a frame whose
/// positions are there may still lack the rest.  It is whole once the next
/// frame has begun.  With no next frame it is read after `QUIET`, and again
/// when the next one has begun.
#[derive(Default)]
struct Held {
    frames: Vec<Frame>,
    since: Option<Instant>,
    /// The frame read with no next one.
    again: Option<Frame>,
}

const QUIET: Duration = Duration::from_millis(1500);

impl Held {
    fn add(&mut self, frames: Vec<Frame>) {
        // One that wrote no position changes no eval.
        let n = self.frames.len();
        self.frames.extend(frames.into_iter().filter(|f| !f.1.is_empty()));
        if self.frames.len() > n {
            self.since = Some(Instant::now());
        }
    }

    /// The frames to read, and the newest one, which must have begun first.
    fn ready(&mut self) -> Option<(Vec<Frame>, Frame)> {
        self.ready_at(self.since.is_some_and(|s| s.elapsed() >= QUIET))
    }

    fn ready_at(&mut self, quiet: bool) -> Option<(Vec<Frame>, Frame)> {
        let newest = self.frames.last()?.clone();
        let whole = self.frames.len() - usize::from(!quiet);
        if whole == 0 {
            return None;
        }
        let mut out: Vec<Frame> = self.again.take().into_iter().collect();
        out.extend(self.frames.drain(..whole));
        if quiet {
            self.again = Some(newest.clone());
        }
        Some((out, newest))
    }
}

/// The graph once `frame` has begun: a frame is in the log before the writer
/// puts it into the files, and every record it wrote carries its number.
fn applied(graph: &Path, frame: &Frame) -> Maps {
    for _ in 0..600 {
        let maps = Maps::open_read_only(graph).unwrap_or_else(|e| die(&e.to_string()));
        let v = View::new(&maps);
        if frame.1.iter().all(|&id| v.core_bytes(id).is_some_and(|b| Core::decode(b).version >= frame.0)) {
            return maps;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    die("a frame of the log never reached the graph")
}

/// A graph that answers the same question the same way twice, so that two
/// trees read the same state while the writer goes on.
struct Still<'a> {
    v: View<'a>,
    cores: RefCell<HashMap<u64, Core>>,
    exts: RefCell<HashMap<u64, Option<Ext>>>,
    children: RefCell<HashMap<u64, Vec<Edge>>>,
    parents: RefCell<HashMap<u64, Vec<PosId>>>,
    claims: RefCell<HashMap<u64, Vec<Claim>>>,
}

impl<'a> Still<'a> {
    fn new(v: View<'a>) -> Still<'a> {
        Still {
            v,
            cores: Default::default(),
            exts: Default::default(),
            children: Default::default(),
            parents: Default::default(),
            claims: Default::default(),
        }
    }
}

/// The list kept for `id`, or read now and kept.
fn kept<T: Copy>(m: &RefCell<HashMap<u64, Vec<T>>>, id: PosId, out: &mut Vec<T>, read: impl FnOnce(&mut Vec<T>)) {
    out.extend_from_slice(m.borrow_mut().entry(id.0).or_insert_with(|| {
        let mut x = Vec::new();
        read(&mut x);
        x
    }));
}

impl GraphRead for Still<'_> {
    fn len(&self) -> u64 {
        self.v.len()
    }
    fn core(&self, id: PosId) -> Core {
        *self.cores.borrow_mut().entry(id.0).or_insert_with(|| self.v.core(id))
    }
    fn ext(&self, id: PosId) -> Option<Ext> {
        *self.exts.borrow_mut().entry(id.0).or_insert_with(|| self.v.ext(id))
    }
    fn children(&self, id: PosId, out: &mut Vec<Edge>) {
        kept(&self.children, id, out, |x| self.v.children(id, x));
    }
    fn parents(&self, id: PosId, out: &mut Vec<PosId>) {
        kept(&self.parents, id, out, |x| self.v.parents(id, x));
    }
    fn claims_on_edges(&self) -> bool {
        self.v.claims_on_edges()
    }
    fn claims(&self, id: PosId, out: &mut Vec<Claim>) {
        kept(&self.claims, id, out, |x| self.v.claims(id, x));
    }
    fn lookup(&self, fp: &Fingerprint) -> Option<PosId> {
        self.v.lookup(fp)
    }
    fn fen(&self, id: PosId) -> Option<String> {
        self.v.fen(id)
    }
    fn blob(&self, r: BlobRef) -> Option<Vec<u8>> {
        self.v.blob(r)
    }
    fn of_search(&self, id: PosId, eval_cp: i16) -> i16 {
        self.v.of_search(id, eval_cp)
    }
}

/// What the frames since the last report cost.
#[derive(Default)]
struct Cost {
    frames: u64,
    written: u64,
    changed: u64,
    micros: Vec<u64>,
    looks: Vec<u64>,
    largest: usize,
    ordered: usize,
    /// Entries of the file that changed, and the time that took, a frame.
    entries: Vec<u64>,
    placing: Vec<u64>,
}

fn spread(x: &mut [u64]) -> [u64; 5] {
    x.sort_unstable();
    [500, 900, 990, 999, 1000].map(|q| x.get((x.len() * q / 1000).min(x.len().saturating_sub(1))).copied().unwrap_or(0))
}

fn take(live: &mut Live, g: &impl GraphRead, frames: &[Frame], file: Option<&Shown>, cost: &mut Cost) {
    for f in frames {
        let t = Instant::now();
        cost.changed += live.refresh(g, &f.1) as u64;
        cost.micros.push(t.elapsed().as_micros() as u64);
        cost.looks.push(live.looks);
        cost.frames += 1;
        cost.written += f.1.len() as u64;
        cost.largest = cost.largest.max(live.largest);
        cost.ordered = cost.ordered.max(live.ordered);
        if let Some(file) = file {
            let (t, mut n) = (Instant::now(), 0);
            live.place(g, |id, e| n += u64::from(file.put(id, e)));
            file.stamp(f.0, now());
            cost.placing.push(t.elapsed().as_micros() as u64);
            cost.entries.push(n);
        }
    }
}

/// The tree as the shown evals count it.
fn view<'a>(maps: &'a Maps, old: &'a OldNet) -> View<'a> {
    View { old: (old.percent() > 100).then_some(old), ..View::new(maps) }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn main() {
    let a = Args::parse();
    let db = a.path("db");
    let out = a.get("json").map(PathBuf::from);
    let graph = db.join("graph");
    let t0 = Instant::now();
    let hours = |k: &str, d: f64| Duration::from_secs_f64(a.f(k, d) * 3600.0);
    let (life, every, hour) = (hours("hours", 24.0), hours("check-hours", 6.0), hours("report-hours", 1.0));
    // Room for the tree and half as much again (the file is sparse).  It had
    // 2^30 positions, two weeks from full on 30-Dec-2026.  A page keeps the
    // room of the file it opened: start this before the site when it grows.
    let room = {
        let maps = Maps::open_read_only(&graph).unwrap_or_else(|e| die(&e.to_string()));
        let n = View::new(&maps).len();
        (n + n / 2).max(1 << 31)
    };
    let percent = a.n("old-counts", 100) as i32;
    let create = |p: &Path| Shown::create(p, room).unwrap_or_else(|e| die(&format!("{}: {e}", p.display())));
    // With another rule than the file's, a new one: the readers keep the old
    // evals, all of one rule, until every new one is there.
    let place = a.get("values").map(PathBuf::from);
    let beside = place.as_ref().map(|p| p.with_extension("next"));
    let values = place.as_ref().map(|p| {
        let s = create(p);
        if !s.is_complete() || s.old_counts() == percent.max(100) {
            return (s, false);
        }
        let next = beside.as_ref().unwrap_or_else(|| unreachable!());
        if let Err(e) = std::fs::remove_file(next)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            die(&format!("{}: {e}", next.display()));
        }
        (create(next), true)
    });
    let file = values.as_ref().map(|v| &v.0);

    let rx = follow(db.clone());
    // Whatever is written while it reads the tree is read again afterwards.
    let old = Arc::new(OldNet::new(percent));
    let from_nothing = |graph: &Path, old: &OldNet| {
        let maps = Maps::open_read_only(graph).unwrap_or_else(|e| die(&e.to_string()));
        Live::new(load_ready(&view(&maps, old)))
    };
    let mut held = Held::default();
    let step = |live: &mut Live, held: &mut Held, cost: &mut Cost| -> Vec<Frame> {
        let Some((frames, newest)) = held.ready() else { return Vec::new() };
        let maps = applied(&graph, &newest);
        take(live, &view(&maps, &old), &frames, file.filter(|f| f.stamped().0 > 0), cost);
        frames
    };
    let mut live = from_nothing(&graph, &old);
    std::thread::sleep(Duration::from_secs(5));
    held.add(arrived(&rx));
    let mut cost = Cost::default();
    let frames = step(&mut live, &mut held, &mut cost);
    let root = {
        let maps = Maps::open_read_only(&graph).unwrap_or_else(|e| die(&e.to_string()));
        View::new(&maps)
            .lookup(&Key::of_canonical_fen(av2_rules::testkit::START_FEN).fingerprint())
            .unwrap_or_else(|| die("no start position"))
    };
    let at = |l: &Live| l.t.node(root.0).map(|i| l.val[i]).filter(|&x| x != NONE);
    let state = |l: &Live| {
        json!({"root": at(l), "nodes": l.t.nodes.len(), "no_value": l.inf.iter().filter(|x| !**x).count(), "groups": l.members.len(),
            "in_groups": l.members.values().map(Vec::len).sum::<usize>(), "largest_group": l.members.values().map(Vec::len).max()})
    };
    let age = || t0.elapsed().as_secs() as f64 / 3600.0;
    emit(
        &out,
        &json!({"stage": "start", "secs": t0.elapsed().as_secs(), "frames_while_reading": frames.len(),
            "catch_up_ms": cost.micros.iter().sum::<u64>() / 1000, "wrong": live.check(), "tree": state(&live)})
        .to_string(),
    );
    if let Some(file) = file {
        let t = Instant::now();
        let maps = Maps::open_read_only(&graph).unwrap_or_else(|e| die(&e.to_string()));
        let (mut entries, mut changed, mut endless) = (0u64, 0u64, 0u64);
        file.set_old_counts(old.percent());
        live.place_all(&view(&maps, &old), |id, e| {
            entries += u64::from(e.is_some());
            endless += u64::from(e.is_some_and(|e| e.plies == 999));
            changed += u64::from(file.put(id, e));
        });
        file.stamp(frames.last().map_or(1, |f| f.0), now());
        file.complete();
        if let (Some((_, true)), Some(from), Some(to)) = (&values, &beside, &place) {
            std::fs::rename(from, to).unwrap_or_else(|e| die(&format!("{}: {e}", to.display())));
        }
        emit(&out, &json!({"stage": "file", "entries": entries, "changed": changed, "on_no_search": endless, "secs": t.elapsed().as_secs(), "wrong": live.wrong_in(|id| file.get(id))}).to_string());
    }
    cost = Cost::default();
    let (mut checked, mut told) = (Instant::now(), Instant::now());
    // The first comparison comes soon: a mistake should not wait hours.
    let mut wait = every.min(hours("first-check-hours", 0.33));
    // The tree being read again beside this, and the frames since it began.
    let mut second: Option<(std::thread::JoinHandle<Live>, Vec<Frame>)> = None;
    while life.is_zero() || t0.elapsed() < life {
        std::thread::sleep(Duration::from_millis(300));
        if let Some(file) = file {
            file.stamp(file.stamped().0, now());
        }
        held.add(arrived(&rx));
        let frames = step(&mut live, &mut held, &mut cost);
        if let Some((_, since)) = &mut second {
            since.extend(frames);
        }
        if told.elapsed() >= hour {
            told = Instant::now();
            let total = cost.micros.iter().sum::<u64>() / 1000;
            emit(
                &out,
                &json!({"stage": "followed", "hours": age(), "frames": cost.frames, "positions_written": cost.written,
                    "positions_changed": cost.changed, "columns": "50 90 99 99.9 100 percent", "microseconds_a_frame": spread(&mut cost.micros),
                    "worked_out_a_frame": spread(&mut cost.looks), "all_ms": total, "largest_group_solved": cost.largest,
                    "most_groups_looked_at_for_the_order": cost.ordered, "entries": cost.entries.iter().sum::<u64>(),
                    "entries_a_frame": spread(&mut cost.entries), "microseconds_to_place_a_frame": spread(&mut cost.placing), "tree": state(&live)})
                .to_string(),
            );
            cost = Cost::default();
        }
        if second.is_none() && checked.elapsed() >= wait {
            let (graph, old) = (graph.clone(), old.clone());
            second = Some((std::thread::spawn(move || from_nothing(&graph, &old)), Vec::new()));
            checked = Instant::now();
        }
        if second.as_ref().is_some_and(|s| s.0.is_finished()) {
            let t = Instant::now();
            let (thread, mut since) = second.take().unwrap_or_else(|| unreachable!());
            let mut new = thread.join().unwrap_or_else(|_| die("the second reading failed"));
            // Whatever was written while it read is in the log, and whole.
            for _ in 0..2 {
                std::thread::sleep(QUIET);
                held.add(arrived(&rx));
            }
            if let Some((frames, newest)) = held.ready_at(true) {
                // Those before `newest` are whole; `newest` itself, once more
                // with the next one, and here the same for both.
                drop(applied(&graph, &newest));
                std::thread::sleep(QUIET);
                since.extend(frames);
            }
            let (mut later, mut missed) = (0, Vec::new());
            if let Some(last) = since.iter().map(|f| f.0).max() {
                // Both read the same state of whatever was written meanwhile.
                let maps = Maps::open_read_only(&graph).unwrap_or_else(|e| die(&e.to_string()));
                let still = Still::new(view(&maps, &old));
                take(&mut live, &still, &since, file, &mut Cost::default());
                take(&mut new, &still, &since, None, &mut Cost::default());
                // The writer goes on, so some positions around these hold a
                // frame after `last`, and the two trees do not read the same
                // ones: now both read all of them.  One with other data than
                // this tree has, and nothing later in it, is a change missed.
                let ids = around(&still, since.iter().flat_map(|f| f.1.iter().copied()));
                for id in live.stale(&still, &ids) {
                    let mut es = Vec::new();
                    still.children(PosId(id), &mut es);
                    let newest = es.iter().map(|e| still.core(e.child).version).chain([still.core(PosId(id)).version]).max();
                    if newest > Some(last) {
                        later += 1;
                    } else {
                        missed.push(id);
                    }
                }
                let all = [(last, ids)];
                take(&mut live, &still, &all, file, &mut Cost::default());
                take(&mut new, &still, &all, None, &mut Cost::default());
            }
            let (x, y) = (live.apart(&new), new.apart(&live));
            emit(
                &out,
                &json!({"stage": "compared", "hours": age(), "positions": y[0], "other_value": x[2], "other_data": x[3],
                    "which": live.differences(&new, 10), "missed": missed.len(), "which_missed": &missed[..missed.len().min(10)],
                    "with_a_later_frame": later,
                    "only_here_only_there": [x[1], y[1]], "wrong_here": live.check(), "wrong_there": new.check(),
                    "wrong_in_file": file.map(|f| new.wrong_in(|id| f.get(id))),
                    "root_here_there": [at(&live), at(&new)], "groups_here_there": [live.members.len(), new.members.len()],
                    "secs": t.elapsed().as_secs()})
                .to_string(),
            );
            wait = every;
        }
    }
    emit(&out, &json!({"stage": "end", "hours": age()}).to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_read_once_the_next_one_has_begun() {
        let f = |n: u64| (n, vec![n]);
        let of = |x: Option<(Vec<Frame>, Frame)>| x.map(|(a, b)| (a.iter().map(|f| f.0).collect::<Vec<_>>(), b.0));
        let mut h = Held::default();
        assert_eq!(of(h.ready_at(true)), None);
        h.add(vec![f(1), (2, vec![]), f(3)]);
        assert_eq!(of(h.ready_at(false)), Some((vec![1], 3)));
        assert_eq!(of(h.ready_at(false)), None, "3 may still lack its moves");
        h.add(vec![f(4)]);
        assert_eq!(of(h.ready_at(false)), Some((vec![3], 4)));
        // Nothing follows 4: it is read, and again after 5 has begun.
        assert_eq!(of(h.ready_at(true)), Some((vec![4], 4)));
        assert_eq!(of(h.ready_at(true)), None);
        h.add(vec![f(5)]);
        assert_eq!(of(h.ready_at(false)), None);
        h.add(vec![f(6)]);
        assert_eq!(of(h.ready_at(false)), Some((vec![4, 5], 6)));
    }
}
