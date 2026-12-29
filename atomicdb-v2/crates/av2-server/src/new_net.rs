//! Marks the evals the new net gave before the writer kept that by itself
//! (`F_NEW_NET`, `F_NEW_LINES`, `av2_store::old_net`; 28-Dec-2026, one-off).
//!
//! Input: a file in `<home>/ladder-backfill/` with `id budget nodes...` a
//! line: what the new net searched, the largest budget of each position and
//! the nodes of each search, named in
//! `POST /admin/new-net?file=NAME[&dry=1][&chunk=N][&pause_ms=N]` on the
//! service listener.  A position's eval is marked when one of these searches
//! gave it; its lines when the search they come from is one of these, and then
//! also its moves that nobody searched and that these lines name with the
//! number they still have.
//! What to mark is worked out on the committed graph; the writer marks a
//! record only if nothing wrote it since, in an earlier batch or in the same
//! one.  A second pass marks nothing.

use crate::ladder_backfill::parse_query;
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_model::record::{F_NEW_LINES, F_NEW_NET};
use av2_model::{BlobRef, Core, GraphRead, GraphWrite, PosId};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub positions: u64,
    /// The stored eval is of an older, longer search (EXP-2.6).
    pub longer_old_search: u64,
    /// The stored eval is another search's: one of some moves only, by the new
    /// net, found nothing better (EXP-2.5).
    pub eval_of_another: u64,
    pub no_search: u64,
    pub marked_positions: u64,
    pub marked_lines: u64,
    pub marked_moves: u64,
}

/// A record to mark, and what it was marked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    pub id: PosId,
    /// The flags to add.
    pub flags: u16,
    /// The record as it was.
    pub core: Core,
    /// The searches that say so, those of this position, as they were.
    pub by: (PosId, BlobRef),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Marks {
    pub of: Vec<Mark>,
    pub counts: Counts,
}

/// A position, the largest budget, the nodes of each search.
pub type Row = (PosId, u64, Vec<u64>);

pub fn parse(text: &str) -> Result<Vec<Row>, String> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(n, l)| match l.split_whitespace().map(|x| x.parse().ok()).collect::<Option<Vec<u64>>>().as_deref() {
            Some([id, budget, nodes @ ..]) if !nodes.is_empty() => Ok((PosId(*id), *budget, nodes.to_vec())),
            _ => Err(format!("line {}: {l:?}", n + 1)),
        })
        .collect()
}

/// The nodes of the search the stored lines come from (EXP-2.3, EXP-2.4):
/// `passes` has the newest search first.
fn nodes_of_lines(passes: &[Value]) -> Option<u64> {
    passes.iter().find(|p| p["showcase"].as_bool().unwrap_or(false))?["budget"].as_u64()
}

/// The nodes of the last search that gave this eval.
fn nodes_of_eval(passes: &[Value], eval: i16) -> Option<u64> {
    passes.iter().find(|p| p["eval_cp"].as_f64() == Some(f64::from(eval)))?["budget"].as_u64()
}

