//! `GET|HEAD /atomicdb/api/map/v1` (`conquest_map.map_api`,
//! `docs/api-contract.md` 3.7): query validation, the rendered body, its
//! weak ETag and cache headers, 304, gzip.  CSRF on POST (403 HTML) and the
//! security headers are the HTTP layer's, as for the other read endpoints.

use crate::canon;
use crate::render::{DEFAULT_DEPTH, DEFAULT_MARKS, MAX_DEPTH, MAX_MARKS, MapOpenings, Weight, render_map};
use crate::snapshot::{Snapshot, parse_key};
use av2_view::json::Json;
use sha2::{Digest, Sha256};
use std::io::Write;

pub const ERROR_SCHEMA: &str = "atomicdb.map.error.v1";
pub const MAX_API_BYTES: usize = 2 * 1024 * 1024;
pub const CACHE_CONTROL: &str = "public, max-age=60, stale-while-revalidate=300";
pub const CONTENT_TYPE: &str = "application/json; charset=utf-8";

/// One answer: status, headers in the order v1 sets them, body bytes (as
/// sent: gzip when negotiated; empty for HEAD and 304).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// A validated query (`request` of the document).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MapQuery {
    /// `None` = the snapshot's root.
    pub root: Option<[u8; 32]>,
    pub weight: Weight,
    pub limit: usize,
    pub depth: u32,
}

/// An error document (`_error`): Django's `JsonResponse` text.
fn error(code: &str, message: &str, status: u16) -> Response {
    let body = Json::Obj(vec![
        ("schema".into(), Json::str(ERROR_SCHEMA)),
        ("error".into(), Json::Obj(vec![("code".into(), Json::str(code)), ("message".into(), Json::str(message))])),
    ]);
    Response { status, headers: vec![("Content-Type".into(), "application/json".into())], body: body.dumps().into_bytes() }
}

/// `_unavailable`: 503 with `Cache-Control: no-store`.
pub fn unavailable() -> Response {
    let mut r = error("snapshot_unavailable", "Atomic move-tree snapshot is temporarily unavailable", 503);
    r.headers.push(("Cache-Control".into(), "no-store".into()));
    r
}

/// Django's `request.GET.get(name)`: the last value.
fn param<'a>(q: &'a [(String, String)], name: &str) -> Option<&'a str> {
    q.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

/// Python's `int(text)` for the decimal forms a query carries: surrounding
/// whitespace, one sign, ASCII digits with single `_` between digits.
pub fn py_int(raw: &str) -> Option<i64> {
    let t = raw.trim();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'+') => (false, &t[1..]),
        Some(b'-') => (true, &t[1..]),
        _ => (false, t),
    };
    let b = digits.as_bytes();
    if b.is_empty() || b[0] == b'_' || b[b.len() - 1] == b'_' || digits.contains("__") {
        return None;
    }
    if !b.iter().all(|c| c.is_ascii_digit() || *c == b'_') {
        return None;
    }
    let clean: String = digits.chars().filter(|c| *c != '_').collect();
    // Out of i64 is out of range for every bound here.
    let v: i64 = clean.parse().unwrap_or(i64::MAX);
    Some(if neg { -v } else { v })
}

/// `_query_integer`.
fn query_integer(q: &[(String, String)], name: &str, default: i64, min: i64, max: i64) -> Result<i64, Response> {
    let raw = match param(q, name) {
        None | Some("") => return Ok(default),
        Some(r) => r,
    };
    let Some(v) = py_int(raw) else {
        return Err(error("invalid_query", &format!("{name} must be an integer"), 400));
    };
    if !(min <= v && v <= max) {
        return Err(error("invalid_query", &format!("{name} must be between {min} and {max}"), 400));
    }
    Ok(v)
}

/// The query checks of `map_api`, in v1's order.
pub fn parse_query(method: &str, q: &[(String, String)]) -> Result<MapQuery, Response> {
    if method != "GET" && method != "HEAD" {
        return Err(error("method_not_allowed", "GET required", 405));
    }
    let mut unknown: Vec<&str> =
        q.iter().map(|(k, _)| k.as_str()).filter(|k| !matches!(*k, "root" | "weight" | "limit" | "depth")).collect();
    unknown.sort_unstable();
    if let Some(first) = unknown.first() {
        return Err(error("invalid_query", &format!("unknown query parameter: {first}"), 400));
    }
    let Some(weight) = Weight::parse(param(q, "weight").unwrap_or("frontier")) else {
        return Err(error("invalid_weight", "weight must be frontier, explored or compute", 400));
    };
    let limit = query_integer(q, "limit", DEFAULT_MARKS as i64, 1, MAX_MARKS as i64)? as usize;
    let depth = query_integer(q, "depth", DEFAULT_DEPTH as i64, 1, MAX_DEPTH as i64)? as u32;
    let root = match param(q, "root") {
        None => None,
        Some(r) => Some(parse_key(&r.to_lowercase()).ok_or_else(|| error("invalid_root", "root must be a 64-hex key", 400))?),
    };
    Ok(MapQuery { root, weight, limit, depth })
}

/// A rendered view: its canonical body and weak ETag (v1's cache entry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    pub raw: Vec<u8>,
    pub etag: String,
}

