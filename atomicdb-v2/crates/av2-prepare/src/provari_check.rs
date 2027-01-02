//! Phase 1 of `docs/specs/provari-certificates.md`: an uploaded `.pvr` proof
//! checked by the pinned provari release (`provari check`).
//!
//! The check is a preparer: the caller runs it on the request's own thread
//! (off the writer, never on a land thread) and hands the writer the
//! [`Verdict`].  provari runs as a child process:
//!
//! - only the binary whose sha256 is the pinned one (`Checker::sha256`, from
//!   the deploy config) runs; the file is hashed before every run, and a
//!   mismatch refuses the check;
//! - with a wall clock ([`Limits::wall`], 270 s), the server's own: past it
//!   the process is killed and the proof rejected;
//! - with a memory cap: provari's own walk memory (`--memory`,
//!   [`Limits::memory_mb`]) and, around the whole process, a cap the
//!   operating system enforces ([`Limits::process_cap_mb`]: `RLIMIT_DATA` on
//!   Linux, a job object on Windows);
//! - with [`Sandbox::Namespaces`] (Linux): in a new user namespace with no
//!   mapping (an unprivileged user without capabilities) and a new network
//!   namespace (no network).  The server itself must not run as root.  A
//!   sandbox that cannot be set up refuses the check: it never runs without.
//!   [`Sandbox::None`] (tests, Windows) is only ever chosen in the config;
//! - with an empty environment, its own scratch directory and no stdin.
//!
//! Every accepted proof carries the version, commit and sha256 of the
//! provari that checked it ([`Report`]), so the closures of a release found
//! wrong can be listed and checked again.

use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The pinned release (the deploy config pins its binary by sha256).
pub const PROVARI_VERSION: &str = "0.10.0";
pub const PROVARI_COMMIT: &str = "e9cfa8a38bc2f7cb34ac3aac8ea76da2c2ee4c11";
/// The proof formats the server reads (FORMAT.md): provari writes version 2
/// up to 0.9.0 and version 3 from 0.10.0 on.
pub const FORMAT_VERSIONS: std::ops::RangeInclusive<u64> = 2..=3;
/// Spec, "Limits": compressed size, positions, check time (under the 300 s
/// that nginx waits for an answer).
pub const MAX_PROOF_BYTES: usize = 4 << 20;
pub const MAX_POSITIONS: u64 = 50_000_000;
pub const WALL_SECONDS: u64 = 270;
/// provari's checker walks 5,000 positions a MB (USAGE.md): the memory of a
/// walk of `MAX_POSITIONS`.
pub const MEMORY_MB: u64 = MAX_POSITIONS / 5_000;
/// What the process may take besides the walk (code, the 256 MB stack of the
/// checking thread, buffers).
pub const OVERHEAD_MB: u64 = 1_024;

/// How the child process is isolated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sandbox {
    /// Linux: new user and network namespaces (no capabilities, no network).
    Namespaces,
    /// No isolation beyond the limits (tests; the only choice on Windows).
    None,
}

impl Sandbox {
    /// The config's word: `namespaces` or `none`.
    pub fn parse(word: &str) -> Option<Sandbox> {
        match word.trim() {
            "namespaces" => Some(Sandbox::Namespaces),
            "none" => Some(Sandbox::None),
            _ => None,
        }
    }
}

/// The limits of one check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The wall clock: past it the process is killed.
    pub wall: Duration,
    /// provari's `--memory`: what its walk may take.
    pub memory_mb: u64,
    /// The whole process's cap, enforced by the operating system.
    pub process_cap_mb: u64,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { wall: Duration::from_secs(WALL_SECONDS), memory_mb: MEMORY_MB, process_cap_mb: MEMORY_MB + OVERHEAD_MB }
    }
}

/// A proof's header line (FORMAT.md): the fields the server reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub provari: u64,
    pub variant: String,
    pub root: String,
    pub tablebases: u32,
    pub moves: u32,
    pub positions: u64,
    /// `white` or `black` when the attacker is not the side to move.
    pub attacker: Option<String>,
}

