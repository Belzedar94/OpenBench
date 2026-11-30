//! OpenBench's accounts, read from Django's database: worker and script
//! credentials (`views._auth_pair`) and the session cookie of the GET doors.
//!
//! Production (checked 28-Nov-2026, read-only): Django 4.2.30, the default
//! database is the SQLite file `/opt/openbench/db.sqlite3` (gunicorn runs
//! without `OPENBENCH_POSTGRES_DB`), `ModelBackend`, every one of the 103
//! accounts hashed with `pbkdf2_sha256` at 600,000 iterations,
//! `OpenBench_profile.enabled` next to `user_id`.  v2 opens that file
//! read-only and never writes it: Django keeps owning accounts and sessions.
//!
//! `_auth_pair(username, password)`:
//!
//! 1. a cached success (300 s, keyed by an HMAC of the pair with
//!    `SECRET_KEY`, never the password) is re-checked in one query: the
//!    account still active with an enabled profile, the same username, and
//!    the SHA-256 of the stored hash unchanged.  A password change or a
//!    disabled profile takes effect on the next request;
//! 2. otherwise Django's `authenticate`: the user by exact username, the
//!    password against its hash, `is_active`; then `Profile.enabled`.
//!    Failures are never cached.  An unknown username still runs the hasher
//!    once (Django does, against timing attacks).
//!
//! Not done (Django writes, v2 never does): rehashing a password whose
//! hasher or iteration count is outdated on a successful login.  All
//! production hashes are current.

use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

/// `views.AUTH_CACHE_SECONDS`.
pub const AUTH_CACHE_SECONDS: u64 = 300;

/// An authenticated OpenBench account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: i64,
    pub username: String,
    pub is_staff: bool,
}

/// Who a worker's or script's credentials belong to (`_auth_pair`).
pub trait Accounts: Send + Sync {
    fn authenticate(&self, username: &str, password: &str) -> Option<Account>;
    /// `Profile.enabled` of an account (`depth.may_choose` needs it).
    fn enabled(&self, username: &str) -> bool;
}

/// Who a session cookie belongs to (the GET doors of my-queue/my-workers).
pub trait Sessions: Send + Sync {
    fn user(&self, session_key: &str) -> Option<Account>;
}

/// Nobody: every credential is refused, every visitor anonymous.
pub struct Nobody;

impl Accounts for Nobody {
    fn authenticate(&self, _: &str, _: &str) -> Option<Account> {
        None
    }
    fn enabled(&self, _: &str) -> bool {
        false
    }
}

impl Sessions for Nobody {
    fn user(&self, _: &str) -> Option<Account> {
        None
    }
}

// ------------------------------------------------------------ hashers

