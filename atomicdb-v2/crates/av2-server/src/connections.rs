//! Which accounts ask from the same connection, so that together they get the
//! turns of one account (`QueueState::set_connections`).
//!
//! An account belongs to the connection of its last request.  The file next
//! to the store keeps that over a restart; it holds a hash of the address,
//! never the address, and nothing here is shown on any page.

use av2_queue::Ms;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// An account that asked for nothing in this long shares with nobody.
const FORGET: Ms = 7 * 24 * 3_600_000;
/// How often the forgotten ones are taken out and the file is written again.
const TIDY: Ms = 3_600_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Seen {
    net: String,
    at: Ms,
}

/// The accounts and the connection each one asked from last.
#[derive(Debug, Default)]
pub struct Connections {
    path: Option<PathBuf>,
    seen: BTreeMap<String, Seen>,
    tidied: Ms,
}

/// The connection of an address: the address, or the first 64 bits of a v6
/// one (a home gets that many).  `None` for one that says nothing.
fn net_of(ip: &str) -> Option<String> {
    let net = match ip.trim().parse::<IpAddr>().ok()?.to_canonical() {
        IpAddr::V4(a) if a.is_loopback() || a.is_private() || a.is_unspecified() => return None,
        IpAddr::V6(a) if a.is_loopback() || a.is_unspecified() => return None,
        IpAddr::V4(a) => a.to_string(),
        IpAddr::V6(a) => a.segments()[..4].iter().map(|s| format!("{s:x}")).collect::<Vec<_>>().join(":"),
    };
    let mut h = DefaultHasher::new();
    net.hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

impl Connections {
    /// What the file at `path` says; a missing or unreadable one is a fresh start.
    pub fn open(path: &Path, now: Ms) -> Connections {
        let mut seen: BTreeMap<String, Seen> = match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                eprintln!("av2-server: connections: {} unreadable ({e}): starting over", path.display());
                BTreeMap::new()
            }),
            Err(_) => BTreeMap::new(),
        };
        seen.retain(|_, s| s.at > now - FORGET);
        Connections { path: Some(path.to_path_buf()), seen, tidied: now }
    }

    /// Account -> number of its connection, for the connections that more
    /// than one account uses.
    pub fn shared(&self) -> Arc<BTreeMap<String, u32>> {
        let mut of: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (account, s) in &self.seen {
            of.entry(&s.net).or_default().push(account);
        }
        let many = of.into_values().filter(|v| v.len() > 1).enumerate();
        Arc::new(many.flat_map(|(n, v)| v.into_iter().map(move |a| (a.to_string(), n as u32))).collect())
    }

    /// A request of `account` from `ip`; an empty `ip` (a line sweep at work)
    /// keeps the connection it has.  `Some` when who shares may have changed.
    pub fn note(&mut self, account: &str, ip: &str, now: Ms) -> Option<Arc<BTreeMap<String, u32>>> {
        if account.is_empty() {
            return None;
        }
        let net = net_of(ip);
        let moved = net.is_some() && self.seen.get(account).map(|s| &s.net) != net.as_ref();
        if let Some(net) = net {
            self.seen.insert(account.to_string(), Seen { net, at: now });
        } else if let Some(s) = self.seen.get_mut(account) {
            s.at = now;
        }
        if !moved && now - self.tidied < TIDY {
            return None;
        }
        self.tidied = now;
        let n = self.seen.len();
        self.seen.retain(|_, s| s.at > now - FORGET);
        self.save();
        (moved || self.seen.len() < n).then(|| self.shared())
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let tmp = path.with_extension("tmp");
        let done = serde_json::to_vec(&self.seen).map_err(std::io::Error::other).and_then(|b| {
            std::fs::write(&tmp, b)?;
            std::fs::rename(&tmp, path)
        });
        if let Err(e) = done {
            eprintln!("av2-server: connections: {}: {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_of_one_connection_are_found_and_forgotten() {
        let dir = std::env::temp_dir().join(format!("av2-conn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("connections.json");
        let mut c = Connections::open(&path, 0);
        assert!(c.note("ann", "203.0.113.7", 1).unwrap().is_empty());
        assert!(c.note("", "203.0.113.7", 1).is_none(), "nobody is signed in");
        assert!(c.note("bob", "127.0.0.1", 1).is_none(), "says nothing");
        let two = c.note("bob", "203.0.113.7", 2).unwrap();
        assert_eq!(two.len(), 2);
        assert_eq!(two["ann"], two["bob"]);
        assert!(c.note("bob", "203.0.113.7", 3).is_none(), "nothing new");
        // The same home, by its first 64 bits.
        c.note("cat", "2001:db8:1:2:aaaa::1", 3);
        assert_eq!(c.note("dan", "2001:db8:1:2:bbbb::9", 3).unwrap().len(), 4);
        // The file brings it back, with no address in it.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("203.0.113") && !text.contains("2001:db8"), "{text}");
        let mut c = Connections::open(&path, 4);
        assert_eq!(c.shared().len(), 4);
        // Bob moves house: ann is alone again.
        let left = c.note("bob", "198.51.100.4", 4).unwrap();
        assert!(!left.contains_key("ann") && !left.contains_key("bob"));
        // Dan does not ask for a week; cat does, always from the same place,
        // the last time by a line sweep.
        assert_eq!(c.shared().len(), 2);
        assert!(c.note("cat", "2001:db8:1:2:aaaa::1", FORGET - TIDY).is_none());
        assert!(c.note("cat", "", FORGET + 4).unwrap().is_empty());
        assert!(c.seen.contains_key("cat") && !c.seen.contains_key("dan"));
        // Nor does a restart bring back who was away.
        let c = Connections::open(&path, 2 * FORGET + 5);
        assert!(c.seen.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
