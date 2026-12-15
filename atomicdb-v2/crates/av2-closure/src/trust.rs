//! REV-2.1 the trust gate, as data.  v1 reads `TrustedAccount` rows and the
//! `ATOMICDB_CLOSURE_TRUST_GATE` setting at apply time, and believes solver
//! disproofs (SOL-2.6) and six-piece table results (TB-2.2) from
//! `is_staff or username in ATOMICDB_TB_TRUSTED`; in v2 trust changes are
//! facts in the log (determinism register 11), so the writer keeps a
//! `TrustSet` built from them ([`TrustChange`]) and hands the doors the
//! account's standing.

use std::collections::BTreeSet;

/// The production default of `ATOMICDB_TB_TRUSTED` (env, default
/// `belzedar`).
pub const TB_TRUSTED_DEFAULT: &str = "belzedar";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustSet {
    /// `ATOMICDB_CLOSURE_TRUST_GATE` (default on).
    pub gate: bool,
    /// The `TrustedAccount` usernames (case-sensitive, as v1's filter).
    pub accounts: BTreeSet<String>,
    /// `ATOMICDB_TB_TRUSTED`.
    pub tb_trusted: BTreeSet<String>,
    /// Accounts with `is_staff`.
    pub staff: BTreeSet<String>,
}

impl Default for TrustSet {
    fn default() -> Self {
        TrustSet {
            gate: true,
            accounts: BTreeSet::new(),
            tb_trusted: BTreeSet::from([TB_TRUSTED_DEFAULT.to_string()]),
            staff: BTreeSet::new(),
        }
    }
}

/// A change of trust, logged as an input (`manage.py atomicdb_trust`, a
/// settings change, a staff flag).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustChange {
    /// `atomicdb_trust add` (`get_or_create`).
    Add { username: String },
    /// `atomicdb_trust remove`.
    Remove { username: String },
    /// `ATOMICDB_CLOSURE_TRUST_GATE`.
    Gate { enabled: bool },
    /// `ATOMICDB_TB_TRUSTED` (comma-separated in the env; names stripped,
    /// empty ones dropped).
    TbTrusted { usernames: Vec<String> },
    /// `User.is_staff`.
    Staff { username: String, staff: bool },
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

    /// `user.is_staff or user.username in ATOMICDB_TB_TRUSTED`: the solve
    /// view's `trusted_submitter` (SOL-2.6, read by SOL-2.4) and the
    /// six-piece gate of `prepare_tb_closure` (TB-2.2).
    pub fn trusted_submitter(&self, username: &str) -> bool {
        self.staff.contains(username) || self.tb_trusted.contains(username)
    }

    /// May this account submit analysis from an engine the reference-engine
    /// gate does not know?  Staff and listed `TrustedAccount`s only.  Unlike
    /// [`TrustSet::account_trusted`] this ignores the closure trust gate:
    /// with that gate off every account may close, but a custom engine still
    /// needs an account somebody vouched for.
    pub fn custom_engine_trusted(&self, username: &str) -> bool {
        !username.is_empty() && (self.staff.contains(username) || self.accounts.contains(username))
    }

    pub fn apply(&mut self, change: &TrustChange) {
        match change {
            TrustChange::Add { username } => {
                self.accounts.insert(username.clone());
            }
            TrustChange::Remove { username } => {
                self.accounts.remove(username);
            }
            TrustChange::Gate { enabled } => self.gate = *enabled,
            TrustChange::TbTrusted { usernames } => {
                self.tb_trusted = usernames.iter().map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).collect();
            }
            TrustChange::Staff { username, staff } => {
                if *staff {
                    self.staff.insert(username.clone());
                } else {
                    self.staff.remove(username);
                }
            }
        }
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

    /// test_closure_trust.py::CooperativeMateTests::test_the_gate_can_be_switched_off,
    /// test_tb.py::AtomicTablebaseTests::test_trusted_default_contains_owner
    #[test]
    fn changes_and_the_submitter() {
        let mut t = TrustSet::default();
        t.apply(&TrustChange::Add { username: "friend".into() });
        assert!(t.account_trusted("friend"));
        t.apply(&TrustChange::Remove { username: "friend".into() });
        assert!(!t.account_trusted("friend"));
        t.apply(&TrustChange::Gate { enabled: false });
        assert!(t.account_trusted("stranger"));
        assert!(t.trusted_submitter("belzedar"));
        assert!(!t.trusted_submitter("solver"));
        t.apply(&TrustChange::Staff { username: "solver".into(), staff: true });
        assert!(t.trusted_submitter("solver"));
        t.apply(&TrustChange::TbTrusted { usernames: vec![" a ".into(), String::new()] });
        assert!(t.trusted_submitter("a") && !t.trusted_submitter("belzedar"));
    }

    /// A custom engine needs a listed or staff account, whatever the closure gate says.
    #[test]
    fn custom_engines_need_a_vouched_account() {
        let mut t = TrustSet { gate: false, ..TrustSet::default() };
        assert!(t.account_trusted("stranger") && !t.custom_engine_trusted("stranger"));
        t.apply(&TrustChange::Add { username: "jean_heibig".into() });
        t.apply(&TrustChange::Staff { username: "admin".into(), staff: true });
        assert!(t.custom_engine_trusted("jean_heibig") && t.custom_engine_trusted("admin"));
        assert!(!t.custom_engine_trusted("Jean_heibig") && !t.custom_engine_trusted(""));
        t.apply(&TrustChange::Remove { username: "jean_heibig".into() });
        assert!(!t.custom_engine_trusted("jean_heibig"));
    }
}
