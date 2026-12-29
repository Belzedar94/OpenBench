#!/usr/bin/env python3
"""AtomicDB events to #events (Belzedar Labs), with anti-spam: v2 sources.

Port of /root/discord_events_feed.py (v1, Django models) to AtomicDB v2,
30-Nov-2026: the same messages, rules, budget and state file
(/root/events_feed_state.json), read from v2's projection (``meta.sqlite``,
read-only) and the writer's ``/explain``.  v2's ``db_event`` ids continue
v1's, so the cursor carries over.  Run by discord-events-feed.timer every 15
minutes.  The webhook URL lives in /root/events_webhook (never printed).

The "new longest proven mate" record (v1 read ``Position.mate_in`` of every
closed key) reads ``mate_in`` from the NODE_CLOSED payload, which the writer
carries since 1-Dec-2026 (the position's value as the closing input left
it).  Events logged before that have none: the record stays sealed at its
last value until a longer mate closes.
"""
import json
import os
import sys
from datetime import datetime, timezone

import urllib.parse
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import av2meta as m  # noqa: E402

STATE = os.environ.get('EVENTS_FEED_STATE', '/root/events_feed_state.json')
HOOK_FILE = os.environ.get('EVENTS_WEBHOOK_FILE', '/root/events_webhook')
DRY_RUN = '--dry-run' in sys.argv

EVENT_BUDGET_PER_RUN = 3       # at most, per 15-minute pass
SURGE_COOLDOWN_H = 12
SURGE_FACTOR = 2.0
DIGEST_HOUR_UTC = 18
# The requests of the accounts that ended since a time, one account after the
# other: the index starts with the name.  (Until 27-Dec-2026 it counted the
# rows of the old bell.)
SERVED_SINCE = """
WITH RECURSIVE a(name) AS (
    SELECT MIN(requested_by) FROM task WHERE requested_by > ''
    UNION ALL
    SELECT (SELECT MIN(requested_by) FROM task WHERE requested_by > a.name)
    FROM a WHERE a.name IS NOT NULL)
SELECT SUM((SELECT COUNT(*) FROM task WHERE requested_by = a.name
            AND source = 'USER' AND state = 'COMPLETED' AND completed >= ?))
FROM a WHERE a.name IS NOT NULL"""
STALE_HOURS = 2                # an older unread backlog is skipped
EVENTS_PER_RUN = 20000
NODE_GOAL_STEP = 100 * 10 ** 12
CLUB_FLOOR = 10 ** 12

