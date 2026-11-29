//! `GET /atomicdb/api/roots` (`roots.api_context`, contract 3.6): the two
//! tables of the roots page as data, from the projection (`MetaReader`: the
//! watch list, best/worst records, community names, declared routes, name
//! votes) and the graph (the current value of every watched position).
//!
//! Cached 30 s like v1's `page_cache` (`Cache-Control: max-age=30`,
//! `Expires` 30 s after the copy was built).

use super::http::{Resp, obj};
use av2_model::key::Key;
use av2_model::{GraphRead, Status};
use av2_projection::MetaReader;
use av2_view::json::Json;
use av2_view::openings::{Catalog, credit, in_force};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// v1's page cache of `api/roots`.
pub const ROOTS_CACHE: Duration = Duration::from_secs(30);
const UNNAMED: &str = "Unnamed position";

/// One watched position of a table (`roots.Watched`).
#[derive(Clone, Debug)]
pub struct Watched {
    pub key: String,
    pub kind: String,
    pub label: String,
    pub line: Vec<String>,
    pub line_san: String,
    pub parent: String,
}

/// The catalogue's entries in catalogue order (`roots._catalogue_rows`).
pub fn catalogue_rows(text: &str) -> Result<Vec<Watched>, String> {
    let doc = av2_view::json::parse(text).map_err(|e| format!("catalogue: {e:?}"))?;
    let entries = doc.get("entries").and_then(Json::as_array).ok_or("catalogue: no entries")?;
    Ok(entries
        .iter()
        .filter_map(|e| {
            Some(Watched {
                key: e.get("position_key")?.as_str()?.to_string(),
                kind: "opening".into(),
                label: e.get("name")?.as_str()?.to_string(),
                line: e
                    .get("reference_line_uci")
                    .and_then(Json::as_array)
                    .map(|l| l.iter().filter_map(Json::as_str).map(str::to_string).collect())
                    .unwrap_or_default(),
                line_san: e.get("reference_line_san").and_then(Json::as_str).unwrap_or("").to_string(),
                parent: String::new(),
            })
        })
        .collect())
}

/// What the table rows read of each watched key (`roots._records`).
#[derive(Clone, Debug, Default)]
struct Record {
    source: String,
    present: bool,
    value: Option<i32>,
    status: &'static str,
    extreme: Option<av2_projection::query::Extreme>,
}

fn status_word(s: Status) -> &'static str {
    match s {
        Status::Unknown => "UNKNOWN",
        Status::WhiteWin => "WHITE_WIN",
        Status::BlackWin => "BLACK_WIN",
        Status::Draw => "DRAW",
    }
}

/// The projection keeps times in Unix milliseconds (`RootExtreme` columns
/// included: `docs/projection.md`); `isoformat` takes microseconds.
fn iso(ms: i64) -> Json {
    if ms == 0 { Json::Null } else { Json::str(av2_landing::time::isoformat(ms.saturating_mul(1000))) }
}

/// One row of the API (`_row` then `_api_row`, keys in `API_FIELDS` order).
fn row(
    w: &Watched,
    r: Option<&Record>,
    label: Option<&str>,
    community: Option<&av2_view::openings::CommunityName>,
    route: Option<&[String]>,
) -> Json {
    let r = r.cloned().unwrap_or(Record { status: "UNKNOWN", ..Record::default() });
    let x = r.extreme.as_ref();
    let line = || Json::Arr(w.line.iter().map(|m| Json::str(m.clone())).collect());
    obj(vec![
        ("key", Json::str(w.key.clone())),
        ("label", Json::str(label.unwrap_or(&w.label))),
        ("kind", Json::str(w.kind.clone())),
        ("line", line()),
        ("line_san", Json::str(w.line_san.clone())),
        ("community", Json::Bool(community.is_some())),
        ("named_by", community.map(|c| Json::str(credit(c))).unwrap_or(Json::Null)),
        ("present", Json::Bool(r.present)),
        ("value", r.value.map(|v| Json::Int(v as i64)).unwrap_or(Json::Null)),
        ("status", Json::str(r.status)),
        ("best_value", x.map(|x| Json::Int(x.best_value)).unwrap_or(Json::Null)),
        ("best_status", x.map(|x| Json::str(x.best_status.clone())).unwrap_or(Json::Null)),
        ("best_at", x.map(|x| iso(x.best_at)).unwrap_or(Json::Null)),
        ("worst_value", x.map(|x| Json::Int(x.worst_value)).unwrap_or(Json::Null)),
        ("worst_status", x.map(|x| Json::str(x.worst_status.clone())).unwrap_or(Json::Null)),
        ("worst_at", x.map(|x| iso(x.worst_at)).unwrap_or(Json::Null)),
        ("changes", x.map(|x| Json::Int(x.changes)).unwrap_or(Json::Null)),
        ("route", route.map(|r| Json::Arr(r.iter().map(|m| Json::str(m.clone())).collect())).unwrap_or_else(line)),
    ])
}

