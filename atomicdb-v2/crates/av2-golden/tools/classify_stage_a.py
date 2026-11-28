"""Classify why a golden landing case (`stage_a`) differs between v1 and v2.

    zstd -dc golden/stage_a/*.zst > cases.jsonl
    av2-golden --mode v2 --kind stage_a --cases report.jsonl golden/stage_a
    python classify_stage_a.py cases.jsonl report.jsonl

For every case that is not clean, each difference is put in the first class
whose evidence the case itself carries:

- v1 raised: the case has an `error` (its transaction rolled back);
- post-image concurrent write: a column no UPDATE/INSERT of the case wrote
  (the post image is read at commit and sees other transactions' commits);
- post-image overwrote the case's own write: v2 wrote exactly what v1's
  statement wrote, and a later transaction changed it again;
- the concurrent closer of a lost CAS: a closure v1 tried with
  `WHERE status = 'UNKNOWN'` and lost (`n = 0`);
- claim lost a race: the conditional seed UPDATE touched no row (CLM-1);
- concurrent read of the row: the case read the row twice with different
  values (another transaction committed in between).

What is left is printed as OPEN.  Downstream effects of a race (a chain v2
materialises because its closure did not lose) need the two diagnostics of
av2-golden: AV2_GOLDEN_RACES=1 and AV2_GOLDEN_IMAGE=last (docs/landing.md).
"""

import collections
import json
import re
import sys

HEX = re.compile(r'[0-9a-f]{64}')
COLS = ('status', 'closure', 'proof', 'mate_in', 'clock_slack', 'eval_cp',
        'nodes_invested', 'expanded', 'won_line', 'best_move', 'backed_eval',
        'visits')


def keys_in(params):
    return [x for x in params or [] if isinstance(x, str) and HEX.fullmatch(x)]


def written_cols(case):
    out = collections.defaultdict(set)
    for q in case['queries']:
        sql = q['sql']
        if sql.startswith('UPDATE "atomicdb_position"'):
            cols = re.findall(r'"(\w+)" = ', sql.split(' WHERE ')[0])
            for k in keys_in(q.get('params')):
                out[k].update(cols)
        if sql.startswith('INSERT INTO "atomicdb_position"'):
            for k in keys_in(q.get('params')):
                out[k].add('*')
    return out


def stmt_values(case):
    out = {}
    for q in case['queries']:
        sql, p = q['sql'], q.get('params') or []
        if sql.startswith('UPDATE "atomicdb_position"') and (q.get('n') or 0) > 0:
            cols = re.findall(r'"(\w+)" = ', sql.split(' WHERE ')[0])
            for k in keys_in(p[len(cols):]):
                for col, v in zip(cols, p[:len(cols)]):
                    out[(k, col)] = v
    return out


def changed_reads(case):
    seen, changed = {}, set()
    for q in case['queries']:
        cols = q.get('cols') or []
        for r in q.get('rows') or []:
            d = dict(zip(cols, r))
            k = d.get('key')
            if not isinstance(k, str):
                continue
            for col in COLS:
                if col in d:
                    if (k, col) in seen and seen[(k, col)] != d[col]:
                        changed.add(k)
                    seen.setdefault((k, col), d[col])
    return changed


def lost(case, prefix, cas):
    out = set()
    for q in case['queries']:
        sql = q['sql']
        if not sql.startswith(prefix) or q.get('n') != 0:
            continue
        if cas and not sql.endswith('"atomicdb_position"."status" = %s)'):
            continue
        out.update(keys_in(q.get('params')))
    return out


def main(cases_path, report_path):
    cases = {}
    for line in open(cases_path, encoding='utf-8'):
        c = json.loads(line)
        cases[c['id']] = c
    totals = collections.Counter()
    for line in open(report_path, encoding='utf-8'):
        r = json.loads(line)
        if r['status'] == 'clean' or r['id'] not in cases:
            continue
        c = cases[r['id']]
        if c.get('error'):
            print('EXPLAINED', r['id'], 'v1 raised:', str(c['error'])[:60])
            totals['EXPLAINED'] += 1
            continue
        w, sv, ch = written_cols(c), stmt_values(c), changed_reads(c)
        lost_cas = lost(c, 'UPDATE "atomicdb_position" SET "status" = %s', True)
        lost_seed = lost(c, 'UPDATE "atomicdb_position" SET "eval_cp" = %s, "updated" = %s WHERE', False)
        classes, rest = collections.Counter(), []
        for d in r['diffs']:
            if d['class'] == 'existing_edge':
                continue
            full = [k for k in set(w) | ch | lost_cas if k.startswith(d['key'][:40])]
            k = full[0] if full else None
            col = d.get('column')
            if d['class'] in ('missing_write', 'value_diff') and (
                    k is None or k not in w or (col not in w[k] and '*' not in w[k])):
                classes['post-image concurrent write'] += 1
            elif k and d['class'] == 'value_diff' and json.dumps(sv.get((k, col))) == json.dumps(d['v2']):
                classes["post-image overwrote the case's own write"] += 1
            elif k in lost_cas:
                classes['the concurrent closer of a lost CAS'] += 1
            elif k in lost_seed and col == 'eval_cp':
                classes['claim lost a race (CLM-1)'] += 1
            elif k in ch:
                classes['concurrent read of the row'] += 1
            else:
                rest.append(d)
        verdict = 'OPEN' if rest else 'EXPLAINED'
        totals[verdict] += 1
        print(verdict, r['id'], dict(classes), 'lost CAS', len(lost_cas), 'lost seeds', len(lost_seed), 'changed reads', len(ch))
        for d in rest[:8]:
            print('   ', d['class'], d['key'][:16], d.get('column'), json.dumps(d['v1'])[:80], '|', json.dumps(d['v2'])[:80])
    print(dict(totals))


if __name__ == '__main__':
    main(sys.argv[1], sys.argv[2])
