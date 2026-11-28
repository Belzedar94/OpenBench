//! EXP-6.1: the landing record and its seeds, what stage (a) hands to the
//! climb (`av2_rules::climb::climb`).

use av2_model::{GraphRead, PosId};
use av2_rules::effects::ClosureSource;

/// `ingest.Landing`: computed with reads of the edges only, right after the
/// landed position is written.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Landing {
    pub pos: PosId,
    /// Every position this landing closed, in closure order.
    pub closed: Vec<PosId>,
    /// The parents of the closed positions other than the landed position
    /// and the closed positions themselves (the transpositions, CAS-1.4),
    /// distinct.
    pub others: Vec<PosId>,
    /// The parents of the landed position.
    pub parents: Vec<PosId>,
    /// CLM-3.1: the re-seeded children, then every other parent of each.
    pub audience: Vec<PosId>,
    /// CAS-4.1.
    pub source: ClosureSource,
}

impl Landing {
    /// `Landing.of(pos, closed_keys, reseeded)`.
    ///
    /// Order (no effect on values, spec EXP-6.1 "Determinism"): v1 reads
    /// `others`, `parents` and the audience from the database without an
    /// ORDER BY; v2 lists parents in parent-list order (the order the edges
    /// were added), `others` in closure order then parent order.  v1 keeps a
    /// parent twice in `parents` when two of its moves reach the position;
    /// v2's parent list holds it once.  The lists only seed the climb, whose
    /// first level is deduplicated (`dict.fromkeys`), so neither difference
    /// changes a value.
    pub fn of(g: &dyn GraphRead, pos: PosId, closed: &[PosId], reseeded: &[PosId], source: ClosureSource) -> Landing {
        let mut buf = Vec::new();
        let mut others = Vec::new();
        for &k in closed {
            buf.clear();
            g.parents(k, &mut buf);
            for &p in &buf {
                if p != pos && !closed.contains(&p) && !others.contains(&p) {
                    others.push(p);
                }
            }
        }
        let mut parents = Vec::new();
        g.parents(pos, &mut parents);
        let mut audience: Vec<PosId> = reseeded.to_vec();
        for &c in reseeded {
            buf.clear();
            g.parents(c, &mut buf);
            audience.extend(buf.iter().copied().filter(|&p| p != pos));
        }
        Landing { pos, closed: closed.to_vec(), others, parents, audience, source }
    }

    /// `[key, *closed, *others]`.
    pub fn cascade_seeds(&self) -> Vec<PosId> {
        let mut v = vec![self.pos];
        v.extend(&self.closed);
        v.extend(&self.others);
        v
    }

    /// `[key, *parents, *others, *audience]`.
    pub fn backed_seeds(&self) -> Vec<PosId> {
        let mut v = vec![self.pos];
        v.extend(&self.parents);
        v.extend(&self.others);
        v.extend(&self.audience);
        v
    }
}