pub fn find(g: &dyn GraphRead, rows: &[Row]) -> Marks {
    let mut m = Marks::default();
    let mut kids = Vec::new();
    for (id, budget, nodes) in rows {
        let (id, budget) = (*id, *budget);
        m.counts.positions += 1;
        let Some(ext) = (id.0 < g.len()).then(|| g.ext(id)).flatten() else {
            m.counts.no_search += 1;
            continue;
        };
        if ext.searched_exact > budget {
            m.counts.longer_old_search += 1;
            continue;
        }
        let c = g.core(id);
        let passes: Vec<Value> = g.blob(ext.passes).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let ours = |n: Option<u64>| n.is_some_and(|n| nodes.contains(&n));
        let eval_too = ours(c.eval().and_then(|e| nodes_of_eval(&passes, e)));
        m.counts.eval_of_another += u64::from(!eval_too);
        let lines_too = ours(nodes_of_lines(&passes));
        let flags = (if eval_too { F_NEW_NET } else { 0 } | if lines_too { F_NEW_LINES } else { 0 }) & !c.flags;
        if flags != 0 {
            m.of.push(Mark { id, flags, core: c, by: (id, ext.passes) });
            m.counts.marked_positions += u64::from(flags & F_NEW_NET != 0);
            m.counts.marked_lines += u64::from(flags & F_NEW_LINES != 0);
        }
        if !lines_too {
            continue;
        }
        let lines: Vec<Value> = g.blob(ext.analysis).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        kids.clear();
        g.children(id, &mut kids);
        for l in lines.iter().filter(|l| !l["prior_pass"].as_bool().unwrap_or(false)) {
            let (Some(uci), Some(number)) = (l["move"].as_str(), l["eval_cp"].as_i64()) else { continue };
            let Some(e) = kids.iter().find(|e| e.mv.to_uci() == uci) else { continue };
            let k = g.core(e.child);
            if k.is_open()
                && !k.flag(F_NEW_NET)
                && k.eval().map(i64::from) == Some(number)
                && g.ext(e.child).is_none_or(|x| x.nodes_invested == 0)
            {
                m.of.push(Mark { id: e.child, flags: F_NEW_NET, core: k, by: (id, ext.passes) });
                m.counts.marked_moves += 1;
            }
        }
    }
    m
}

/// The writer's side: how many it marked.
pub fn apply(g: &mut dyn GraphWrite, of: &[Mark]) -> Result<u64, av2_rules::RulesError> {
    let mut n = 0;
    for &Mark { id, flags, core, by } in of {
        let mut c = g.core(id);
        // A batch keeps the version until its end, so all of the record; and a
        // search that changed nothing in it still adds itself to `passes`.
        if c == core && g.ext(by.0).is_some_and(|x| x.passes == by.1) && c.flags & flags != flags {
            c.flags |= flags;
            g.put_core(id, c)?;
            n += 1;
        }
    }
    Ok(n)
}

