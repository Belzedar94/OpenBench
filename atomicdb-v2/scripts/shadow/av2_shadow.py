"""The standing v1 follower of the AtomicDB v2 shadow (docs/fullscale.md section 6).

    python av2_shadow.py start    launch the supervisor (hidden, below-normal priority,
                                  outside the caller's job) unless one is running
    python av2_shadow.py stop     ask for a clean stop (stop file) and wait for it
    python av2_shadow.py status   supervisor, follower, last poll, lag, disk
    python av2_shadow.py ensure   start only if not running (for a scheduled relaunch)
    python av2_shadow.py run      the supervisor loop itself (what `start` launches)

The supervisor runs `bin/av2-follow.exe` (built with `--features shadow`) on
`store/` with the shadow differ's pass writing to `shadow/`, and a lifetime
cap (LIFETIME_S); when the follower exits it rotates the logs and starts it
again (after a growing pause if it failed).  Once per UTC day, after
NIGHTLY_AT, it runs `nightly.ps1 -Out shadow` (yesterday's report and the
days-clean gate; never `-Post`), logging to `logs/nightly.log`.  A stop file (`stop`) ends the follower
after its current poll, then the supervisor.  One supervisor (pid file and a
live-process check) and one follower (the store's lock file) at a time.

Lives in the shadow folder next to `bin/`, `store/` and `logs/`; the folder is
the directory of this file.  Owner: the AtomicDB v2 coordinator.
"""
import ctypes
import json
import os
import pathlib
import subprocess
import sys
import time

HOME = pathlib.Path(__file__).resolve().parent
BIN = HOME / "bin" / "av2-follow.exe"
STORE = HOME / "store"
LOGS = HOME / "logs"
STOP = HOME / "stop"
PIDFILE = HOME / "supervisor.pid"
SHADOW_OUT = HOME / "shadow"
SHADOW_EXE = HOME / "bin" / "av2-shadow.exe"
NIGHTLY = HOME / "nightly.ps1"
NIGHTLY_AT = (0, 30)  # UTC
NIGHTLY_DONE = HOME / "nightly.last"
FPIDFILE = HOME / "follower.pid"
HOST = "root@94.130.239.23"
KEY = pathlib.Path.home() / ".ssh" / "spellbench_key"
LIFETIME_S = 6 * 3600
LOG_MAX = 32 << 20
LOG_KEEP = 5
FOLLOW_ARGS = ["--poll-ms", "2000", "--edges", "5000", "--jobs", "300", "--events", "5000", "--preparers", "6", "--report-secs", "300",
               "--shadow-out", str(SHADOW_OUT), "--shadow-api", "https://belzedar.duckdns.org", "--shadow-api-rate", "2"]


def follow_mode():
    """`mode` file next to this script: `a` (copy v1's graph) or `b` (land v1's jobs
    through the real pipeline, the default)."""
    try:
        m = (HOME / "mode").read_text().strip()
    except OSError:
        m = "hybrid"
    return m if m in ("a", "b", "hybrid") else "hybrid"


CREATE_NO_WINDOW = 0x08000000
CREATE_NEW_PROCESS_GROUP = 0x00000200
BELOW_NORMAL_PRIORITY_CLASS = 0x00004000
CREATE_BREAKAWAY_FROM_JOB = 0x01000000
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
STILL_ACTIVE = 259


def image_of(pid):
    """Executable path of a live process, or None."""
    k = ctypes.windll.kernel32
    h = k.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, int(pid))
    if not h:
        return None
    try:
        code = ctypes.c_ulong()
        if not k.GetExitCodeProcess(h, ctypes.byref(code)) or code.value != STILL_ACTIVE:
            return None
        buf = ctypes.create_unicode_buffer(1024)
        n = ctypes.c_ulong(len(buf))
        if not k.QueryFullProcessImageNameW(h, 0, buf, ctypes.byref(n)):
            return ""
        return buf.value
    finally:
        k.CloseHandle(h)


def read_pid(p):
    try:
        return int(p.read_text().split()[0])
    except (OSError, ValueError, IndexError):
        return None


