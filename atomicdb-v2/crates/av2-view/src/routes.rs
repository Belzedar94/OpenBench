//! Declared move orders of named positions (v1 `opening_routes`, 20-Nov):
//! what a link to an opening name opens.
//!
//! A link to a name takes, first that answers: the position's declared line
//! (set by an approver), the catalogue's reference line ([`Catalog::lines`]),
//! or nothing (the bare position).  A line is accepted only if it replays
//! from the start position, legal, without repeating a position, within the
//! explorer's route limit and, when a position is named, ending exactly
//! there.  The declared lines are a small map the caller holds (the
//! projection's `OpeningRoute` rows); materialising a newly declared line is
//! the writer's (`Door::Click` per ply, as v1's `set_route` does through the
//! click path).

use crate::openings::Catalog;
use av2_model::GraphRead;
use av2_model::key::Key;
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// `opening_routes.MAX_PLIES` (the explorer's `PLAY_ROUTE_MAX_PLIES`).
pub const MAX_PLIES: usize = crate::lineage::PLAY_ROUTE_MAX_PLIES;
/// `opening_routes.MAX_CHARS`.
pub const MAX_CHARS: usize = MAX_PLIES * 6;
/// `opening_routes.RAW_MAX_CHARS`: what may be typed.
pub const RAW_MAX_CHARS: usize = 2000;

/// A line that cannot be a declared route; the message says why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineError(pub String);

impl std::fmt::Display for LineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for LineError {}

fn err(s: impl Into<String>) -> LineError {
    LineError(s.into())
}

fn uci_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[a-h][1-8][a-h][1-8][qrbn]?$").unwrap())
}

fn is_uci(t: &str) -> bool {
    uci_re().is_match(t)
}

/// `views._PGN_FEN_HEADER`.
fn has_fen_header(text: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?i)\[\s*FEN\s+"([^"]*)"\s*\]"#).unwrap()).is_match(text)
}

/// `urllib.parse.unquote_plus` (what `parse_qs` does to a value).
fn unquote_plus(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                Some(v) => {
                    out.push(v);
                    i += 2;
                }
                None => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `parse_qs(query).get('play', [''])[0]`.
fn play_param(query: &str) -> String {
    for pair in query.split(['&', ';']) {
        if let Some((k, v)) = pair.split_once('=')
            && unquote_plus(k) == "play"
            && !v.is_empty()
        {
            return unquote_plus(v);
        }
    }
    String::new()
}

/// `opening_routes.parse(raw)`: the UCI moves of what was typed, from the
/// start position: UCI (`g1f3,f7f6` or `g1f3 f7f6`), SAN movetext
/// (`1. Nf3 f6 2. Nc3`), or an explorer link with a `?play=`.  `[]` for an
/// empty text.  SAN is checked for legality here (reading it needs the
/// position); [`validate`] checks everything.
pub fn parse(raw: &str) -> Result<Vec<String>, LineError> {
    let mut text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return Ok(Vec::new());
    }
    if text.chars().count() > RAW_MAX_CHARS {
        return Err(err("that line is too long"));
    }
    if text.contains("play=") {
        // `urlsplit(text).query or text.split('?', 1)[-1]`.
        let query = match text.split_once('?') {
            Some((_, q)) => q.split('#').next().unwrap_or("").to_string(),
            None => text.clone(),
        };
        text = play_param(&query);
    }
    let tokens: Vec<&str> = text.split(|c: char| c.is_whitespace() || c == ',').filter(|t| !t.is_empty()).collect();
    if !tokens.is_empty() && tokens.iter().all(|t| is_uci(t)) {
        return Ok(tokens.iter().map(|t| t.to_string()).collect());
    }
    san_to_uci(&text)
}

/// `views._pgn_tokens(raw)`: the SAN of the main line (no headers,
/// comments, variations, NAGs, move numbers or result).
pub fn pgn_tokens(raw: &str) -> Vec<String> {
    static HEADERS: OnceLock<[Regex; 4]> = OnceLock::new();
    let [headers, comments, nags, number] = HEADERS.get_or_init(|| {
        [
            Regex::new(r"\[[^\]]*\]").unwrap(),
            Regex::new(r"\{[^}]*\}").unwrap(),
            Regex::new(r"\$\d+").unwrap(),
            Regex::new(r"^\d+\.{0,3}").unwrap(),
        ]
    });
    let text = headers.replace_all(raw, " ");
    let text = comments.replace_all(&text, " ");
    let text = nags.replace_all(&text, " ");
    let mut depth = 0usize;
    let mut keep = String::new();
    for ch in text.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            c if depth == 0 => keep.push(c),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for item in keep.split_whitespace() {
        if ["1-0", "0-1", "1/2-1/2", "*"].contains(&item) {
            continue;
        }
        let item = number.replace(item, "");
        let item = item.trim_end_matches(['!', '?', '+', '#']);
        if !item.is_empty() {
            out.push(item.to_string());
        }
    }
    out
}

