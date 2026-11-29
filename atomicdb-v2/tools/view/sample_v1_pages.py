#!/usr/bin/env python3
"""Sample v1 explorer pages and the rows they were drawn from (read-only).

Runs on production.  For N positions picked by random walks from the start
position it fetches the explorer page from the local app (<= 1 request a
second) and, right after, reads by key/index only:
  * the position, its edges and children (rows, deepest searched budget,
    work in flight, open claims, pn/dn of the active campaign);
  * the reverse breadth-first walk to the start position (v1's canonical
    line: up to 64 parents of each frontier position, a superset of the 16
    v1 reads per child);
  * the backed_move chain of every child (24 plies), for the loop marking.
Every statement has statement_timeout and runs read-only.  Output: JSON lines,
read by `cargo run --release -p av2-view --example v1_pages -- FILE`.

Usage (on production, outside 04:30-07:15 UTC):
    nice python3 sample_v1_pages.py N OUT.jsonl [deep]
`deep` walks through searched children and samples from depth 6 on.
"""
import hashlib, html.parser, json, random, subprocess, sys, time, urllib.request

ROOT = hashlib.sha256(b'rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1').hexdigest()
UA = 'atomicdb-v2-view/1 (read-only, <=1 req/s)'
N = int(sys.argv[1]) if len(sys.argv) > 1 else 40
OUT = sys.argv[2] if len(sys.argv) > 2 else '/tmp/view_sample.jsonl'
DEEP = len(sys.argv) > 3 and sys.argv[3] == 'deep'
random.seed(1129 if DEEP else 1128)


def q(sql):
    """JSON rows of one read-only statement (psql, by key/index only)."""
    full = ("SET statement_timeout='20s'; SET default_transaction_read_only=on; "
            "SELECT coalesce(json_agg(t), '[]'::json) FROM (" + sql + ") t;")
    out = subprocess.run(['sudo', '-u', 'postgres', 'psql', '-d', 'atomicdb', '-X', '-A', '-t', '-q', '-c', full],
                         capture_output=True, text=True, check=True).stdout
    return json.loads(out.strip())


def lit(keys):
    return "ARRAY[" + ",".join("'%s'" % k for k in keys if all(c in '0123456789abcdef' for c in k)) + "]::text[]"


def edges_of(keys):
    if not keys:
        return []
    return q("SELECT e.id, e.parent_id, e.move_uci, e.child_id, c.status, c.nodes_invested FROM atomicdb_edge e "
             "JOIN atomicdb_position c ON c.key = e.child_id WHERE e.parent_id = ANY(%s)" % lit(keys))


def sample():
    picked = []
    for walk in range(40 if DEEP else 12):
        node = ROOT
        for depth in range(1, 40):
            kids = [e for e in edges_of([node]) if e['status'] == 'UNKNOWN']
            if DEEP and any((e['nodes_invested'] or 0) > 0 for e in kids):
                kids = [e for e in kids if (e['nodes_invested'] or 0) > 0]
            if not kids:
                break
            node = random.choice(kids)['child_id']
            if (DEEP and depth >= 6 and depth % 3 == 0) or (not DEEP and depth in (1, 2, 3, 5, 8, 12, 16, 20, 25, 30, 36)):
                picked.append(node)
    random.shuffle(picked)
    if DEEP:
        return list(dict.fromkeys(picked))[:N]
    return [ROOT] + list(dict.fromkeys(picked))[:N - 1]


class Page(html.parser.HTMLParser):
    """The move table's rows, the board's arrow and the header summary."""

    def __init__(self):
        super().__init__()
        self.rows, self.best, self.summary = [], None, None
        self.tr = None
        self.td = -1
        self.stack = []
        self.text_into = None

    def handle_starttag(self, tag, a):
        a = dict(a)
        cls = a.get('class', '') or ''
        if 'data-best-move' in a and 'atomic-board' in cls:
            self.best = a['data-best-move']
        if tag == 'tr':
            self.tr = {'cells': [], 'marks': [], 'linked': False, 'uci': None}
            self.td = -1
        if self.tr is None:
            if tag == 'span' and 'moves-summary' in cls:
                self.text_into = ['summary', '']
            return
        if tag == 'td':
            self.td += 1
            self.tr['cells'].append('')
        if tag == 'a' and self.td == 1:
            self.tr['linked'] = True
        if tag == 'strong' and 'data-uci' in a and self.tr['uci'] is None:
            self.tr['uci'] = a['data-uci']
        if tag == 'span' and cls.startswith('chip '):
            self.tr['chip'] = cls.split()[1]
        if tag == 'span' and 'ev' in cls.split():
            self.tr['cp'] = a.get('data-cp')
        if tag == 'em' and 'eval-claim' in cls:
            self.tr['claim'] = a.get('title')
        if 'backed-mark' in cls:
            self.tr['marks'].append([cls, a.get('title', ''), ''])
            self.stack.append(tag)
            self.text_into = ['mark', '']

    def handle_endtag(self, tag):
        if self.text_into and self.text_into[0] == 'summary' and tag == 'span':
            self.summary = self.text_into[1].strip()
            self.text_into = None
        if self.tr is not None and self.text_into and self.text_into[0] == 'mark' and self.stack and tag == self.stack[-1]:
            self.stack.pop()
            if not self.stack:
                self.tr['marks'][-1][2] = self.text_into[1].strip()
                self.text_into = None
        if tag == 'tr' and self.tr is not None:
            if self.tr['uci']:
                self.rows.append(self.tr)
            self.tr = None

    def handle_data(self, d):
        if self.text_into:
            self.text_into[1] += d
        if self.tr is not None and self.td >= 0:
            self.tr['cells'][self.td] += d