/// `_compute_entry` minus the process cache: 404 for a root outside the
/// snapshot, 503 when the render fails or exceeds the payload budget.
pub fn render(snapshot: &Snapshot, q: &MapQuery, openings: &MapOpenings<'_>) -> Result<Rendered, Response> {
    let root = match q.root {
        None => snapshot.meta.root,
        Some(k) => snapshot.find(&k).ok_or_else(|| error("root_not_found", "root is not startpos-reachable", 404))?,
    };
    let Ok(doc) = render_map(snapshot, root, q.weight, q.limit, q.depth, openings) else {
        return Err(unavailable());
    };
    let raw = canon::to_vec(&doc);
    if raw.len() > MAX_API_BYTES {
        return Err(error("payload_budget_exceeded", "Atomic move-tree response exceeds the payload budget", 503));
    }
    let etag = format!("W/\"{}\"", hex::encode(Sha256::digest(&raw)));
    Ok(Rendered { raw, etag })
}

/// `_accepts_gzip(Accept-Encoding)`.
pub fn accepts_gzip(header: Option<&str>) -> bool {
    for part in header.unwrap_or("").to_lowercase().split(',') {
        let bits: Vec<&str> = part.split(';').map(str::trim).collect();
        if bits[0] != "gzip" {
            continue;
        }
        for p in &bits[1..] {
            if let Some(q) = p.strip_prefix("q=") {
                return q.trim().parse::<f64>().map(|v| v > 0.0).unwrap_or(false);
            }
        }
        return true;
    }
    false
}

/// `_etag_matches(If-None-Match, etag)`: weak comparison, `*` matches.
pub fn etag_matches(header: Option<&str>, etag: &str) -> bool {
    let weak = |v: &str| v.strip_prefix("W/").unwrap_or(v).to_string();
    let target = weak(etag);
    header.unwrap_or("").split(',').map(str::trim).any(|v| v == "*" || weak(v) == target)
}

fn cache_headers(headers: &mut Vec<(String, String)>, etag: &str) {
    headers.push(("ETag".into(), etag.to_string()));
    headers.push(("Cache-Control".into(), CACHE_CONTROL.into()));
    headers.push(("Vary".into(), "Accept-Encoding".into()));
}

/// gzip as v1 stores its cache entry (level 6, mtime 0).
pub fn gzip(raw: &[u8]) -> Vec<u8> {
    let mut gz = flate2::GzBuilder::new().mtime(0).write(Vec::new(), flate2::Compression::new(6));
    gz.write_all(raw).expect("gzip in memory");
    gz.finish().expect("gzip in memory")
}

/// The full answer of a rendered view (`map_api` after the cache).
pub fn respond_rendered(method: &str, rendered: &Rendered, if_none_match: Option<&str>, accept_encoding: Option<&str>) -> Response {
    if etag_matches(if_none_match, &rendered.etag) {
        // Django's bare HttpResponse(status=304) keeps its default type.
        let mut headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
        cache_headers(&mut headers, &rendered.etag);
        return Response { status: 304, headers, body: Vec::new() };
    }
    let use_gzip = accepts_gzip(accept_encoding);
    let body = if use_gzip { gzip(&rendered.raw) } else { rendered.raw.clone() };
    let mut headers = vec![("Content-Type".into(), CONTENT_TYPE.into())];
    if use_gzip {
        headers.push(("Content-Encoding".into(), "gzip".into()));
    }
    headers.push(("Content-Length".into(), body.len().to_string()));
    cache_headers(&mut headers, &rendered.etag);
    Response { status: 200, headers, body: if method == "HEAD" { Vec::new() } else { body } }
}

/// `map_api` end to end: `snapshot` is the published snapshot, `None` when
/// it is absent or failed validation (503).
pub fn map_api(
    snapshot: Option<&Snapshot>,
    openings: &MapOpenings<'_>,
    method: &str,
    query: &[(String, String)],
    if_none_match: Option<&str>,
    accept_encoding: Option<&str>,
) -> Response {
    let q = match parse_query(method, query) {
        Ok(q) => q,
        Err(r) => return r,
    };
    let Some(snapshot) = snapshot else { return unavailable() };
    match render(snapshot, &q, openings) {
        Ok(rendered) => respond_rendered(method, &rendered, if_none_match, accept_encoding),
        Err(r) => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_int_forms() {
        for (t, v) in [
            ("5", Some(5)),
            (" 7 ", Some(7)),
            ("+3", Some(3)),
            ("-0", Some(0)),
            ("1_0", Some(10)),
            ("x", None),
            ("1__0", None),
            ("_1", None),
            ("", None),
            ("1.0", None),
        ] {
            assert_eq!(py_int(t), v, "{t}");
        }
    }

    #[test]
    fn negotiation_and_etags() {
        assert!(accepts_gzip(Some("gzip, deflate, br")));
        assert!(!accepts_gzip(Some("identity")));
        assert!(!accepts_gzip(Some("gzip;q=0")));
        assert!(accepts_gzip(Some("br;q=1, GZIP ; q=0.5")));
        assert!(!accepts_gzip(None));
        let etag = "W/\"abc\"";
        assert!(etag_matches(Some("\"abc\""), etag));
        assert!(etag_matches(Some("x, W/\"abc\""), etag));
        assert!(etag_matches(Some("*"), etag));
        assert!(!etag_matches(Some("\"abd\""), etag));
        assert!(!etag_matches(None, etag));
    }
}
