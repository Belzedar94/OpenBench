//! av2-cut-off: which positions lie only below solved ones, so that a search
//! there cannot change the start position's value (Max, 28-Dec-2026).
//! Read-only, beside the live writer.
//!
//! ```text
//! av2-cut-off --db DIR --ids FILE [--cap N] [--minutes M]
//! ```
//!
//! `FILE`: a position number a line, with anything after it.  Prints the line
//! again with one word: `solved` (the position itself), `open` (a chain of
//! unsolved positions leads up to the start), `cut` (none does), `loose` (none
//! does, and one chain ends at a position without parents) or `far` (more than
//! N positions read).

use av2_model::{GraphRead, PosId};
use av2_store::mapped::Maps;
use av2_store::view::View;
use av2_tools::{Args, die};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

/// Climbs from many positions; what one climb learns serves the next.
struct Climb {
    known: HashMap<PosId, &'static str>,
    cap: usize,
    read: u64,
}

impl Climb {
    fn verdict(&mut self, g: &dyn GraphRead, start: PosId, id: PosId) -> &'static str {
        if !g.core(id).is_open() {
            return "solved";
        }
        // Depth first, the oldest parent first: the way the position came.
        let mut from: HashMap<PosId, PosId> = HashMap::new();
        let mut seen: HashSet<PosId> = HashSet::from([id]);
        let (mut stack, mut parents, mut loose) = (vec![id], Vec::new(), false);
        while let Some(p) = stack.pop() {
            match self.known.get(&p) {
                Some(&"open") => return self.open(&from, p),
                Some(&w) => {
                    loose |= w == "loose";
                    continue;
                }
                None => {}
            }
            if p == start {
                return self.open(&from, p);
            }
            if seen.len() > self.cap {
                return "far";
            }
            self.read += 1;
            parents.clear();
            g.parents(p, &mut parents);
            loose |= parents.is_empty();
            parents.sort_unstable_by(|a, b| b.cmp(a));
            parents.dedup();
            for &q in &parents {
                if g.core(q).is_open() && seen.insert(q) {
                    from.insert(q, p);
                    stack.push(q);
                }
            }
        }
        // Every unsolved position above was read, and none reaches the start.
        let w = if loose { "loose" } else { "cut" };
        self.known.extend(seen.into_iter().map(|p| (p, w)));
        w
    }

    /// The whole chain from `top` down to where the climb began is open.
    fn open(&mut self, from: &HashMap<PosId, PosId>, top: PosId) -> &'static str {
        let mut p = Some(top);
        while let Some(q) = p {
            self.known.insert(q, "open");
            p = from.get(&q).copied();
        }
        "open"
    }
}

fn main() {
    let a = Args::parse();
    let maps = Maps::open_read_only(&a.path("db").join("graph")).unwrap_or_else(|e| die(&e.to_string()));
    let v = View::new(&maps);
    let text = std::fs::read_to_string(a.path("ids")).unwrap_or_else(|e| die(&e.to_string()));
    let start_fen = av2_chess::start_fen();
    let start = (0..v.len().min(1_000))
        .map(PosId)
        .find(|&p| v.fen(p).as_deref() == Some(start_fen.as_str()))
        .unwrap_or_else(|| die("no start position"));
    let mut c = Climb { known: HashMap::new(), cap: a.n("cap", 100_000) as usize, read: 0 };
    let (begin, end) = (Instant::now(), Duration::from_secs(60 * a.n("minutes", 10)));
    let mut count: BTreeMap<&str, u64> = BTreeMap::new();
    for l in text.lines() {
        let Some(id) = l.split_whitespace().next().and_then(|w| w.parse().ok()).filter(|&i: &u64| i < v.len()) else { continue };
        if begin.elapsed() > end {
            *count.entry("no time").or_default() += 1;
            continue;
        }
        let w = c.verdict(&v, start, PosId(id));
        *count.entry(w).or_default() += 1;
        println!("{l} {w}");
    }
    eprintln!("{count:?} read {} in {:.1} s", c.read, begin.elapsed().as_secs_f64());
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::{Closure, Proof, Status};
    use av2_rules::testkit::Fixture;

    #[test]
    fn only_a_chain_of_unsolved_positions_counts() {
        let mut g = Fixture::new();
        let [top, won, below, deep, side, alone] = ["top", "won", "below", "deep", "side", "alone"].map(|n| g.named(n, false));
        g.closed(won, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(3), None, "");
        for (p, m, k) in [(top, "a2a3", won), (won, "a7a6", below), (below, "b2b3", deep), (top, "c2c3", side)] {
            g.edge(p, m, k);
        }
        let mut c = Climb { known: HashMap::new(), cap: 100, read: 0 };
        let of = |c: &mut Climb, id| c.verdict(&g.g, top, id);
        assert_eq!([won, deep, below, side, alone, top].map(|p| of(&mut c, p)), ["solved", "cut", "cut", "open", "loose", "open"]);
        // Another way up, through an unsolved position.
        g.edge(side, "a7a6", deep);
        let mut c = Climb { known: HashMap::new(), cap: 100, read: 0 };
        assert_eq!([below, deep].map(|p| c.verdict(&g.g, top, p)), ["cut", "open"]);
    }
}
