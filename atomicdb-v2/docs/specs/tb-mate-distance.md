# Mate distance on TB-closed nodes (spec)

## Goal

A node closed by the tablebases (`Closure::Tb`) only knows WDL, so the site shows "TB win" with no number. Its losing ancestors also lose their mate distance, because `loser_distance` needs every child to have one (`av2-rules/src/distance.rs:116-123`).

This spec adds a **measurement** on top of the TB closure: a background mate search with tablebases **off**. Its proven mate line gives the node a `mate_in`. The TB closure stays exactly as it is: status, closure and proof never change, and the node never reopens.

Requested by jean_heibig in #suggestions (15-Dec).

## What blocks it today (all verified in `atomicdb-v2` at f960466b)

1. **Lease.** `choose_pending` skips every position the server tables cover (`av2-queue/src/lease.rs:459-461`). `serves_task` needs the node open or `unmeasured()`, and `unmeasured` leaves out table range (`env.rs:47-51,97-111`).
2. **Worker.** The python-chess pre-probe answers any position of 6 men or fewer before searching (`Client/atomicdb_worker.py:3686-3714`). `SyzygyPath` is set only once, when the engine starts (`:1700`).
3. **Routing.** A landing carrying `tb_wdl`, or one the server tables cover, drops all its lines (`av2-prepare/src/route.rs:41-49`).
4. **Writer.** `Core::unmeasured()` leaves out `Closure::Tb` (`av2-model/src/record.rs:265-269`). `improve_with_line` refuses Tb (`av2-closure/src/mate.rs:216`). A landing on a closed node writes only `time_invested` (`av2-landing/src/apply.rs:210-214`).

## Design

### 1. Task: `measure_tb`
- Add a flag on `Task`, `tb_off: bool`, or a new `route`.
- Only **TB-won** nodes get these tasks, where the side to move wins.
- TB-lost nodes need no task of their own. Once all their children are measured, `mate_distance_refresh` gives them a distance, because the cascade already refreshes Tb nodes (`cascade.rs:164-172`).
- Lease rule: a `tb_off` task skips the `server_tables_cover` check. It is served when the node is `Closure::Tb`, won and has `mate_in == NO_MATE`.
- Source: `Auto` with `background = true`, so a user request always comes first. Off-peak only, with the same throttle as the other background work.
- Seeding priority:
  - first, TB-won nodes whose parent is decisive but has no distance, i.e. the ones blocking a number further up the line;
  - then the rest, by depth from the root.

### 2. Worker
- Workers advertise the capability with `tb_off=1` in the lease form, from the new worker build onwards. Old workers never get these tasks.
- For a `tb_off` task:
  - skip the pre-probe;
  - send `setoption name SyzygyPath value <empty>` before the search, and set the path back afterwards. Stockfish re-initialises the tables when the option changes, so the engine doesn't need a restart;
  - search with `go nodes N mate M`, which stops at the first mate.
- Default `N` is 16M and goes up a ladder (16M â†’ 128M) on failure, at most 2 tries per node before it is parked.

### 3. Server routing and proof
- `tb_off` landings skip the `ServerTb` route and go through the normal mate path: `verify_mate_pv`, then `prove_forced_mate`.
- A line counts only if it **agrees with the WDL**: a mate for the side the tables say wins. Anything else is logged as a contradiction and nothing is written.
- Trust works as for any MATE_PV. A proven line is written. An unproven line from an untrusted account becomes a pending claim, as today (`mate.rs:99-103`).

### 4. Writer: `measure_tb_node`
- A new path only for `Closure::Tb` nodes. It sets `mate_in = len(pv)` and stores the witness line (`won_line` / `best_move`).
- It doesn't touch status, closure, proof or `clock_slack`.
- After that, the usual cascade spreads the number up the tree.
- If a later proven line is shorter, it replaces the stored one. That matches how `mate_in` is a shortest-proven distance for MATE_PV nodes.

### 5. Display
- "TB win" becomes "TB win Â· mate in N" once measured. N is a **proven** mate, which is an upper bound on the true distance, the same meaning as every other "mate in N" on the site.
- An unmeasured node keeps "TB win".

## Not in scope
- Exact DTM. That needs DTM tables, and none exist for atomic at 6 men. The number here is the shortest mate proven so far.
- Changing any TB closure or the 50-move handling.

## Tests
- Lease:
  - a `tb_off` task on a TB-won unmeasured node is served;
  - a normal task on the same node is not;
  - an old worker without `tb_off=1` never gets one.
- Worker: a `tb_off` task skips the pre-probe and runs with an empty `SyzygyPath`, which is restored afterwards.
- Writer:
  - a measured node keeps status, closure and proof;
  - a line against the WDL is rejected;
  - a shorter proven line replaces a longer one.
- Cascade:
  - a TB-lost parent gets a distance once every TB-won child is measured;
  - a winning ancestor picks it up.

## Open questions
- Children of TB-lost nodes that were never seeded don't exist in the tree. Should the seeding step create them, the way the TB sweep does now, or skip those parents?
- Should the 16M ladder start smaller for 3â€“4 men, where mates are short?