/// The piece letters of a FEN's board by square name.
fn pieces(fen: &str) -> BTreeMap<String, char> {
    let mut at = BTreeMap::new();
    let board = fen.split_whitespace().next().unwrap_or("");
    for (ri, rank) in board.split('/').enumerate() {
        let mut file = 0u8;
        for ch in rank.chars() {
            if let Some(d) = ch.to_digit(10) {
                file += d as u8;
            } else {
                at.insert(format!("{}{}", (b'a' + file) as char, 8 - ri), ch);
                file += 1;
            }
        }
    }
    at
}

/// `views._uci_for_san(fen, token)`: the legal UCI whose SAN is `token`, or
/// `None` (v1's heuristic narrows the candidates, the engine's SAN decides
/// between the rest).
pub fn uci_for_san(fen: &str, token: &str) -> Option<String> {
    static SAN: OnceLock<Regex> = OnceLock::new();
    let legal = av2_chess::legal_moves(fen).ok()?;
    let at = pieces(fen);
    let white = fen.split_whitespace().nth(1) == Some("w");
    let mut bare = token.trim_end_matches(['+', '#']).to_string();
    let castle = bare.replace('0', "O");
    let candidates: Vec<String> = if castle == "O-O" || castle == "O-O-O" {
        let king = if white { 'K' } else { 'k' };
        let wings = if castle == "O-O" { ['g', 'h'] } else { ['c', 'a'] };
        bare = castle;
        legal
            .iter()
            .filter(|u| at.get(&u[..2]) == Some(&king) && u.as_bytes()[0] == b'e' && wings.contains(&(u.as_bytes()[2] as char)))
            .cloned()
            .collect()
    } else {
        let re = SAN.get_or_init(|| Regex::new(r"^([KQRBN]?)([a-h]?)([1-8]?)x?([a-h][1-8])(=?([QRBN]))?$").unwrap());
        let m = re.captures(&bare)?;
        let piece = m.get(1).map(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or("P");
        let from_file = m.get(2).map(|x| x.as_str()).unwrap_or("");
        let from_rank = m.get(3).map(|x| x.as_str()).unwrap_or("");
        let target = m.get(4).unwrap().as_str();
        let promo = m.get(6).map(|x| x.as_str());
        legal
            .iter()
            .filter(|u| {
                let (src, dst) = (&u[..2], &u[2..4]);
                dst == target
                    && at.get(src).map(|c| c.to_ascii_uppercase().to_string()).as_deref().unwrap_or("?") == piece
                    && (from_file.is_empty() || &src[..1] == from_file)
                    && (from_rank.is_empty() || &src[1..2] == from_rank)
                    && match promo {
                        Some(p) => u.len() >= 5 && u[4..5].to_ascii_uppercase() == p,
                        None => u.len() < 5,
                    }
            })
            .cloned()
            .collect()
    };
    if candidates.len() == 1 {
        return candidates.into_iter().next();
    }
    let pool = if candidates.is_empty() { legal } else { candidates };
    let matches: Vec<String> = pool
        .into_iter()
        .filter(|u| match av2_chess::san(fen, u) {
            Ok(s) => {
                let s = s.trim_end_matches(['+', '#']).to_string();
                s == bare || s.replace('=', "") == bare.replace('=', "")
            }
            Err(_) => false,
        })
        .collect();
    if matches.len() == 1 { matches.into_iter().next() } else { None }
}

/// `opening_routes._san_to_uci(text)`.
fn san_to_uci(text: &str) -> Result<Vec<String>, LineError> {
    if has_fen_header(text) {
        return Err(err("a line starts at the start position, without a FEN"));
    }
    let tokens = pgn_tokens(text);
    if tokens.is_empty() {
        return Err(err("no moves found in that line"));
    }
    if tokens.len() > MAX_PLIES {
        return Err(err(format!("a line is at most {MAX_PLIES} plies")));
    }
    let mut fen = av2_chess::start_fen();
    let mut ucis = Vec::new();
    for (ply, token) in tokens.iter().enumerate() {
        let Some(uci) = uci_for_san(&fen, token) else {
            let number = ply / 2 + 1;
            let side = if ply % 2 == 0 { "White" } else { "Black" };
            return Err(err(format!("move {number} for {side} (\"{token}\") is not a legal atomic move at that point of the line")));
        };
        fen = av2_chess::apply_move(&fen, &uci).map_err(|e| err(e.to_string()))?;
        ucis.push(uci);
    }
    Ok(ucis)
}

/// `opening_routes.validate(ucis, target_key)`: `(fens, keys)` of a line
/// replayed from the start position, both starting with it.
pub fn validate(ucis: &[String], target_key: Option<&str>) -> Result<(Vec<String>, Vec<String>), LineError> {
    if ucis.is_empty() {
        return Err(err("no moves in that line"));
    }
    if ucis.len() > MAX_PLIES || ucis.join(",").len() > MAX_CHARS {
        return Err(err(format!("a line is at most {MAX_PLIES} plies")));
    }
    let mut fen = av2_chess::start_fen();
    let mut fens = vec![fen.clone()];
    let mut keys = vec![av2_chess::key_of(&fen).to_hex()];
    for (i, uci) in ucis.iter().enumerate() {
        let ply = i + 1;
        let legal = av2_chess::legal_moves(&fen).unwrap_or_default();
        if !is_uci(uci) || !legal.contains(uci) {
            return Err(err(format!("ply {ply} ({uci}) is not a legal atomic move at that point of the line")));
        }
        fen = av2_chess::apply_move(&fen, uci).map_err(|e| err(e.to_string()))?;
        let key = av2_chess::key_of(&fen).to_hex();
        if keys.contains(&key) {
            return Err(err(format!("the line repeats a position at ply {ply}")));
        }
        fens.push(fen.clone());
        keys.push(key);
    }
    if let Some(t) = target_key
        && keys.last().map(String::as_str) != Some(t)
    {
        return Err(err("that line does not end on this position"));
    }
    Ok((fens, keys))
}

/// The declared lines: `{position_key: moves}` (the `OpeningRoute` rows).
pub type Declared = BTreeMap<String, Vec<String>>;

/// `opening_routes.route_for(key, catalogue_line, declared)`.
pub fn route_for(key: &str, catalogue_line: &[String], declared: &Declared) -> Option<Vec<String>> {
    let line = declared.get(key).filter(|l| !l.is_empty()).cloned().unwrap_or_else(|| catalogue_line.to_vec());
    if line.is_empty() || line.len() > MAX_PLIES {
        return None;
    }
    Some(line)
}

/// `opening_routes.explore_url(key, line)`.
pub fn explore_url(key: &str, line: Option<&[String]>) -> String {
    let mut url = format!("/atomicdb/explore/{key}/");
    if let Some(l) = line.filter(|l| !l.is_empty()) {
        url.push_str("?play=");
        url.push_str(&l.join(","));
    }
    url
}

/// `opening_routes.name_url(key, declared)`.
pub fn name_url(key: &str, catalog: &Catalog, declared: &Declared) -> String {
    let catalogue = catalog.lines.get(key).cloned().unwrap_or_default();
    explore_url(key, route_for(key, &catalogue, declared).as_deref())
}

/// `opening_routes.openable(pairs)`: `{key: line}` of the pairs whose line
/// the explorer will open as it is: it replays to `key` and every position
/// along it is in the tree.
pub fn openable(g: &dyn GraphRead, pairs: &[(String, Vec<String>)]) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for (key, line) in pairs {
        if line.is_empty() {
            continue;
        }
        let Ok((_, keys)) = validate(line, None) else { continue };
        if keys.last() != Some(key) {
            continue;
        }
        let in_tree = keys.iter().all(|k| Key::from_hex(k).is_ok_and(|k| g.lookup(&k.fingerprint()).is_some()));
        if in_tree {
            out.insert(key.clone(), line.clone());
        }
    }
    out
}

/// `opening_routes.set_route(key, ucis)`: declare `ucis` as the line of
/// `key` (or clear it with `[]`) in `declared`: `"set"`, `"cleared"` or
/// `"unchanged"`.  The positions along a set line are the writer's to
/// materialise (a click per ply).
pub fn set_route(declared: &mut Declared, key: &str, ucis: &[String]) -> Result<&'static str, LineError> {
    if ucis.is_empty() {
        return Ok(if declared.remove(key).is_some() { "cleared" } else { "unchanged" });
    }
    validate(ucis, Some(key))?;
    if declared.get(key).is_some_and(|l| l.as_slice() == ucis) {
        return Ok("unchanged");
    }
    declared.insert(key.to_string(), ucis.to_vec());
    Ok("set")
}
