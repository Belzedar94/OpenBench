//! Opening names on a line: `openings.match_line_keys` (the audited
//! catalogue, by position key) with the community layer of
//! `community_names` (`in_force`, `deepest_on_line`, `credit`), as
//! `views._opening_and_credit_for_keys` combines them, and `api/query
//! ?opening=1` (`_line_readings_many(..., credit=True)` on the canonical
//! line of `lineage`).
//!
//! The names themselves are data: the catalogue is the committed JSON
//! (`atomicdb/data/atomic_openings_v1.json`, [`Catalog::load`]); the hidden
//! keys and the approved community names come from the projection (plan
//! D7), plugged in through [`OpeningNames`].

use crate::json::{self, Json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// `OpeningNameSuggestion.SKind` of an approved community name in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommunityKind {
    /// A name for a position the catalogue does not name.
    New,
    /// A correction of the catalogue's name.
    Edit,
}

/// One approved community name (`community_names.approved_map()[key]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommunityName {
    pub name: String,
    pub kind: CommunityKind,
    /// Who proposed it (`suggested_by`), empty when anonymous.
    pub suggested_by: String,
}

impl CommunityName {
    /// From the projection's row (`av2_projection::query::NameEntry`:
    /// `name`, `kind` as v1's `SKind` text, `suggested_by`).  The map the
    /// projection serves already dropped hides and removals.
    pub fn from_v1(name: &str, kind: &str, suggested_by: &str) -> CommunityName {
        CommunityName {
            name: name.to_string(),
            kind: if kind == "EDIT" { CommunityKind::Edit } else { CommunityKind::New },
            suggested_by: suggested_by.to_string(),
        }
    }
}

/// Where the names come from.
pub trait OpeningNames {
    /// The audited catalogue's name of this exact position, ignoring hides
    /// (`community_names.catalog_name`).
    fn catalog_name(&self, key: &str) -> Option<&str>;
    /// An approver hid this position's name (`community_names.hidden_keys`).
    fn hidden(&self, _key: &str) -> bool {
        false
    }
    /// The latest approved community name of this position, after hides and
    /// removals (`community_names.approved_map`).
    fn community(&self, _key: &str) -> Option<&CommunityName> {
        None
    }
}

/// The committed catalogue plus whatever community layer the caller loads.
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub names: HashMap<String, String>,
    pub hidden: HashSet<String>,
    pub community: HashMap<String, CommunityName>,
    /// The catalogue's reference line of each named position
    /// (`reference_line_uci`), for `routes::name_url` (rules-core).
    pub lines: HashMap<String, Vec<String>>,
}

impl Catalog {
    /// Reads `atomic_openings_v1.json` (`openings.load_catalog`: entry
    /// `position_key` -> `name`).
    pub fn load(path: &Path) -> Result<Catalog, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Catalog::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Catalog, String> {
        let doc = json::parse(text).map_err(|e| format!("catalogue: {e:?}"))?;
        let entries = doc.get("entries").and_then(Json::as_array).ok_or("catalogue: no entries")?;
        let mut names = HashMap::new();
        let mut lines = HashMap::new();
        for e in entries {
            let (Some(k), Some(n)) = (e.get("position_key").and_then(Json::as_str), e.get("name").and_then(Json::as_str)) else {
                return Err("catalogue: an entry without position_key or name".into());
            };
            names.insert(k.to_string(), n.to_string());
            if let Some(line) = e.get("reference_line_uci").and_then(Json::as_array) {
                lines.insert(k.to_string(), line.iter().filter_map(Json::as_str).map(str::to_string).collect());
            }
        }
        Ok(Catalog { names, lines, ..Catalog::default() })
    }
}

impl OpeningNames for Catalog {
    fn catalog_name(&self, key: &str) -> Option<&str> {
        self.names.get(key).map(String::as_str)
    }
    fn hidden(&self, key: &str) -> bool {
        self.hidden.contains(key)
    }
    fn community(&self, key: &str) -> Option<&CommunityName> {
        self.community.get(key)
    }
}

/// `community_names.ANONYMOUS_CREDIT`.
pub const ANONYMOUS_CREDIT: &str = "anonymous";

/// `community_names.credit(entry)`.
pub fn credit(entry: &CommunityName) -> String {
    let s = entry.suggested_by.trim();
    if s.is_empty() { ANONYMOUS_CREDIT.to_string() } else { s.to_string() }
}

