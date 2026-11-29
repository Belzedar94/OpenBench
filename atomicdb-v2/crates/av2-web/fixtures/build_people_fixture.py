"""Build people.json (the workers page, one contributor page and the node
clubs) from saved copies of production's pages.

    python build_people_fixture.py <dir> <now ISO> <year>

<dir> holds workers.html, user_torom.html, user_torom_workers.html and
club_<slug>.html for the six clubs, saved anonymously.  Numbers the pages
print rounded (`1.2M nodes/s`, `4.70T`) are read back as the value they
print, so the fixture renders the same text.
"""

import calendar
import html
import json
import os
import re
import sys
import time
from datetime import datetime

HERE = os.path.dirname(os.path.abspath(__file__))


def text(s):
    return html.unescape(re.sub(r'<[^>]+>', '', s)).strip()


def unhuman(s):
    s = s.strip().replace(',', '')
    for suffix, mul in (('T', 1e12), ('B', 1e9), ('M', 1e6)):
        if s.endswith(suffix):
            return int(round(float(s[:-1]) * mul))
    return int(s)


def iso_secs(s):
    return calendar.timegm(time.strptime(s.replace('+00:00', ''), '%Y-%m-%dT%H:%M'))


def main_of(page):
    return page[page.index('<main'):page.index('</main>')]


def explore_link(s):
    a = re.search(r'href="/atomicdb/explore/([0-9a-f]{64})/(?:\?play=([^"]*))?" title="([^"]*)">(.*?)</a>', s, re.S)
    if not a:
        return None
    return {'key': a.group(1), 'play': html.unescape(a.group(2) or '').replace('%2C', ','),
            'full': html.unescape(a.group(3)), 'san': text(a.group(4))}


def spec(s):
    """`1 thread · 512 MB hash · Linux · build 2026112501`."""
    out = {'threads': 0, 'hash_mb': 0, 'os': '', 'build': None}
    for part in [p.strip() for p in text(s).split('·')]:
        m = re.match(r'(\d+) threads?$', part)
        if m:
            out['threads'] = int(m.group(1))
        elif re.match(r'\d+ MB hash$', part):
            out['hash_mb'] = int(part.split()[0])
        elif part.startswith('build '):
            out['build'] = int(part[6:])
        elif part and part != 'threads not reported':
            out['os'] = part
    return out


def workers(page):
    page = main_of(page)
    rows, quiet = [], []
    for g in re.finditer(r'<details class="fleet-owner">(.*?)(?=<details class="fleet-owner">|</div></main|$)', page + '</div></main', re.S):
        block = g.group(1)
        owner = text(re.search(r'<span class="fleet-owner-name"><a [^>]*>(.*?)</a>', block).group(1))
        for tr in re.finditer(r'<tr( class="fleet-quiet-row")?>(.*?)</tr>', block, re.S):
            cells = re.findall(r'<td>(.*?)</td>', tr.group(2), re.S)
            if not cells:
                continue
            machine = text(re.search(r'<strong>(.*?)</strong>', cells[0]).group(1))
            if tr.group(1):
                seen = re.search(r'last one ([0-9T:+-]+)"', cells[2]).group(1)
                quiet.append({'owner': owner, 'machine': machine, 'seen': iso_secs(seen)})
                continue
            w = {'machine': machine, 'owner': owner, **spec(re.search(r'<div class="dim contrib-spec">(.*?)</div>', cells[0], re.S).group(1))}
            m = re.match(r'([\d.,]+[TBM]?) nodes/s<div class="dim contrib-spec">([\d.,]+[TBM]?) search', cells[1])
            w['nps'], w['searches'] = (unhuman(m.group(1)), unhuman(m.group(2))) if m else (0, 0)
            link = explore_link(cells[2])
            if link:
                sp = text(re.search(r'<div class="dim contrib-spec">(.*?)</div>', cells[2], re.S).group(1)).split(' · ')
                task = {**link, 'budget': unhuman(sp[0].split()[0]), 'source': sp[1].upper(),
                        'since': sp[2][len('started '):] if len(sp) > 2 else ''}
                req = cells[3]
                a = re.search(r'<a href="/atomicdb/user/[^"]*">(.*?)</a>', req)
                if a:
                    more = re.search(r'and (\d+) more', req)
                    task.update(requester='account', requested_by=text(a.group(1)), more=int(more.group(1)) if more else 0)
                elif 'Anonymous' in req:
                    task.update(requester='anonymous')
                else:
                    reason = 'sweep' if 're-search' in req else 'repair' if 'repair' in req else ''
                    task.update(requester='server', reason=reason)
                w['task'] = task
            rows.append(w)
    return rows, quiet