/// PBKDF2-HMAC-SHA256 (RFC 8018), as Django's `PBKDF2PasswordHasher`.
fn pbkdf2(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    let keyed = HmacSha256::new_from_slice(password).expect("any key length");
    for (block, chunk) in out.chunks_mut(32).enumerate() {
        let mut mac = keyed.clone();
        mac.update(salt);
        mac.update(&((block as u32) + 1).to_be_bytes());
        let mut u: [u8; 32] = mac.finalize().into_bytes().into();
        let mut t = u;
        for _ in 1..iterations {
            let mut mac = keyed.clone();
            mac.update(&u);
            u = mac.finalize().into_bytes().into();
            for (a, b) in t.iter_mut().zip(u.iter()) {
                *a ^= b;
            }
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Django `check_password(raw, encoded)` for `pbkdf2_sha256`
/// (`pbkdf2_sha256$<iterations>$<salt>$<base64 hash>`).
/// Any other or unusable hash answers false.
pub fn check_password(raw: &str, encoded: &str) -> bool {
    let mut parts = encoded.splitn(4, '$');
    let (Some(algo), Some(iterations), Some(salt), Some(hash)) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let Ok(iterations) = iterations.parse::<u32>() else { return false };
    if iterations == 0 {
        return false;
    }
    let Ok(expected) = base64::engine::general_purpose::STANDARD.decode(hash) else { return false };
    let mut got = vec![0u8; expected.len().max(1)];
    match algo {
        "pbkdf2_sha256" => pbkdf2(raw.as_bytes(), salt.as_bytes(), iterations, &mut got),
        // `pbkdf2_sha1` and the other hashers: no production account uses them.
        _ => return false,
    }
    !expected.is_empty() && ct_eq(&got, &expected)
}

/// `make_password` with `pbkdf2_sha256` (tests and the test-database tool).
pub fn make_password(raw: &str, salt: &str, iterations: u32) -> String {
    let mut out = [0u8; 32];
    pbkdf2(raw.as_bytes(), salt.as_bytes(), iterations, &mut out);
    format!("pbkdf2_sha256${iterations}${salt}${}", base64::engine::general_purpose::STANDARD.encode(out))
}

/// Django `salted_hmac(key_salt, value, secret)` with SHA-256.
pub fn salted_hmac(key_salt: &str, value: &[u8], secret: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(key_salt.as_bytes());
    h.update(secret.as_bytes());
    let key = h.finalize();
    let mut mac = HmacSha256::new_from_slice(&key).expect("any key length");
    mac.update(value);
    mac.finalize().into_bytes().into()
}

// ------------------------------------------------------------ the database

/// Django's account tables in its SQLite file, opened read-only, with v1's
/// five-minute success cache.
pub struct DjangoAccounts {
    conn: Mutex<rusqlite::Connection>,
    secret: String,
    ttl: Duration,
    /// `HMAC(pair) -> (stored at, user id, SHA-256 of the stored hash)`.
    cache: Mutex<HashMap<String, (Instant, i64, String)>>,
    /// The hash an unknown username is checked against (timing).
    dummy: String,
}

struct UserRow {
    id: i64,
    username: String,
    password: String,
    active: bool,
    staff: bool,
}

impl DjangoAccounts {
    pub fn open(path: &str, secret: String) -> rusqlite::Result<DjangoAccounts> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )?;
        Ok(Self::with_connection(conn, secret))
    }

    pub fn with_connection(conn: rusqlite::Connection, secret: String) -> DjangoAccounts {
        let _ = conn.busy_timeout(Duration::from_millis(2000));
        DjangoAccounts {
            conn: Mutex::new(conn),
            secret,
            ttl: Duration::from_secs(AUTH_CACHE_SECONDS),
            cache: Mutex::new(HashMap::new()),
            dummy: make_password("", "av2dummysalt", 600_000),
        }
    }

    fn cache_key(&self, username: &str, password: &str) -> Option<String> {
        if username.is_empty() || password.is_empty() {
            return None;
        }
        let mut mac = HmacSha256::new_from_slice(self.secret.as_bytes()).expect("any key length");
        mac.update(username.as_bytes());
        mac.update(b"\0");
        mac.update(password.as_bytes());
        Some(hex::encode(mac.finalize().into_bytes()))
    }

    fn fingerprint(stored: &str) -> String {
        hex::encode(Sha256::digest(stored.as_bytes()))
    }

    fn user_by_name(&self, username: &str) -> Option<UserRow> {
        let conn = self.conn.lock().ok()?;
        conn.query_row("SELECT id, username, password, is_active, is_staff FROM auth_user WHERE username = ?1", [username], |r| {
            Ok(UserRow { id: r.get(0)?, username: r.get(1)?, password: r.get(2)?, active: r.get(3)?, staff: r.get(4)? })
        })
        .ok()
    }

    /// The cache's re-check: active, enabled profile (one query).
    fn enabled_active_by_id(&self, id: i64) -> Option<UserRow> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT u.id, u.username, u.password, u.is_active, u.is_staff FROM \"OpenBench_profile\" p \
             JOIN auth_user u ON u.id = p.user_id WHERE p.user_id = ?1 AND p.enabled AND u.is_active LIMIT 1",
            [id],
            |r| Ok(UserRow { id: r.get(0)?, username: r.get(1)?, password: r.get(2)?, active: r.get(3)?, staff: r.get(4)? }),
        )
        .ok()
    }

    fn profile_enabled(&self, user_id: i64) -> bool {
        let Ok(conn) = self.conn.lock() else { return false };
        conn.query_row("SELECT 1 FROM \"OpenBench_profile\" WHERE user_id = ?1 AND enabled LIMIT 1", [user_id], |_| Ok(())).is_ok()
    }

    fn cache_hit(&self, key: &str, username: &str) -> Option<Account> {
        let (at, id, fingerprint) = self.cache.lock().ok()?.get(key).cloned()?;
        let fresh = at.elapsed() < self.ttl;
        let row = if fresh { self.enabled_active_by_id(id) } else { None };
        match row {
            Some(u) if u.username == username && Self::fingerprint(&u.password) == fingerprint => {
                Some(Account { id: u.id, username: u.username, is_staff: u.staff })
            }
            _ => {
                if let Ok(mut c) = self.cache.lock() {
                    c.remove(key);
                }
                None
            }
        }
    }
}