# Openings whose records are announced (seaside_cliff, 24-Dec-2026).  A
# record is the best eval for the side that stands better: the highest one
# above 0, the lowest one below it (27-Dec-2026).  It counts from
# the first run on.  1.Nf3, 1.Nh3 and 1.e3 are left out: the start position's
# record (section 1b) and the replies followed here cover them.
# The evals before the rules of 23-Dec-2026 do not compare.
API = os.environ.get('EVENTS_API', 'http://127.0.0.1:8090/atomicdb/api/query')
OPENING_STEP = 25              # centipawns above the last announced record
OPENINGS = (
    ('Nf3 e4',
     'rnbqkbnr/ppppp1pp/5p2/8/4P3/5N2/PPPP1PPP/RNBQKB1R b KQkq - 0 1'),
    ('Nf3 e3',
     'rnbqkbnr/ppppp1pp/5p2/8/8/4PN2/PPPP1PPP/RNBQKB1R b KQkq - 0 1'),
    ('Nf3 d4',
     'rnbqkbnr/ppppp1pp/5p2/8/3P4/5N2/PPP1PPPP/RNBQKB1R b KQkq - 0 1'),
    ('Nh3 d4',
     'rnbqkbnr/ppppppp1/7p/8/3P4/7N/PPP1PPPP/RNBQKB1R b KQkq - 0 1'),
    ('Nh3 e4',
     'rnbqkbnr/ppppppp1/7p/8/4P3/7N/PPPP1PPP/RNBQKB1R b KQkq - 0 1'),
    ('Nf3 e5 d4',
     'rnbqkbnr/pppp1ppp/8/4p3/3P4/5N2/PPP1PPPP/RNBQKB1R b KQkq - 0 1'),
    ('Nf3 e5 e4',
     'rnbqkbnr/pppp1ppp/8/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R b KQkq - 0 1'),
    ('Nf3 e5 Ng5',
     'rnbqkbnr/pppp1ppp/8/4p1N1/8/8/PPPPPPPP/RNBQKB1R b KQkq - 0 1'),
    ('Nf3 d6',
     'rnbqkbnr/ppp1pppp/3p4/8/8/5N2/PPPPPPPP/RNBQKB1R w KQkq - 0 1'),
    ('2N exf5',
     'rnbqkb1r/pp1p2pp/2p1p2n/8/3P2P1/2N2N2/PPP2P1P/R1BQKB1R b KQkq - 0 1'),
    ('2N Nh4',
     'rnbqkb1r/pp1p2pp/2p1p2n/5p2/3PP1PN/2N5/PPP2P1P/R1BQKB1R b KQkq - 0 1'),
    ('Lesha spam',
     'r1bqkbnr/pp1p2pp/2n1pp2/1B6/3PP3/5N2/PPP2PPP/R1BQK2R b KQkq - 0 1'),
    ('Castles spam',
     'r1bqkbnr/pp1p2pp/2n1pp2/1B6/4P3/5N2/PPPP1PPP/R1BQ1RK1 b kq - 0 1'),
    ('e3 Nf3',
     'rnbqkbnr/pppp1ppp/4p3/8/8/4PN2/PPPP1PPP/RNBQKB1R b KQkq - 0 1'),
    ('1.d4', 'rnbqkbnr/pppppppp/8/8/3P4/8/PPP1PPPP/RNBQKBNR b KQkq - 0 1'),
    ('1.e4', 'rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1'),
    ('2N d4',
     'rnbqkbnr/pp1pp1pp/2p2p2/8/3P4/2N2N2/PPP1PPPP/R1BQKB1R b KQkq - 0 1'),
    ('Nh3 Nc3',
     'rnbqkbnr/ppppppp1/7p/8/8/2N4N/PPPPPPPP/R1BQKB1R b KQkq - 0 1'),
    ('Nh3 e6',
     'rnbqkbnr/pppp1ppp/4p3/8/8/7N/PPPPPPPP/RNBQKB1R w KQkq - 0 1'),
    ('Nh3 f6',
     'rnbqkbnr/ppppp1pp/5p2/8/8/7N/PPPPPPPP/RNBQKB1R w KQkq - 0 1'),
    ('e3 Nf6',
     'rnbqkb1r/pppppppp/5n2/8/8/4P3/PPPP1PPP/RNBQKBNR w KQkq - 0 1'),
    ('1.Nc3',
     'rnbqkbnr/pppppppp/8/8/8/2N5/PPPPPPPP/R1BQKBNR b KQkq - 0 1'),
    ('1.c3',
     'rnbqkbnr/pppppppp/8/8/8/2P5/PP1PPPPP/RNBQKBNR b KQkq - 0 1'),
    ('1.g3',
     'rnbqkbnr/pppppppp/8/8/8/6P1/PPPPPP1P/RNBQKBNR b KQkq - 0 1'),
    ('1.Na3',
     'rnbqkbnr/pppppppp/8/8/8/N7/PPPPPPPP/R1BQKBNR b KQkq - 0 1'),
    ('1.b4',
     'rnbqkbnr/pppppppp/8/8/1P6/8/P1PPPPPP/RNBQKBNR b KQkq - 0 1'),
    ('1.h3',
     'rnbqkbnr/pppppppp/8/8/8/7P/PPPPPPP1/RNBQKBNR b KQkq - 0 1'),
    ('1.d3',
     'rnbqkbnr/pppppppp/8/8/8/3P4/PPP1PPPP/RNBQKBNR b KQkq - 0 1'),
    ('1.a3',
     'rnbqkbnr/pppppppp/8/8/8/P7/1PPPPPPP/RNBQKBNR b KQkq - 0 1'),
    ('1.f3',
     'rnbqkbnr/pppppppp/8/8/8/5P2/PPPPP1PP/RNBQKBNR b KQkq - 0 1'),
    ('1.b3',
     'rnbqkbnr/pppppppp/8/8/8/1P6/P1PPPPPP/RNBQKBNR b KQkq - 0 1'),
    ('1.f4',
     'rnbqkbnr/pppppppp/8/8/5P2/8/PPPPP1PP/RNBQKBNR b KQkq - 0 1'),
    ('1.h4',
     'rnbqkbnr/pppppppp/8/8/7P/8/PPPPPPP1/RNBQKBNR b KQkq - 0 1'),
    ('1.a4',
     'rnbqkbnr/pppppppp/8/8/P7/8/1PPPPPPP/RNBQKBNR b KQkq - 0 1'),
    ('1.g4',
     'rnbqkbnr/pppppppp/8/8/6P1/8/PPPPPP1P/RNBQKBNR b KQkq - 0 1'),
    ('1.c4',
     'rnbqkbnr/pppppppp/8/8/2P5/8/PP1PPPPP/RNBQKBNR b KQkq - 0 1'),
)

