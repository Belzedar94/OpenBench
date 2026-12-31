//! What players say of endgames (jean_heibig, 29-Dec-2026): who wins, how
//! sure they are, and why.  Their notes climb the tree by themselves, once
//! for each level of certainty, beside the evals and never into them.

use super::StoreSite;
use crate::pages::notes::{MAX_MEN, RESULTS, ending, is_visitor, men, own_tags, short, takes};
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

/// The accounts whose notes come before all others, and the positions where
/// the next note helps most.
#[derive(Clone, Debug, Default)]
pub struct NoteRules {
    pub first: HashSet<String>,
    pub next: Vec<String>,
}

/// Who speaks before whom (jean_heibig, 30-Dec-2026): the accounts of
/// [`NoteRules::first`], then the trusted ones, then every account, then the
/// visitors without one.
#[derive(Debug, Default)]
pub struct Groups {
    pub first: HashSet<String>,
    pub trusted: HashSet<String>,
}

const GROUPS: u8 = 4;

impl Groups {
    fn of(&self, account: &str) -> u8 {
        if self.first.contains(account) {
            0
        } else if self.trusted.contains(account) {
            1
        } else {
            2 + u8::from(is_visitor(account))
        }
    }
}

/// What the notes say now.
#[derive(Debug, Default, PartialEq)]
pub struct Said {
    /// Open positions where two notes of the group that speaks differ, by
    /// key, with the group: no note counts there.
    pub flags: Vec<(String, u8)>,
    /// An open position: its result with the provable notes, with the
    /// confident ones too, and with all of them.
    pub at: HashMap<PosId, [Status; 3]>,
    /// An account: its notes on positions solved since, and the right ones.
    pub right: HashMap<String, (u32, u32)>,
    /// The notes it was worked out from (`MetaReader::notes_stamp`).
    pub of: (i64, i64),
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

/// What the positions of `todo`, new in `said`, decide above them.
fn climb(look: Look<'_>, said: &mut HashMap<PosId, Status>, mut todo: Vec<PosId>) {
    while let Some(id) = todo.pop() {
        let mut open = Vec::new();
        look(&mut |v| {
            let mut parents = Vec::new();
            v.parents(id, &mut parents);
            open = parents.into_iter().filter(|p| v.core(*p).is_open()).collect();
        });
        for p in open {
            if said.len() >= REACH {
                return;
            }
            if said.contains_key(&p) {
                continue;
            }
            let r = from_moves(look, p, said);
            if r.is_closed() {
                said.insert(p, r);
                todo.push(p);
            }
        }
    }
}

/// What `notes` say.  At one position the highest group with a note speaks;
/// what a group decides anywhere stands before the next group is heard.
pub fn measure(look: Look<'_>, notes: &[Note], groups: &Groups) -> Said {
    let mut out = Said::default();
    let mut open: HashMap<PosId, (u8, Vec<&Note>)> = HashMap::new();
    for n in notes {
        let mut at = None;
        look(&mut |v| at = StoreSite::lookup(v, &n.key).map(|id| (id, Status::from(v.core(id).status()))));
        match at {
            Some((id, Status::Unknown)) => {
                let g = groups.of(&n.account);
                let at = open.entry(id).or_insert((g, Vec::new()));
                if g < at.0 {
                    *at = (g, Vec::new());
                }
                if g == at.0 {
                    at.1.push(n);
                }
            }
            Some((_, real)) if real.is_closed() => {
                let r = out.right.entry(n.account.clone()).or_default();
                r.0 += 1;
                r.1 += u32::from(real.v1() == n.result);
            }
            _ => {}
        }
    }
    open.retain(|_, (g, notes)| {
        let one = notes.iter().all(|n| n.result == notes[0].result);
        if !one {
            out.flags.push((notes[0].key.clone(), *g));
        }
        one
    });
    out.flags.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    for (level, least) in [3u8, 2, 1].into_iter().enumerate() {
        let mut said: HashMap<PosId, Status> = HashMap::new();
        for g in 0..GROUPS {
            let mut new = Vec::new();
            for (&id, (_, notes)) in open.iter().filter(|(_, o)| o.0 == g && o.1.iter().any(|n| n.sure >= least)) {
                if let Entry::Vacant(e) = said.entry(id) {
                    e.insert(super::status_word(&notes[0].result));
                    new.push(id);
                }
            }
            climb(look, &mut said, new);
        }
        for (id, s) in said {
            out.at.entry(id).or_default()[level] = s;
        }
    }
    out
}

impl StoreSite {
    /// Notes on endgames, with the accounts that come first.
    pub fn with_notes(mut self, rules: NoteRules) -> StoreSite {
        self.notes = Some(rules);
        self
    }

