//! What players say of endgames (jean_heibig, 29-Dec-2026): who wins, how
//! sure they are, and why.  Their notes climb the tree by themselves, once
//! for each level of certainty, beside the evals and never into them.

use super::StoreSite;
use crate::pages::notes::{MAX_MEN, ending, men, own_tags};
use crate::read::{NoteRow, NotesView, Status};
use av2_model::{GraphRead, PosId};
use av2_projection::query::Note;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// How often what the notes say is worked out again.
const FRESH: Duration = Duration::from_secs(60);
/// The most positions that one level may reach above its notes.
const REACH: usize = 20_000;

/// Whose notes count, and the positions where the next one helps most.
#[derive(Clone, Debug, Default)]
pub struct NoteRules {
    pub count: HashSet<String>,
    pub next: Vec<String>,
}

/// What the notes say now.
#[derive(Debug, Default, PartialEq)]
pub struct Said {
    /// An open position: its result with the provable notes, with the
    /// confident ones too, and with all of them.
    pub at: HashMap<PosId, [Status; 3]>,
    /// An account: its notes on positions solved since, and the right ones.
    pub right: HashMap<String, (u32, u32)>,
}

/// One look at the graph: the store runs it again when a batch came between.
type Look<'a> = &'a dyn Fn(&mut dyn FnMut(&dyn GraphRead));

/// What follows for a position from its moves: `Unknown` while a move that
/// could change the result says nothing.
fn from_moves(look: Look<'_>, id: PosId, said: &HashMap<PosId, Status>) -> Status {
    let mut found = (Status::Unknown, None);
    look(&mut |v| {
        let white = !v.core(id).black_to_move();
        let win = Status::win_for(white);
        let mut edges = Vec::new();
        v.children(id, &mut edges);
        let results: Vec<Status> = edges
            .iter()
            .map(|e| match Status::from(v.core(e.child).status()) {
                Status::Unknown => said.get(&e.child).copied().unwrap_or_default(),
                real => real,
            })
            .collect();
        found = if results.contains(&win) {
            (win, None)
        } else if results.is_empty() || results.contains(&Status::Unknown) {
            (Status::Unknown, None)
        } else {
            let r = if results.contains(&Status::Draw) { Status::Draw } else { Status::win_for(!white) };
            (r, Some((v.fen(id).unwrap_or_default(), results.len())))
        };
    });
    match found {
        // No win for the side to move: every legal move has to be there.
        (r, Some((fen, there))) => match av2_chess::legal_moves(&fen) {
            Ok(m) if m.len() <= there => r,
            _ => Status::Unknown,
        },
        (r, None) => r,
    }
}

/// The notes at their positions, and what they decide above them.
fn climb(look: Look<'_>, mut said: HashMap<PosId, Status>) -> HashMap<PosId, Status> {
    let mut todo: Vec<PosId> = said.keys().copied().collect();
    while let Some(id) = todo.pop() {
        let mut open = Vec::new();
        look(&mut |v| {
            let mut parents = Vec::new();
            v.parents(id, &mut parents);
            open = parents.into_iter().filter(|p| v.core(*p).is_open()).collect();
        });
        for p in open {
            if said.len() >= REACH {
                return said;
            }
            if said.contains_key(&p) {
                continue;
            }
            let r = from_moves(look, p, &said);
            if r.is_closed() {
                said.insert(p, r);
                todo.push(p);
            }
        }
    }
    said
}