/// The header of `blob` (its first line, JSON), or why it is not one.
pub fn parse_header(blob: &[u8]) -> Result<Header, String> {
    let end = blob.iter().take(4097).position(|&b| b == b'\n').ok_or("the file does not start with a provari header line")?;
    let v: Value = serde_json::from_slice(&blob[..end]).map_err(|_| "the header line is not JSON".to_string())?;
    let int = |k: &str| v.get(k).and_then(Value::as_u64).ok_or(format!("the header has no {k}"));
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string).ok_or(format!("the header has no {k}"));
    let small = |k: &str| int(k).and_then(|n| u32::try_from(n).map_err(|_| format!("the header's {k} is out of range")));
    Ok(Header {
        provari: int("provari")?,
        variant: text("variant")?,
        root: text("root")?,
        tablebases: small("tablebases")?,
        moves: small("moves")?,
        positions: int("positions")?,
        attacker: match v.get("attacker") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err("the header's attacker is not a side".into()),
        },
    })
}

/// What an accepted proof says, and which provari said it.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// The proof's root FEN, as written.
    pub root: String,
    pub attacker_white: bool,
    /// The longest line in attacker moves.
    pub moves: u32,
    /// The pieces of the tablebases its lines may end in (0: none).
    pub tablebases: u32,
    pub positions: u64,
    pub won_positions: u64,
    /// The highest halfmove counter at the root the proof holds for.
    pub highest_counter: Option<u64>,
    pub version: String,
    pub commit: String,
    pub sha256: String,
    /// The check's wall time (telemetry only).
    pub seconds: f64,
    pub bytes: usize,
}

impl Report {
    /// The mate bound in attacker moves: `M<=moves` when no line ends in the
    /// tablebases, none otherwise (spec, "What the tree gets").
    pub fn bound(&self) -> Option<u32> {
        (self.tablebases == 0 && self.moves > 0).then_some(self.moves)
    }
}

/// The preparer's answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Accepted(Report),
    /// The reason, for the uploader and the event log.
    Rejected(String),
}

/// The pinned provari and how to run it.
#[derive(Clone, Debug)]
pub struct Checker {
    pub bin: PathBuf,
    /// The pinned sha256 of `bin`, lower-case hex.
    pub sha256: String,
    pub sandbox: Sandbox,
    pub limits: Limits,
    /// The server's Atomic Syzygy WDL directories, and the most pieces they cover.
    pub tablebases: Vec<PathBuf>,
    pub tb_max_men: u32,
    /// AtomicDB's own pawn tables, for a provari that reads them
    /// (`PROVARI_OWN`); empty for the released one.
    pub own_tables: Vec<PathBuf>,
    /// Where each check gets its own scratch directory.
    pub work_dir: PathBuf,
}

/// The sha256 of a file, lower-case hex.
pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

static SCRATCH: AtomicU64 = AtomicU64::new(0);

