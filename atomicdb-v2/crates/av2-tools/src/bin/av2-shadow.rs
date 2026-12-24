//! av2-shadow: the evals by the approved minimax (jean, 24-Dec-2026), kept
//! exact on the live tree's real changes, beside the writer and read-only.
//!
//! ```text
//! av2-shadow --db DIR [--hours 24] [--check-hours 6] [--json OUT]
//! ```
//!
//! It reads the tree once, then follows the log: every frame names the
//! positions it wrote, and [`Live::refresh`] reads those again.  Every
//! `--check-hours` it reads the whole tree from nothing and compares every
//! value.  It writes nothing but its report, and ends after `--hours`.

use av2_model::{BlobRef, Claim, Core, Edge, Ext, Fingerprint, GraphRead, Key, PosId};
use av2_projection::LogTail;
use av2_projection::tail::TailError;
use av2_store::layout::F_CORE;
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::minimax::{Live, NONE, load_ready};
use av2_tools::{Args, die, emit};
use serde_json::json;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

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

/// The graph with these frames in it: a frame is in the log before the writer
/// puts it into the files, and every record it wrote carries its number.
fn applied(graph: &Path, frames: &[Frame]) -> Maps {
    for _ in 0..600 {
        let maps = Maps::open_read_only(graph).unwrap_or_else(|e| die(&e.to_string()));
        let v = View::new(&maps);
        let there = |f: &Frame| f.1.iter().all(|&id| v.core_bytes(id).is_some_and(|b| Core::decode(b).version >= f.0));
        if frames.iter().rev().take(3).all(there) {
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
    fn new(maps: &'a Maps) -> Still<'a> {
        Still {
            v: View::new(maps),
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
}

fn spread(x: &mut [u64]) -> [u64; 5] {
    x.sort_unstable();
    [500, 900, 990, 999, 1000].map(|q| x.get((x.len() * q / 1000).min(x.len().saturating_sub(1))).copied().unwrap_or(0))
}

fn take(live: &mut Live, g: &impl GraphRead, frames: &[Frame], cost: &mut Cost) {
    for f in frames {
        let t = Instant::now();
        cost.changed += live.refresh(g, &f.1) as u64;
        cost.micros.push(t.elapsed().as_micros() as u64);
        cost.looks.push(live.looks);
        cost.frames += 1;
        cost.written += f.1.len() as u64;
        cost.largest = cost.largest.max(live.largest);
        cost.ordered = cost.ordered.max(live.ordered);
    }
}

fn main() {
    let a = Args::parse();
    let db = a.path("db");
    let out = a.get("json").map(PathBuf::from);
    let graph = db.join("graph");
    let t0 = Instant::now();
    let hours = |k: &str, d: f64| Duration::from_secs_f64(a.f(k, d) * 3600.0);
    let (life, every, hour) = (hours("hours", 24.0), hours("check-hours", 6.0), hours("report-hours", 1.0));

    let rx = follow(db.clone());
    // Whatever is written while it reads the tree is read again afterwards.
    let fresh = || -> (Live, Vec<Frame>) {
        let maps = Maps::open_read_only(&graph).unwrap_or_else(|e| die(&e.to_string()));
        let live = Live::new(load_ready(&View::new(&maps)));
        std::thread::sleep(Duration::from_secs(5));
        (live, arrived(&rx))
    };
    let step = |live: &mut Live, frames: &[Frame], cost: &mut Cost| {
        if !frames.is_empty() {
            let maps = applied(&graph, frames);
            take(live, &View::new(&maps), frames, cost);
        }
    };
    let (mut live, frames) = fresh();
    let mut cost = Cost::default();
    step(&mut live, &frames, &mut cost);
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
    cost = Cost::default();
    let (mut checked, mut told) = (Instant::now(), Instant::now());
    // The first comparison comes soon: a mistake should not wait hours.
    let mut wait = every.min(hours("first-check-hours", 0.33));
    while t0.elapsed() < life {
        std::thread::sleep(Duration::from_secs(1));
        step(&mut live, &arrived(&rx), &mut cost);
        if told.elapsed() >= hour || checked.elapsed() >= wait {
            told = Instant::now();
            let total = cost.micros.iter().sum::<u64>() / 1000;
            emit(
                &out,
                &json!({"stage": "followed", "hours": age(), "frames": cost.frames, "positions_written": cost.written,
                    "positions_changed": cost.changed, "columns": "50 90 99 99.9 100 percent", "microseconds_a_frame": spread(&mut cost.micros),
                    "worked_out_a_frame": spread(&mut cost.looks), "all_ms": total, "largest_group_solved": cost.largest,
                    "most_groups_looked_at_for_the_order": cost.ordered, "tree": state(&live)})
                .to_string(),
            );
            cost = Cost::default();
        }
        if checked.elapsed() >= wait {
            let t = Instant::now();
            let (mut new, frames) = fresh();
            if !frames.is_empty() {
                let maps = applied(&graph, &frames);
                let still = Still::new(&maps);
                take(&mut live, &still, &frames, &mut cost);
                take(&mut new, &still, &frames, &mut Cost::default());
            }
            let (x, y) = (live.apart(&new), new.apart(&live));
            emit(
                &out,
                &json!({"stage": "compared", "hours": age(), "positions": y[0], "other_value": x[2], "other_data": x[3],
                    "only_here_only_there": [x[1], y[1]], "wrong_here": live.check(), "wrong_there": new.check(),
                    "root_here_there": [at(&live), at(&new)], "groups_here_there": [live.members.len(), new.members.len()],
                    "secs": t.elapsed().as_secs()})
                .to_string(),
            );
            checked = Instant::now();
            wait = every;
        }
    }
    emit(&out, &json!({"stage": "end", "hours": age()}).to_string());
}