/// What `notes` say, with those of the accounts in `count` climbing.
pub fn measure(look: Look<'_>, notes: &[Note], count: &HashSet<String>) -> Said {
    let mut out = Said::default();
    let mut open: Vec<(PosId, &Note)> = Vec::new();
    for n in notes {
        let mut at = None;
        look(&mut |v| at = StoreSite::lookup(v, &n.key).map(|id| (id, Status::from(v.core(id).status()))));
        match at {
            Some((id, Status::Unknown)) if count.contains(&n.account) => open.push((id, n)),
            Some((_, real)) if real.is_closed() => {
                let r = out.right.entry(n.account.clone()).or_default();
                r.0 += 1;
                r.1 += u32::from(real.v1() == n.result);
            }
            _ => {}
        }
    }
    for (level, least) in [3u8, 2, 1].into_iter().enumerate() {
        // At one position the surest note speaks; two as sure that differ
        // say nothing.
        let mut seeds: HashMap<PosId, (u8, Status)> = HashMap::new();
        for &(id, n) in open.iter().filter(|(_, n)| n.sure >= least) {
            let new = (n.sure, super::status_word(&n.result));
            match seeds.entry(id) {
                Entry::Vacant(e) => {
                    e.insert(new);
                }
                Entry::Occupied(mut e) => {
                    let old = *e.get();
                    if old.0 < new.0 {
                        e.insert(new);
                    } else if old.0 == new.0 && old.1 != new.1 {
                        e.insert((old.0, Status::Unknown));
                    }
                }
            }
        }
        let seeds = seeds.into_iter().filter(|(_, (_, s))| s.is_closed()).map(|(id, (_, s))| (id, s)).collect();
        for (id, s) in climb(look, seeds) {
            out.at.entry(id).or_default()[level] = s;
        }
    }
    out
}

impl StoreSite {
    /// Notes on endgames; those of the accounts of `rules` climb the tree.
    pub fn with_notes(mut self, rules: NoteRules) -> StoreSite {
        self.notes = Some(rules);
        self
    }

    fn said(&self) -> Option<std::sync::Arc<Said>> {
        let count = self.notes.as_ref()?.count.clone();
        let (meta, reader) = (self.meta.clone()?, self.reader.clone());
        self.live.notes.get(FRESH, false, self.background, move || {
            let look = |f: &mut dyn FnMut(&dyn GraphRead)| reader.read(|v| f(v));
            measure(&look, &meta.notes(None).unwrap_or_default(), &count)
        })
    }

    /// Changes when a note changes the page of the position.
    pub(super) fn notes_version(&self, key: &str) -> u64 {
        let Some(m) = self.meta.as_ref().filter(|_| self.notes.is_some()) else { return 0 };
        let mix = |h: u64, x: u64| (h ^ x).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let rows = m.notes(Some(key)).unwrap_or_default();
        let mut h = rows.iter().fold(rows.len() as u64, |h, n| mix(h, n.updated as u64));
        let (Some(said), Some(id)) = (self.said(), self.reader.read(|v| Self::lookup(v, key))) else { return h };
        // "right in 12 of 14" moves when a position elsewhere is solved.
        for (all, right) in rows.iter().filter_map(|n| said.right.get(&n.account)) {
            h = mix(h, u64::from(*all) << 32 | u64::from(*right));
        }
        said.at.get(&id).map_or(h, |l| l.iter().fold(h, |h, s| mix(h, 1 + *s as u64)))
    }

    /// The position takes notes: open, in the tree, with few men.
    pub(super) fn note_here(&self, key: &str) -> bool {
        self.notes.is_some()
            && self
                .reader
                .read(|v| Self::lookup(v, key).filter(|id| v.core(*id).is_open()).and_then(|id| v.fen(id)))
                .is_some_and(|f| men(&f) <= MAX_MEN)
    }

    /// The first position after `after` in the list, and round, where `user`
    /// has no note yet.
    pub(super) fn note_after(&self, after: &str, user: &str) -> Option<String> {
        let list = &self.notes.as_ref()?.next;
        let m = self.meta.as_ref()?;
        let at = list.iter().position(|k| k == after).map_or(0, |i| i + 1);
        let mut round = list[at..].iter().chain(&list[..at]).filter(|k| *k != after && self.note_here(k));
        round.find(|k| m.notes(Some(k)).is_ok_and(|rows| rows.iter().all(|n| n.account != user))).cloned()
    }