def worker_table(block):
    out = []
    for tr in re.finditer(r'<tr>(<td>.*?)</tr>', block, re.S):
        cells = re.findall(r'<td>(.*?)</td>', tr.group(1), re.S)
        w = {'machine': text(re.search(r'<strong>(.*?)</strong>', cells[0]).group(1)),
             **spec(re.search(r'<div class="dim contrib-spec">(.*?)</div>', cells[0], re.S).group(1))}
        link = explore_link(cells[0])
        if link:
            budget = re.search(r'· ([\d.,]+[TBM]?) nodes</span>', cells[0])
            w['searching'] = {**link, 'budget': unhuman(budget.group(1))}
        w['online'] = 'chip won' in cells[1]
        w['seen'] = text(re.search(r'seen (.*?)</div>', cells[1]).group(1))
        for col, idx in (('24h', 2), ('all', 3)):
            n = re.match(r'([\d.,]+[TBM]?) nodes<div class="dim contrib-spec">([\d,]+) analys', cells[idx])
            w['nodes_' + col], w['tasks_' + col] = unhuman(n.group(1)), unhuman(n.group(2))
        m = re.match(r'([\d.,]+[TBM]?) n/s.*?([\d.,]+[TBM]?) search', cells[4], re.S)
        w['nps'], w['searches'] = (unhuman(m.group(1)), unhuman(m.group(2))) if m else (0, 0)
        out.append(w)
    return out


def feed(block, kind):
    out = []
    for li in re.finditer(r'<li>(.*?)</li>', block, re.S):
        s = li.group(1)
        link = explore_link(s)
        if not link:
            continue
        when = text(re.search(r'<span class="contrib-when">(.*?)</span>\s*(?:<form|$)', s, re.S).group(1))
        row = {**link, 'budget': 0}
        parts = when.split(' · ')
        if kind == 'leased':
            m = re.match(r'([\d.,]+[TBM]?) nodes on (.*)', parts[0])
            row.update(budget=unhuman(m.group(1)), machine=m.group(2))
            for p in parts[1:]:
                if p.startswith('started '):
                    row['since'] = p[8:]
                elif p == 'no recent heartbeat':
                    row['quiet'] = True
        elif kind == 'pending':
            place = re.search(r'<span class="t"[^>]*>#(\d+)</span>', s)
            row['place'] = int(place.group(1)) if place else None
            row['budget'] = unhuman(parts[0].split()[0])
            task = re.search(r'/atomicdb/queue/cancel/(\d+)/', s)
            row['task_id'] = int(task.group(1)) if task else 0
            for p in parts[1:]:
                if p.startswith('asked '):
                    row['when'] = p[6:]
                elif p.endswith('asked for this'):
                    row['backers'] = int(p.split()[0])
                elif p == 'background':
                    row['background'] = True
                else:
                    row['opening'] = p
        else:
            row['nodes'] = unhuman(parts[0].split()[0])
            row['when'] = parts[1] if len(parts) > 1 else ''
        out.append(row)
    return out


def section(page, title):
    m = re.search(r'<h3 class="contrib-sub">' + title + r'.*?</h3>(.*?)(?=<h3 class="contrib-sub">|</section>)', page, re.S)
    return m.group(1) if m else ''


