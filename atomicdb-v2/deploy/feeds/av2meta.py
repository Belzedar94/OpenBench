"""Read-only access to AtomicDB v2 for the Discord/ops feeds.

The feeds (events, queue-empty ping, opening-name polls, club roles) read
v1's Django models until the cut-over of 30-Nov-2026.  v1 is frozen since
then, so they read v2 instead: the relational projection ``meta.sqlite``
(table and column names are v1's, times are Unix milliseconds) and, for a
position's own values, the writer's loopback ``/explain``.  Nothing here
writes: the database is opened ``mode=ro`` with ``query_only``.

Standard library only, so the feeds run with the system ``python3`` and do
not import Django (v1's settings point at the frozen Postgres).
"""

import json
import os
import sqlite3
import time
import urllib.request

META = os.environ.get('AV2_META', '/var/lib/atomicdb-v2/meta.sqlite')
CATALOGUE = os.environ.get(
    'AV2_OPENINGS', '/opt/openbench/atomicdb/data/atomic_openings_v1.json')
ADMIN = os.environ.get('AV2_ADMIN', 'http://127.0.0.1:9187')
SITE = 'https://belzedar.duckdns.org'
# logic.key_of(logic.start_fen()): sha256 of the canonical start FEN.
START_KEY = 'b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879'
DAY_MS = 86_400_000

# contributors.MILESTONES, highest club first.
MILESTONES = ((100_000_000_000_000, '100T club'),
              (10_000_000_000_000, '10T club'),
              (1_000_000_000_000, '1T club'),
              (100_000_000_000, '100B club'),
              (10_000_000_000, '10B club'),
              (1_000_000_000, '1B club'))
ANONYMOUS_CREDIT = 'anonymous'
MAX_PLIES = 64      # opening_routes.MAX_PLIES


def now_ms():
    return int(time.time() * 1000)


def connect(path=META):
    """The projection, read-only.  Short statements only: a long read
    transaction holds back the projector's checkpoints."""
    conn = sqlite3.connect(f'file:{path}?mode=ro', uri=True, timeout=30)
    conn.execute('PRAGMA query_only = 1')
    return conn


def one(conn, sql, *args):
    row = conn.execute(sql, args).fetchone()
    return None if row is None else row[0]


# ------------------------------------------------------------- positions

def values_of(position):
    """``/explain`` keeps the values in ``core``: put them beside the rest."""
    return position and {**position, **(position.get('core') or {})}


def explain(key, timeout=20):
    """The position's own values from the writer (``/explain``): v1's column
    names (``status``, ``closure``, ``mate_in``...), or ``None``."""
    url = f'{ADMIN}/explain?key={key}&edges=0&limit=0'
    try:
        with urllib.request.urlopen(url, timeout=timeout) as resp:
            return values_of(json.loads(resp.read()).get('position'))
    except Exception:
        return None


# ----------------------------------------------------------------- names

class Names:
    """The names in force: the committed catalogue plus the community layer
    of the projection (``community_names._load``, ``in_force``,
    ``name_votes.current_name``), read once."""

    def __init__(self, conn, catalogue_path=CATALOGUE):
        with open(catalogue_path, encoding='utf-8') as fh:
            entries = json.load(fh)['entries']
        self.catalogue = {str(e['position_key']): e for e in entries}
        self.community, self.hidden = {}, {}
        rows = conn.execute(
            "SELECT key, proposed_name, resolved_by, resolved_at, kind, "
            "previous_name, suggested_by FROM name_suggestion "
            "WHERE status = 'APPROVED' "
            "ORDER BY resolved_at IS NULL, resolved_at, id")
        for key, name, by, at, kind, previous, suggested_by in rows:
            # A hide wins like any later approval and leaves no community
            # name; any later approval lifts it again.
            if kind == 'HIDE':
                self.community.pop(key, None)
                self.hidden[key] = {'previous': previous, 'approved_by': by,
                                    'approved_at': at}
                continue
            self.hidden.pop(key, None)
            self.community[key] = {'name': name, 'kind': kind,
                                   'corrects': previous, 'approved_by': by,
                                   'approved_at': at,
                                   'suggested_by': suggested_by}

    def catalog_name(self, key):
        """The audited name of this exact position (hides ignored)."""
        e = self.catalogue.get(key)
        return None if e is None else str(e['name'])

    def catalogue_line(self, key):
        e = self.catalogue.get(key)
        return tuple(e.get('reference_line_uci') or ()) if e else ()

    def catalogue_line_san(self, key):
        e = self.catalogue.get(key)
        return str(e.get('reference_line_san') or '') if e else ''

    def in_force(self, key):
        """The community entry that rules here: only an approved EDIT beats
        the catalogue, and a correction back to the audited name steps
        aside."""
        entry = self.community.get(key)
        if entry is None:
            return None
        official = self.catalog_name(key)
        if entry['kind'] != 'EDIT' and official is not None:
            return None
        if entry['name'] == official:
            return None
        return entry

    def current_name(self, key):
        """``(name, community entry or None)`` of the position itself."""
        entry = self.in_force(key)
        if entry is not None:
            return entry['name'], entry
        if key in self.hidden:
            return None, None
        name = self.catalog_name(key)
        return (name, None) if name is not None else (None, None)

    def named(self, key):
        """``views._named_right_here``: the exact name, or ``''``."""
        return self.current_name(key)[0] or ''


