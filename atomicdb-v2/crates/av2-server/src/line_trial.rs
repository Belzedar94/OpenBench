//! The switch of the line trial (`av2_landing::line`, docs/landing.md 5c):
//! which searches also write the positions of their best line.
//!
//! - `AV2_WRITE_LINES_BELOW=<fen>`: searches of that position and below it.
//!   Unset, empty or unreadable: none.
//! - `AV2_WRITE_LINES_HALF=1`: only half of them, by the position's key
//!   ([`in_half`]), so the other half, searched on the same days, is what the
//!   trial is compared with.
//! - `POST /admin/write-lines?on=0` stops it without a restart, `on=1` starts
//!   it again, neither reads it.  A restart goes back to the environment.

use av2_model::{Fingerprint, Key};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub struct LineTrial {
    pub below: Fingerprint,
    pub half: bool,
    on: AtomicBool,
}

/// The half that writes its lines: the 24th hex character of the key is even
/// (`substr(key, 24, 1) IN ('0','2','4','6','8','a','c','e')` in SQL).
pub fn in_half(key: &Key) -> bool {
    key.fingerprint().0[11] & 1 == 0
}

impl LineTrial {
    pub fn new(below: Fingerprint, half: bool) -> LineTrial {
        LineTrial { below, half, on: AtomicBool::new(true) }
    }

    /// From the environment; `Err` says why a value given is not used.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Result<Option<LineTrial>, String> {
        let Some(fen) = get("AV2_WRITE_LINES_BELOW").filter(|f| !f.trim().is_empty()) else { return Ok(None) };
        if av2_chess::pf::validate_fen(fen.trim()) != 1 {
            return Err(format!("AV2_WRITE_LINES_BELOW is not a position: {fen}"));
        }
        let new = av2_expand::NewPosition::from_fen(fen.trim()).map_err(|e| format!("AV2_WRITE_LINES_BELOW: {e}"))?;
        let half = get("AV2_WRITE_LINES_HALF").is_some_and(|v| v.trim() == "1");
        Ok(Some(LineTrial::new(new.key.fingerprint(), half)))
    }

    /// Whether a search of `key` takes part, its place in the tree aside.
    pub fn takes(&self, key: &Key) -> bool {
        self.on.load(Relaxed) && (!self.half || in_half(key))
    }

    /// `POST /admin/write-lines[?on=0|1]`.
    pub fn admin(&self, query: &str) -> Result<Value, (u16, String)> {
        match crate::trust_admin::param(query, "on").as_deref() {
            None => {}
            Some("0") => self.on.store(false, Relaxed),
            Some("1") => self.on.store(true, Relaxed),
            Some(_) => return Err((400, "on is 0 or 1".into())),
        }
        Ok(json!({"ok": true, "on": self.on.load(Relaxed), "half": self.half}))
    }
}