# The names as players say them, without Black's usual reply (seaside_cliff,
# 27-Dec-2026); the records saved under the old names move to the new ones.
RENAMED = {
    '1.Nf3 f6 2.e4': 'Nf3 e4',
    '1.Nf3 f6 2.e3': 'Nf3 e3',
    '1.Nf3 f6 2.d4': 'Nf3 d4',
    '1.Nh3 h6 2.d4': 'Nh3 d4',
    '1.Nh3 h6 2.e4': 'Nh3 e4',
    '1.Nf3 e5 2.d4': 'Nf3 e5 d4',
    '1.Nf3 e5 2.e4': 'Nf3 e5 e4',
    '1.Nf3 e5 2.Ng5': 'Nf3 e5 Ng5',
    '1.Nf3 d6': 'Nf3 d6',
    '1.e3 e6 2.Nf3': 'e3 Nf3',
    '1.Nh3 h6 2.Nc3': 'Nh3 Nc3',
    '1.Nh3 e6': 'Nh3 e6',
    '1.Nh3 f6': 'Nh3 f6',
    '1.e3 Nf6': 'e3 Nf6',
}

COLOR = {'solve': 0xE8A33D, 'campaign': 0x7FA650, 'record': 0xB07FE8,
         'fleet': 0x4D91D9, 'milestone': 0x8F8A83, 'digest': 0x67615A,
         'revoke': 0xF03A3A, 'club': 0xD4AF37}


def load():
    try:
        with open(STATE) as fh:
            return json.load(fh)
    except FileNotFoundError:
        return {}


def save(s):
    tmp = STATE + '.tmp'
    with open(tmp, 'w') as fh:
        json.dump(s, fh)
    os.replace(tmp, STATE)


def send(kind, title, desc, url=None):
    e = {'title': title, 'description': desc, 'color': COLOR[kind]}
    if url:
        e['url'] = url
    if DRY_RUN:
        print('DRY evento [%s] %s | %s | %s' % (kind, title, desc, url or ''))
        return
    with open(HOOK_FILE) as fh:
        hook = fh.read().strip()
    req = urllib.request.Request(
        hook, data=json.dumps({'embeds': [e]}).encode(), method='POST',
        headers={'Content-Type': 'application/json',
                 'User-Agent': 'atomicdb-events (belzedar.duckdns.org, 2.0)'})
    with urllib.request.urlopen(req, timeout=30) as resp:
        resp.read()
    print('evento [%s] %s' % (kind, title))


def explore(key):
    return '%s/atomicdb/explore/%s/' % (m.SITE, key)


def utc(ms):
    return datetime.fromtimestamp(ms / 1000, timezone.utc)


def _md(text):
    for ch in '\\*_~|`>':
        text = text.replace(ch, '\\' + ch)
    return text