impl Accounts for DjangoAccounts {
    fn authenticate(&self, username: &str, password: &str) -> Option<Account> {
        let key = self.cache_key(username, password);
        if let Some(k) = &key
            && let Some(a) = self.cache_hit(k, username)
        {
            return Some(a);
        }
        let Some(u) = self.user_by_name(username) else {
            // Django: "Run the default password hasher once to reduce the
            // timing difference between an existing and a nonexistent user".
            let _ = check_password(password, &self.dummy);
            return None;
        };
        if !check_password(password, &u.password) || !u.active || !self.profile_enabled(u.id) {
            return None;
        }
        if let Some(k) = key
            && let Ok(mut c) = self.cache.lock()
        {
            if c.len() > 10_000 {
                let ttl = self.ttl;
                c.retain(|_, (at, _, _)| at.elapsed() < ttl);
            }
            c.insert(k, (Instant::now(), u.id, Self::fingerprint(&u.password)));
        }
        Some(Account { id: u.id, username: u.username, is_staff: u.staff })
    }

    fn enabled(&self, username: &str) -> bool {
        self.user_by_name(username).map(|u| self.profile_enabled(u.id)).unwrap_or(false)
    }
}

// ------------------------------------------------------------ sessions

const SESSION_SALT: &str = "django.contrib.sessions.SessionStore";
const AUTH_HASH_SALT: &str = "django.contrib.auth.models.AbstractBaseUser.get_session_auth_hash";
const MODEL_BACKEND: &str = "django.contrib.auth.backends.ModelBackend";

/// Django `signing.loads(data, salt=SessionStore)` (the row's `expire_date`
/// is the expiry).  The same bridge as `av2-web::auth`.
pub fn decode_session(data: &str, secret: &str) -> Option<serde_json::Value> {
    let (value, sig) = data.rsplit_once(':')?;
    let expected = salted_hmac(&format!("{SESSION_SALT}signer"), value.as_bytes(), secret);
    let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(expected);
    if !ct_eq(expected.as_bytes(), sig.as_bytes()) {
        return None;
    }
    let (payload, _timestamp) = value.rsplit_once(':')?;
    let (compressed, b64) = match payload.strip_prefix('.') {
        Some(rest) => (true, rest),
        None => (false, payload),
    };
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64.trim_end_matches('=')).ok()?;
    let json = if compressed {
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(&raw[..]).take(1 << 20).read_to_end(&mut out).ok()?;
        out
    } else {
        raw
    };
    serde_json::from_slice(&json).ok()
}

/// `YYYY-MM-DD HH:MM:SS.ffffff` UTC, as Django stores datetimes in SQLite.
pub fn sqlite_now() -> String {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let (y, mo, da, h, mi, s) = crate::api::time::civil(d.as_secs() as i64);
    format!("{y:04}-{mo:02}-{da:02} {h:02}:{mi:02}:{s:02}.{:06}", d.subsec_micros())
}

/// Django's database sessions in its SQLite file, read-only, cached 10 s.
pub struct DjangoSessions {
    conn: Mutex<rusqlite::Connection>,
    secret: String,
    cache: Mutex<HashMap<String, (Instant, Option<Account>)>>,
}

