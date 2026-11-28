//! REV-2.1 the trust gate, as data.  v1 reads `TrustedAccount` rows and the
//! `ATOMICDB_CLOSURE_TRUST_GATE` setting at apply time; in v2 trust changes
//! are facts in the log (determinism register 11), so the writer keeps a
//! `TrustSet` built from them and hands the landing the account's standing.

use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustSet {
    /// `ATOMICDB_CLOSURE_TRUST_GATE` (default on).
    pub gate: bool,
    /// The `TrustedAccount` usernames (case-sensitive, as v1's filter).
    pub accounts: BTreeSet<String>,
}

impl Default for TrustSet {
    fn default() -> Self {
        TrustSet { gate: true, accounts: BTreeSet::new() }
    }
}

impl TrustSet {
    /// `account_trusted(username)`: may this account close positions with
    /// lines the server did not prove?  True with the gate off; false for an
    /// empty name; else whether the account is listed.
    pub fn account_trusted(&self, username: &str) -> bool {
        if !self.gate {
            return true;
        }
        if username.is_empty() {
            return false;
        }
        self.accounts.contains(username)
    }
}

/// The account a landing is judged by: `AnalysisTask.delivered_by`, else the
/// payload's `username` (`apply_job`).
pub fn delivering_account<'a>(delivered_by: Option<&'a str>, payload_username: Option<&'a str>) -> &'a str {
    match delivered_by {
        Some(d) if !d.is_empty() => d,
        _ => payload_username.unwrap_or(""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// test_closure_trust.py::TrustCommandTests::test_add_list_remove (the gate half)
    #[test]
    fn the_gate() {
        let mut t = TrustSet::default();
        t.accounts.insert("Torom".into());
        t.accounts.insert("BManBJ".into());
        assert!(t.account_trusted("Torom"));
        assert!(!t.account_trusted("torom"));
        assert!(!t.account_trusted(""));
        t.accounts.remove("Torom");
        assert!(!t.account_trusted("Torom"));
        let open = TrustSet { gate: false, ..TrustSet::default() };
        assert!(open.account_trusted(""));
        assert_eq!(delivering_account(Some("a"), Some("b")), "a");
        assert_eq!(delivering_account(None, Some("b")), "b");
        assert_eq!(delivering_account(Some(""), None), "");
    }
}