def club_crossings(club_rows, sealed):
    now_of = {}
    for club in club_rows:                 # highest club first, exclusive
        threshold = m.CLUB_BY_SLUG[club['slug']][0]
        if threshold < CLUB_FLOOR:
            continue
        for nodes, _tasks, name in club['members']:
            now_of.setdefault(name, (threshold, club['label'], club['slug'],
                                     nodes))
    new = sorted(((row, name) for name, row in now_of.items()
                  if sealed is not None and row[0] > sealed.get(name, 0)),
                 key=lambda item: (-item[0][0], -item[0][3], item[1].lower()))
    return now_of, new


def club_message(new):
    site = m.SITE + '/atomicdb/clubs/%s/'

    def club(label):
        return label.replace(' club', ' Club')
    if len(new) == 1:
        (threshold, label, slug, nodes), name = new[0]
        return ('\U0001F389 %s just joined the %s!' % (_md(name), club(label)),
                '%.1fT engine nodes searched for AtomicDB. Thank you!'
                % (nodes / 1e12), site % slug)
    lines = ['**%s** just joined the %s (%.1fT nodes)'
             % (_md(name), club(label), nodes / 1e12)
             for (threshold, label, slug, nodes), name in new]
    return ('\U0001F389 New club members!', '\n'.join(lines) +
            '\nThank you all!', m.SITE + '/atomicdb/clubs/')


def opening_values():
    """``(open, solved)``: ``{name: (value for White, key)}`` of the open
    positions in OPENINGS and ``{name: (status, key)}`` of the solved ones."""
    out, solved = {}, {}
    for name, fen in OPENINGS:
        with urllib.request.urlopen(
                API + '?fen=' + urllib.parse.quote(fen), timeout=20) as resp:
            row = json.loads(resp.read())
        if row.get('status') != 'UNKNOWN':
            solved[name] = (row['status'], row['key'])
        elif row.get('score') is not None:
            # The API answers for the side to move.
            sign = 1 if fen.split()[1] == 'w' else -1
            out[name] = (sign * row['score'], row['key'])
    return out, solved


# The records without a date of their own are from the first day.
OPENINGS_FROM = '2026-12-24'


def short_day(iso):
    """`2026-12-24` as `24 Dec`."""
    d = datetime.strptime(iso, '%Y-%m-%d')
    return '%d %s' % (d.day, d.strftime('%b'))


def record_mate_in(body):
    """The mate length of a closure that may be a record, or 0: only a mate
    that the engine found in that position.  A provari proof often starts
    with a very long line that gets short later (753 plies, then 25, on
    26-Dec-2026), and a backed-up closure can carry that length."""
    mate_in = body.get('mate_in')
    if (body.get('closure') != 'MATE_PV' or isinstance(mate_in, bool)
            or not isinstance(mate_in, int)):
        return 0
    return mate_in


def renamed(sealed):
    """The saved records under the names of today."""
    return {RENAMED.get(name, name): row for name, row in sealed.items()}


def opening_records(values, sealed, today):
    """``(sealed, rose)``: ``sealed`` is ``{name: {'best', 'at', 'low',
    'low_at', 'last'}}``, the highest and the lowest value with their days;
    ``rose`` is ``[(name, value, old record, its day, key)]``.

    An opening is sealed at its value the first time it is seen.  After that a
    value counts once two runs in a row (15 minutes apart) are at least
    OPENING_STEP past the record: the nearer one of the two is the new one, so
    an eval that jumps and comes back is not a record.  A highest value is
    announced above 0 only, and a lowest one below 0 only.
    """
    new, rose = dict(sealed), []
    for name, (value, key) in values.items():
        was = sealed.get(name)
        if was is None:
            new[name] = {'best': value, 'at': today, 'low': value,
                         'low_at': today, 'last': value}
            continue
        row, since = {'last': value}, was.get('at', OPENINGS_FROM)
        # A record from before 27-Dec-2026 has no lowest value.
        low = was.get('low', min(was['best'], was['last']))
        for side, field, day, old, at in (
                (1, 'best', 'at', was['best'], since),
                (-1, 'low', 'low_at', low, was.get('low_at', since))):
            held = min(side * value, side * was['last'])
            if held >= side * old + OPENING_STEP:
                if held > 0:
                    rose.append((name, side * held, old, at, key))
                old, at = side * held, today
            row[field], row[day] = old, at
        new[name] = row
    return new, rose