impl DjangoSessions {
    pub fn open(path: &str, secret: String) -> rusqlite::Result<DjangoSessions> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )?;
        Ok(Self::with_connection(conn, secret))
    }

    pub fn with_connection(conn: rusqlite::Connection, secret: String) -> DjangoSessions {
        let _ = conn.busy_timeout(Duration::from_millis(500));
        DjangoSessions { conn: Mutex::new(conn), secret, cache: Mutex::new(HashMap::new()) }
    }

    fn lookup(&self, session_key: &str) -> Option<Account> {
        if session_key.is_empty() || session_key.len() > 64 || !session_key.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        let conn = self.conn.lock().ok()?;
        let data: String = conn
            .query_row(
                "SELECT session_data FROM django_session WHERE session_key = ?1 AND expire_date > ?2",
                rusqlite::params![session_key, sqlite_now()],
                |r| r.get(0),
            )
            .ok()?;
        let session = decode_session(&data, &self.secret)?;
        if session.get("_auth_user_backend")?.as_str()? != MODEL_BACKEND {
            return None;
        }
        let id: i64 = match session.get("_auth_user_id")? {
            serde_json::Value::String(s) => s.parse().ok()?,
            serde_json::Value::Number(n) => n.as_i64()?,
            _ => return None,
        };
        let (username, password, active, staff): (String, String, bool, bool) = conn
            .query_row("SELECT username, password, is_active, is_staff FROM auth_user WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .ok()?;
        let hash = session.get("_auth_user_hash")?.as_str()?;
        let want = hex::encode(salted_hmac(AUTH_HASH_SALT, password.as_bytes(), &self.secret));
        if !active || !ct_eq(hash.as_bytes(), want.as_bytes()) {
            return None;
        }
        Some(Account { id, username, is_staff: staff })
    }
}

impl Sessions for DjangoSessions {
    fn user(&self, session_key: &str) -> Option<Account> {
        let now = Instant::now();
        if let Ok(c) = self.cache.lock()
            && let Some((at, u)) = c.get(session_key)
            && now.duration_since(*at) < Duration::from_secs(10)
        {
            return u.clone();
        }
        let u = self.lookup(session_key);
        if let Ok(mut c) = self.cache.lock() {
            if c.len() > 10_000 {
                c.retain(|_, (at, _)| now.duration_since(*at) < Duration::from_secs(10));
            }
            c.insert(session_key.to_string(), (now, u.clone()));
        }
        u
    }
}

/// The usernames whose `User.is_active` is true (`backlog.top_up`'s
/// "enabled", Q-6.45: not `Profile.enabled`), sorted.  Opens the file
/// read-only for the one query: the selector asks every five minutes.
pub fn active_usernames(path: &str) -> rusqlite::Result<Vec<String>> {
    let c = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )?;
    let _ = c.busy_timeout(Duration::from_millis(2000));
    let mut s = c.prepare("SELECT username FROM auth_user WHERE is_active ORDER BY username")?;
    s.query_map([], |r| r.get::<_, String>(0))?.collect()
}

/// The selector's account source (`selector::AccountsLook`) over Django's
/// database file.
pub fn accounts_look(path: String) -> crate::selector::AccountsLook {
    std::sync::Arc::new(move || active_usernames(&path).map_err(|e| e.to_string()))
}

