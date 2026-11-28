"""Build account_queues.json (one account's queue page and the anonymous
one) from saved copies of production's queue/<user>/ and queue/anonymous/.

    python build_queue_pages_fixture.py <saved queue_user.html> <user> <saved queue_anonymous.html>
"""

import html
import json
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))


def text(s):
    return html.unescape(re.sub(r'<[^>]+>', '', s)).replace('\xa0', ' ').strip()


def items(block):
    out = []
    for li in re.finditer(r'<li>(.*?)</li>', block, re.S):
        s = li.group(1)
        a = re.search(r'href="/atomicdb/explore/([0-9a-f]{64})/(?:\?play=([^"]*))?" title="([^"]*)">(.*?)</a>', s)
        if not a:
            continue
        place = re.search(r'<span class="t"[^>]*>#(\d+)</span>', s)
        when = text((re.search(r'<span class="contrib-when">(.*?)</span>\s*$', s, re.S) or re.match('()', '')).group(1))
        out.append({'key': a.group(1), 'play': html.unescape(a.group(2) or ''), 'full': html.unescape(a.group(3)),
                    'san': text(a.group(4)), 'place': int(place.group(1)) if place else None, 'detail': when})
    return out


def section(page, title):
    m = re.search(r'<h3 class="contrib-sub">' + title + r'.*?</h3>(.*?)(?=<h3 class="contrib-sub">|</section>)', page, re.S)
    return m.group(1) if m else ''


def parse(page):
    counts = {}
    for m in re.finditer(r'<strong>([^<]+)</strong> (waiting|running|served in the last hour)', page):
        counts[m.group(2)] = m.group(1)
    served_total = re.search(r'title="([^"]+) served in total"', page)
    return {
        'waiting': counts.get('waiting'), 'running': counts.get('running'),
        'served_hour': counts.get('served in the last hour'),
        'served_total': served_total.group(1) if served_total else None,
        'leased': items(section(page, 'Running now')),
        'pending': items(section(page, 'Waiting')),
        'done': items(section(page, 'Served')),
    }


def main():
    user = parse(open(sys.argv[1], encoding='utf-8').read())
    user['user'] = sys.argv[2]
    anon = parse(open(sys.argv[3], encoding='utf-8').read())
    anon['user'] = ''
    json.dump({'queues': [user, anon]}, open(os.path.join(HERE, 'account_queues.json'), 'w', encoding='utf-8'),
              ensure_ascii=False, indent=1)
    print({k: len(user[k]) for k in ('leased', 'pending', 'done')}, {k: len(anon[k]) for k in ('leased', 'pending', 'done')})


if __name__ == '__main__':
    main()