fn value_of(j: &Json) -> Option<i64> {
    j.get("value").and_then(Json::as_int)
}

/// Build the `api/roots` body.
pub fn build(g: &dyn GraphRead, meta: &MetaReader, catalogue: &[Watched], names: &Catalog) -> Result<String, String> {
    let e = |x: rusqlite::Error| x.to_string();
    let watched = meta.watched_keys().map_err(e)?;
    let extremes = meta.root_extremes().map_err(e)?;
    let mut records: HashMap<String, Record> = HashMap::new();
    for (key, source, _added) in &watched {
        let id = Key::from_hex(key).ok().and_then(|k| g.lookup(&k.fingerprint()));
        let (present, value, status) = match id {
            Some(id) => {
                let c = g.core(id);
                let v = av2_view::roots::value_of(c.status(), c.backed().map(i32::from), c.eval().map(i32::from));
                (true, v, status_word(c.status()))
            }
            None => (false, None, "UNKNOWN"),
        };
        records.insert(key.clone(), Record { source: source.clone(), present, value, status, extreme: extremes.get(key).cloned() });
    }
    // The first table: start, the first moves best first, each with its replies.
    let first: Vec<Watched> = av2_view::roots::first_table()
        .into_iter()
        .map(|w| Watched { key: w.key, kind: w.kind.to_string(), label: w.label, line: w.line, line_san: w.line_san, parent: w.parent })
        .collect();
    let mut start = None;
    let mut moves: Vec<(&Watched, Json)> = Vec::new();
    let mut replies: HashMap<String, Vec<Json>> = HashMap::new();
    for w in &first {
        let j = row(w, records.get(&w.key), None, None, None);
        match w.kind.as_str() {
            "start" => start = Some(j),
            "move" => moves.push((w, j)),
            _ => replies.entry(w.parent.clone()).or_default().push(j),
        }
    }
    moves.sort_by(|a, b| {
        let (va, vb) = (value_of(&a.1), value_of(&b.1));
        (va.is_none(), -va.unwrap_or(0), a.0.label.clone()).cmp(&(vb.is_none(), -vb.unwrap_or(0), b.0.label.clone()))
    });
    let by_value_ascending = |rows: &[Json]| {
        let mut known: Vec<Json> = rows.iter().filter(|r| value_of(r).is_some()).cloned().collect();
        known.sort_by_key(value_of);
        known.extend(rows.iter().filter(|r| value_of(r).is_none()).cloned());
        known
    };
    let mut positions: Vec<Json> = start.into_iter().collect();
    for (w, j) in moves {
        positions.push(j);
        positions
            .extend(by_value_ascending(replies.get(w.line.first().map(String::as_str).unwrap_or("")).map(Vec::as_slice).unwrap_or(&[])));
    }
    let since = first.iter().filter_map(|w| records.get(&w.key)?.extreme.as_ref().map(|x| x.since)).filter(|&s| s != 0).min();
    // The openings: catalogue names, then the community's own positions.
    let declared: HashMap<String, Vec<String>> = meta
        .routes()
        .map_err(e)?
        .into_iter()
        .map(|r| (r.key, r.line.split(',').filter(|m| !m.is_empty()).map(str::to_string).collect()))
        .collect();
    let mut rows: Vec<Json> = Vec::new();
    let mut catalogued: HashSet<&str> = HashSet::new();
    for w in catalogue {
        catalogued.insert(&w.key);
        if names.hidden.contains(&w.key) {
            continue;
        }
        let entry = in_force(names, &w.key);
        rows.push(row(w, records.get(&w.key), entry.map(|c| c.name.as_str()), entry, declared.get(&w.key).map(Vec::as_slice)));
    }
    let mut community_keys: Vec<&String> =
        records.keys().filter(|k| !catalogued.contains(k.as_str()) && !names.hidden.contains(*k)).collect();
    community_keys.sort();
    for key in community_keys {
        let r = &records[key];
        let entry = in_force(names, key);
        if entry.is_none() && r.source != "COMMUNITY" {
            continue;
        }
        let w = Watched {
            key: key.clone(),
            kind: "opening".into(),
            label: entry.map(|c| c.name.clone()).unwrap_or_else(|| UNNAMED.into()),
            line: Vec::new(),
            line_san: String::new(),
            parent: String::new(),
        };
        let route = if entry.is_some() { declared.get(key).map(Vec::as_slice) } else { None };
        rows.push(row(&w, Some(r), None, entry, route));
    }
    // Votes (`_attach_votes`): on the rows with a name of their own.
    let tallies = meta.name_tallies().unwrap_or_default();
    let flags = meta.open_flags().unwrap_or_default();
    let rows: Vec<Json> = rows
        .into_iter()
        .map(|r| {
            let key = r.get("key").and_then(Json::as_str).unwrap_or("").to_string();
            let label = r.get("label").and_then(Json::as_str).unwrap_or("").to_string();
            let votable = label != UNNAMED;
            let (up, down) = if votable { tallies.get(&(key.clone(), label.clone())).copied().unwrap_or((0, 0)) } else { (0, 0) };
            let review = votable && flags.iter().any(|f| f.key == key && f.name == label);
            let Json::Obj(mut pairs) = r else { return r };
            pairs.push(("votes_up".into(), Json::Int(up as i64)));
            pairs.push(("votes_down".into(), Json::Int(down as i64)));
            pairs.push(("under_review".into(), Json::Bool(review)));
            Json::Obj(pairs)
        })
        .collect();
    // The page's default order: by name (casefold), then the SAN line.
    let mut rows = rows;
    rows.sort_by_cached_key(|r| {
        (
            r.get("label").and_then(Json::as_str).unwrap_or("").to_lowercase(),
            r.get("line_san").and_then(Json::as_str).unwrap_or("").to_string(),
        )
    });
    let body = obj(vec![
        ("perspective", Json::str("white")),
        ("since", since.map(iso).unwrap_or(Json::Null)),
        ("positions", Json::Arr(positions)),
        ("openings", Json::Arr(rows)),
    ]);
    Ok(body.dumps())
}

