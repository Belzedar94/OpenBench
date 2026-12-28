//! What an eval counts as that only the old net gave (jean_heibig and
//! math_god, 28-Dec-2026): that eval divided by 1.2.
//!
//! The new net's evals are lower where White is far ahead, so among old and
//! new evals the old ones looked better than they are, and fell when somebody
//! searched them.  The stored numbers stay as the engines gave them: a
//! [`View`](crate::View) that was given an [`OldNet`] reads them divided.
//! Only plain evals: mates, tablebase results and solved positions do not
//! change.

use av2_model::record::{F_NEW_NET, NO_CP};
use av2_model::{Core, GraphRead, PosId};

/// The largest plain eval (`av2_rules::bands::PLAIN_MAX`); above it are the
/// tablebase and mate bands.
const PLAIN_MAX: i16 = 8_999;

pub struct OldNet {
    /// 120: an old +12.00 counts as +10.00.
    percent: i32,
    /// The positions the new net searched before the writer marked them
    /// ([`F_NEW_NET`]), one bit each.
    seen: Vec<u64>,
}

impl OldNet {
    pub fn new(percent: i32) -> OldNet {
        OldNet { percent: percent.max(100), seen: Vec::new() }
    }

    pub fn mark(&mut self, id: u64) {
        let at = (id / 64) as usize;
        if self.seen.len() <= at {
            self.seen.resize(at + 1, 0);
        }
        self.seen[at] |= 1 << (id % 64);
    }

    /// The position `id`, searched by the new net with `budget` nodes: its eval
    /// is that net's unless an older, longer search is kept (EXP-2.6), and so
    /// are those of its moves that nobody searched.
    pub fn mark_search(&mut self, g: &dyn GraphRead, id: u64, budget: u64) -> bool {
        if g.ext(PosId(id)).is_some_and(|x| x.searched_exact > budget) {
            return false;
        }
        self.mark(id);
        if g.claims_on_edges() {
            return true; // a claim goes by the search that made it
        }
        let mut moves = Vec::new();
        g.children(PosId(id), &mut moves);
        for e in moves {
            if g.ext(e.child).is_none_or(|x| x.nodes_invested == 0) {
                self.mark(e.child.0);
            }
        }
        true
    }

    #[inline]
    pub fn is_old(&self, id: u64, stored: &Core) -> bool {
        stored.flags & F_NEW_NET == 0 && self.seen.get((id / 64) as usize).is_none_or(|w| w >> (id % 64) & 1 == 0)
    }

    /// What `v` counts as, rounded to the nearest.
    #[inline]
    pub fn counts(&self, v: i16) -> i16 {
        if v == NO_CP || v.unsigned_abs() > PLAIN_MAX as u16 {
            return v;
        }
        let x = i32::from(v) * 100;
        ((x + x.signum() * self.percent / 2) / self.percent) as i16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_evals_are_divided() {
        let o = OldNet::new(120);
        for (v, now) in
            [(1300, 1083), (-1300, -1083), (1200, 1000), (0, 0), (1, 1), (8_999, 7_499), (9_000, 9_000), (9_990, 9_990), (-9_990, -9_990)]
        {
            assert_eq!(o.counts(v), now, "{v}");
        }
        assert_eq!(o.counts(NO_CP), NO_CP);
        assert_eq!(OldNet::new(100).counts(1_234), 1_234);
        // Never another order.
        assert!((-8_999..8_999).all(|v| o.counts(v) <= o.counts(v + 1)));
    }

    #[test]
    fn a_position_is_old_until_the_new_net_searches_it() {
        let mut o = OldNet::new(120);
        let mut c = Core::default();
        assert!(o.is_old(700, &c));
        o.mark(700);
        assert!(!o.is_old(700, &c) && o.is_old(701, &c) && o.is_old(1 << 30, &c));
        c.flags |= F_NEW_NET;
        assert!(!o.is_old(701, &c));
    }
}
