"""Cut the map-render golden fixture out of the production artifact.

Run from the repository root inside the Django environment:

    python manage.py shell -c "exec(open(r'D:/ob-pub/v2-map-data/extract_map_fixture.py').read())"

Loads the published snapshot of 28-Nov-2026 (the one every recorded
``api/map/v1`` answer of ``tests/golden/v1-20261128`` was rendered from),
re-renders each recorded query with v1's own ``render_map`` (checking the
bytes against the recording), records which nodes the renders read, and
writes ``map-render-fixture.json.gz``: the snapshot's metadata plus exactly
those nodes (their ``k`` lists keep every child key, read or not), and the
hidden opening-name keys in force when the answers were recorded.
"""

import gzip
import hashlib
import json
import os

from atomicdb import conquest_map

ARTIFACT = os.environ.get(
    'MAP_ARTIFACT', r'D:/ob-pub/v2-map-data/conquest-map-v1-20261128.json.gz')
GOLDEN = os.environ.get(
    'MAP_GOLDEN', r'atomicdb-v2/tests/golden/v1-20261128/responses.jsonl.gz')
OUT = os.environ.get(
    'MAP_OUT', r'atomicdb-v2/tests/golden/v1-20261128/map-render-fixture.json.gz')
# community_names.hidden_keys() on production, 28-Nov-2026 ~17:00 UTC (no
# hide was approved between the recording and this read).
HIDDEN = frozenset((
    '269150855fc38863f2c3e0e4ba057f2fa36c62d8d2650d5f7cd7365431d17d1c',
    '2b3482c72dfdf6877164759a7e7fd8b37dd004b544648a19fbcf1f505663f3f1',
    '88612826848caf7b7dd4c7cc7c452d7b9833bcffc715d4976dd94b5f3ee7022a',
    'c89027b3f24483cc5650e88720ac10bcfc660f16cc7347ec6b29dacc73440643',
))


class Recording(dict):
    """The nodes dict, noting every key read."""

    def __init__(self, *args):
        super().__init__(*args)
        self.read = set()

    def __getitem__(self, key):
        self.read.add(key)
        return super().__getitem__(key)

    def get(self, key, default=None):
        if key in self:
            self.read.add(key)
        return super().get(key, default)


print('loading', ARTIFACT, flush=True)
snapshot = conquest_map.read_snapshot(ARTIFACT)
print('validated', snapshot['snapshot']['id'], len(snapshot['nodes']), flush=True)
nodes = Recording(snapshot['nodes'])
snapshot['nodes'] = nodes
root_default = snapshot['snapshot']['root_key']

records = []
with gzip.open(GOLDEN, 'rt', encoding='utf-8') as stream:
    for line in stream:
        record = json.loads(line)
        if record['endpoint'] == 'map' and record['status'] == 200:
            records.append(record)

checked = 0
for record in records:
    query = dict(record['query'])
    root = (query.get('root') or root_default).lower()
    weight = query.get('weight', 'frontier')
    limit = int(query.get('limit') or conquest_map.DEFAULT_MARKS)
    depth = int(query.get('depth') or conquest_map.DEFAULT_DEPTH)
    document = conquest_map.render_map(
        snapshot, root, weight, limit, depth, hidden=HIDDEN)
    raw = conquest_map._canonical_json(document)
    assert raw.decode('utf-8') == record['body'], record['id']
    etag = f'W/"{hashlib.sha256(raw).hexdigest()}"'
    assert etag == record['headers']['etag'], record['id']
    checked += 1
print('re-rendered byte-identical:', checked, 'of', len(records), flush=True)

kept = {key: dict.__getitem__(nodes, key) for key in sorted(nodes.read)}
fixture = {
    'schema': 'atomicdb-v2.map-render-fixture.v1',
    'artifact_sha256': hashlib.sha256(open(ARTIFACT, 'rb').read()).hexdigest(),
    'hidden_keys': sorted(HIDDEN),
    'snapshot_schema': snapshot['schema'],
    'snapshot': snapshot['snapshot'],
    'nodes': kept,
}
with gzip.GzipFile(OUT, 'wb', compresslevel=9, mtime=0) as out:
    out.write(json.dumps(fixture, sort_keys=True, separators=(',', ':'),
                         ensure_ascii=False).encode('utf-8'))
print('wrote', OUT, 'nodes', len(kept), 'bytes', os.path.getsize(OUT))
