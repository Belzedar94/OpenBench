#!/usr/bin/env python3
"""Opening names under review -> Discord polls in #opening-names: v2 source.

Port of v1's ``manage.py post_opening_name_flags`` (atomicdb/
name_flags_discord.py), 30-Nov-2026.  v2's writer opens the flags itself
when a vote puts a name under review (``moderation.rs``, the cast), and the
projection carries them (``name_flag``).  This job only reads v2: it posts
each open flag that has no Discord message yet as a native poll (same
message, options and thread as v1), at most 5 per run, and keeps what it
posted in its own state file (``FLAGS_STATE``), because v2's store is
read-only to the feeds.  Consequences while that holds:

* the poll id is not written back to the flag, so the site's "poll" link
  shows only for flags v1 posted;
* v1's STALE sweep (closing a flag whose position no longer shows its name)
  is not done here: such a flag is skipped, not closed.

A failed post is retried on the next runs, 5 attempts at most.  The bot token
(/etc/openbench/discord-bot.token) is never printed.  ``--dry-run`` prints
the posts and touches neither Discord nor the token.
"""
import json
import os
import pathlib
import sys
import time
import urllib.error
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import av2meta as m  # noqa: E402

API = 'https://discord.com/api/v10'
USER_AGENT = 'DiscordBot (https://belzedar.duckdns.org, 1.0)'
GUILD = os.environ.get('ATOMICDB_DISCORD_GUILD', '1532350146367586304')
CHANNEL = os.environ.get('ATOMICDB_OPENING_NAMES_CHANNEL', '1570156441153835039')
TOKEN_FILE = os.environ.get('ATOMICDB_DISCORD_TOKEN_FILE',
                            '/etc/openbench/discord-bot.token')
STATE = pathlib.Path(os.environ.get(
    'FLAGS_STATE', '/var/lib/atomicdb-v2-feeds/name_flags.json'))
POLL_HOURS = 72
MAX_ATTEMPTS = 5
PER_RUN = 5
QUESTION_MAX, ANSWER_MAX, CONTENT_MAX, THREAD_MAX = 300, 55, 2000, 100


def _clip(text, limit):
    return text if len(text) <= limit else text[:limit - 1] + '…'


def load_state():
    try:
        return json.loads(STATE.read_text(encoding='utf-8'))
    except (OSError, ValueError):
        return {'flags': {}}


def save_state(state):
    STATE.parent.mkdir(parents=True, exist_ok=True)
    tmp = STATE.with_suffix('.tmp')
    tmp.write_text(json.dumps(state, indent=1), encoding='utf-8')
    tmp.replace(STATE)


def answers_for(flag_name, catalogue, community):
    options = ['Keep']
    if community and catalogue and catalogue != flag_name:
        options.append(_clip(f'Restore catalogue name: {catalogue}', ANSWER_MAX))
    if community:
        options.append('Remove')
    options.append('No name for this position')
    options.append('Rename (propose in the thread)')
    return options


def payload(conn, names, routes, flag_key, flag_name):
    declared, sans = routes
    _name, entry = names.current_name(flag_key)
    community = entry is not None
    catalogue = names.catalog_name(flag_key) or ''
    up, down = m.tally(conn, flag_key, flag_name)
    line = sans.get(flag_key) or names.catalogue_line_san(flag_key)
    if community:
        origin = f'Community name, named by {m.credit(entry)}.'
        if catalogue and catalogue != flag_name:
            origin += f' Catalogue name: {catalogue}.'
    else:
        origin = 'Catalogue name.'
    url = m.SITE + m.name_url(names, declared, flag_key)
    content = '\n'.join([
        f'**{flag_name}** is under review: '
        f'\U0001F44D {up} / \U0001F44E {down} on the Openings page.',
        f'Line: {line or "(not in the tree yet)"}',
        origin,
        url,
        'The poll is advisory: a moderator applies the outcome. '
        'Propose a better name in the thread.',
    ])
    return {
        'content': _clip(content, CONTENT_MAX),
        'allowed_mentions': {'parse': []},
        'poll': {
            'question': {'text': _clip(f'What should we do with "{flag_name}"?',
                                       QUESTION_MAX)},
            'answers': [{'poll_media': {'text': text}}
                        for text in answers_for(flag_name, catalogue, community)],
            'duration': POLL_HOURS,
            'allow_multiselect': False,
        },
    }