/// A scratch directory removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Checker {
    /// A checker for the binary at `bin`, pinned to `sha256`.  Refuses a
    /// binary that does not match the pin or does not say it is
    /// [`PROVARI_VERSION`].
    pub fn new(bin: PathBuf, sha256: &str, sandbox: Sandbox) -> Result<Checker, String> {
        let sha256 = sha256.trim().to_ascii_lowercase();
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("the pinned provari sha256 is not 64 hex digits".into());
        }
        let c = Checker {
            bin,
            sha256,
            sandbox,
            limits: Limits::default(),
            tablebases: Vec::new(),
            tb_max_men: 0,
            own_tables: Vec::new(),
            work_dir: std::env::temp_dir(),
        };
        c.verify_binary()?;
        let out = Command::new(&c.bin).arg("version").stdin(Stdio::null()).output().map_err(|e| format!("cannot run provari: {e}"))?;
        let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if said != format!("provari {PROVARI_VERSION}") {
            return Err(format!("the provari binary says {said:?}, not provari {PROVARI_VERSION}"));
        }
        Ok(c)
    }

    /// The binary on disk is the pinned one.
    pub fn verify_binary(&self) -> Result<(), String> {
        let found = file_sha256(&self.bin).map_err(|e| format!("cannot read the provari binary {}: {e}", self.bin.display()))?;
        if found != self.sha256 {
            return Err(format!(
                "the provari binary {} does not match the pinned sha256 (pinned {}, found {found}): refusing to run it",
                self.bin.display(),
                self.sha256
            ));
        }
        Ok(())
    }

    /// Check `blob` as a proof of a win from `fen` (the position's FEN; the
    /// proof's root must be the same position, counters aside).
    pub fn check(&self, blob: &[u8], fen: &str) -> Verdict {
        self.check_within(blob, fen, self.limits.wall)
    }

    /// [`Checker::check`] with another wall clock than its own.
    pub fn check_within(&self, blob: &[u8], fen: &str, wall: Duration) -> Verdict {
        match self.check_inner(blob, fen, wall) {
            Ok(r) => Verdict::Accepted(r),
            Err(reason) => Verdict::Rejected(reason),
        }
    }

    fn check_inner(&self, blob: &[u8], fen: &str, wall: Duration) -> Result<Report, String> {
        if blob.is_empty() {
            return Err("the proof file is empty".into());
        }
        if blob.len() > MAX_PROOF_BYTES {
            return Err(format!("the proof is {} bytes; at most {MAX_PROOF_BYTES} are accepted", blob.len()));
        }
        let h = parse_header(blob)?;
        if !FORMAT_VERSIONS.contains(&h.provari) {
            let (first, last) = FORMAT_VERSIONS.into_inner();
            return Err(format!("the proof is in format version {}; the server reads versions {first} to {last}", h.provari));
        }
        if h.variant != "atomic" {
            return Err(format!("the proof is for {}, not atomic", h.variant));
        }
        if h.positions > MAX_POSITIONS {
            return Err(format!("the proof has {} positions; at most {MAX_POSITIONS} are accepted", h.positions));
        }
        if h.tablebases > 0 && (self.tablebases.is_empty() || h.tablebases > self.tb_max_men) {
            return Err(format!(
                "the proof ends lines in {}-piece tablebases; the server holds tables up to {} pieces",
                h.tablebases,
                if self.tablebases.is_empty() { 0 } else { self.tb_max_men }
            ));
        }
        if av2_chess::canonical_fen(&h.root) != av2_chess::canonical_fen(fen) {
            return Err(format!("the proof's root ({}) is not this position", h.root));
        }
        let started = Instant::now();
        let line = self.run("check", blob, h.tablebases > 0, wall)?;
        let seconds = started.elapsed().as_secs_f64();
        let error = line.get("error").and_then(Value::as_str).unwrap_or("").to_string();
        match line.get("valid") {
            Some(Value::Bool(true)) => {}
            Some(Value::Bool(false)) => return Err(format!("provari rejected the proof: {error}")),
            _ => return Err(format!("provari could not check the proof: {error}")),
        }
        let attacker = line.get("attacker").and_then(Value::as_str).unwrap_or("");
        let attacker_white = match attacker {
            "white" => true,
            "black" => false,
            _ => return Err("provari's verdict names no attacker".into()),
        };
        if h.attacker.as_deref().is_some_and(|a| a != attacker) {
            return Err("provari's verdict and the header name different attackers".into());
        }
        let moves = line.get("moves").and_then(Value::as_u64);
        if moves != Some(h.moves as u64) || line.get("root").and_then(Value::as_str) != Some(h.root.as_str()) {
            return Err("provari's verdict does not match the proof's header".into());
        }
        Ok(Report {
            root: h.root,
            attacker_white,
            moves: h.moves,
            tablebases: h.tablebases,
            positions: h.positions,
            won_positions: line.get("won_positions").and_then(Value::as_u64).unwrap_or(0),
            highest_counter: line.get("highest_counter").and_then(Value::as_u64),
            version: if self.own_tables.is_empty() { PROVARI_VERSION.into() } else { format!("{PROVARI_VERSION}+own") },
            commit: PROVARI_COMMIT.into(),
            sha256: self.sha256.clone(),
            seconds,
            bytes: blob.len(),
        })
    }

    /// What `provari line` says of an accepted proof: its first move, the
    /// replies with their lengths, and the longest line.
    pub fn line(&self, blob: &[u8], wall: Duration) -> Result<Value, String> {
        self.run("line", blob, parse_header(blob)?.tablebases > 0, wall)
    }

    /// One run of `provari check` or `provari line`: its JSON line.
    fn run(&self, what: &str, blob: &[u8], tables: bool, wall: Duration) -> Result<Value, String> {
        self.verify_binary()?;
        #[cfg(unix)]
        if unsafe { libc::geteuid() } == 0 {
            return Err("provari is never run as root".into());
        }
        #[cfg(not(target_os = "linux"))]
        if self.sandbox == Sandbox::Namespaces {
            return Err("the provari sandbox (namespaces) is only available on Linux".into());
        }
        let n = SCRATCH.fetch_add(1, Ordering::Relaxed);
        let dir = self.work_dir.join(format!("av2-provari-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make the check's directory: {e}"))?;
        let scratch = Scratch(dir);
        let proof = scratch.0.join("proof.pvr");
        std::fs::write(&proof, blob).map_err(|e| format!("cannot write the proof: {e}"))?;
        let out = std::fs::File::create(scratch.0.join("out")).map_err(|e| e.to_string())?;
        let err = std::fs::File::create(scratch.0.join("err")).map_err(|e| e.to_string())?;
        let cap = self.limits.process_cap_mb.saturating_mul(1 << 20);
        let mut cmd = sys::command(&self.bin, &scratch.0, cap, self.sandbox == Sandbox::Namespaces);
        // No `--seconds`: the wall clock below is the one time limit.
        cmd.arg(what);
        if what == "check" {
            cmd.args(["--variant", "atomic"]).args(["--memory", &self.limits.memory_mb.max(1).to_string()]);
        }
        if tables {
            let joined = std::env::join_paths(&self.tablebases).map_err(|e| format!("tablebase paths: {e}"))?;
            cmd.arg("--tablebases").arg(joined);
        }
        cmd.arg("proof.pvr").env_clear().stdin(Stdio::null()).stdout(out).stderr(err);
        if !self.own_tables.is_empty() {
            cmd.env("PROVARI_OWN", std::env::join_paths(&self.own_tables).map_err(|e| format!("our tables' paths: {e}"))?);
        }
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
        let mut child = cmd.spawn().map_err(|e| format!("cannot start provari in its sandbox: {e}"))?;
        #[cfg(windows)]
        let _job = match sys::Job::confine(&child, cap) {
            Ok(j) => j,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("cannot cap provari's memory: {e}"));
            }
        };
        let deadline = Instant::now() + wall;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("provari did not finish within {} s", wall.as_secs_f64()));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => {
                    let _ = child.kill();
                    return Err(format!("cannot wait for provari: {e}"));
                }
            }
        };
        let stdout = std::fs::read_to_string(scratch.0.join("out")).unwrap_or_default();
        if let Some(v) = stdout.lines().next().and_then(|l| serde_json::from_str::<Value>(l).ok()).filter(Value::is_object) {
            return Ok(v);
        }
        let stderr = std::fs::read_to_string(scratch.0.join("err")).unwrap_or_default();
        let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(300).collect::<String>();
        Err(format!(
            "provari stopped without a verdict ({status}; memory cap {} MB){}",
            self.limits.process_cap_mb,
            if last.is_empty() { String::new() } else { format!(": {last}") }
        ))
    }
}

