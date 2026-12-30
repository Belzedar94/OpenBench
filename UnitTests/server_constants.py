"""Numbers that the AtomicDB worker and server must agree on, from the
server's source (atomicdb-v2/, Rust)."""

from pathlib import Path
import re


CRATES = Path(__file__).resolve().parents[1] / 'atomicdb-v2' / 'crates'


def server_constant(file, name):
    source = (CRATES / file).read_text(encoding='utf-8')
    found = re.findall(rf'^pub const {name}: \w+ = ([\d_]+);', source, re.M)
    if len(found) != 1:
        raise AssertionError(f'{name} is not one plain number in {file}')
    return int(found[0].replace('_', ''))