def credit(entry):
    return (entry.get('suggested_by') or '').strip() or ANONYMOUS_CREDIT


def routes(conn):
    """``{key: (uci, ...)}`` of the declared lines, and their SAN."""
    lines, sans = {}, {}
    for key, line, san in conn.execute(
            "SELECT key, line, line_san FROM opening_route WHERE line != ''"):
        lines[key] = tuple(line.split(','))
        sans[key] = san
    return lines, sans


def name_url(names, declared, key):
    """``opening_routes.name_url``: the explorer, with ``?play=`` along the
    declared line or the catalogue's reference line."""
    line = declared.get(key) or names.catalogue_line(key)
    url = f'/atomicdb/explore/{key}/'
    if line and len(line) <= MAX_PLIES:
        url += '?play=' + ','.join(line)
    return url


def tally(conn, key, name):
    """``name_votes.tally``: votes on the name the position shows now."""
    up, down = conn.execute(
        "SELECT COALESCE(SUM(value > 0), 0), COALESCE(SUM(value < 0), 0) "
        "FROM name_vote WHERE key = ? AND name = ?", (key, name)).fetchone()
    return int(up), int(down)


# -------------------------------------------------------------- numbers

_PROVEN = {'WHITE_WIN': 'White win', 'BLACK_WIN': 'Black win', 'DRAW': 'Draw'}


def value_text(value, status='UNKNOWN'):
    """``roots.value_text``: pawns from White's side, or the proven status."""
    label = _PROVEN.get(status)
    if label is not None:
        return label
    if value is None:
        return '—'
    sign = '+' if value > 0 else ('−' if value < 0 else '')
    return f'{sign}{abs(value) / 100:.2f}'


def snapshots(conn, limit=1, before=None):
    """The newest hourly ``ProgressSnapshot`` rows (dicts), newest first;
    with ``before`` (ms) only those whose bucket starts at or before it."""
    if before is None:
        rows = conn.execute("SELECT row FROM progress_snapshot "
                            "ORDER BY bucket_start DESC LIMIT ?", (limit,))
    else:
        rows = conn.execute("SELECT row FROM progress_snapshot "
                            "WHERE bucket_start <= ? "
                            "ORDER BY bucket_start DESC LIMIT ?",
                            (before, limit))
    return [json.loads(r[0]) for r in rows]


def completed_since(conn, since_ms):
    """Completed analyses since ``since_ms`` (index ``task_state_done``)."""
    return one(conn, "SELECT COUNT(*) FROM task "
                     "WHERE state = 'COMPLETED' AND completed >= ?",
               since_ms) or 0


def pending_user_requests(conn):
    """``AnalysisTask(state=PENDING, source=USER)``: the request queue."""
    return one(conn, "SELECT COUNT(*) FROM task "
                     "WHERE state = 'PENDING' AND source = 'USER'") or 0


# ----------------------------------------------------------------- clubs

def club_slug(label):
    return label.split()[0].lower()


CLUB_BY_SLUG = {club_slug(label): (threshold, label)
                for threshold, label in MILESTONES}


def account_totals(conn):
    """``contributors._account_totals``: every account's all-time totals,
    summed over the machines it has a ``WorkerPing`` for (what a profile
    and the clubs page show; v2: ``query::account_totals_by_pings``)."""
    machines = {}
    for machine, nodes, tasks in conn.execute(
            "SELECT machine, SUM(nodes), SUM(tasks) FROM contrib_total "
            "WHERE tasks != 0 OR nodes != 0 GROUP BY machine"):
        machines[machine] = (max(nodes or 0, 0), max(tasks or 0, 0))
    totals = {}
    for machine, user in conn.execute("SELECT machine, user FROM worker_ping"):
        life = machines.get(machine)
        if life and life[0]:
            row = totals.setdefault(user, [0, 0])
            row[0] += life[0]
            row[1] += life[1]
    return totals


def clubs(conn):
    """``contributors.clubs()``: every club, highest first, with its members
    ``(nodes, tasks, name)``; clubs are exclusive."""
    totals = account_totals(conn)
    out, ceiling = [], None
    for threshold, label in MILESTONES:
        members = sorted(((n, t, name) for name, (n, t) in totals.items()
                          if n >= threshold
                          and (ceiling is None or n < ceiling)),
                         key=lambda m: (-m[0], m[2]))
        out.append({'slug': club_slug(label), 'label': label,
                    'members': members})
        ceiling = threshold
    return out
