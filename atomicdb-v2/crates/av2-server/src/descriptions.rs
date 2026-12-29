//! The descriptions of openings (seaside_cliff, 29-Dec-2026): a short text
//! and one optional link on the page of a position with a name of its own.
//! Anyone suggests one (`describe/<key>/`), the approvers of names decide
//! (`suggestions/description/`), and at most one is in force on a position:
//! an approval replaces the one before it.
//!
//! Writer state like the names' (`moderation.rs`): decisions read these rows
//! and log `Meta` facts, which `PeopleState::replay` re-applies and the
//! projection mirrors (`opening_description`).

use crate::moderation::{Decision, Ms, NameState, SUGGESTIONS_PER_IP_DAY, collapse, cut};
use av2_facts::meta::MetaOp;

pub const TEXT_MIN_CHARS: usize = 10;
pub const TEXT_MAX_CHARS: usize = 400;
pub const LINK_MAX_CHARS: usize = 300;

const DAY: Ms = 86_400_000;

/// A row of `opening_description`: `PENDING`, `APPROVED` (in force),
/// `REJECTED`, `REPLACED` (a later one was approved) or `REMOVED` (an
/// approver took it off).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Description {
    pub id: u64,
    pub key: String,
    pub text: String,
    pub link: String,
    pub suggested_by: String,
    pub ip: String,
    pub created: Ms,
    pub status: String,
}

/// The link as it is kept: empty, or an `https` address without spaces,
/// quotes or angle brackets.  `None`: not a link.
pub fn read_link(raw: &str) -> Option<String> {
    let link = raw.trim();
    if link.is_empty() {
        return Some(String::new());
    }
    let host = link.strip_prefix("https://")?.split(['/', '?', '#']).next()?;
    let host_ok = host.contains('.') && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
    let ok = link.chars().count() <= LINK_MAX_CHARS && link.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '<' | '>'));
    (host_ok && ok).then(|| link.to_string())
}

impl NameState {
    /// The state change of a logged op (decisions and replay alike).
    pub(crate) fn change_description(&mut self, at: Ms, op: &MetaOp) {
        match op {
            MetaOp::DescriptionSuggest { id, key, text, link, suggested_by, ip } => {
                self.descriptions.insert(
                    *id,
                    Description {
                        id: *id,
                        key: key.clone(),
                        text: text.clone(),
                        link: link.clone(),
                        suggested_by: suggested_by.clone(),
                        ip: ip.clone(),
                        created: at,
                        status: "PENDING".into(),
                    },
                );
            }
            MetaOp::DescriptionResolve { id, status, .. } => {
                let Some(key) = self.descriptions.get_mut(id).map(|d| {
                    d.status = status.clone();
                    d.key.clone()
                }) else {
                    return;
                };
                if status == "APPROVED" {
                    for d in self.descriptions.values_mut().filter(|d| d.id != *id && d.key == key && d.status == "APPROVED") {
                        d.status = "REPLACED".into();
                    }
                }
            }
            _ => {}
        }
    }

    /// The description a position shows.
    pub fn description(&self, key: &str) -> Option<&Description> {
        self.descriptions.values().find(|d| d.key == key && d.status == "APPROVED")
    }

    /// `describe/<key>/` on an existing position: `ok`, `updated` (the
    /// author's own PENDING text is replaced), `invalid`, `bad-link`,
    /// `unnamed`, `unchanged`, `duplicate`, `rate-limited`.
    pub fn describe(&mut self, now: Ms, key: &str, text: &str, link: &str, account: &str, ip: &str) -> Decision {
        let mut d = Decision::default();
        let text = collapse(text);
        if !(TEXT_MIN_CHARS..=TEXT_MAX_CHARS).contains(&text.chars().count()) || text.chars().any(char::is_control) {
            d.status = "invalid";
            return d;
        }
        let Some(link) = read_link(link) else {
            d.status = "bad-link";
            return d;
        };
        if self.current_name(key).0.is_none() {
            d.status = "unnamed";
            return d;
        }
        if self.description(key).is_some_and(|n| n.text == text && n.link == link) {
            d.status = "unchanged";
            return d;
        }
        let waiting = || self.descriptions.values().filter(|n| n.key == key && n.status == "PENDING");
        let own = waiting()
            .filter(|n| if account.is_empty() { n.ip == ip && n.suggested_by.is_empty() } else { n.suggested_by == account })
            .map(|n| n.id)
            .max();
        if own.is_none() {
            if waiting().any(|n| n.ip == ip) {
                d.status = "duplicate";
                return d;
            }
            if self.descriptions.values().filter(|n| n.ip == ip && n.created >= now - DAY).count() >= SUGGESTIONS_PER_IP_DAY {
                d.status = "rate-limited";
                return d;
            }
        }
        let id = own.unwrap_or_else(|| self.descriptions.keys().next_back().map_or(1, |m| m + 1));
        let op = MetaOp::DescriptionSuggest { id, key: key.into(), text, link, suggested_by: account.into(), ip: ip.into() };
        self.log(&mut d, now, op);
        d.status = if own.is_some() { "updated" } else { "ok" };
        d
    }

    /// `suggestions/description/`: `approve` or `reject` a PENDING one,
    /// `remove` the one in force.  The answer is the state written, or
    /// `ignored`.
    pub fn moderate_description(&mut self, now: Ms, approver: &str, id: Option<u64>, action: &str) -> Decision {
        let mut d = Decision { status: "ignored", ..Decision::default() };
        let (from, to) = match action {
            "approve" => ("PENDING", "APPROVED"),
            "reject" => ("PENDING", "REJECTED"),
            "remove" => ("APPROVED", "REMOVED"),
            _ => return d,
        };
        let Some(id) = id.filter(|i| self.descriptions.get(i).is_some_and(|n| n.status == from)) else { return d };
        self.log(&mut d, now, MetaOp::DescriptionResolve { id, status: to.into(), resolved_by: cut(approver, 64) });
        d.status = to;
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_a_plain_https_address() {
        assert_eq!(read_link("  "), Some(String::new()));
        for ok in ["https://lichess.org/study/abcd1234/efgh5678", "https://www.chess.com/game/live/1?move=3#a"] {
            assert_eq!(read_link(&format!(" {ok} ")).as_deref(), Some(ok));
        }
        let long = format!("https://lichess.org/{}", "a".repeat(LINK_MAX_CHARS));
        for bad in [
            "lichess.org/abcd1234",
            "http://lichess.org/abcd1234",
            "javascript:alert(1)",
            "https://",
            "https://localhost/x",
            "https://user@lichess.org/x",
            "https://lichess.org/a b",
            "https://lichess.org/\"onclick=x",
            long.as_str(),
        ] {
            assert_eq!(read_link(bad), None, "{bad}");
        }
    }
}