def contributor(page, year):
    page = main_of(page)
    c = {'user': text(re.search(r'<h2 class="contrib-name"[^>]*>(.*?)</h2>', page).group(1))}
    num = lambda pat: unhuman(re.search(pat, page).group(1)) if re.search(pat, page) else 0
    c['nodes_all'] = num(r'all time"><strong>([^<]+)</strong> nodes')
    c['tasks_all'] = num(r'<strong>([^<]+)</strong> analyses')
    c['nodes_24h'] = num(r'last 24 hours"><strong>([^<]+)</strong> nodes')
    c['fleet_nodes_24h'] = num(r'Share of the ([^ ]+) nodes')
    share = re.search(r'<strong>([\d.]+)%</strong> of the fleet', page)
    c['fleet_share'] = float(share.group(1)) if share else 0.0
    c['requests_total'] = num(r'<strong>([^<]+)</strong> made')
    for key, word in (('rank_all', 'all time'), ('rank_24h', 'today')):
        m = re.search(r'<strong>#(\d+)</strong> of (\d+) ' + word, page)
        c[key] = {'rank': int(m.group(1)), 'of': int(m.group(2))} if m else None
    first = re.search(r'title="First contribution"><strong>([^<]+)</strong>', page)
    c['first_at'] = calendar.timegm(time.strptime(first.group(1), '%b %d, %Y')) if first else None
    c['spark'] = [[calendar.timegm(time.strptime(f'{d} {year}', '%b %d %Y')), unhuman(n)]
                  for d, n in re.findall(r'<title>([A-Z][a-z]{2} \d\d): ([\d.,]+[TBM]?) nodes</title>', page)]
    c['leased'] = feed(section(page, 'Running now'), 'leased')
    c['pending'] = feed(section(page, 'Waiting'), 'pending')
    c['done'] = feed(section(page, 'Served'), 'done')
    running = re.search(r'Running now · ([\d.,]+[TBM]?)', page)
    c['running_total'] = unhuman(running.group(1)) if running else len(c['leased'])
    more = re.search(r'and (\d+) more waiting', page)
    c['pending_more'] = int(more.group(1)) if more else 0
    more = re.search(r'and (\d+) more served', page)
    c['done_more'] = int(more.group(1)) if more else 0
    table = re.search(r'<div class="contrib-scroll" id="contrib-workers">(.*?)</table>', page, re.S)
    c['workers'] = worker_table(table.group(1)) if table else []
    total = re.search(r'Show all (\d+) workers', page)
    c['workers_total'] = int(total.group(1)) if total else len(c['workers'])
    c['workers_more'] = c['workers_total'] - len(c['workers'])
    c['suggestions'] = []
    names = re.search(r'<table class="contrib-names">(.*?)</table>', page, re.S)
    for tr in re.finditer(r'<tr><td>(.*?)</tr>', names.group(1) if names else '', re.S):
        cells = re.findall(r'(?:^|<td>)(.*?)</td>', tr.group(1), re.S)
        prev = re.search(r"<span class=\"dim\">'(.*?)' →</span>", cells[0])
        link = explore_link(cells[1])
        c['suggestions'].append({'name': text(re.search(r'<strong>(.*?)</strong>', cells[0]).group(1)),
                                 'previous': html.unescape(prev.group(1)) if prev else '', 'edit': bool(prev),
                                 'when': text(re.search(r'<div class="dim contrib-spec">(.*?)</div>', cells[0]).group(1)),
                                 'status': text(cells[2]), 'key': link['key'], 'san': link['san'], 'full': link['full']})
    more = re.search(r'and (\d+) more\.</p>', page)
    c['suggestions_more'] = int(more.group(1)) if more else 0
    return c


def club(page, slug):
    page = main_of(page)
    label = text(re.search(r'<h2 id="clubs"[^>]*>(.*?) <a', page).group(1))
    members = []
    for tr in re.finditer(r'<tr><td class="lb-place">(.*?)</tr>', page, re.S):
        cells = re.findall(r'<td[^>]*>(.*?)</td>', '<td>' + tr.group(1), re.S)
        members.append([unhuman(text(cells[2])), unhuman(text(cells[3])), text(cells[1])])
    return {'slug': slug, 'label': label, 'members': members}


def main():
    d, now, year = sys.argv[1], sys.argv[2], sys.argv[3]
    read = lambda name: open(os.path.join(d, name), encoding='utf-8').read()
    ws, quiet = workers(read('workers.html'))
    user = contributor(read('user_torom.html'), year)
    every = worker_table(read('user_torom_workers.html'))
    clubs = [club(read(f'club_{slug}.html'), slug) for slug in ('100t', '10t', '1t', '100b', '10b', '1b')]
    out = {'now': calendar.timegm(datetime.fromisoformat(now.replace('Z', '+00:00')).utctimetuple()),
           'workers': ws, 'quiet': quiet, 'contributors': [user], 'every_worker': {user['user']: every}, 'clubs': clubs}
    json.dump(out, open(os.path.join(HERE, 'people.json'), 'w', encoding='utf-8'), ensure_ascii=False, indent=1)
    print(len(ws), 'workers', len(quiet), 'quiet;', user['user'], len(user['workers']), 'of', user['workers_total'],
          'workers,', len(every), 'in the fragment;', [len(c['members']) for c in clubs], 'club members')


if __name__ == '__main__':
    main()
