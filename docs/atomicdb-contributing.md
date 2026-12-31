# Contributing to AtomicDB

AtomicDB is the Rust workspace in `atomicdb-v2/`: one program that keeps the
tree, gives the searches to the workers, applies their results and draws the
website. It stores a graph of Atomic chess positions that volunteer machines
deepen with Atomic-Stockfish. A position is closed (`WHITE_WIN`, `BLACK_WIN`
or `DRAW`) only by something the server checks itself: a terminal position, a
mate line verified move by move, a minimax over the complete legal move list,
a proof, or a tablebase result. An evaluation decides what is searched next
and never closes a position.

The public instance is <https://belzedar.duckdns.org/atomicdb/>.
`/atomicdb/method/` explains what closes a position, and `/atomicdb/docs/`
explains every number on the pages and the public API.

The first site was a Django app. Its code left this branch on 30-Dec-2026;
commit 9293d343 is the last one with it. Django still runs OpenBench and the
accounts (`OpenBench/`, `OpenSite/`), and AtomicDB reads its sessions.

## Where things are

| Area | Where |
|---|---|
| Crates, one line each | `atomicdb-v2/README.md` |
| Rules of the values | `crates/av2-rules`, `crates/av2-closure`, `crates/av2-proof`; each rule with its number in `docs/rules-spec.md`, `rules-spec-queue.md` and `rules-spec-proofs.md` |
| Storage | `crates/av2-store`, `docs/store.md` |
| Queue and leases | `crates/av2-queue`, `docs/queue.md` |
| Results landing | `crates/av2-landing`, `crates/av2-prepare`, `docs/landing.md`, `docs/stage-a.md` |
| Server, public API, worker protocol | `crates/av2-server`, `docs/server.md`, `docs/api.md`, `docs/api-contract.md` |
| Website | `crates/av2-web`, `docs/web.md`; styles, pieces and the older scripts in `atomicdb/static/atomicdb/` |
| People, events, statistics | `crates/av2-projection`, `docs/projection.md` |
| Opening names | `atomicdb/data/`, policy in `docs/atomicdb-opening-authority.md` |
| Worker | `Client/atomicdb_worker.py`, one file that does not depend on the OpenBench client; tests in `UnitTests/test_atomicdb_worker_*.py` |
| Running it | `atomicdb-v2/deploy/`, `docs/ops.md` |

Paths without a folder in front are inside `atomicdb-v2/`.

## Tests

From `atomicdb-v2/` (`rust-toolchain.toml` pins the compiler, and a C++17
compiler is needed for the chess rules):

```console
cargo test
cargo test -p av2-web --features ssr,store
cargo clippy --all-targets -- -D warnings
cargo fmt --all --check
```

From the root of the repository:

```console
pip install -r Client/requirements.txt python-chess==1.999
python -m unittest discover -s UnitTests -t UnitTests -v
pip install -r requirements.txt
python manage.py test OpenBench
```

To see the pages without a server or a tree, `docs/web.md` says how to start
the website on its example data.

## The worker

The worker's own usage line is
`python atomicdb_worker.py -U user -P pass -S https://server -T 8`. `-S`
defaults to `https://belzedar.duckdns.org`. At startup the worker reads
`.env` from the current directory, else next to the script; its
`ATOMICDB_USER` and `ATOMICDB_PASSWORD` make `-U` and `-P` optional, and `-U`
/ `-P` on the command line still win. `--dotenv PATH` reads one specific file
instead and cannot be combined with `-U`/`-P`. `--engine`
points it at a local engine build. Without `--engine` it downloads the
reference engine and moves to a newly published one while it runs;
`--no-engine-update` turns that off. Each search prints one line when it
starts and one when it ends; `-v`/`--verbose` adds the server's raw replies.
The first Ctrl+C drains the worker: no job takes another task, each running
search finishes and is submitted (the job then prints `[N] has finished
working`), and the worker exits once every job has finished. A task leased as
the drain began is handed back unsearched. When `--drain-timeout` runs out
(`10m` by default; a plain number is seconds) the worker prints `Timeout
expired, returning remaining tasks back to server` and stops as below. A
second Ctrl+C, SIGTERM, a closed terminal and, on Windows, Ctrl+Break or
closing the console window all stop it at once: the engines are ended, the
tasks it holds are handed back in one `api/release` call, and it exits.
`--drain-timeout 0` makes the first Ctrl+C stop at once too. SIGTERM is not
drained because service managers follow it with a SIGKILL long before a
search ends; to drain a worker under systemd, set `KillSignal=SIGINT` and a
`TimeoutStopSec` longer than the drain timeout. The engines run in a process
group of their own so that the console's Ctrl+C does not end their searches;
every stop still ends them, and an engine whose worker died quits when its
standard input closes. `--once` is never drained.

By default every thread of `-T` runs its own engine of one thread (at most 32
engines, the server's cap per machine), each with a hash sized to the free
memory; `--jobs K` runs K engines and splits `-T` between them (`--jobs 1` is
the old single engine) and `--hash` fixes the table size per engine. An
explicit `--hash` that the free memory cannot hold is reduced (and, if need
be, so is the number of jobs), with a warning; `--allow-hash-overcommit` keeps
it as given. `--max-budget N` (`128M`, `512M`, `2B` or a plain node count)
makes a slow machine take only tasks of at most N nodes: the worker sends
`max_budget` with each `api/lease`, and the server
leaves larger tasks in the queue for the other workers (a request without
the field leases as before). Every task starts
from a cleared engine (`ucinewgame`), the search stops at the first mate
(`go nodes N mate 250`), and only the lines of the last complete iteration are
sent, never a `lowerbound`/`upperbound` line. An engine that dies hands its
task back at once, and the worker refuses to start on an engine that does not
identify itself as an Atomic-Stockfish build (`--skip-engine-check` overrides
that).

A development worker never talks to the public instance.

## Proposing a change

1. Fork the repository and create a branch from `atomicdb-v2`.
2. Keep one idea per pull request. A fix and an unrelated cleanup are two
   pull requests.
3. Include tests. A behaviour change comes with a test that fails without it,
   and a bug fix comes with a test that reproduces the report.
4. Open the pull request against `atomicdb-v2` and describe what changes for a
   visitor, a worker or an operator.

Write code comments, documentation, commit messages and pull requests in
English. Do not commit credentials or instance data.

Some changes need agreement before code. Discuss them first, in a draft pull
request or on the Discord server linked under Support in the sidebar of the
OpenBench pages:

- **What closes a position, and what its value means.** Changing a rule changes
  what every position already closed claims.
- **The public API.** Other people's programs use it: a change is announced
  first.
- **Anything under `Client/`.** OpenBench workers download and run the commit
  named by `client_repo_ref` in `Config/config.json`, and CI requires that
  commit to carry exactly the `Client/` being merged. The AtomicDB worker
  updates itself from the server and carries `ATOMICDB_WORKER_BUILD`, which
  must increase with every published change and is never reused. A worker
  installs only a file with its own `ATOMICDB_WORKER_UPDATE_PROTOCOL`, so
  raising the protocol leaves every older copy on its build until its owner
  downloads the new file by hand.
- **Opening names.** People propose them on the site and vote; they are not
  edited in the JSON.