def closings_after(conn, last, limit):
    """The closings and revocations with a number above ``last``: rows
    ``(id, kind, key, payload, ts)`` in order.  Since 31-Dec-2026 the closings
    have a table of their own, with db_event's numbering; the older ones may
    still be in db_event."""
    # +kind keeps SQLite on the ids after the cursor.  With plain kind it
    # took event_kind_ts and read every closure ever made, 5 minutes of
    # disk in each run (24-Dec-2026).  One statement for both tables: between
    # two, a commit could put a revocation behind the cursor unread.
    return conn.execute(
        "SELECT * FROM (SELECT id, kind, key, payload, ts FROM db_event "
        "WHERE id > :last AND +kind IN ('NODE_CLOSED', 'CLOSURE_REVOKED') "
        "ORDER BY id LIMIT :limit) "
        "UNION ALL "
        "SELECT * FROM (SELECT c.id, 'NODE_CLOSED', lower(hex(c.key)), json_object("
        "'status', k.status, 'closure', k.closure, 'mate_in', c.mate_in), c.ts "
        "FROM closing c CROSS JOIN closing_kind k ON k.id = c.kind "
        "WHERE c.id > :last ORDER BY c.id LIMIT :limit) "
        "ORDER BY 1 LIMIT :limit", {'last': last, 'limit': limit}).fetchall()