def supervisor_pid():
    pid = read_pid(PIDFILE)
    img = image_of(pid) if pid else None
    return pid if img is not None and "python" in img.lower() else None


def follower_pid():
    # (The store's follow.lock is held without sharing: the supervisor notes the pid.)
    pid = read_pid(FPIDFILE)
    img = image_of(pid) if pid else None
    return pid if img is not None and img.lower().endswith("av2-follow.exe") else None


def log(msg):
    LOGS.mkdir(exist_ok=True)
    with open(LOGS / "supervisor.log", "a", encoding="utf-8") as f:
        f.write(f"{time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())} {msg}\n")


def rotate():
    for name in ["follow.jsonl", "follow.out.log", "follow.err.log", "supervisor.log", "nightly.log"]:
        p = LOGS / name
        if p.exists() and p.stat().st_size > LOG_MAX:
            for i in range(LOG_KEEP - 1, 0, -1):
                a, b = LOGS / f"{name}.{i}", LOGS / f"{name}.{i + 1}"
                if a.exists():
                    a.replace(b)
            p.replace(LOGS / f"{name}.1")


def nightly_due():
    """The UTC date whose report is due, or None."""
    now = time.gmtime()
    if (now.tm_hour, now.tm_min) < NIGHTLY_AT:
        return None
    today = time.strftime("%Y-%m-%d", now)
    try:
        if NIGHTLY_DONE.read_text().strip() == today:
            return None
    except OSError:
        pass
    return today


def nightly(today):
    """Yesterday's shadow report (nightly.ps1 without -Post), hidden."""
    NIGHTLY_DONE.write_text(today)
    if not NIGHTLY.exists():
        log("nightly: nightly.ps1 missing, skipped")
        return
    cmd = ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(NIGHTLY),
           "-Out", str(SHADOW_OUT), "-Exe", str(SHADOW_EXE)]
    with open(LOGS / "nightly.log", "ab") as out:
        out.write(f"\n===== {time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())} =====\n".encode())
        out.flush()
        try:
            code = subprocess.run(cmd, cwd=str(HOME), stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT,
                                  creationflags=CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS, timeout=3600).returncode
        except subprocess.TimeoutExpired:
            code = "timeout"
    log(f"nightly report for the day before {today}: exit {code}")


