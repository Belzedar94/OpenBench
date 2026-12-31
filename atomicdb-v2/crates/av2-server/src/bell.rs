//! What a search changed, for the bell, in the evals the pages show.
//!
//! The pages show the evals of `av2_store::shown`, which `av2-shown` places
//! shortly after each frame; the writer knows only the stored ones, and the
//! two differ in about 7 % of the positions people ask for.  So the writer
//! hands each search that left its position open to [`Bell`], with the shown
//! value from before, and [`spawn`]'s thread logs the news
//! (`MetaOp::AnalysisNews`) once the shown evals hold that frame.  A restart
//! forgets the searches still waiting: seconds of them.
//!
//! The same thread looks at the positions people follow, every
//! [`FOLLOWED_EVERY`], and logs the ones that changed enough for one of them
//! (`MetaOp::FollowNews`).

use crate::people::{Ms, PeopleInput};
use av2_facts::meta::MetaOp;
use av2_model::{Core, GraphRead, Key, PosId};
use av2_projection::MetaReader;
use av2_projection::query::worth_telling;
use av2_store::Reader;
use av2_store::shown::Shown;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the thread looks.
pub const EVERY: Duration = Duration::from_secs(2);
/// How often the thread looks at the followed positions.
pub const FOLLOWED_EVERY: Duration = Duration::from_secs(60);
/// The searches kept while `av2-shown` is stopped; the oldest go first.
const KEPT: usize = 10_000;

/// A search somebody asked for that left its position open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finished {
    pub task: u64,
    pub pos: PosId,
    pub before: Option<i32>,
}

pub struct Bell {
    shown: Arc<Shown>,
    waiting: Mutex<VecDeque<(u64, Finished)>>,
}

/// The value the pages give a position, from White's side.
pub fn value(c: &Core) -> Option<i32> {
    av2_view::roots::value_of(c.status(), c.backed().map(i32::from), c.eval().map(i32::from))
}

impl Bell {
    pub fn new(shown: Arc<Shown>) -> Bell {
        Bell { shown, waiting: Mutex::default() }
    }

    /// The value shown now for the position whose stored row is `c`.
    pub fn shown(&self, pos: PosId, c: Core) -> Option<i32> {
        value(&self.shown.now().on(pos.0, c))
    }

    /// Frame `seq`, now committed, had these searches.
    pub fn committed(&self, seq: u64, finished: Vec<Finished>) {
        if finished.is_empty() {
            return;
        }
        let Ok(mut w) = self.waiting.lock() else { return };
        w.extend(finished.into_iter().map(|f| (seq, f)));
        while w.len() > KEPT {
            w.pop_front();
        }
    }

    /// The searches whose frame the shown evals already hold.
    pub fn ready(&self) -> Vec<Finished> {
        let (upto, _) = self.shown.now().stamped();
        let Ok(mut w) = self.waiting.lock() else { return Vec::new() };
        let n = w.iter().take_while(|(seq, _)| *seq <= upto).count();
        w.drain(..n).map(|(_, f)| f).collect()
    }

    /// The news of the searches that are ready (`reader` shows what the pages
    /// show).
    pub fn news(&self, reader: &Reader) -> Vec<MetaOp> {
        self.ready()
            .into_iter()
            .map(|f| {
                let c = reader.read(|g| g.core(f.pos));
                MetaOp::AnalysisNews {
                    task: f.task,
                    before: f.before,
                    after: value(&c),
                    status: c.status().v1().to_string(),
                    mate: mate(&c),
                }
            })
            .collect()
    }
}

/// A solved position's mate, in plies.
pub fn mate(c: &Core) -> Option<u16> {
    if c.is_open() { None } else { c.mate() }
}

/// The followed positions that changed enough for somebody who follows them.
pub fn followed(meta: &MetaReader, reader: &Reader) -> Vec<MetaOp> {
    let told = match meta.told() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("av2-bell: followed positions: {e}");
            return Vec::new();
        }
    };
    told.chunk_by(|a, b| a.key == b.key)
        .filter_map(|same| {
            let key = &same[0].key;
            let fp = Key::from_hex(key).ok()?.fingerprint();
            let c = reader.read(|g| g.lookup(&fp).map(|id| g.core(id)))?;
            let (value, status) = (value(&c), c.status().v1());
            let news = same.iter().any(|t| worth_telling((t.value, &t.status), (value, status), t.least));
            news.then(|| MetaOp::FollowNews { key: key.clone(), value, status: status.to_string() })
        })
        .collect()
}

/// How the thread hands an input to the writer.
pub type Submit = Box<dyn Fn(PeopleInput) + Send>;

/// Logs the news every [`EVERY`], until `stop`.  `reader` shows what the
/// pages show.
pub fn spawn(
    bell: Option<Arc<Bell>>,
    meta: Option<Arc<MetaReader>>,
    reader: Reader,
    submit: Submit,
    clock: impl Fn() -> Ms + Send + 'static,
    stop: Arc<AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("av2-bell".into()).spawn(move || {
        let mut looked = Instant::now();
        while !stop.load(Ordering::Acquire) {
            let mut news = bell.as_ref().map(|b| b.news(&reader)).unwrap_or_default();
            if looked.elapsed() >= FOLLOWED_EVERY {
                looked = Instant::now();
                news.extend(meta.iter().flat_map(|m| followed(m, &reader)));
            }
            for op in news {
                submit(PeopleInput::Meta { now: clock(), op });
            }
            std::thread::sleep(EVERY);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_waits_for_the_shown_evals_to_hold_its_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shown");
        let file = Shown::create(&path, 10).unwrap();
        file.stamp(4, 0);
        file.complete();
        let bell = Bell::new(Arc::new(Shown::open(&path).unwrap()));
        let f = |task| Finished { task, pos: PosId(1), before: None };
        bell.committed(4, vec![f(1)]);
        bell.committed(5, vec![f(2), f(3)]);
        bell.committed(6, vec![f(4)]);
        assert_eq!(bell.ready(), [f(1)]);
        assert_eq!(bell.ready(), []);
        file.stamp(5, 0);
        assert_eq!(bell.ready(), [f(2), f(3)]);
    }
}