#[cfg(unix)]
mod sys {
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::Command;

    /// The util-linux programs that confine the check, each of which starts
    /// the next one.
    const TOOLS: [&str; 3] = ["/usr/bin/unshare", "/usr/bin/setpriv", "/usr/bin/prlimit"];

    /// `bin`, to be run in `dir` and confined, its arguments still to come.
    ///
    /// The server must not `fork` for it, and a [`Command`] with a working
    /// directory or a `pre_exec` does.  A fork copies the page tables of the
    /// whole server with its memory map locked: on 1-Jan-2027 that was 64 to
    /// 256 ms, 47 times in 45 seconds, and no thread could read a page from
    /// the disk meanwhile.  Without them it is a `posix_spawn`, which shares
    /// the map, and the tools do in the child what `pre_exec` did.
    pub fn command(bin: &Path, dir: &Path, cap_bytes: u64, namespaces: bool) -> Command {
        if namespaces && TOOLS.iter().all(|t| Path::new(t).exists()) {
            return wrapped(bin, dir, cap_bytes);
        }
        let mut cmd = Command::new(bin);
        cmd.current_dir(dir);
        confine(&mut cmd, cap_bytes, namespaces);
        cmd
    }

    /// [`confine`] by the tools: the namespaces first, since entering them
    /// takes back the signal that comes with the server's death.
    fn wrapped(bin: &Path, dir: &Path, cap_bytes: u64) -> Command {
        let [unshare, setpriv, prlimit] = TOOLS;
        let mut cmd = Command::new(unshare);
        cmd.args(["--user", "--net", "--wd"]).arg(dir).arg("--");
        cmd.args([setpriv, "--no-new-privs", "--pdeathsig", "KILL", "--"]);
        cmd.arg(prlimit).args([&format!("--data={cap_bytes}:{cap_bytes}"), "--core=0:0", "--"]);
        cmd.arg(bin);
        cmd
    }

