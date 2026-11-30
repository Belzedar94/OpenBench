#!/usr/bin/env python3
"""Sync the AtomicDB node-club roles on the Belzedar Labs Discord.

Each mapped account gets the role of its highest club (clubs are exclusive,
as on https://belzedar.duckdns.org/atomicdb/clubs/) and loses the other club
roles.  Any member holding a club role who should not (unmapped, or out of
every club) loses it.  No other role is ever touched.

  sync_club_roles.py            dry run (default): print the plan only
  sync_club_roles.py --apply    make the changes

Map of accounts -> Discord ids: account_map.json next to this script.
Bot token: /etc/openbench/discord-bot.token (never printed).

Clubs come from AtomicDB v2 since 30-Nov-2026 (v1 is frozen): the same sums
as the site's clubs page, read from v2's projection (``av2meta.clubs``,
read-only), instead of v1's ``contributors.clubs()`` in a Django shell.
"""
import argparse
import fcntl
import json
import os
import pathlib
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, os.environ.get('AV2_FEEDS_DIR', '/usr/local/lib/atomicdb-v2-feeds'))
import av2meta  # noqa: E402

GUILD = '1532350146367586304'
ROLES = {  # label on the site -> Discord role id, highest club first
    '100T club': '1569459822561206432',
    '10T club': '1569394703890251980',
    '1T club': '1569394709636448357',
    '100B club': '1569394715512803328',
    '10B club': '1569459829699907676',
    '1B club': '1569394721397276793',
}
HERE = pathlib.Path(__file__).resolve().parent
MAP_FILE = HERE / 'account_map.json'
LOCK_FILE = '/run/lock/clubroles.lock'
TOKEN_FILE = pathlib.Path('/etc/openbench/discord-bot.token')
API = 'https://discord.com/api/v10'
UA = 'DiscordBot (https://belzedar.duckdns.org, 1.0)'
REASON = 'AtomicDB node club sync'
def load_clubs():
    """{account: club label} from AtomicDB v2's projection (``av2meta.clubs``)."""
    try:
        conn = av2meta.connect()
        rows = av2meta.clubs(conn)
        conn.close()
    except Exception as exc:
        sys.exit(f'reading the clubs from AtomicDB v2 failed: {exc!r}')
    club_of = {}
    for club in rows:
        label = club['label']
        if label not in ROLES:
            sys.exit(f'unknown club label from the site: {label!r}')
        for _nodes, _tasks, name in club['members']:
            club_of.setdefault(name, label)  # exclusive anyway; first seen = highest
    if not club_of:
        sys.exit('the site returned no club members; refusing to strip every role')
    return club_of


def api(method, path, body=None):
    token = TOKEN_FILE.read_text(encoding='utf-8').strip()
    for _ in range(8):
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(API + path, data=data, method=method, headers={
            'Authorization': 'Bot ' + token, 'User-Agent': UA,
            'Content-Type': 'application/json',
            'X-Audit-Log-Reason': urllib.parse.quote(REASON)})
        try:
            with urllib.request.urlopen(req, timeout=20) as resp:
                raw = resp.read()
            return json.loads(raw) if raw else None
        except urllib.error.HTTPError as err:
            payload = err.read()
            if err.code == 429:
                try:
                    wait = float(json.loads(payload or b'{}').get('retry_after', 2))
                except ValueError:
                    wait = 2.0
                time.sleep(min(wait, 60) + 0.5)
                continue
            sys.exit(f'HTTP {err.code} on {method} {path}: {payload[:300]!r}')
    sys.exit(f'gave up after repeated 429 on {method} {path}')


def all_members():
    members, after = [], '0'
    while True:
        page = api('GET', f'/guilds/{GUILD}/members?limit=1000&after={after}')
        members += page
        if len(page) < 1000:
            return members
        after = page[-1]['user']['id']


def main():
    parser = argparse.ArgumentParser(description='Sync AtomicDB node-club roles on Discord.')
    parser.add_argument('--apply', action='store_true',
                        help='make the changes (default: dry run)')
    args = parser.parse_args()

    lock = open(LOCK_FILE, 'w')
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit('another sync_club_roles run holds the lock; exiting')

    accounts = json.loads(MAP_FILE.read_text(encoding='utf-8'))['accounts']
    club_of = load_clubs()

    def discord_id(name):
        return str(accounts.get(name, {}).get('discord_id') or '').strip()

    want = {}  # discord id -> the one club role id it should hold
    for name, label in club_of.items():
        did = discord_id(name)
        if did:
            want[did] = ROLES[label]
    club_role_ids = set(ROLES.values())
    label_of = {v: k for k, v in ROLES.items()}

    members = {m['user']['id']: m for m in all_members()}
    plan = []
    for did, member in members.items():
        have = set(member['roles']) & club_role_ids
        target = want.get(did)
        for rid in sorted(have - {target}):
            plan.append(('remove', did, rid))
        if target and target not in have:
            plan.append(('add', did, target))

    mode = 'APPLY' if args.apply else 'DRY RUN'
    print(f'[{mode}] {len(club_of)} accounts in clubs, {len(want)} mapped, '
          f'{len(plan)} change(s)')
    for action, did, rid in plan:
        user = members[did]['user']['username']
        print(f'  {action:6} {label_of[rid]:9} {user} ({did})')
        if args.apply:
            api('PUT' if action == 'add' else 'DELETE',
                f'/guilds/{GUILD}/members/{did}/roles/{rid}')
            time.sleep(1.0)
    for did in sorted(d for d in want if d not in members):
        print(f'  skip   mapped id {did} is not in the server')
    unmapped = sorted(n for n in club_of if not discord_id(n))
    print('  unmapped club accounts: ' + (', '.join(unmapped) or 'none'))


if __name__ == '__main__':
    main()
