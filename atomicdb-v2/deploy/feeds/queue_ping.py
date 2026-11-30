#!/usr/bin/env python3
"""AtomicDB queue-empty notice on Discord (poll of 15-Oct-2026): v2 source.

Port of /usr/local/lib/atomicdb-queue-ping/queue_ping.py, 30-Nov-2026: the
same role sync, gap and message, with the request queue read from AtomicDB
v2 (the projection's ``task`` table, read-only: PENDING USER rows, index
``task_state_done``) instead of v1's frozen Postgres.  Run by
atomicdb-queue-ping.timer every 2 minutes.

Each pass:
  1. syncs the "Queue empty" role with the bell reactions on the pinned
     message of #queue-empty (state of our own: who this script gave it to);
  2. when the USER request queue goes from something to empty, and the last
     notice is at least an hour old, posts in #queue-empty mentioning the
     role, through the "events bot" webhook of that channel.

The bot token (/etc/openbench/discord-bot.token) and the webhook URL
(/root/queue_webhook) are never printed.
"""
import json
import os
import pathlib
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import av2meta as m  # noqa: E402

GUILD = '1532350146367586304'
ROLE = '1561350415813976194'
CHANNEL = '1561350418166976642'
MESSAGE = '1561350419911938055'
BELL = '\U0001F514'
MIN_GAP_SECONDS = 60 * 60
STATE = pathlib.Path(os.environ.get('QUEUE_PING_STATE',
                                    '/var/lib/atomicdb-queue-ping/state.json'))
TOKEN_FILE = pathlib.Path('/etc/openbench/discord-bot.token')
QUEUE_WEBHOOK = pathlib.Path('/root/queue_webhook')
API = 'https://discord.com/api/v10'
UA = 'DiscordBot (https://belzedar.duckdns.org, 1.0)'
TEXT = (f'<@&{ROLE}> The request queue is empty: the whole fleet is free, so a request '
        'you send now goes straight to a worker.')
DRY_RUN = '--dry-run' in sys.argv


def api(method, path, body=None):
    token = TOKEN_FILE.read_text(encoding='utf-8').strip()
    data = None if body is None else json.dumps(body).encode('utf-8')
    req = urllib.request.Request(API + path, data=data, method=method, headers={
        'Authorization': 'Bot ' + token, 'User-Agent': UA,
        'Content-Type': 'application/json'})
    with urllib.request.urlopen(req, timeout=20) as resp:
        raw = resp.read()
    return json.loads(raw) if raw else None


def post_ping():
    url = QUEUE_WEBHOOK.read_text(encoding='utf-8').strip() + '?wait=true'
    body = json.dumps({'content': TEXT,
                       'allowed_mentions': {'roles': [ROLE]}}).encode('utf-8')
    req = urllib.request.Request(url, data=body, method='POST', headers={
        'User-Agent': UA, 'Content-Type': 'application/json'})
    with urllib.request.urlopen(req, timeout=20) as resp:
        resp.read()


def pending_user_requests():
    conn = m.connect()
    try:
        return m.pending_user_requests(conn)
    finally:
        conn.close()


def reactors():
    found, after = set(), None
    while True:
        query = '?limit=100' + (f'&after={after}' if after else '')
        page = api('GET', f'/channels/{CHANNEL}/messages/{MESSAGE}/reactions/'
                          f'{urllib.parse.quote(BELL)}{query}') or []
        found.update(u['id'] for u in page if not u.get('bot'))
        if len(page) < 100:
            return found
        after = page[-1]['id']


def load_state():
    try:
        return json.loads(STATE.read_text(encoding='utf-8'))
    except (OSError, ValueError):
        return {'members': [], 'last_count': 0, 'last_ping': 0}


def save_state(state):
    STATE.parent.mkdir(parents=True, exist_ok=True)
    tmp = STATE.with_suffix('.tmp')
    tmp.write_text(json.dumps(state), encoding='utf-8')
    tmp.replace(STATE)


def sync_role(state):
    want = reactors()
    have = set(state.get('members', []))
    for user in sorted(want - have):
        api('PUT', f'/guilds/{GUILD}/members/{user}/roles/{ROLE}')
        print(f'rol dado a {user}')
    for user in sorted(have - want):
        try:
            api('DELETE', f'/guilds/{GUILD}/members/{user}/roles/{ROLE}')
        except urllib.error.HTTPError as error:
            if error.code != 404:      # someone who left no longer has it
                raise
        print(f'rol quitado a {user}')
    state['members'] = sorted(want)


def main():
    state = load_state()
    count = pending_user_requests()
    if DRY_RUN:
        due = (count == 0 and state.get('last_count', 0) > 0
               and time.time() - state.get('last_ping', 0) >= MIN_GAP_SECONDS)
        print(f'DRY pending USER requests={count} last_count='
              f'{state.get("last_count")} would_ping={due}')
        return
    try:
        sync_role(state)
    except Exception as error:         # the notice does not depend on it
        print(f'sincronizacion del rol fallida: {error}')
    now = time.time()
    if (count == 0 and state.get('last_count', 0) > 0
            and now - state.get('last_ping', 0) >= MIN_GAP_SECONDS):
        post_ping()
        state['last_ping'] = now
        print('aviso enviado: la cola de peticiones se ha vaciado')
    state['last_count'] = count
    save_state(state)


if __name__ == '__main__':
    main()
