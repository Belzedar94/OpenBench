//! Marks the evals the new net gave before the writer kept that by itself
//! (`F_NEW_NET`, `av2_store::old_net`; 28-Dec-2026, one-off).
//!
//! Input: a file in `<home>/ladder-backfill/` with `id budget` a line, the
//! positions whose eval comes from a search by the new net, named in
//! `POST /admin/new-net?file=NAME[&dry=1][&chunk=N][&pause_ms=N]` on the
//! service listener.  A position is marked, and so are its moves that nobody
//! searched and that its last search named with the number they still have.
//! What to mark is worked out on the committed graph; the writer marks a
//! record only if nothing wrote it since.  A second pass marks nothing.

use crate::ladder_backfill::parse_query;
use crate::pipeline::{PipelineInput, PipelineOutput};
use av2_model::record::F_NEW_NET;
use av2_model::{GraphRead, GraphWrite, PosId};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub positions: u64,
    /// The stored eval is of an older, longer search (EXP-2.6).
    pub longer_old_search: u64,
    pub no_search: u64,
    pub marked_positions: u64,
    pub marked_moves: u64,
}

/// The records to mark: the position and the version it had.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    pub of: Vec<(PosId, u64)>,
    pub counts: Counts,
}

pub fn parse(text: &str) -> Result<Vec<(PosId, u64)>, String> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(n, l)| {
            let f: Vec<u64> = l.split_whitespace().map_while(|x| x.parse().ok()).collect();
            if let [id, budget] = f[..] { Ok((PosId(id), budget)) } else { Err(format!("line {}: {l:?}", n + 1)) }
        })
        .collect()
}

pub fn find(g: &dyn GraphRead, rows: &[(PosId, u64)]) -> Marks {
    let mut m = Marks::default();
    let mut kids = Vec::new();
    for &(id, budget) in rows {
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
        if !c.flag(F_NEW_NET) {
            m.of.push((id, c.version));
            m.counts.marked_positions += 1;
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
                m.of.push((e.child, k.version));
                m.counts.marked_moves += 1;
            }
        }
    }
    m
}

/// The writer's side: how many it marked.
pub fn apply(g: &mut dyn GraphWrite, of: &[(PosId, u64)]) -> Result<u64, av2_rules::RulesError> {
    let mut n = 0;
    for &(id, version) in of {
        let mut c = g.core(id);
        if c.version == version && !c.flag(F_NEW_NET) {
            c.set_flag(F_NEW_NET, true);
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
        c.no_search += m.counts.no_search;
        c.marked_positions += m.counts.marked_positions;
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
    Ok(json!({"dry": q.dry, "positions": c.positions, "longer_old_search": c.longer_old_search, "no_search": c.no_search,
        "found_positions": c.marked_positions, "found_moves": c.marked_moves, "written": written, "secs": t.elapsed().as_secs_f64()}))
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
        f.set_ext(p, |e| {
            e.searched_exact = 64;
            e.analysis = blob;
        });
        assert_eq!(find(&f.g, &[(p, 63)]).counts.longer_old_search, 1);
        let m = find(&f.g, &[(p, 64), (PosId(99), 1)]);
        assert_eq!(m.of.iter().map(|x| x.0).collect::<Vec<_>>(), [p, a]);
        assert_eq!((m.counts.marked_positions, m.counts.marked_moves, m.counts.no_search), (1, 1, 1));

        // One that changed meanwhile is left to the search that changed it.
        let stale = [m.of[0], (a, m.of[1].1 + 1)];
        assert_eq!(apply(&mut f.g, &stale).unwrap(), 1);
        let left = find(&f.g, &[(p, 64)]).of;
        assert_eq!(apply(&mut f.g, &left).unwrap(), 1);
        assert!(find(&f.g, &[(p, 64)]).of.is_empty(), "a second pass marks nothing");
        assert!([p, a].iter().all(|&k| f.g.core(k).flag(F_NEW_NET)) && [b, c, d].iter().all(|&k| !f.g.core(k).flag(F_NEW_NET)));
    }

    #[test]
    fn the_file() {
        assert_eq!(parse("7 64000000\n\n9 128000000\n").unwrap(), vec![(PosId(7), 64_000_000), (PosId(9), 128_000_000)]);
        assert!(parse("7\n").is_err() && parse("x 1\n").is_err());
    }
}
