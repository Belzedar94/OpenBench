#!/usr/bin/env python3
"""The v1 baseline report over a window that includes AtomicDB v2.

v2's service (``av2-server --perf-dir /var/lib/atomicdb-perf``) appends
``job``, ``drain`` and ``av2_sample`` lines to the same
``events-YYYYMMDD.jsonl`` files v1's ``atomicdb/perf_events.py`` writes
(crates/av2-server/src/perf.rs).  This wrapper runs v1's own report
(``Scripts/atomicdb_perf_report.py``, docs/atomicdb/v2-baseline.md 1.5)
over them, so the before/after tables are computed by the same code:

  * v1 jobs (positive ids) get their ``created``/``updated`` from
    ``atomicdb_ingestjob`` by primary key, exactly as before;
  * v2 jobs (negative ids) carry ``created_t`` and ``visible_t`` in their
    event, which this wrapper hands to the report in place of the database
    lookup;
  * CPU and memory by unit come from v1's minute sampler, whose unit glob
    (``system.slice/atomicdb-*.service``) already covers
    ``atomicdb-v2.service``; HTTP latency comes from the same nginx timing
    log, which keeps logging ``/atomicdb/`` whichever upstream answers.

After v1's tables it prints one more, from the ``av2_sample`` lines: v2's
positions, bytes per position and growth.

    av2_perf_report.py --since 2026-12-01T00:00 --until 2026-12-02T00:00 \\
        [--v1-scripts /opt/openbench/Scripts] [--no-v1-db] [v1 report options]
"""

import argparse
import glob
import os
import sys


def v2_job_times(perf_dir, read_jsonl):
    times = {}
    for e in read_jsonl(sorted(glob.glob(os.path.join(perf_dir,
                                                      'events-*.jsonl')))):
        if (e.get('kind') == 'job' and e.get('src') == 'v2'
                and isinstance(e.get('job'), int)
                and e.get('created_t') is not None):
            times[e['job']] = (float(e['created_t']),
                               float(e.get('visible_t') or e['t']))
    return times


def v2_table(report, args):
    lo, hi = report.epoch(args.since), report.epoch(args.until)
    samples = [e for e in report.read_jsonl(sorted(glob.glob(
        os.path.join(args.perf_dir, 'events-*.jsonl'))))
        if e.get('kind') == 'av2_sample' and lo <= e.get('t', 0) < hi]
    out = ['### AtomicDB v2 store', '']
    if not samples:
        out += ['No `av2_sample` lines in the window.', '']
        return '\n'.join(out)
    a, b = samples[0], samples[-1]
    hours = (b['t'] - a['t']) / 3600
    day = 24 / hours if hours > 0 else 0
    row = report.row
    fmt = report.fmt
    out.append(row(['Metric', 'Value']))
    out.append(row(['---', '---:']))
    out.append(row(['Positions at the end', fmt(b.get('positions'))]))
    out.append(row(['Bytes per position, graph files',
                    fmt(b.get('bytes_per_position'), 1)]))
    total = (b.get('graph_bytes', 0) + b.get('log_bytes', 0)
             + b.get('archive_bytes', 0))
    out.append(row(['Bytes per position, graph + log + archive',
                    fmt(total / max(1, b.get('positions') or 1), 1)]))
    if day:
        out.append(row(['New positions per day',
                        fmt(int((b.get('positions', 0) - a.get('positions', 0))
                                * day))]))
        out.append(row(['Graph growth per day, GB',
                        fmt((b.get('graph_bytes', 0) - a.get('graph_bytes', 0))
                            / 1e9 * day, 2)]))
        out.append(row(['Archive growth per day, GB',
                        fmt((b.get('archive_bytes', 0)
                             - a.get('archive_bytes', 0)) / 1e9 * day, 2)]))
    depth = report.sampler.percentiles(
        [s.get('queue_depth') for s in samples
         if isinstance(s.get('queue_depth'), (int, float))])
    out.append(row(['Writer queue depth, mean / max',
                    f"{fmt(depth.get('mean'), 1)} / {fmt(depth.get('max'))}"]))
    out.append('')
    return '\n'.join(out)


def main(argv=None):
    pre = argparse.ArgumentParser(add_help=False)
    pre.add_argument('--v1-scripts', default='/opt/openbench/Scripts')
    pre.add_argument('--no-v1-db', action='store_true',
                     help='do not look v1 jobs up in Postgres (v2-only windows)')
    known, rest = pre.parse_known_args(argv)
    sys.path.insert(0, known.v1_scripts)
    import atomicdb_perf_report as report  # noqa: E402

    parser = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    parser.add_argument('--since', required=True)
    parser.add_argument('--until', required=True)
    parser.add_argument('--exclude', action='append')
    parser.add_argument('--perf-dir', default=report.PERF_DIR)
    parser.add_argument('--timing-glob', default=report.TIMING_GLOB)
    parser.add_argument('--no-http', action='store_true')
    args = parser.parse_args(rest)
    args.no_db = False      # the lookup below decides per job

    v2 = v2_job_times(args.perf_dir, report.read_jsonl)
    v1_lookup = report.job_times

    def job_times(job_ids):
        out = {j: v2[j] for j in job_ids if j in v2}
        v1_ids = [j for j in job_ids if j not in v2 and j > 0]
        if v1_ids and not known.no_v1_db:
            out.update(v1_lookup(v1_ids))
        return out

    report.job_times = job_times
    print(report.report(args))
    print(v2_table(report, args))
    return 0


if __name__ == '__main__':
    sys.exit(main())
