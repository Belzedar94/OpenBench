//! What an eval counts as that only the old net gave (jean_heibig and
//! math_god, 28-Dec-2026): that eval divided by 1.2.
//!
//! The new net's evals are lower where White is far ahead, so among old and
//! new evals the old ones looked better than they are, and fell when somebody
//! searched them.  The stored numbers stay as the engines gave them; they are
//! divided as they are read: by whoever works out the shown evals, and by the
//! readers of these, which find the number in their file ([`crate::shown`]).
//! Only plain evals: mates, tablebase results and solved positions do not
//! change.

use av2_model::Core;
pub use av2_model::nets::counts;

pub struct OldNet {
    percent: i32,
    /// The positions the new net searched before the writer marked them, one
    /// bit each.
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

    /// `flag`: `F_NEW_NET` for its eval, `F_NEW_LINES` for the lines it keeps.
    #[inline]
    pub fn is_old(&self, id: u64, stored: &Core, flag: u16) -> bool {
        stored.flags & flag == 0 && self.seen.get((id / 64) as usize).is_none_or(|w| w >> (id % 64) & 1 == 0)
    }

    pub fn percent(&self) -> i32 {
        self.percent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::record::{F_NEW_LINES, F_NEW_NET};

    #[test]
    fn a_position_is_old_until_the_new_net_searches_it() {
        let mut o = OldNet::new(120);
        let mut c = Core::default();
        assert!(o.is_old(700, &c, F_NEW_NET));
        o.mark(700);
        assert!(!o.is_old(700, &c, F_NEW_NET) && o.is_old(701, &c, F_NEW_NET) && o.is_old(1 << 30, &c, F_NEW_NET));
        c.flags |= F_NEW_NET;
        assert!(!o.is_old(701, &c, F_NEW_NET) && o.is_old(701, &c, F_NEW_LINES));
    }
}