    /// In the child, before `exec`: die with the server, no new privileges,
    /// the memory cap, no core files, and the namespaces.
    fn confine(cmd: &mut Command, cap_bytes: u64, namespaces: bool) {
        // SAFETY: only async-signal-safe system calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                let fail = || Err(std::io::Error::last_os_error());
                #[cfg(target_os = "linux")]
                {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0) != 0 {
                        return fail();
                    }
                    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong, 0, 0, 0) != 0 {
                        return fail();
                    }
                }
                let cap = libc::rlimit { rlim_cur: cap_bytes as libc::rlim_t, rlim_max: cap_bytes as libc::rlim_t };
                if libc::setrlimit(libc::RLIMIT_DATA, &cap) != 0 {
                    return fail();
                }
                let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                if libc::setrlimit(libc::RLIMIT_CORE, &none) != 0 {
                    return fail();
                }
                #[cfg(target_os = "linux")]
                if namespaces && libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) != 0 {
                    return fail();
                }
                #[cfg(not(target_os = "linux"))]
                let _ = namespaces;
                Ok(())
            });
        }
    }
}

#[cfg(windows)]
mod sys {
    //! A job object that caps the process's committed memory and kills it
    //! when the job is closed (kernel32, which every Windows build links).
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::process::Command;

