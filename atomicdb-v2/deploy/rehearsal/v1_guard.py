#!/usr/bin/env python3
"""Guard v1 while the on-box rehearsal loads and follows (docs/ops.md 11.1).

v1 is production.  This reads nginx's AtomicDB timing log
(/var/log/nginx/atomicdb-timing.log: ``msec|status|request_time|upstream|
method|uri``), classes requests as v1's own sampler does (explorer pages,
the worker lease), and compares each minute's median request time with a
baseline: the median of the per-minute medians of the hour before the guard
started.  When a class stays above ``--factor`` (2.0) times its baseline for
``--minutes`` (5) minutes in a row, with at least ``--min-requests`` (20) in
each of those minutes, it stops the rehearsal's units (``--victims``),
writes ``PAUSED`` with the reason next to its log, and exits 3.

    v1_guard.py --victims atomicdb-v2-follow.service,av2-rehearsal-load.scope \
        [--factor 2.0] [--minutes 5] [--log DIR] [--max-hours 10]

Single instance (flock), lifetime capped (--max-hours), read-only except
for stopping the victims.  Run as a transient unit by onbox.sh guard.
"""

import argparse
import fcntl
import json
import os
import statistics
import subprocess
import sys
import time

TIMING = '/var/log/nginx/atomicdb-timing.log'
CLASSES = ('explore', 'lease')


def classify(uri):
    if not uri.startswith('/atomicdb/'):
        return None
    rest = uri[len('/atomicdb/'):]
    head = rest.split('/', 1)[0]
    if head == 'api' and rest.startswith('api/lease'):
        return 'lease'
    if head in ('explore', 'goto', 'lite', 'backed-source', 'proven-line-end'):
        return 'explore'
    return None


def parse(line):
    parts = line.rstrip('\n').split('|', 5)
    if len(parts) != 6:
        return None
    try:
        return float(parts[0]), float(parts[2]), parts[5]
    except ValueError:
        return None


def minute_medians(lines, lo, hi):
    """{class: {minute: median request time}} over [lo, hi)."""
    per = {c: {} for c in CLASSES}
    for line in lines:
        rec = parse(line)
        if not rec:
            continue
        ts, rt, uri = rec
        if not (lo <= ts < hi):
            continue
        c = classify(uri)
        if c:
            per[c].setdefault(int(ts // 60), []).append(rt)
    return {c: {m: (statistics.median(v), len(v)) for m, v in d.items()}
            for c, d in per.items()}


def tail_lines(path, max_bytes=64 << 20):
    with open(path, 'rb') as f:
        f.seek(0, os.SEEK_END)
        size = f.tell()
        f.seek(max(0, size - max_bytes))
        data = f.read().decode('utf-8', 'replace')
    return data.splitlines(), size


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--victims', required=True)
    ap.add_argument('--factor', type=float, default=2.0)
    ap.add_argument('--minutes', type=int, default=5)
    ap.add_argument('--min-requests', type=int, default=20)
    ap.add_argument('--log', default='/var/lib/atomicdb-v2/rehearsal')
    ap.add_argument('--max-hours', type=float, default=10.0)
    a = ap.parse_args()
    os.makedirs(a.log, exist_ok=True)
    lock = open(os.path.join(a.log, 'guard.lock'), 'w')
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        sys.exit('another guard is running')
    logf = open(os.path.join(a.log, 'guard.jsonl'), 'a')

    def log(**kv):
        kv['t'] = round(time.time(), 1)
        logf.write(json.dumps(kv, sort_keys=True) + '\n')
        logf.flush()

    now = time.time()
    lines, offset = tail_lines(TIMING)
    base_med = minute_medians(lines, now - 3600, now)
    baseline = {}
    for c in CLASSES:
        meds = [m for m, n in base_med[c].values() if n >= a.min_requests]
        baseline[c] = statistics.median(meds) if meds else None
    log(event='start', baseline=baseline, victims=a.victims, factor=a.factor,
        minutes=a.minutes)
    over = {c: 0 for c in CLASSES}
    deadline = now + a.max_hours * 3600
    pending = []
    while time.time() < deadline:
        time.sleep(60)
        try:
            with open(TIMING, 'rb') as f:
                f.seek(0, os.SEEK_END)
                size = f.tell()
                if size < offset:          # rotated
                    offset = 0
                f.seek(offset)
                chunk = f.read().decode('utf-8', 'replace')
                offset = size
        except OSError as e:
            log(event='read-error', error=str(e))
            continue
        pending.extend(chunk.splitlines())
        t = time.time()
        minute = int(t // 60) - 1          # the last complete minute
        med = minute_medians(pending, minute * 60, (minute + 1) * 60)
        pending = [l for l in pending if (parse(l) or (0,))[0] >= (minute + 1) * 60]
        row = {}
        for c in CLASSES:
            m = med[c].get(minute)
            row[c] = m
            b = baseline[c]
            if m and b and m[1] >= a.min_requests and m[0] > a.factor * b:
                over[c] += 1
            elif m and m[1] >= a.min_requests:
                over[c] = 0
        log(event='minute', minute=minute, medians=row, over=over)
        bad = [c for c in CLASSES if over[c] >= a.minutes]
        if bad:
            reason = ', '.join(
                f'{c} p50 {med[c][minute][0] * 1000:.0f} ms > {a.factor}x baseline '
                f'{baseline[c] * 1000:.0f} ms for {over[c]} minutes' for c in bad)
            for v in a.victims.split(','):
                subprocess.run(['systemctl', 'stop', v], check=False)
            with open(os.path.join(a.log, 'PAUSED'), 'w') as f:
                f.write(f'{time.strftime("%FT%TZ", time.gmtime())} {reason}\n')
            log(event='paused', reason=reason)
            sys.exit(3)
    log(event='lifetime-over')


if __name__ == '__main__':
    main()