    fn said(&self) -> Option<std::sync::Arc<Said>> {
        let first = self.notes.as_ref()?.first.clone();
        let (meta, reader) = (self.meta.clone()?, self.reader.clone());
        // A note that came, changed or went shows on the next page: the first
        // click saves an intuition, and what the player says after it must not
        // wait a minute (jean_heibig, 31-Dec-2026).
        let of = meta.notes_stamp().unwrap_or_default();
        let new = self.live.notes.peek().is_none_or(|s| s.of != of);
        let oldest = if new { Duration::ZERO } else { Duration::MAX };
        self.live.notes.get_within(FRESH, oldest, new, self.background, move || {
            let look = |f: &mut dyn FnMut(&dyn GraphRead)| reader.read(|v| f(v));
            let groups = Groups { first, trusted: meta.trusted().unwrap_or_default().into_iter().collect() };
            Said { of, ..measure(&look, &meta.notes(None).unwrap_or_default(), &groups) }
        })
    }

    /// The group of `account`, 0 the first to speak.
    fn note_group(&self, account: &str) -> u8 {
        let first = self.notes.as_ref().map(|r| r.first.clone()).unwrap_or_default();
        let trusted = self.meta.as_ref().and_then(|m| m.trusted().ok()).unwrap_or_default().into_iter().collect();
        Groups { first, trusted }.of(account)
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
        if let Some((_, g)) = said.flags.iter().find(|f| f.0 == key) {
            h = mix(h, 16 + u64::from(*g));
        }
        said.at.get(&id).map_or(h, |l| l.iter().fold(h, |h, s| mix(h, 1 + *s as u64)))
    }

    /// The position takes notes: open, in the tree, and one of [`takes`].
    pub(super) fn note_here(&self, key: &str) -> bool {
        self.notes.is_some()
            && self
                .reader
                .read(|v| Self::lookup(v, key).filter(|id| v.core(*id).is_open()).and_then(|id| v.fen(id)))
                .is_some_and(|f| takes(&f))
    }

    /// The first position after `after` in the list, and round, where `user`
    /// has no note yet: first the flags that a note of theirs can settle,
    /// then the list of the file.
    pub(super) fn note_after(&self, after: &str, user: &str) -> Option<String> {
        let m = self.meta.as_ref()?;
        let rules = self.notes.as_ref()?;
        let group = self.note_group(user);
        let flags = self.said().map(|s| s.flags.iter().filter(|f| group < f.1).map(|f| f.0.clone()).collect::<Vec<_>>());
        let list: Vec<String> = flags.unwrap_or_default().into_iter().chain(rules.next.iter().cloned()).collect();
        let at = list.iter().position(|k| k == after).map_or(0, |i| i + 1);
        let mut round = list[at..].iter().chain(&list[..at]).filter(|k| *k != after && self.note_here(k));
        round.find(|k| m.notes(Some(k)).is_ok_and(|rows| rows.iter().all(|n| n.account != user))).cloned()
    }

    pub(super) fn notes_view(&self, key: &str, fen: &str, closed: bool) -> Option<NotesView> {
        let rules = self.notes.as_ref()?;
        let said = self.said();
        let (few, takes) = (men(fen) <= MAX_MEN, takes(fen));
        let id = self.reader.read(|v| Self::lookup(v, key));
        let levels = said.as_ref().filter(|_| !closed).and_then(|s| s.at.get(&id?).copied());
        if !takes && levels.is_none() {
            return None;
        }
        let rows = if takes { self.meta.as_ref()?.notes(Some(key)).unwrap_or_default() } else { Vec::new() };
        // Visitors have no name: only how many of them say what.
        let (visitors, mut rows): (Vec<Note>, Vec<Note>) = rows.into_iter().partition(|n| is_visitor(&n.account));
        let visitors = RESULTS.map(|(s, _)| visitors.iter().filter(|n| super::status_word(&n.result) == s).count() as u32);
        rows.sort_by_cached_key(|n| (self.note_group(&n.account), std::cmp::Reverse(n.sure)));
        let flag = said.as_ref().is_some_and(|s| !closed && s.flags.iter().any(|f| f.0 == key));
        let row = |n: Note| NoteRow {
            right: said.as_ref().and_then(|s| s.right.get(&n.account).copied()),
            result: super::status_word(&n.result),
            account: n.account,
            sure: n.sure,
            tags: n.tags,
            why: n.why,
        };
        Some(NotesView {
            ask: takes && !closed,
            next: !rules.next.is_empty(),
            ending: if few { ending(fen) } else { String::new() },
            tags: if few { own_tags(fen) } else { Vec::new() },
            levels,
            flag,
            visitors,
            rows: rows.into_iter().map(row).collect(),
        })
    }