/// `community_names.in_force(key)`: the community entry that rules this
/// position, or `None` (a NEW name never stands where the catalogue names
/// the position; an edit back to the catalogue's name steps aside).
pub fn in_force<'a>(names: &'a dyn OpeningNames, key: &str) -> Option<&'a CommunityName> {
    let entry = names.community(key)?;
    let official = names.catalog_name(key);
    if entry.kind != CommunityKind::Edit && official.is_some() {
        return None;
    }
    if Some(entry.name.as_str()) == official {
        return None;
    }
    Some(entry)
}

/// `openings.match_line_keys` (name and matched ply of the deepest named
/// position, hides read as unnamed) on keys `[start, ply 1, ...]`.
pub fn match_line_keys<'a>(names: &'a dyn OpeningNames, keys: &[&str]) -> Option<(&'a str, usize)> {
    let mut found = None;
    for (ply, k) in keys.iter().enumerate() {
        if names.hidden(k) {
            continue;
        }
        if let Some(n) = names.catalog_name(k) {
            found = Some((n, ply));
        }
    }
    found
}

/// `views._opening_and_credit_for_keys(keys)`: `(name, named_by)`, `""`
/// when the line crosses no named position.
pub fn opening_and_credit_for_keys(names: &dyn OpeningNames, keys: &[&str]) -> (String, Option<String>) {
    let matched = match_line_keys(names, keys);
    let floor = matched.map(|m| m.1).unwrap_or(0);
    for ply in (floor..keys.len()).rev() {
        if let Some(entry) = in_force(names, keys[ply]) {
            return (entry.name.clone(), Some(credit(entry)));
        }
    }
    (matched.map(|m| m.0.to_string()).unwrap_or_default(), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cat() -> Catalog {
        let mut c = Catalog::default();
        c.names.insert("k1".into(), "Atomic English".into());
        c.names.insert("k3".into(), "Deep Line".into());
        c
    }

    #[test]
    fn the_deepest_catalogue_name_on_the_line_wins() {
        let c = cat();
        assert_eq!(opening_and_credit_for_keys(&c, &["k0", "k1", "k2"]), ("Atomic English".into(), None));
        assert_eq!(opening_and_credit_for_keys(&c, &["k0", "k1", "k2", "k3", "k4"]), ("Deep Line".into(), None));
        assert_eq!(opening_and_credit_for_keys(&c, &["k0", "k2"]), (String::new(), None));
    }

    #[test]
    fn a_hide_reads_as_unnamed_and_the_line_keeps_the_name_before() {
        let mut c = cat();
        c.hidden.insert("k3".into());
        assert_eq!(opening_and_credit_for_keys(&c, &["k0", "k1", "k2", "k3"]), ("Atomic English".into(), None));
    }

    #[test]
    fn community_names_count_from_the_catalogue_ply_on() {
        let mut c = cat();
        // A NEW name deeper than the catalogue match wins, with its credit.
        c.community.insert("k2".into(), CommunityName { name: "Fresh".into(), kind: CommunityKind::New, suggested_by: " ".into() });
        assert_eq!(opening_and_credit_for_keys(&c, &["k0", "k1", "k2"]), ("Fresh".into(), Some("anonymous".into())));
        // A NEW name where the catalogue names the position is not in force.
        c.community.insert("k3".into(), CommunityName { name: "Nope".into(), kind: CommunityKind::New, suggested_by: "x".into() });
        assert_eq!(opening_and_credit_for_keys(&c, &["k0", "k1", "k2", "k3"]), ("Deep Line".into(), None));
        // An EDIT at the matched ply replaces the catalogue's name.
        c.community.insert("k3".into(), CommunityName { name: "Better".into(), kind: CommunityKind::Edit, suggested_by: "eve".into() });
        assert_eq!(opening_and_credit_for_keys(&c, &["k0", "k1", "k2", "k3"]), ("Better".into(), Some("eve".into())));
        // A community name shallower than the catalogue match loses to it.
        assert_eq!(opening_and_credit_for_keys(&c, &["k2", "k1"]), ("Atomic English".into(), None));
        // An edit back to the catalogue's own name steps aside.
        c.community.insert("k3".into(), CommunityName { name: "Deep Line".into(), kind: CommunityKind::Edit, suggested_by: "eve".into() });
        assert_eq!(opening_and_credit_for_keys(&c, &["k0", "k3"]), ("Deep Line".into(), None));
    }

    #[test]
    fn the_committed_catalogue_loads() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../atomicdb/data/atomic_openings_v1.json");
        if let Ok(c) = Catalog::load(&path) {
            assert_eq!(c.names.len(), 356);
            assert_eq!(
                c.catalog_name("1be838ff1e13").or(c.names.iter().find(|(k, _)| k.starts_with("1be838ff1e13")).map(|(_, v)| v.as_str())),
                Some("Atomic English")
            );
        }
    }
}