def _request(token, method, path, body):
    data = None if body is None else json.dumps(body).encode('utf-8')
    req = urllib.request.Request(API + path, data=data, method=method, headers={
        'Authorization': 'Bot ' + token, 'User-Agent': USER_AGENT,
        'Content-Type': 'application/json'})
    with urllib.request.urlopen(req, timeout=20) as resp:
        raw = resp.read()
    return json.loads(raw) if raw else {}


def _error_text(exc):
    """The status and Discord's message, never a header (the token is one)."""
    if isinstance(exc, urllib.error.HTTPError):
        try:
            detail = json.loads(exc.read() or b'{}').get('message', '')
        except Exception:
            detail = ''
        return f'HTTP {exc.code} {detail}'.strip()[:200]
    return type(exc).__name__[:200]


def due(conn, state):
    """Open flags with no poll yet (neither v1's nor ours), oldest first."""
    out = []
    for fid, key, name, attempts in conn.execute(
            "SELECT id, key, name, post_attempts FROM name_flag "
            "WHERE resolved_at IS NULL AND discord_message_id = '' "
            "ORDER BY flagged_at, id"):
        mine = state['flags'].get(str(fid), {})
        if mine.get('message_id'):
            continue
        if (attempts or 0) + mine.get('attempts', 0) >= MAX_ATTEMPTS:
            continue
        out.append((fid, key, name))
    return out


def main():
    dry_run = '--dry-run' in sys.argv
    conn = m.connect()
    names = m.Names(conn)
    routes = m.routes(conn)
    state = load_state()
    posted = failed = stale = 0
    rows = due(conn, state)
    token = None
    for fid, key, name in rows:
        if posted + failed >= PER_RUN:
            break
        if names.current_name(key)[0] != name:
            stale += 1     # v1 would close it STALE; read-only here: skip
            continue
        body = payload(conn, names, routes, key, name)
        if dry_run:
            print(json.dumps(body, ensure_ascii=False, indent=1))
            continue
        if token is None:
            with open(TOKEN_FILE, encoding='utf-8') as fh:
                token = fh.read().strip()
        mine = state['flags'].setdefault(str(fid), {'key': key, 'name': name,
                                                    'attempts': 0})
        mine['attempts'] = mine.get('attempts', 0) + 1
        try:
            message = _request(token, 'POST', f'/channels/{CHANNEL}/messages', body)
        except Exception as exc:
            mine['error'] = _error_text(exc)
            failed += 1
            save_state(state)
            print(f'could not post the review of {key}: {mine["error"]}')
            continue
        mine['message_id'] = str(message.get('id', ''))[:32]
        mine['posted_at'] = int(time.time() * 1000)
        mine['error'] = ''
        save_state(state)
        posted += 1
        try:
            thread = _request(token, 'POST', f'/channels/{CHANNEL}/messages/'
                              f'{mine["message_id"]}/threads',
                              {'name': _clip(f'Rename: {name}', THREAD_MAX),
                               'auto_archive_duration': 4320})
            mine['thread_id'] = str(thread.get('id', ''))[:32]
            save_state(state)
        except Exception as exc:
            print(f'no thread for the review of {key}: {_error_text(exc)}')
    print(f'flags due={len(rows)} stale={stale} posted={posted} failed={failed}'
          + (' (dry run)' if dry_run else ''))
    if failed:
        raise SystemExit(1)


if __name__ == '__main__':
    main()