def run():
    if supervisor_pid() not in (None, os.getpid()):
        print("a supervisor is already running")
        return 1
    PIDFILE.write_text(str(os.getpid()))
    log(f"supervisor {os.getpid()} starts (lifetime {LIFETIME_S} s per follower run)")
    pause = 60
    try:
        while not STOP.exists():
            rotate()
            if follower_pid():
                # A follower outlived a previous supervisor: wait for it.
                time.sleep(30)
                continue
            cmd = [str(BIN), "--db", str(STORE), "--host", HOST, "--ssh-key", str(KEY),
                   "--secs", str(LIFETIME_S), "--stop-file", str(STOP),
                   "--json", str(LOGS / "follow.jsonl"), "--mode", follow_mode()] + FOLLOW_ARGS
            t0 = time.time()
            with open(LOGS / "follow.out.log", "ab") as out, open(LOGS / "follow.err.log", "ab") as err:
                p = subprocess.Popen(cmd, cwd=str(HOME), stdin=subprocess.DEVNULL, stdout=out, stderr=err,
                                     creationflags=CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
                FPIDFILE.write_text(str(p.pid))
                log(f"follower {p.pid} started")
                while True:
                    try:
                        code = p.wait(timeout=60)
                        break
                    except subprocess.TimeoutExpired:
                        due = nightly_due()
                        if due:
                            nightly(due)
            ran = time.time() - t0
            log(f"follower {p.pid} exited {code} after {ran:.0f} s")
            if STOP.exists():
                break
            if code == 0 and ran > 60:
                pause = 60
                time.sleep(5)
            else:
                log(f"pause {pause} s before the next start")
                for _ in range(pause):
                    if STOP.exists():
                        break
                    time.sleep(1)
                pause = min(pause * 2, 900)
    finally:
        log(f"supervisor {os.getpid()} stops")
        PIDFILE.unlink(missing_ok=True)
    return 0


def start():
    pid = supervisor_pid()
    if pid:
        print(f"already running: supervisor {pid}, follower {follower_pid()}")
        return 0
    if not BIN.exists():
        print(f"missing {BIN}")
        return 1
    STOP.unlink(missing_ok=True)
    LOGS.mkdir(exist_ok=True)
    SHADOW_OUT.mkdir(exist_ok=True)
    py = pathlib.Path(sys.executable)
    pyw = py.with_name("pythonw.exe")
    cmd = [str(pyw if pyw.exists() else py), str(pathlib.Path(__file__).resolve()), "run"]
    flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | BELOW_NORMAL_PRIORITY_CLASS
    kw = dict(cwd=str(HOME), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, close_fds=True)
    try:
        p = subprocess.Popen(cmd, creationflags=flags | CREATE_BREAKAWAY_FROM_JOB, **kw)
        where = "outside the launcher's job"
    except PermissionError:
        p = subprocess.Popen(cmd, creationflags=flags, **kw)
        where = "INSIDE the launcher's job (dies with it)"
    for _ in range(20):
        time.sleep(0.5)
        if supervisor_pid():
            break
    print(f"supervisor {p.pid} started, hidden, below-normal priority, {where}")
    return 0


def stop(wait_s=180):
    if not supervisor_pid() and not follower_pid():
        print("not running")
        return 0
    STOP.write_text(time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
    t0 = time.time()
    while time.time() - t0 < wait_s:
        if not supervisor_pid() and not follower_pid():
            print(f"stopped in {time.time() - t0:.0f} s")
            return 0
        time.sleep(1)
    print(f"still running after {wait_s} s: supervisor {supervisor_pid()}, follower {follower_pid()}")
    return 1


def last_status():
    p = LOGS / "follow.jsonl"
    if not p.exists():
        return None
    with open(p, "rb") as f:
        f.seek(0, 2)
        f.seek(max(0, f.tell() - 65536))
        lines = f.read().decode("utf-8", "replace").strip().splitlines()
    for line in reversed(lines):
        try:
            return json.loads(line), time.time() - p.stat().st_mtime
        except ValueError:
            continue
    return None


def status():
    sp, fp = supervisor_pid(), follower_pid()
    print(f"supervisor: {sp or 'not running'}   follower: {fp or 'not running'}   stop file: {STOP.exists()}")
    s = last_status()
    if s:
        j, age = s
        print(f"last report {age:.0f} s ago: polls {j.get('polls')}, failed {j.get('failed_polls')}, "
              f"cursor {j.get('cursor')}, behind {j.get('behind_ids')}, lag job/event ms "
              f"{j.get('lag_ms_job')}/{j.get('lag_ms_event')}, positions +{j.get('positions_created')} "
              f"edges +{j.get('edges_added')} (this run)")
    size = sum(f.stat().st_size for f in STORE.rglob("*") if f.is_file())
    free = ctypes.c_ulonglong()
    ctypes.windll.kernel32.GetDiskFreeSpaceExW(str(HOME), None, None, ctypes.byref(free))
    print(f"store {size / 2**30:.2f} GiB on disk; {free.value / 2**30:.1f} GiB free on the volume")
    gate = SHADOW_OUT / "gate.json"
    if gate.exists():
        print(f"shadow gate: {gate.read_text(encoding='utf-8').strip()[:300]}")
    tail = LOGS / "supervisor.log"
    if tail.exists():
        print("supervisor.log:", *tail.read_text(encoding="utf-8").splitlines()[-3:], sep="\n  ")
    return 0


def ensure():
    return 0 if supervisor_pid() else start()


if __name__ == "__main__":
    cmds = {"start": start, "stop": stop, "status": status, "ensure": ensure, "run": run}
    if len(sys.argv) != 2 or sys.argv[1] not in cmds:
        print(__doc__)
        sys.exit(2)
    sys.exit(cmds[sys.argv[1]]())
