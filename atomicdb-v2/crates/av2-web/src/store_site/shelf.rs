//! The proofs that people click through (`proof/<key>/`; math_god,
//! 31-Dec-2026).  A stored proof is small because it holds only the winner's
//! moves, as numbers: to say what it plays somewhere it has to be walked
//! whole (`av2_prepare::provari_walk`).  So the first click unpacks it, and it
//! stays here while somebody looks at it.

use crate::read::{PROOF_OPENS_MOST, ProofLook, ProofMove, ProofSeen};
use av2_prepare::provari_walk::{Walked, walk};
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

/// Positions with the winner to move of all proofs on the shelf: the walk of
/// a million takes about 700 MB, and less stays.
const ROOM: usize = 3_000_000;
/// A proof that nobody clicked for this long goes.
const IDLE: Duration = Duration::from_secs(30 * 60);
/// Proofs that may wait to be unpacked, one at a time.
const WAITING: usize = 4;

pub type Tables = Arc<av2_tb::Tablebases>;

pub enum Opened {
    Here(Arc<Walked>),
    /// Being unpacked, or in the row for it.
    Soon,
    Never(String),
}

struct Kept {
    blob: u64,
    last: Instant,
    /// `None` until it is unpacked.
    what: Option<Result<Arc<Walked>, String>>,
}

#[derive(Default)]
pub struct Shelf {
    kept: Mutex<Vec<Kept>>,
    turn: Mutex<()>,
    sweeper: Once,
}

impl Shelf {
    fn kept(&self) -> MutexGuard<'_, Vec<Kept>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sweep(&self) {
        self.kept().retain(|k| k.what.is_none() || k.last.elapsed() < IDLE);
    }

    /// Lets the idle ones go also when nobody clicks any more.
    fn keep_sweeping(self: &Arc<Self>) {
        self.sweeper.call_once(|| {
            let shelf = Arc::downgrade(self);
            let sweep = move || {
                while let Some(s) = shelf.upgrade() {
                    s.sweep();
                    drop(s);
                    std::thread::sleep(Duration::from_secs(60));
                }
            };
            let _ = std::thread::Builder::new().name("proof-sweeper".into()).spawn(sweep);
        });
    }

    /// The proof in `blob`; the first call unpacks what `read` returns, on a
    /// thread of its own.
    pub fn open(self: &Arc<Self>, blob: u64, tables: Option<Tables>, read: impl FnOnce() -> Option<Vec<u8>> + Send + 'static) -> Opened {
        self.keep_sweeping();
        let mut kept = self.kept();
        if let Some(k) = kept.iter_mut().find(|k| k.blob == blob) {
            k.last = Instant::now();
            return match &k.what {
                None => Opened::Soon,
                Some(Ok(w)) => Opened::Here(w.clone()),
                Some(Err(e)) => Opened::Never(e.clone()),
            };
        }
        if kept.iter().filter(|k| k.what.is_none()).count() >= WAITING {
            return Opened::Soon;
        }
        kept.push(Kept { blob, last: Instant::now(), what: None });
        drop(kept);
        let shelf = self.clone();
        let started = std::thread::Builder::new().name("proof-shelf".into()).spawn(move || {
            let _turn = shelf.turn.lock().unwrap_or_else(|e| e.into_inner());
            let unpack = || {
                let bytes = read().ok_or("the proof is not stored")?;
                let probe = |fen: &str, men: usize| tables.as_ref().and_then(|t| t.probe_wdl_en_passant(fen, men));
                walk(&bytes, tables.is_some().then_some(&probe), 2 * PROOF_OPENS_MOST as usize)
            };
            let what = std::panic::catch_unwind(std::panic::AssertUnwindSafe(unpack)).unwrap_or_else(|_| Err("the walk panicked".into()));
            shelf.put(blob, what.map(Arc::new));
        });
        if started.is_err() {
            self.kept().retain(|k| k.blob != blob);
        }
        Opened::Soon
    }

    /// The oldest ones make room for the new one.
    fn put(&self, blob: u64, what: Result<Arc<Walked>, String>) {
        if let Err(e) = &what {
            eprintln!("av2-web: proof {blob} cannot be opened: {e}");
        }
        let mut kept = self.kept();
        let Some(k) = kept.iter_mut().find(|k| k.blob == blob) else { return };
        (k.last, k.what) = (Instant::now(), Some(what));
        kept.sort_by_key(|k| std::cmp::Reverse(k.last));
        let mut room = 0;
        kept.retain(|k| {
            room += if let Some(Ok(w)) = &k.what { w.distinct() } else { 0 };
            k.blob == blob || k.what.is_none() || room <= ROOM
        });
    }
}

/// What the proof plays after `play` (UCI moves from its position).
pub fn look(proof: &Walked, play: &[&str]) -> ProofLook {
    let no = |why: &str| ProofLook::No(why.into());
    let mut seen = ProofSeen { fen: proof.root_fen(), ..Default::default() };
    let Some(mut at) = proof.see(&seen.fen) else { return no("This proof cannot be opened here. You can still download it.") };
    for mv in play {
        let Some(m) = at.moves.into_iter().find(|m| m.uci == *mv) else { return no("The proof does not have this line.") };
        let Some(next) = proof.see(&m.fen) else { return no("The proof does not have this line.") };
        seen.line.push(m.san);
        (seen.fen, at) = (m.fen, next);
    }
    (seen.winner_to_move, seen.length, seen.table) = (at.winner_to_move, at.length, at.table);
    seen.moves = at.moves.into_iter().map(|m| ProofMove { uci: m.uci, san: m.san, length: m.length }).collect();
    ProofLook::Seen(seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proof() -> Vec<u8> {
        std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../av2-prepare/tests/fixtures/provari/turned-v3.pvr")).unwrap()
    }

    fn wait(shelf: &Arc<Shelf>, blob: u64, bytes: fn() -> Option<Vec<u8>>) -> Result<Arc<Walked>, String> {
        for _ in 0..600 {
            match shelf.open(blob, None, bytes) {
                Opened::Here(w) => return Ok(w),
                Opened::Never(e) => return Err(e),
                Opened::Soon => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        panic!("never opened")
    }

    #[test]
    fn a_proof_is_unpacked_once_and_stays() {
        let shelf = Arc::new(Shelf::default());
        assert!(matches!(shelf.open(7, None, || Some(proof())), Opened::Soon));
        let first = wait(&shelf, 7, || panic!("it is on its way")).unwrap();
        assert_eq!(first.moves, 8);
        assert!(Arc::ptr_eq(&first, &wait(&shelf, 7, || panic!("it is here")).unwrap()));
        assert!(wait(&shelf, 8, || None).is_err_and(|e| e.contains("not stored")));
        assert!(wait(&shelf, 9, || Some(b"{}\n".to_vec())).is_err());
        assert_eq!(shelf.kept().len(), 3);
    }

    #[test]
    fn only_a_few_wait_and_the_old_ones_go() {
        let shelf = Arc::new(Shelf::default());
        {
            let _turn = shelf.turn.lock().unwrap();
            for blob in 0..9 {
                assert!(matches!(shelf.open(blob, None, || Some(proof())), Opened::Soon));
            }
            assert_eq!(shelf.kept().len(), WAITING);
        }
        for blob in 0..WAITING as u64 {
            wait(&shelf, blob, || None).unwrap();
        }
        for k in shelf.kept().iter_mut() {
            k.last = Instant::now().checked_sub(IDLE).unwrap();
        }
        shelf.sweep();
        assert!(shelf.kept().is_empty());
    }
}