def fetch(key):
    req = urllib.request.Request('http://127.0.0.1:8000/atomicdb/explore/%s/' % key,
                                 headers={'Host': 'belzedar.duckdns.org', 'X-Forwarded-Proto': 'https', 'User-Agent': UA})
    with urllib.request.urlopen(req, timeout=30) as r:
        return r.status, r.read().decode('utf-8', 'replace')


def lineage(key):
    """Every node and edge v1's reverse walk can read: all parents of each
    frontier node, 16 per child, until the start position (96 plies)."""
    frontier, seen, edges = [key], {key}, []
    for _ in range(96):
        if not frontier or ROOT in seen:
            break
        rows = q("SELECT e.id, e.parent_id, e.move_uci, e.child_id FROM atomicdb_edge e WHERE e.child_id = ANY(%s)" % lit(frontier))
        nxt = []
        by_child = {}
        for e in rows:
            by_child.setdefault(e['child_id'], []).append(e)
        for c, es in by_child.items():
            es.sort(key=lambda e: (e['parent_id'] != ROOT, e['parent_id'], e['move_uci']))
            for e in es[:64]:
                edges.append(e)
                if e['parent_id'] not in seen and len(seen) < 4096:
                    seen.add(e['parent_id'])
                    nxt.append(e['parent_id'])
        frontier = nxt
    return seen, edges


def main():
    out = open(OUT, 'w')
    targets = sample()
    out.write(json.dumps({'kind': 'meta', 'targets': len(targets), 'at': time.time()}) + '\n')
    for i, key in enumerate(targets):
        t0 = time.time()
        status, body = fetch(key)
        p = Page()
        p.feed(body)
        out.write(json.dumps({'kind': 'page', 'key': key, 'status': status, 'best': p.best, 'summary': p.summary,
                              'rows': p.rows, 'fetched': t0}) + '\n')
        kids = edges_of([key])
        seen, ledges = lineage(key)
        chain_nodes, chain_edges = set(), []
        frontier = [e['child_id'] for e in kids]
        for _ in range(24):
            if not frontier:
                break
            rows = q("SELECT key, backed_move FROM atomicdb_position WHERE key = ANY(%s) AND backed_move IS NOT NULL "
                     "AND backed_move <> ''" % lit(frontier))
            pairs = [(r['key'], r['backed_move']) for r in rows if r['backed_move'].isalnum()]
            if not pairs:
                break
            values = ",".join("('%s','%s')" % p for p in pairs)
            eds = q("SELECT e.id, e.parent_id, e.move_uci, e.child_id FROM atomicdb_edge e JOIN (VALUES %s) v(p, m) "
                    "ON e.parent_id = v.p AND e.move_uci = v.m" % values)
            frontier = []
            for ed in eds:
                chain_edges.append(ed)
                if ed['child_id'] not in chain_nodes:
                    chain_nodes.add(ed['child_id'])
                    frontier.append(ed['child_id'])
        child_keys = [e['child_id'] for e in kids]
        all_keys = set(seen) | set(child_keys) | chain_nodes | {key}
        keys = sorted(all_keys)
        for j in range(0, len(keys), 500):
            for r in q("SELECT row_to_json(p) AS row FROM atomicdb_position p WHERE p.key = ANY(%s)" % lit(keys[j:j + 500])):
                out.write(json.dumps({'kind': 'position', 'target': key, 'row': r['row']}) + '\n')
        for e in kids + ledges + chain_edges:
            out.write(json.dumps({'kind': 'edge', 'target': key, 'row': {k: e[k] for k in ('id', 'parent_id', 'move_uci', 'child_id')}}) + '\n')
        if child_keys:
            for r in q("SELECT position_id AS key, max(budget_nodes) AS b FROM atomicdb_analysistask WHERE position_id = ANY(%s) "
                       "AND state='COMPLETED' AND nodes_searched > 0 GROUP BY position_id" % lit(child_keys)):
                out.write(json.dumps({'kind': 'searched', 'target': key, 'key': r['key'], 'budget_nodes': r['b']}) + '\n')
            for r in q("SELECT t.position_id AS key, t.state, j.state AS job FROM atomicdb_analysistask t "
                       "LEFT JOIN atomicdb_ingestjob j ON j.task_id = t.id WHERE t.position_id = ANY(%s) "
                       "AND (t.state IN ('PENDING','LEASED') OR (t.state='COMPLETED' AND j.state IN ('PENDING','PROCESSING')))" % lit(child_keys)):
                out.write(json.dumps({'kind': 'pending', 'target': key, **r}) + '\n')
            for r in q("SELECT position_key AS key, kind FROM atomicdb_pendingclaim WHERE position_key = ANY(%s) AND resolved IS NULL" % lit(child_keys)):
                out.write(json.dumps({'kind': 'claim', 'target': key, **r}) + '\n')
            for r in q("SELECT n.position_id AS key, n.pn, n.dn FROM atomicdb_proofnode n WHERE n.campaign_id = "
                       "(SELECT id FROM atomicdb_proofcampaign WHERE active ORDER BY id LIMIT 1) AND n.position_id = ANY(%s)" % lit(child_keys)):
                out.write(json.dumps({'kind': 'proof', 'target': key, **r}) + '\n')
        out.flush()
        print('%d/%d %s rows=%d lineage=%d chain=%d %.1fs' % (i + 1, len(targets), key[:12], len(p.rows), len(seen), len(chain_nodes), time.time() - t0), flush=True)
        time.sleep(max(0.0, 1.0 - (time.time() - t0)))
    out.close()


if __name__ == '__main__':
    main()