    /// `bin`, to be run in `dir`; [`Job::confine`] caps it once it runs.
    pub fn command(bin: &Path, dir: &Path, _cap_bytes: u64, _namespaces: bool) -> Command {
        let mut cmd = Command::new(bin);
        cmd.current_dir(dir);
        cmd
    }

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimits {
        per_process_user_time: i64,
        per_job_user_time: i64,
        limit_flags: u32,
        min_working_set: usize,
        max_working_set: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_LIMIT_PROCESS_MEMORY: u32 = 0x100;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(job: *mut c_void, class: i32, info: *mut c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    pub struct Job(*mut c_void);

    impl Job {
        pub fn confine(child: &std::process::Child, cap_bytes: u64) -> std::io::Result<Job> {
            // SAFETY: plain Win32 calls on handles this function owns or borrows.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if job.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let job = Job(job);
                let mut info = ExtendedLimits::default();
                info.basic.limit_flags = JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                info.process_memory_limit = usize::try_from(cap_bytes).unwrap_or(usize::MAX);
                let len = std::mem::size_of::<ExtendedLimits>() as u32;
                if SetInformationJobObject(job.0, JOB_OBJECT_EXTENDED_LIMIT_INFORMATION, &mut info as *mut _ as *mut c_void, len) == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if AssignProcessToJobObject(job.0, child.as_raw_handle()) == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(job)
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is ours and closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the tools leave around the check, seen from inside: no network,
    /// no user of ours and no capability, no way to get new ones, the signal
    /// of the server's death, the memory cap, no core files.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_tools_confine_as_the_fork_did() {
        let dir = std::env::temp_dir().join(format!("av2-confine-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = "pwd; id -u; grep -E '^(NoNewPrivs|CapEff)' /proc/self/status; ulimit -d; ulimit -c; \
                      grep -c : /proc/net/dev; exec /usr/bin/setpriv --dump";
        let seen = |namespaces: bool| {
            let out = sys::command(Path::new("/bin/sh"), &dir, 64 << 20, namespaces).args(["-c", script]).env_clear().output().unwrap();
            (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        let (out, err) = seen(true);
        if err.contains("unshare failed") {
            eprintln!("skipped: no user namespaces here ({})", err.trim());
            return;
        }
        let lines: Vec<&str> = out.lines().map(str::trim).collect();
        let here = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(lines[0], here.to_str().unwrap(), "{out}{err}");
        assert_eq!(lines[1], "65534", "{out}{err}");
        assert!(lines[2].starts_with("CapEff") && lines[2].ends_with("0000000000000000"), "{out}");
        assert!(lines[3].starts_with("NoNewPrivs") && lines[3].ends_with('1'), "{out}");
        assert_eq!(lines[4..7], ["65536", "0", "1"], "{out}");
        // Last and by `exec`: a forked child does not get the signal.
        assert!(lines.iter().any(|l| l.to_lowercase().starts_with("parent death signal") && l.ends_with("KILL")), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn header_fields() {
        let h = parse_header(b"{\"provari\":2,\"variant\":\"atomic\",\"root\":\"8/8/8/8/8/8/8/8 w - - 0 1\",\"tablebases\":0,\"moves\":3,\"positions\":9}\n\x28\xb5").unwrap();
        assert_eq!((h.provari, h.variant.as_str(), h.tablebases, h.moves, h.positions, h.attacker), (2, "atomic", 0, 3, 9, None));
        assert!(parse_header(b"no header").is_err());
        assert!(parse_header(b"[1]\n").is_err());
        assert!(parse_header(b"{\"provari\":2}\n").is_err());
    }

    #[test]
    fn the_bound_needs_no_tablebases() {
        let mut r = Report {
            root: String::new(),
            attacker_white: true,
            moves: 16,
            tablebases: 0,
            positions: 1,
            won_positions: 1,
            highest_counter: None,
            version: PROVARI_VERSION.into(),
            commit: PROVARI_COMMIT.into(),
            sha256: String::new(),
            seconds: 0.0,
            bytes: 1,
        };
        assert_eq!(r.bound(), Some(16));
        r.tablebases = 5;
        assert_eq!(r.bound(), None);
    }

    #[test]
    fn a_bad_pin_is_refused() {
        assert!(Checker::new(PathBuf::from("does-not-exist"), "abc", Sandbox::None).is_err());
        let e = Checker::new(PathBuf::from("does-not-exist"), &"0".repeat(64), Sandbox::None).unwrap_err();
        assert!(e.contains("cannot read the provari binary"), "{e}");
    }
}