    /// The positions where notes of one group differ: key and men.
    pub(super) fn disagreements(&self) -> Vec<(String, String)> {
        let Some(said) = self.said() else { return Vec::new() };
        let fen = |k: &str| self.reader.read(|v| Self::lookup(v, k).and_then(|id| v.fen(id)));
        said.flags.iter().filter_map(|(k, _)| Some((k.clone(), short(&fen(k)?)))).collect()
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

    /// jean comes first, tom is trusted, bob and eve have an account.
    fn run(f: &Fixture, notes: &[Note]) -> Said {
        let of = |a: &str| HashSet::from([a.to_string()]);
        measure(&|look| look(&f.g), notes, &Groups { first: of("jean"), trusted: of("tom") })
    }

    #[test]
    fn a_note_climbs_once_for_each_level() {
        let (f, ids) = line();
        let s = run(&f, &[note(LAST, "bob", "WHITE_WIN", 2)]);
        let w = Some(&[Status::Unknown, Status::WhiteWin, Status::WhiteWin]);
        assert_eq!((s.at.get(&ids[2]), s.at.get(&ids[1])), (w, w), "one winning move is enough");
        // Black loses once every legal move loses, and only then.
        let only = av2_chess::legal_moves(&format!("{TOP} 0 1")).unwrap() == ["a8a7"];
        assert_eq!(s.at.get(&ids[0]), if only { w } else { None });
        // A draw below says nothing yet: White has other moves.
        let s = run(&f, &[note(LAST, "jean", "DRAW", 3)]);
        assert_eq!((s.at.len(), s.at[&ids[2]]), (1, [Status::Draw; 3]));
    }

    #[test]
    fn the_highest_group_speaks() {
        let (f, ids) = line();
        let all =
            [note(TOP, "t:x", "WHITE_WIN", 3), note(TOP, "bob", "DRAW", 3), note(TOP, "tom", "BLACK_WIN", 2), note(TOP, "jean", "DRAW", 1)];
        let last = |notes: &[Note]| run(&f, notes).at[&ids[0]];
        let (no, draw) = (Status::Unknown, Status::Draw);
        assert_eq!(last(&all), [no, no, draw], "even when it is less sure");
        assert_eq!(last(&all[..3]), [no, Status::BlackWin, Status::BlackWin]);
        assert_eq!(last(&all[..2]), [draw; 3]);
        assert_eq!(last(&all[..1]), [Status::WhiteWin; 3], "a visitor, when nobody else wrote");
        // What a higher group says below stands before a lower one's note.
        let s = run(&f, &[note(BELOW, "bob", "DRAW", 3), note(LAST, "tom", "WHITE_WIN", 3)]);
        assert_eq!(s.at[&ids[1]], [Status::WhiteWin; 3]);
        let s = run(&f, &[note(BELOW, "tom", "DRAW", 3), note(LAST, "bob", "WHITE_WIN", 3)]);
        assert_eq!(s.at[&ids[1]], [draw; 3]);
    }

    #[test]
    fn two_of_one_group_that_differ_raise_a_flag() {
        let (f, ids) = line();
        let two = [note(TOP, "bob", "WHITE_WIN", 3), note(TOP, "eve", "DRAW", 1)];
        let s = run(&f, &two);
        assert_eq!((s.at.len(), &s.flags), (0, &vec![(key(TOP), 2)]), "no note counts there");
        // The next group up settles it, and so do two that agree.
        let s = run(&f, &[two[0].clone(), two[1].clone(), note(TOP, "tom", "DRAW", 2)]);
        assert_eq!((s.at[&ids[0]], s.flags.len()), ([Status::Unknown, Status::Draw, Status::Draw], 0));
        let s = run(&f, &[two[0].clone(), note(TOP, "eve", "WHITE_WIN", 1)]);
        assert_eq!((s.at[&ids[0]], s.flags.len()), ([Status::WhiteWin; 3], 0));
        // A lower group does not.
        assert_eq!(run(&f, &[two[0].clone(), two[1].clone(), note(TOP, "t:x", "DRAW", 3)]).flags.len(), 1);
    }

    #[test]
    fn a_solved_position_says_who_was_right() {
        let (mut f, ids) = line();
        f.close(ids[0], av2_model::Status::Draw, Closure::Tb, Proof::None);
        let s = run(&f, &[note(TOP, "bob", "WHITE_WIN", 3), note(TOP, "eve", "DRAW", 1)]);
        assert!(s.at.is_empty() && s.flags.is_empty());
        assert_eq!((s.right["bob"], s.right["eve"]), ((1, 0), (1, 1)));
    }
}