/// Create a Django-shaped account database (tests and local test servers):
/// `auth_user`, `OpenBench_profile`, `django_session`.
pub fn create_test_database(path: &str, users: &[(&str, &str, bool, bool)]) -> rusqlite::Result<()> {
    let c = rusqlite::Connection::open(path)?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS auth_user (id integer PRIMARY KEY, password varchar(128), last_login datetime, \
           is_superuser bool DEFAULT 0, username varchar(150) UNIQUE, last_name varchar(150) DEFAULT '', email varchar(254) DEFAULT '', \
           is_staff bool DEFAULT 0, is_active bool DEFAULT 1, date_joined datetime DEFAULT '', first_name varchar(150) DEFAULT '');
         CREATE TABLE IF NOT EXISTS \"OpenBench_profile\" (id integer PRIMARY KEY, games integer DEFAULT 0, tests integer DEFAULT 0, \
           repos text DEFAULT '{}', engine varchar(64) DEFAULT '', approver bool DEFAULT 0, updated datetime DEFAULT '', \
           user_id integer UNIQUE, enabled bool DEFAULT 0);
         CREATE TABLE IF NOT EXISTS django_session (session_key varchar(40) PRIMARY KEY, session_data text, expire_date datetime);",
    )?;
    for (i, (name, password, enabled, staff)) in users.iter().enumerate() {
        let id = i as i64 + 1;
        let salt = format!("salt{id:08}");
        // Few iterations: a test database, never a real account.
        c.execute(
            "INSERT OR REPLACE INTO auth_user (id, password, username, is_staff, is_active) VALUES (?1, ?2, ?3, ?4, 1)",
            rusqlite::params![id, make_password(password, &salt, 1000), name, staff],
        )?;
        c.execute(
            "INSERT OR REPLACE INTO \"OpenBench_profile\" (id, user_id, enabled) VALUES (?1, ?1, ?2)",
            rusqlite::params![id, enabled],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbkdf2_matches_django() {
        // Django 4.2: make_password("correct horse", "saltsalt1234", PBKDF2PasswordHasher) with 1000
        // iterations equals the RFC 8018 construction; pinned against Python's hashlib.pbkdf2_hmac.
        let encoded = make_password("correct horse", "saltsalt1234", 1000);
        assert!(check_password("correct horse", &encoded));
        assert!(!check_password("correct horsf", &encoded));
        assert!(!check_password("x", "argon2$argon2id$v=19$m=102400,t=2,p=8$abc$def"));
        assert!(!check_password("x", "!unusable"));
        // hashlib.pbkdf2_hmac('sha256', b'password', b'salt', 1) (RFC 7914 test vector).
        let mut out = [0u8; 32];
        pbkdf2(b"password", b"salt", 1, &mut out);
        assert_eq!(hex::encode(out), "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b");
        let mut out = [0u8; 32];
        pbkdf2(b"password", b"salt", 4096, &mut out);
        assert_eq!(hex::encode(out), "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a");
    }

    #[test]
    fn django_hash_from_production_format() {
        // Generated with Django 4.2.30: make_password("av2-test-pw", "Q2r9cJvXxYzA1b2C3d4E5f", PBKDF2PasswordHasher(), iterations 600000)
        // is not reproduced here (slow); the format is checked through a 1000-iteration twin.
        let e = make_password("pw", "abc", 1000);
        assert!(e.starts_with("pbkdf2_sha256$1000$abc$"));
        assert_eq!(e.rsplit('$').next().unwrap().len(), 44);
    }

    fn db(dir: &tempfile::TempDir) -> String {
        let path = dir.path().join("db.sqlite3").to_string_lossy().into_owned();
        create_test_database(&path, &[("alice", "pw-a", true, false), ("bob", "pw-b", false, false), ("staff", "pw-s", true, true)])
            .unwrap();
        path
    }

    /// `User.is_active`, not `Profile.enabled` (bob's profile is disabled,
    /// his account active; carol's account is inactive).
    #[test]
    fn active_usernames_reads_user_is_active() {
        let dir = tempfile::tempdir().unwrap();
        let path = db(&dir);
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute("INSERT INTO auth_user (id, password, username, is_active) VALUES (9, '!', 'carol', 0)", []).unwrap();
        }
        assert_eq!(active_usernames(&path).unwrap(), vec!["alice", "bob", "staff"]);
    }

    #[test]
    fn credentials_profile_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = db(&dir);
        let a = DjangoAccounts::open(&path, "secret".into()).unwrap();
        assert_eq!(a.authenticate("alice", "pw-a").map(|u| u.username), Some("alice".into()));
        assert!(a.authenticate("alice", "wrong").is_none());
        assert!(a.authenticate("Alice", "pw-a").is_none(), "usernames are exact");
        assert!(a.authenticate("bob", "pw-b").is_none(), "disabled profile");
        assert!(a.authenticate("nobody", "x").is_none());
        assert!(a.authenticate("", "").is_none());
        assert!(a.authenticate("staff", "pw-s").unwrap().is_staff);
        assert!(a.enabled("alice") && !a.enabled("bob"));
        // A cached success is re-checked: a disabled profile or a new
        // password takes effect at once.
        let w = rusqlite::Connection::open(&path).unwrap();
        w.execute("UPDATE \"OpenBench_profile\" SET enabled = 0 WHERE user_id = 1", []).unwrap();
        assert!(a.authenticate("alice", "pw-a").is_none());
        w.execute("UPDATE \"OpenBench_profile\" SET enabled = 1 WHERE user_id = 1", []).unwrap();
        assert!(a.authenticate("alice", "pw-a").is_some());
        w.execute("UPDATE auth_user SET password = ?1 WHERE id = 1", [make_password("new", "s", 1000)]).unwrap();
        assert!(a.authenticate("alice", "pw-a").is_none());
        assert!(a.authenticate("alice", "new").is_some());
    }
}