/// Django's `http_date`: `Sat, 28 Nov 2026 08:20:04 GMT`.
pub fn http_date(secs: i64) -> String {
    let (y, mo, d, h, mi, s) = super::time::civil(secs);
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][secs.div_euclid(86_400).rem_euclid(7) as usize];
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][(mo - 1) as usize];
    format!("{weekday}, {d:02} {month} {y:04} {h:02}:{mi:02}:{s:02} GMT")
}

/// The 30-second copy of the body.
#[derive(Default)]
pub struct RootsCache {
    copy: Mutex<Option<(Instant, i64, String)>>,
}

impl RootsCache {
    /// The cached answer, rebuilt when older than [`ROOTS_CACHE`].
    pub fn answer(&self, build: impl FnOnce() -> Result<String, String>) -> Resp {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let mut c = self.copy.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = c.as_ref().is_some_and(|(at, _, _)| at.elapsed() < ROOTS_CACHE);
        if !fresh {
            match build() {
                Ok(body) => *c = Some((Instant::now(), now, body)),
                Err(e) => {
                    eprintln!("av2-api: roots: {e}");
                    if c.is_none() {
                        return Resp::json(503, &obj(vec![("error", Json::str("the roots table is not available yet"))]))
                            .with_header("Retry-After", "30")
                            .with_header("Cache-Control", "no-store");
                    }
                }
            }
        }
        let (_, built, body) = c.as_ref().expect("a copy");
        Resp::json_text(200, body.clone())
            .with_header("Cache-Control", "max-age=30")
            .with_header("Expires", http_date(built + ROOTS_CACHE.as_secs() as i64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_dates_like_django() {
        // email.utils.formatdate(1795852360, usegmt=True)
        assert_eq!(http_date(1_795_852_360), "Sat, 28 Nov 2026 07:52:40 GMT");
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
    }
}
