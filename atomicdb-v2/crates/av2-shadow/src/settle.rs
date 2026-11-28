//! When a difference counts.
//!
//! v2 follows v1 a few seconds behind, and either side can change between
//! two reads, so one differing comparison proves nothing.  A difference
//! **settles** when two attempts on the same position, at least
//! `settle_secs` apart, both differ, each side answered the same both times
//! (equal hashes), and v2 had, by the later attempt, applied everything v1
//! had when the earlier one was read (v2's cursor covers v1's ids of the
//! earlier read; checked when both are known).  Then v2 has caught up and
//! still holds something else: the difference is real.
//!
//! Outcomes per position and day:
//! - `same`: the latest attempt matched;
//! - `caught_up`: it differed earlier and matched later (v2 was behind);
//! - `settled`: as above (then classified);
//! - `moving`: it differs but never held still long enough (asked again by
//!   the next pass; not counted against the gate, reported).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::obs::Attempt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Same,
    CaughtUp,
    Settled,
    Moving,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Same => "same",
            Outcome::CaughtUp => "caught_up",
            Outcome::Settled => "settled",
            Outcome::Moving => "moving",
        }
    }
}

/// The outcome of one position's attempts (in time order) and, when it
/// settled, the index of the attempt that settles it (the later one).
pub fn settle(attempts: &[&Attempt], settle_secs: u64) -> (Outcome, Option<usize>) {
    let Some(last) = attempts.last() else { return (Outcome::Same, None) };
    if !last.differs() {
        let earlier = attempts.iter().any(|a| a.differs());
        return (if earlier { Outcome::CaughtUp } else { Outcome::Same }, None);
    }
    // Look for the latest pair (earlier, later) that settles.
    for j in (0..attempts.len()).rev() {
        let b = attempts[j];
        if !b.differs() {
            break;
        }
        for i in (0..j).rev() {
            let a = attempts[i];
            if !a.differs() {
                break;
            }
            if b.at_unix < a.at_unix + settle_secs {
                continue;
            }
            if a.v1_hash != b.v1_hash || a.v2_hash != b.v2_hash {
                continue;
            }
            let caught_up = match (&b.v2_ids, &a.v1_ids) {
                (Some(v2), Some(v1)) => v2.covers(v1),
                _ => true,
            };
            if caught_up {
                return (Outcome::Settled, Some(j));
            }
        }
    }
    (Outcome::Moving, None)
}

/// Group attempts by key, each group in time order.
pub fn by_key(attempts: &[Attempt]) -> BTreeMap<&str, Vec<&Attempt>> {
    let mut m: BTreeMap<&str, Vec<&Attempt>> = BTreeMap::new();
    for a in attempts {
        m.entry(a.key.as_str()).or_default().push(a);
    }
    for v in m.values_mut() {
        v.sort_by_key(|a| a.at_unix);
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obs::{Evidence, FieldDiff, Ids, Source};
    use serde_json::json;

    fn at(t: u64, differs: bool, h1: u64, h2: u64) -> Attempt {
        Attempt {
            key: "k".into(),
            source: Source::Random,
            pass: String::new(),
            at_unix: t,
            v1_ids: Some(Ids { edge: t, job: t, event: t, at_unix: t }),
            v2_ids: Some(Ids { edge: t - 5, job: t - 5, event: t - 5, at_unix: t }),
            v1_hash: h1,
            v2_hash: h2,
            body: false,
            diffs: if differs { vec![FieldDiff::new("row", "eval_cp", json!(1), json!(2))] } else { vec![] },
            evidence: Evidence::default(),
        }
    }

    #[test]
    fn outcomes() {
        let s = |v: &[Attempt]| settle(&v.iter().collect::<Vec<_>>(), 600).0;
        assert_eq!(s(&[at(1000, false, 1, 1)]), Outcome::Same);
        assert_eq!(s(&[at(1000, true, 1, 2), at(1700, false, 1, 1)]), Outcome::CaughtUp);
        assert_eq!(s(&[at(1000, true, 1, 2), at(1700, true, 1, 2)]), Outcome::Settled);
        // too close together
        assert_eq!(s(&[at(1000, true, 1, 2), at(1300, true, 1, 2)]), Outcome::Moving);
        // v1 moved in between
        assert_eq!(s(&[at(1000, true, 1, 2), at(1700, true, 3, 2)]), Outcome::Moving);
        // a single differing attempt
        assert_eq!(s(&[at(1000, true, 1, 2)]), Outcome::Moving);
        // settles on a later pair after moving
        assert_eq!(s(&[at(1000, true, 1, 2), at(1700, true, 3, 4), at(2400, true, 3, 4)]), Outcome::Settled);
        // v2 had not caught up with v1's earlier read
        let mut late = at(1700, true, 1, 2);
        late.v2_ids = Some(Ids { edge: 990, job: 990, event: 990, at_unix: 1700 });
        assert_eq!(s(&[at(1000, true, 1, 2), late]), Outcome::Moving);
    }
}