pub fn admin(svc: &crate::Service<PipelineInput, PipelineOutput>, dir: &Path, query: &str) -> Result<Value, (u16, String)> {
    let q = parse_query(query).map_err(|e| (400, e))?;
    let path = dir.join(&q.file);
    let text = std::fs::read_to_string(&path).map_err(|e| (404, format!("{}: {e}", path.display())))?;
    let rows = parse(&text).map_err(|e| (400, e))?;
    let (reader, t) = (svc.reader(), std::time::Instant::now());
    let (mut c, mut written) = (Counts::default(), 0);
    for chunk in rows.chunks(q.chunk.min(500)) {
        // Each part by itself: a read that lasts longer than the gap between
        // two batches of the writer would never end.
        let m = reader.read(|g| find(g, chunk));
        c.positions += m.counts.positions;
        c.longer_old_search += m.counts.longer_old_search;
        c.eval_of_another += m.counts.eval_of_another;
        c.no_search += m.counts.no_search;
        c.marked_positions += m.counts.marked_positions;
        c.marked_lines += m.counts.marked_lines;
        c.marked_moves += m.counts.marked_moves;
        if q.dry || m.of.is_empty() {
            continue;
        }
        match svc.submit_wait(PipelineInput::NewNet(m.of)) {
            Ok(ack) => match ack.output {
                PipelineOutput::NewNet(n) => written += n,
                _ => return Err((500, "unexpected writer output".into())),
            },
            Err(e) => return Err((500, format!("writer refused the batch: {e}"))),
        }
        std::thread::sleep(std::time::Duration::from_millis(q.pause_ms));
    }
    Ok(json!({"dry": q.dry, "positions": c.positions, "longer_old_search": c.longer_old_search,
        "eval_of_another": c.eval_of_another, "no_search": c.no_search,
        "found_positions": c.marked_positions, "found_lines": c.marked_lines, "found_moves": c.marked_moves, "written": written, "secs": t.elapsed().as_secs_f64()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_rules::testkit::Fixture;

    #[test]
    fn it_marks_what_the_search_gave_and_nothing_else() {
        let mut f = Fixture::new();
        let p = f.named("p", true);
        let [a, b, c, d] = ["a", "b", "c", "d"].map(|n| f.named(n, false));
        for (m, k) in [("e2e4", a), ("d2d4", b), ("c2c4", c), ("b2b4", d)] {
            f.edge(p, m, k);
        }
        // Named with the number it has; named before another search gave it
        // another one; of an earlier pass; with a search of its own.
        for (k, x) in [(p, 700), (a, 700), (b, 650), (c, 900), (d, 600)] {
            f.set(k, |c| c.eval_cp = x);
        }
        f.set_ext(d, |e| e.nodes_invested = 5);
        let lines = br#"[{"move":"e2e4","eval_cp":700},{"move":"d2d4","eval_cp":690},{"move":"b2b4","eval_cp":600},{"move":"c2c4","eval_cp":900,"prior_pass":true}]"#;
        let blob = f.g.put_blob(lines).unwrap();
        let passes =
            f.g.put_blob(
                br#"[{"budget":59,"eval_cp":650,"restricted":true},{"budget":60,"eval_cp":700,"showcase":false},
                {"budget":61,"eval_cp":690,"showcase":true},{"budget":62,"eval_cp":700,"showcase":true}]"#,
            )
            .unwrap();
        f.set_ext(p, |e| {
            e.searched_exact = 64;
            e.analysis = blob;
            e.passes = passes;
        });
        assert_eq!(find(&f.g, &[(p, 63, vec![61])]).counts.longer_old_search, 1);
        // A search of some moves that found nothing better gave nothing.
        let none = find(&f.g, &[(p, 64, vec![59, 62])]);
        assert_eq!((none.of.len(), none.counts.eval_of_another), (0, 1));
        // The search it keeps the lines of is somebody else's: only the eval.
        assert_eq!(find(&f.g, &[(p, 64, vec![60, 62])]).of.iter().map(|m| (m.id, m.flags)).collect::<Vec<_>>(), [(p, F_NEW_NET)]);
        let m = find(&f.g, &[(p, 64, vec![60, 61]), (PosId(99), 1, vec![1])]);
        assert_eq!(m.of.iter().map(|x| x.id).collect::<Vec<_>>(), [p, a]);
        assert_eq!((m.counts.marked_positions, m.counts.marked_lines, m.counts.marked_moves, m.counts.no_search), (1, 1, 1, 1));

        // One that changed meanwhile is left to the search that changed it.
        let version = Core { version: m.of[1].core.version + 1, ..m.of[1].core };
        assert_eq!(apply(&mut f.g, &[Mark { core: version, ..m.of[1] }]).unwrap(), 0);
        // In the same batch the version is still the same: another eval, and
        // another search that gave the same one.
        f.set(a, |c| c.eval_cp = 650);
        assert_eq!(apply(&mut f.g, &m.of[1..]).unwrap(), 0);
        f.set(a, |c| c.eval_cp = 700);
        f.set_ext(p, |e| e.passes = blob);
        assert_eq!(apply(&mut f.g, &m.of).unwrap(), 0);
        f.set_ext(p, |e| e.passes = passes);
        assert_eq!(apply(&mut f.g, &m.of[..1]).unwrap(), 1);
        let left = find(&f.g, &[(p, 64, vec![61])]).of;
        assert_eq!(apply(&mut f.g, &left).unwrap(), 1);
        assert!(find(&f.g, &[(p, 64, vec![61])]).of.is_empty() && f.g.core(p).flag(F_NEW_LINES), "a second pass marks nothing");
        assert!([p, a].iter().all(|&k| f.g.core(k).flag(F_NEW_NET)) && [b, c, d].iter().all(|&k| !f.g.core(k).flag(F_NEW_NET)));
    }

    #[test]
    fn the_file() {
        assert_eq!(parse("7 64 65\n\n9 128 5 129\n").unwrap(), vec![(PosId(7), 64, vec![65]), (PosId(9), 128, vec![5, 129])]);
        assert!(["7\n", "7 64\n", "x 1 2\n", "7 64 y\n"].iter().all(|t| parse(t).is_err()));
    }
}