def main():
    conn = m.connect()
    names = m.Names(conn)
    now = m.now_ms()
    state = load()
    first_run = not state
    budget = EVENT_BUDGET_PER_RUN

    # ---------- 1) closures of NAMED positions, from the db_event stream
    last_ev = state.get('last_dbevent', 0)
    newest = m.one(conn, "SELECT max(ifnull((SELECT MAX(id) FROM db_event), 0), "
                         "ifnull((SELECT MAX(id) FROM closing), 0))")
    if first_run:
        state['last_dbevent'] = newest
    else:
        oldest = [row[4] for row in closings_after(conn, last_ev, 1)]
        if oldest and now - oldest[0] > STALE_HOURS * 3600_000:
            print('saltado: sin leer desde %s, cursor %d -> %d' % (
                utc(oldest[0]).strftime('%Y-%m-%d %H:%M'), last_ev, newest))
            last_ev = newest or last_ev
            state['last_dbevent'] = last_ev
        evs = closings_after(conn, last_ev, EVENTS_PER_RUN)
        record_mate = state.get('record_mate_plies', 0)
        for ev_id, kind, key, payload, _ in evs:
            state['last_dbevent'] = ev_id
            try:
                body = json.loads(payload or '{}')
            except ValueError:
                body = {}
            if not isinstance(body, dict):
                body = {}
            if not key:
                key = body.get('key') or ''
            if not key:
                continue
            name = names.named(key)
            if kind == 'CLOSURE_REVOKED' and name and budget > 0:
                send('revoke', '%s: closure revoked' % name,
                     'New evidence contradicted the previous verdict; the '
                     'position is open again. That is the system working.',
                     explore(key))
                budget -= 1
            elif kind == 'NODE_CLOSED':
                if name and budget > 0:
                    pos = m.explain(key)
                    if pos is None:
                        pos = body
                    if (pos.get('status') or 'UNKNOWN') != 'UNKNOWN':
                        mate = (' (mate in %d plies)' % pos['mate_in']
                                if pos.get('mate_in') else '')
                        send('solve', '%s is SOLVED: %s' % (name, pos['status']),
                             'Proven via %s%s.' % (pos.get('closure'), mate),
                             explore(key))
                        budget -= 1
                    # else: reopened since (v1 read the row as it is now)
                # The longest proven mate (v1): from the payload's mate_in,
                # which the writer adds to every NODE_CLOSED since 1-Dec-2026
                # (older events have none and count for nothing).  The first
                # value seen only seals the record.
                mate_in = record_mate_in(body)
                if mate_in > record_mate:
                    state['record_mate_plies'] = mate_in
                    if record_mate and budget > 0:
                        send('record',
                             'New longest proven mate: %d plies' % mate_in,
                             'Previous record: %d plies.' % record_mate,
                             explore(key))
                        budget -= 1
                    record_mate = max(record_mate, mate_in)

    # ---------- 1b) the start position's record (Torom, 1-Nov-2026)
    row = conn.execute("SELECT best_value, best_status, best_at "
                       "FROM root_extreme WHERE key = ?",
                       (m.START_KEY,)).fetchone()
    if row is not None:
        best_value, best_status, best_at = row
        announced = state.get('start_best')
        rose = announced is not None and best_value > announced
        if rose and budget > 0:
            send('record',
                 'New record for the start position: %s'
                 % m.value_text(best_value, best_status),
                 'Up from %s, the record since %s UTC. The roots page has the '
                 'history.' % (m.value_text(announced,
                                            state.get('start_best_status',
                                                      'UNKNOWN')),
                               state.get('start_best_at', '?')),
                 m.SITE + '/atomicdb/roots/')
            budget -= 1
            seal = True
        elif rose:
            seal = False      # no room left this run: the next one announces it
        else:
            seal = best_value != announced
        if seal:
            state['start_best'] = best_value
            state['start_best_status'] = best_status
            state['start_best_at'] = utc(best_at).strftime('%Y-%m-%d %H:%M')

    # ---------- 1c) records of the followed openings (seaside_cliff,
    # 24-Dec-2026), one message for all that rose.  Errors here never stop
    # the rest of the feed.
    try:
        values, solved = opening_values()
        today = utc(now).strftime('%Y-%m-%d')
        sealed, rose = opening_records(
            values, renamed(state.get('openings', {})), today)
        # A solved one leaves the list; section 1 announces it by its name
        # when the position has one.
        for name, (status, key) in solved.items():
            if name not in sealed:
                continue
            if not names.named(key):
                if budget <= 0:
                    continue           # the next run announces it
                send('solve', '%s is SOLVED: %s' % (name, status), '',
                     explore(key))
                budget -= 1
            del sealed[name]
        if rose and budget > 0:
            lines = ['[%s](%s): %s (%s) \u2192 **%s** (%s)'
                     % (name, explore(key), m.value_text(old), short_day(at),
                        m.value_text(value), short_day(today))
                     for name, value, old, at, key in rose]
            send('record', 'New opening record%s'
                 % ('s' if len(rose) > 1 else ''),
                 '\n'.join(lines))
            budget -= 1
        else:
            for name, value, old, at, _ in rose:  # the next run announces them
                field, day = (('best', 'at') if value > 0
                              else ('low', 'low_at'))
                sealed[name].update({field: old, day: at})
        state['openings'] = sealed
    except Exception as exc:
        print('aperturas: error %r' % (exc,))

    # ---------- 2) campaign transitions
    snap = state.get('campaigns', {})
    fresh = {}
    for cid, cname, cstate, proposed_by, votes, root in conn.execute(
            "SELECT id, name, state, proposed_by, votes, root_key "
            "FROM campaign ORDER BY id"):
        fresh[str(cid)] = cstate
        old = snap.get(str(cid))
        if first_run or old == cstate:
            continue
        title = cname or ('campaign %d' % cid)
        if cstate == 'PROPOSED' and old is None and budget > 0:
            who = (' by %s' % proposed_by) if proposed_by else ''
            send('campaign', 'Campaign proposed: %s' % title,
                 'Proposed%s — vote for it on the proposals page: '
                 '%s/atomicdb/campaigns/' % (who, m.SITE), explore(root))
            budget -= 1
        elif cstate == 'ACTIVE' and budget > 0:
            send('campaign', 'Campaign ACTIVE: %s' % title,
                 'The solver is now digging this line with %d votes behind '
                 'it.' % (votes or 0), explore(root))
            budget -= 1
        elif cstate == 'DONE' and budget > 0:
            send('campaign', 'Campaign completed: %s' % title,
                 'Its root is closed. Thanks to everyone who voted and '
                 'lent cores.', explore(root))
            budget -= 1
    state['campaigns'] = fresh

    # ---------- 3) fleet surge (hysteresis + cooldown)
    an10 = m.completed_since(conn, now - 600_000)
    samples = (state.get('an10_samples', []) + [an10])[-96:]
    state['an10_samples'] = samples
    med = sorted(samples)[len(samples) // 2] if samples else 0
    last_surge = state.get('last_surge_ts', 0)
    if (not first_run and len(samples) >= 24 and med >= 5
            and an10 >= SURGE_FACTOR * med
            and (now / 1000 - last_surge) > SURGE_COOLDOWN_H * 3600
            and budget > 0):
        send('fleet', 'The fleet is surging',
             '%d analyses in the last 10 minutes (recent norm: ~%d). '
             'Someone plugged in serious hardware — thank you, whoever you '
             'are.' % (an10, med))
        state['last_surge_ts'] = now / 1000
        budget -= 1

    # ---------- 4) totals from the hourly progress capture
    last = (m.snapshots(conn) or [None])[0]
    total = (last or {}).get('positions_total') or 0

    # ---------- 4b) node goals, every 100T engine nodes
    if last is not None:
        reached = (last.get('engine_nodes_total') or 0) // NODE_GOAL_STEP
        sealed = state.get('node_goal')
        if sealed is None or reached < sealed:
            state['node_goal'] = reached
        elif reached > sealed and budget > 0:
            send('milestone', '%dT nodes searched' % (reached * 100),
                 'AtomicDB has now searched %.1fT engine nodes in total. '
                 'Thanks to everyone lending cores.'
                 % (last['engine_nodes_total'] / 1e12))
            state['node_goal'] = reached
            budget -= 1

    # ---------- 4c) node clubs per account, 1T upward (first run seals)
    try:
        sealed = state.get('club_of')
        now_of, new = club_crossings(m.clubs(conn), sealed)
        if sealed is None:
            if now_of:            # an empty read must not seal 'nobody'
                state['club_of'] = {n: row[0] for n, row in now_of.items()}
                print('clubes sellados: %d cuentas' % len(now_of))
        elif new and budget > 0:
            send('club', *club_message(new))
            for row, name in new:
                sealed[name] = row[0]
            budget -= 1
    except Exception as exc:          # the rest of the feed must still run
        print('clubes: error %r' % (exc,))

    # ---------- 5) daily digest (one a day, fixed hour, only with activity)
    now_dt = utc(now)
    today = now_dt.strftime('%Y-%m-%d')
    if (not first_run and now_dt.hour >= DIGEST_HOUR_UTC
            and state.get('last_digest') != today):
        day_ago = now - m.DAY_MS
        d_analyses = m.completed_since(conn, day_ago)
        d_closed, nodes_text = 0, ''
        if last is not None:
            before = (m.snapshots(conn, before=last['bucket_start'] - m.DAY_MS)
                      or [None])[0]
            if before is not None:
                d_closed = max(0, (last.get('positions_closed') or 0)
                               - (before.get('positions_closed') or 0))
                day = ((last.get('engine_nodes_total') or 0)
                       - (before.get('engine_nodes_total') or 0))
                nodes_text = ' · %.1fT nodes searched (%.1fT in total)' % (
                    day / 1e12, (last.get('engine_nodes_total') or 0) / 1e12)
        d_served = m.one(conn, SERVED_SINCE, day_ago) or 0
        if d_analyses >= 50:
            send('digest', 'Today in AtomicDB',
                 '%s analyses served · %s positions proven · %s visitor '
                 'requests delivered · %s positions in the tree%s'
                 % (format(d_analyses, ','), format(d_closed, ','),
                    format(d_served, ','), format(total, ','), nodes_text))
        state['last_digest'] = today

    if DRY_RUN:
        print('DRY state: cursor %s -> %s' % (last_ev, state.get('last_dbevent')))
        return
    save(state)
    if first_run:
        print('estado inicial sellado')


if __name__ == '__main__':
    main()
