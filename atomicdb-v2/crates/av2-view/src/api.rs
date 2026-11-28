//! The read endpoints as v1 answers them: status and body text
//! (`docs/api-contract.md`, 3.1 to 3.3).  Headers and transport (nginx, the
//! security headers, CSRF on POST) are the HTTP layer's.

use crate::fen::parse_public_fen;
use crate::json::Json;
use crate::query::{PV_API_MAX_LINES, PV_API_MAX_PLIES, backed_source, bounded_int, principal_variations, query};
use crate::source::ViewSource;
use av2_model::PosId;
use av2_model::key::Key;

/// An answer: HTTP status and the JSON body text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    pub body: String,
}

impl Answer {
    fn json(status: u16, body: &Json) -> Answer {
        Answer { status, body: body.dumps() }
    }

    fn error(status: u16, text: &str) -> Answer {
        Answer::json(status, &Json::Obj(vec![("error".into(), Json::str(text))]))
    }
}

/// Django's `request.GET.get(name)`: the last value of the parameter.
fn param<'a>(query: &'a [(String, String)], name: &str) -> Option<&'a str> {
    query.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

/// The position a public FEN names: `Err` is the 400 or 404 answer.
pub fn position_of(src: &dyn ViewSource, raw_fen: &str) -> Result<PosId, Answer> {
    let fen = parse_public_fen(raw_fen).map_err(|_| Answer::error(400, "invalid fen"))?;
    let fp = Key::of_canonical_fen(&fen).fingerprint();
    src.graph().lookup(&fp).ok_or_else(|| Answer::error(404, "unknown position"))
}

/// `GET /atomicdb/api/query?fen=...[&opening=1]`.
pub fn api_query(src: &dyn ViewSource, query_params: &[(String, String)]) -> Answer {
    match position_of(src, param(query_params, "fen").unwrap_or("")) {
        Err(a) => a,
        Ok(id) => Answer::json(200, &query(src, id, param(query_params, "opening") == Some("1"))),
    }
}

/// `GET /atomicdb/api/principal-variations?fen=...[&line_count=N][&ply_count=N]`.
pub fn api_principal_variations(src: &dyn ViewSource, query_params: &[(String, String)]) -> Answer {
    match position_of(src, param(query_params, "fen").unwrap_or("")) {
        Err(a) => a,
        Ok(id) => {
            let lines = bounded_int(param(query_params, "line_count"), PV_API_MAX_LINES, PV_API_MAX_LINES);
            let plies = bounded_int(param(query_params, "ply_count"), PV_API_MAX_PLIES, PV_API_MAX_PLIES);
            Answer::json(200, &principal_variations(src, id, lines, plies))
        }
    }
}

/// `GET /atomicdb/api/backed-source?fen=...`.
pub fn api_backed_source(src: &dyn ViewSource, query_params: &[(String, String)]) -> Answer {
    match position_of(src, param(query_params, "fen").unwrap_or("")) {
        Err(a) => a,
        Ok(id) => Answer::json(200, &backed_source(src, id)),
    }
}

/// The GET endpoints above by path, `None` for any other path.
pub fn get(src: &dyn ViewSource, path: &str, query_params: &[(String, String)]) -> Option<Answer> {
    Some(match path {
        "/atomicdb/api/query" => api_query(src, query_params),
        "/atomicdb/api/principal-variations" => api_principal_variations(src, query_params),
        "/atomicdb/api/backed-source" => api_backed_source(src, query_params),
        _ => return None,
    })
}