    pub(super) fn notes_view(&self, key: &str, fen: &str, closed: bool) -> Option<NotesView> {
        let rules = self.notes.as_ref()?;
        let said = self.said();
        let few = men(fen) <= MAX_MEN;
        let id = self.reader.read(|v| Self::lookup(v, key));
        let levels = said.as_ref().filter(|_| !closed).and_then(|s| s.at.get(&id?).copied());
        if !few && levels.is_none() {
            return None;
        }
        let mut rows = if few { self.meta.as_ref()?.notes(Some(key)).unwrap_or_default() } else { Vec::new() };
        rows.sort_by_key(|n| std::cmp::Reverse(n.sure));
        let row = |n: Note| NoteRow {
            right: said.as_ref().and_then(|s| s.right.get(&n.account).copied()),
            result: super::status_word(&n.result),
            account: n.account,
            sure: n.sure,
            tags: n.tags,
            why: n.why,
        };
        Some(NotesView {
            ask: few && !closed,
            next: !rules.next.is_empty(),
            ending: if few { ending(fen) } else { String::new() },
            tags: if few { own_tags(fen) } else { Vec::new() },
            levels,
            rows: rows.into_iter().map(row).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::{Closure, Key, Proof};
    use av2_rules::testkit::Fixture;

    // Black's only move is Ka7; White has many.
    const TOP: &str = "k7/2K5/8/8/8/8/7P/8 b - -";
    const BELOW: &str = "8/k1K5/8/8/8/8/7P/8 w - -";
    const LAST: &str = "8/k1K5/8/8/8/7P/8/8 b - -";

    fn key(fen: &str) -> String {
        Key::of_canonical_fen(&format!("{fen} 0 1")).to_hex()
    }

    fn note(fen: &str, account: &str, result: &str, sure: u8) -> Note {
        Note { key: key(fen), account: account.into(), result: result.into(), sure, tags: vec![], why: String::new(), updated: 1 }
    }

    fn line() -> (Fixture, [PosId; 3]) {
        let mut f = Fixture::new();
        let ids = [TOP, BELOW, LAST].map(|p| f.pos(&format!("{p} 0 1")));
        f.edge(ids[0], "a8a7", ids[1]);
        f.edge(ids[1], "h2h3", ids[2]);
        (f, ids)
    }

    fn run(f: &Fixture, notes: &[Note], count: &[&str]) -> Said {
        measure(&|look| look(&f.g), notes, &count.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn a_note_climbs_once_for_each_level() {
        let (f, ids) = line();
        let s = run(&f, &[note(LAST, "jean", "WHITE_WIN", 2)], &["jean"]);
        let w = Some(&[Status::Unknown, Status::WhiteWin, Status::WhiteWin]);
        assert_eq!((s.at.get(&ids[2]), s.at.get(&ids[1])), (w, w), "one winning move is enough");
        // Black loses once every legal move loses, and only then.
        let only = av2_chess::legal_moves(&format!("{TOP} 0 1")).unwrap() == ["a8a7"];
        assert_eq!(s.at.get(&ids[0]), if only { w } else { None });
        // A draw below says nothing yet: White has other moves.
        let s = run(&f, &[note(LAST, "jean", "DRAW", 3)], &["jean"]);
        assert_eq!((s.at.len(), s.at[&ids[2]]), (1, [Status::Draw; 3]));
        // The note of somebody else stays where it is written.
        assert!(run(&f, &[note(LAST, "bob", "WHITE_WIN", 3)], &["jean"]).at.is_empty());
    }

    #[test]
    fn the_surest_note_speaks_and_two_as_sure_that_differ_do_not() {
        let (f, ids) = line();
        let s = run(&f, &[note(TOP, "a", "WHITE_WIN", 1), note(TOP, "b", "DRAW", 2)], &["a", "b"]);
        assert_eq!(s.at[&ids[0]], [Status::Unknown, Status::Draw, Status::Draw]);
        assert!(run(&f, &[note(TOP, "a", "WHITE_WIN", 1), note(TOP, "b", "DRAW", 1)], &["a", "b"]).at.is_empty());
    }

    #[test]
    fn a_solved_position_says_who_was_right() {
        let (mut f, ids) = line();
        f.close(ids[0], av2_model::Status::Draw, Closure::Tb, Proof::None);
        let s = run(&f, &[note(TOP, "a", "WHITE_WIN", 3), note(TOP, "b", "DRAW", 1)], &["a"]);
        assert!(s.at.is_empty());
        assert_eq!((s.right["a"], s.right["b"]), ((1, 0), (1, 1)));
    }
}
