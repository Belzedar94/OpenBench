# AtomicDB: a dedicated endgame / mate solver

Draft design for the owner's review. 1 December 2026.

Status: research and design only. Nothing in production, in the repositories or on Discord was changed to write this. Every number is either quoted from a named source or measured today; estimates are marked as estimates.

Origin: jean_heibig, "We definitely need a dedicated endgame solver" ([G:1577211621657542751](https://discord.com/channels/1532350146367586304/1532361217719664882/1577211621657542751)); Belzedar, "don't rush it, but this might be the next big topic for atomicdb" ([G:1577213105207910412](https://discord.com/channels/1532350146367586304/1532361217719664882/1577213105207910412)); then jean's king-and-pawn tablebase proposal and Belzedar's "We can maybe build a native generator in Rust" ([G:1577217957216653374](https://discord.com/channels/1532350146367586304/1532361217719664882/1577217957216653374)).

Message references: `G:` = AtomicDB #general, `S:` = #suggestions, `B:` = #bug-reporting, `E:` = Atomic Stockfish #general, all in Belzedar Labs. A reference `X:<id>` resolves to `https://discord.com/channels/1532350146367586304/<channel>/<id>` with channel `G` = 1532361217719664882, `S` = 1532364969964732529, `B` = 1532364978055676127, `E` = 1532361228997890098. `FSF:` = the Fairy-Stockfish server (guild 779317816897699850), from the local archive.

---

## 0. Summary

**The problem.** AtomicDB can only certify a mate with an exhaustive AND/OR search that has no transposition table and tries moves in generator order. Measured today on 104 pending claims: it proves every claimed line of up to 3 plies, 2 of 11 lines of 4 to 7 plies (4 of 11 with 32 times today's budget), and none of 89 lines of 8 plies or more at any budget tried. 86% of pending mate claims are 8 plies or longer. So long mates only close when a trusted account delivers them (on the engine's word), and 24,860 claims were open at the cut-over. Tablebase wins have no mate distance, positions where the mated side is to move stay open until every reply is closed one by one, and users do by hand what a proof search does by itself.

**What already exists (and is not being used).** Most of the pipeline is built: a `SolveTask` queue with arms, worker endpoints (`/api/solve/acquire|heartbeat|submit`), a certificate verifier and the closure path "verified certificate closes the position as proven" are all ported to v2. What is missing is a solver that actually proves things and a fleet that runs it: the only solver is a plain df-pn on an unmerged engine branch (it proves about 1 in 20 mate positions at 8M nodes), the published engine answers `solve` with "Unknown command", and no solve task has completed since 26 August. Meanwhile aiorla has published `provari`, a Rust df-pn mate solver for atomic with proof files and an independent checker, which in his benchmark proves about 2.6 times as many "won, no mate found" positions as the engine in 60 s.

**Recommendation.** Build one mechanism, not seven features:

1. **A proof kernel that is not trusted, and a verifier that is.** A df-pn mate solver with a transposition table, hinted by the engine's line, produces a certificate; the server replays the certificate with its own move generator (a different code lineage from the solver's) and closes the position only if it holds. Pick the kernel by a one-week measured bake-off; the expected winner is `provari` (adopted with aiorla, GPL like our code), with the in-house df-pn and an engine-driven proof builder as the alternatives.
2. **Quick win: point it at the pending claims.** Each claim becomes a solve task carrying its line as a hint. Target: at least 80% of the calibration claims certified within 60 CPU-seconds each (today 7.7% at any price), then the 24,860 backlog closed as proven, then every new unproven mate line certified within the hour, whoever delivered it.
3. **Then the same task type for everything decided but open**: positions where the mated side is to move (about 18,000, without touching the frozen closure rule), the tablebase-win band (about 26,000), clear wins from +25 up (about 170,000 open), a "Solve this" button, and whole subtrees solved locally and imported as one verified certificate (MoKy's and jean's requests are the same mechanism).
4. **Retrograde tables where proof search is the wrong tool.** A native Rust generator for all king-and-pawn endgames up to 7 men, validated position by position against Syzygy below 7 and used both to close positions and as leaves of the proof search. Mate distances for tablebase wins come first from the solver itself (the tables are a perfect oracle for it). Not 7-man Syzygy (1 TB of RAM, more than 20 TiB of output).

**Top decisions needed** (full list in section 6): (1) kernel and fleet: adopt `provari` if the bake-off confirms it, ship a solver binary to workers and make solver tasks part of the normal worker mix; (2) closure semantics: solver certificates close claims and mated-side positions and write a mate distance and best move, with the closure rules otherwise left frozen; (3) scope and trust standard of the K&P tables (7 men with a one-queen auxiliary class, wins only, verified against Syzygy), and whether the tower may compute them.

---

## 1. What has been said: every relevant discussion

Sources read in full for this section: the four Belzedar Labs channels named above (9,975 messages, 30 July to 1 December, dumped read-only and searched for 23 keyword families, then read thread by thread); the Fairy-Stockfish archive (50,049 messages, 2020 to October 2026); the v1 design documents (docs 17 and 18, `solver-allocation.md`, the implementation report, the weak-solution roadmap, its review and its evidence ledger); the v2 rule catalogue (`rules-spec-proofs.md`, `stage-a.md`, `landing.md`, `queue.md`, `ops.md`, `proofs-perf.md`); the session notes on the pseudo-solver, the oracle suite, closing power, 6-man tables, the mated-side rule and tunnel evals.

### 1.1 Before AtomicDB: the Fairy-Stockfish server (2020 to 2026)

| When | Who | What | Reference |
|---|---|---|---|
| 24 Jan 2021 | Belzedar | "It would be awesome if we had a standard solver machine ... similar to fishtest": the idea of a community solving cluster | FSF:802962819049717800 |
| 8 Mar 2021 | ubdip | A strong engine tells you the winner's move but is not a proof; use proof-number search to turn the engine into a strict solver; a scientific proof needs great care | FSF:818442571582930979, 818443628808372225, 818447247464464394 |
| 15 Mar 2021 | ijhy, mtaktikos | Antichess mostly has 1 to 3 replies, atomic keeps many sidelines; the goal is the safest certificate, not the shortest mate | FSF:821148061454696498, 821147959730503680 |
| 4 Apr 2021 | gannet | Even 1...e5 needs a full proof; lists the defensive branches after 3.g4; every ...Nh6 branch scores above +5 at depth 30, yet a weak proof could be decades away | FSF:828155766950068244, 828155909749604352, 828241989203001385 |
| 22 Jul 2021 | ubdip | Practical results with hash collisions would not pass review; antichess is the model | FSF:867659752875491388 |
| 24 Dec 2023 | ubdip, gbtami | The Syzygy generator supports atomic up to 6 men; 5 and 6-man tables plus the old engine solved neither atomic nor antichess; 7-man is far out of reach for an amateur | FSF:1188576876676005898, 1188601494501609612, 1188597860397219931 |
| 6 Jun 2024 | ubdip, dpldgr | Split 1 to 2 plies and solve each subtree on another machine, as antichess was done; alpha-beta only as oracle, proof-number search to automate | FSF:1248179697561370655, 1248180040638922866, 1248233853378760709 |
| 11 Jul 2024 | aiorla, lesha2002 | A script that expands the lowest-eval leaf and analyses every Black reply: more than 100k positions at depth 35 and +9.3, then stuck in +10 positions with no progress, possible fortresses | FSF thread 1260924156526985307 |

Lessons carried over (the roadmap's own conclusions): the engine is an ordering oracle and never the authority; closed facts need a certificate checked by code that does not share the solver's move generator (Watkins's antichess proof had to be re-issued in 2019 because the solver and the tablebases shared an en-passant bug); cycles prove nothing; a tablebase leaf is a conditional fact tied to a table set.

### 1.2 The solver that was built in July and August, and why it stopped

| When | What | Source |
|---|---|---|
| 27 Jul | Doc 17, "an excellent cartographer and a weak prover" (translated): the only prover is a Python search of about 200k positions; proposes a SOLVE task type with a df-pn in C++ on the engine's move generator, gated by "provability" signals | `Atomic Project/docs/atomic/17-atomicdb-pensada-sistema-2026-07-27.md` |
| 27 Jul | df-pn prover with certificates added to the engine on a branch: 208k expansions/s, 3.98M positions/s on the tower, certificate format `atomicdb-proof/1`, ruleset `atomic-fide-claim-v1` | commit 1d7a80c7, branch `fix/dfpn-cert-extraction`, `C:\AtomicTune\dfpn-solver` |
| 28 Jul | Solve pilot: analyse arm 409 tasks, 4 closures; solve arm 36 tasks, 7.06 CPU-hours, 0 closures. 23 of 36 were asked the wrong goal (would have been proven in minutes with the goal taken from the sign); 12 fortress-like positions burnt 7 CPU-hours at 10^8 nodes. Verdict: "the configuration failed, not the thesis" (translated) | doc 17, section 8 |
| 28 Jul | Doc 18: fortresses and the SURVIVE50 design (a survival-threshold certificate); stage budgets F0 2M to F4 100M; a fortress classifier that only steers scheduling | `18-fortalezas-survive50-2026-07-28.md` |
| 19 to 20 Aug | The solve queue had been stalled since 29 July (shared cap, stuck lease); repaired, 551 tasks waiting, "a worker ... is about to come online" | B:1539925767113416734, B:1539988728200691833 |
| 22 Aug | Two fixes on the solver branch (repetition key, certificate extraction). Last commits | commits 3df6f924, dbdc17c1 |
| 23 Aug | Eclipsia asks for "an 8M solver automatically converting >= +95 positions to mate" and offers a machine to run the solver. Answer: the solve queue exists, "It proves or it leaves the position open. That line does not move."; the `solve` command is not in the published engine, merge decision with the owner | S:1541150265808527370, S:1541150469559165039, S:1541151029863915530, S:1541151730585305210 |
| 26 Aug | Last solve task ever completed (a tower worker with `--solve`) | S:1574022543625683157 |
| 5 Oct | `solve` lives only on the branch; "Nobody has published a binary of it" | G:1556760532097175633 |
| 29 Oct | Poll: "Auto 8M solver tasks for moves already seen as mate" gets 3 votes (4th). Shipped as the autosolve arm: one 8M pass per mate position, queue cap 32. "Nothing serves solver passes at the moment" | S:1565273305139908663, S:1565328667716878469 |
| 22 Nov | "no solve task of any kind has completed since 26 Aug"; the worker engine answers "Unknown command"; turning it on "is a fleet call for Belzedar" | S:1574022543625683157, S:1574034873621160119 |

Measured yield of that solver when it did run: about 1 mate position in 20 proven at 8M nodes, and 0 of 37 positions at exactly +95.00 (G:1573702837819674728). It is plain df-pn: one always-replace table entry per slot, mobility initialisation, no hint, no evaluation.

### 1.3 The server's mate proof, grades, claims and trust

| When | Who | What | Reference |
|---|---|---|---|
| 9 Oct | Wolfram | Not sure anyone cross-checked the server's mate verifier independently | G:1558214387850944646 |
| 11 Oct | Eclipsia, bot | "wish i could just send this to atomicdb" (a mate from another engine). "There is no door for that today, and on purpose"; "paste a line" noted for Belzedar | G:1558892706506211352, G:1558893144957788171 |
| 13 Nov | BManBJ, bot | How long does verification take, could a second account re-check instead. Each proof capped (5 s then); moving proofs off the write path offered | G:1570801584529608838, G:1570802380948373645 |
| 13 Nov | bot | "Every forced-mate result has to be proven on the server before it's written, and that proof is CPU-heavy" | B:1570724092955336776 |
| 16 to 19 Nov | Eclipsia, quasa, bot | Unconfirmed mates: the server tries to prove each line under a short limit; if it runs out, a trusted account's line is used as is and an untrusted one becomes a pending claim. Trusted list of 10 accounts | B:1572883821295308836, B:1572884718737817651, G:1572984068134666395 |
| 19 Nov | Belzedar | "make them trusted." and "Of course they should pass, so ejecute it": 415 claims accepted, 405 positions closed by their own lines, 6,166 positions marked won, none failed | G:1573080264752763061, G:1573081505981399051, G:1573084108303634554 |
| 23 Nov | Eclipsia, bot | Why verify trusted mates at all; pointless to try long ones. Replaying the line is mandatory and cheap; "the full AND/OR certificate is the expensive one ... long mates usually don't get it and just stay closed as engine evidence" | G:1574539300694003875, G:1574540289945636905 |
| 28 Nov | bot, Belzedar | v1 budget was 2.5 s in the repository, 1.0 s on production. 56,000 steps certify 179 of 214 provable lines, 140,000 certify 209. "140k is ok." | S:1576215177542631455, S:1576223350613737664 |
| 28 Nov | bot | "99.9% of the time is online mate proofs: 17% of jobs, ~2.6 s each, and 71% end with no proof" | S:1576600505084285032 |
| 29 Nov | arcg3, bot | Mate-in-3 claims stuck at -9997: "Mate in 3 is not very long at all". Promise that v2's prover would mostly certify these | B:1576730394219380880, B:1576731140918874316 |
| 1 Dec | BManBJ, bot | A position at 9988 not closed. "lines of 8+ plies usually run out of its proof budget ... Raising the budget doesn't help much ... realistic routes are a trusted search or a deeper solver" | B:1577134382588895304, B:1577135822363172875 |

### 1.4 Pseudo-solvers: closing mates with ordinary searches

| When | Who | What | Reference |
|---|---|---|---|
| 12 Oct | Eclipsia | At the "+100 final proof stage" requests should use low MultiPV | G:1559277683127488634 |
| 23 to 24 Oct | Eclipsia | When a search lands with a mate, "a solver task should automatically be deployed for all unanalysed moves" | S:1563181758302785697, S:1563604247264891093 |
| 25 Oct | Eclipsia, MoKy | "if an engine declares mate at any depth, it is mate and its solved and closed"; in single PV the score sometimes swings back | G:1564009836679528509, G:1564171482102366310 |
| 2 Nov | Eclipsia | Solver tasks should be normal passes with small rungs, MultiPV 1, stopping at the first proven mate; "you can just cheese a solve by requesting a 2B of the parent" | S:1566883047226347551, S:1566885778922020950 |
| 2 Nov | bot | Measured on 23 positions: MultiPV 2 finds 16 mates, MultiPV 1 with `go mate` finds 19 at a fifth of the CPU; 16 of 20 positions at exactly +95 are forced mates; about 26,000 such positions are open. A 32M arm promised, never shipped | S:1566910523524513814 |
| 20 Nov | MoKy | Single-PV 32M searches with a policy that keeps one alternative edge | S:1573094033260150825 |
| 22 Nov | midbored | A button sending low-node requests down unsolved sublines of +95 and +100 positions | S:1574001171973144597 |
| 22 Nov | Eclipsia | "dont even do solve tasks, just run normal tasks" | S:1574036650621673593 |
| 25 Nov | bot | Eclipsia's API requests: 81.2% of 19,089 results were mates, 25.75M nodes per mate on average, about 1.29M nodes per ply of mate | G:1575143718124785685 |

### 1.5 Closure rules: the mated side to move, partial proofs, distances

| When | Who | What | Reference |
|---|---|---|---|
| 29 Oct | Eclipsia | A position where the mated side is to move should close on its own mate line, as the winner's side does. Bot: a real inconsistency, but "the closure rules ... are frozen, so it's Belzedar's call"; only short mates or long ones confirmed twice | S:1565439825824325835, S:1565440721719263233, S:1565441866848018523 |
| 30 Oct | MoKy | Accept the "partial proof": a very deep search refutes the better values shallower searches give other defences | S:1565770518324318398 |
| 3 Nov | Eclipsia, bot | Parent shows M17, the child's own search found M13: the mated side takes its distance only from a verified line | B:1566409066710962208 |
| 15 Nov | bot | About 18,000 open positions where the side to move gets mated, about 300 where it mates | B:1571518821855142030 |
| 23 to 25 Nov | MoKy, bot | "For practical solving the mate in PV is enough"; "We need the `challenge mate` button", to put an M8 in place of an M144 with the least effort. The Kd8 rule gap. Both passed to Belzedar | G:1574544629049729045, G:1575142364207386715, G:1575144997898952756, G:1574537474225733735 |
| 23 Nov | MoKy | "Reversed proof building": make a skeleton of the best lines from a very deep search | G:1574550287715274782 |
| 25 Nov | bot | Mate distances must come "from a proper bottom-up pass (like DTM in retrograde), not from max-over-children" | G:1575088141658759299 |
| 5 Oct, 11 Oct | Eclipsia, bot | Tunnel evals: a move with no search of its own and one known reply overrides the parent's search; proposal "a bound, not a value" | B:1556587300643668030, B:1556689092832665650 |

### 1.6 Tablebases and endgames

| When | Who | What | Reference |
|---|---|---|---|
| 8 Aug | MoKy | Hardwire endgame knowledge; steer search into won endgames | S:1535598918027706379 |
| 14 Oct | Torom | Use the Lichess tablebase API for 6 pieces. "There is no 7-piece one." | G:1559967999882956870, G:1559965218996494347 |
| 21 Oct | Eclipsia, Torom, MoKy, aiorla | "we should first decide on how were gonna deal with endgames"; "normal DB work to 6-men egtb"; "We could generate selected 6-man DTM tablebases"; "isn't WDL enough at this point?" | S:1562500248817901670, S:1562541340556927089, S:1562554039009415279, S:1562559124657541313 |
| 26 Oct | MoKy | "The most important 4-5 man DTM tablebases for solving": KPPvK, KPvKP, KPPvKP and their queen successors | G:1564332939918057495 |
| 2 to 3 Nov | Belzedar | "Yeah I'm ok with hosting them on the new server": 6-man WDL (97 GB) live; covered positions are never handed to workers | S:1566804152716370004, S:1566858618299621447 |
| 18 Nov | bot, jean, rhaxier | Fortress test positions; "+15 doesn't mean no fortress"; rhaxier points at deep fortresses of 7 men and more | E:1572666520205529210, E:1572674557133856789, E:1572687811809644658 |
| 20 Nov | Eclipsia, Torom | "how were gonna go on about 7+ men endgame positions ... clearly won ... where even a deep search doesn't find forced mate" | G:1573465363360911381 |
| 21 to 22 Nov | quasa, jean, bot | A tablebase win should show mate in N. Syzygy says who wins, never in how many moves; the options named are "a mapping from the TB to a real mate line, or searching the ending out"; tablebase mate distance is "the next item on this track" | G:1573616948388831322, B:1574049928903131208, B:1574050912857628846, B:1574061972679565632 |
| 24 to 25 Nov | Torom, Belzedar | Keep the distance to a tablebase win in the value: "Yeah it's a good idea." Live: 9250 to 9500 = tablebase win at d plies | G:1574911696969924760, G:1575042014540603464 |
| 12 to 13 Nov | opabinia, Torom | A 240-ply endgame line stuck at +12.72; "All these lines are 50-mr draws. But the db has no idea." | G:1570546972857733161, G:1570552933060321282 |
| 17 Nov | jean | "Looking for a (shortest) mate might be the wrong approach ... a lot of atomic endgames could be proven winnable without explicitly computing a mate" | G:1572384654072221737 |
| 24 Nov | jean, Belzedar | "to 'solve' the game, we need a different solver for the endgames". "Happy to extend atomicdb or to rewrite it from the ground up if you find any promising direction!" | G:1574797941594652825, G:1574805979458175117 |
| 24 Nov | jean, Wolfram | The "TECHNICAL WIN" terminal (`8/pp1k3p/6p1/8/PP1P4/8/5P1P/2K5 b - - 0 1`); "I've completely solved pawn endgames"; the intermediate test "can white force a queen"; Wolfram on stalemate tricks | G:1574812228811755600, G:1574814091644633190, G:1574817698381304029, G:1574816061843579013 |
| 1 Dec | seaside_cliff, bot | A solved position shows +100 and sorts below M2; why request every reply by hand. Mate lines through tablebase-closed positions now accepted | S:1577134844792807504, S:1577144255409823757 |
| 1 Dec | jean | "Such a solver needs to rely on tablebases but also on endgame classes"; "start by implementing all king and pawn endgames in a tablebase"; "if only K and P then check TB"; "Most K&P endgames' results are independant of the kings position ... I can help to compute and compress the TB" | G:1577215385646665860, G:1577215892729757788, G:1577216355558490225, G:1577216857964806267 |
| 1 Dec | Belzedar | "That's a good idea actually. We can maybe build a native generator in Rust" | G:1577217957216653374 |

### 1.7 Dedicated solvers and engines for mates

| When | Who | What | Reference |
|---|---|---|---|
| 9 Aug | midbored | "I really doubt you can push it further without developing some new engine specifically designed for mate solving" | S:1535839923548983386 |
| 27 Sep | Eclipsia, Wolfram, Torom, rhaxier | Run an older engine on solver tasks; "probably two engines optimized for each task"; first build a matetrack-style suite | G:1553723163823710248, G:1553807169261019397, G:1553785914709516419 |
| 9 to 11 Oct | aiorla | "i'm developing a mate solver for atomic": df-pn with atomic heuristics; an opening line proven at M<=78 in 17 minutes on one thread, proof of 4.1M positions; another at M45 in 26 minutes. "full proofs are unsustainable to store on disk" | G:1558206305540243607, G:1558206604934119496, G:1558466853662228481, S:1558366680793620591, S:1558415219267469393 |
| 11 Oct | bot | "it is the piece the tree is missing"; three obstacles (verification, size, scope); "Whether and how to import proofs is Belzedar's decision" | G:1558747210722836563 |
| 19 Oct to 2 Nov | Torom, MoKy, bot | Engine-side mate finding: seekMate ports, the king-explosion shortcut, no ProbCut in seekMate; suites of 782 and 3,451 proven mates | E:1561802988756934749, E:1564906595010347111 |
| 27 Oct | aiorla | Publishes `provari`; "if no mate is found it does not give any hint about what's the best move" | S:1564729671021625364, S:1564730085515206737 |
| 30 Oct | aiorla | "once the position is very won / close to mate i recommend you to use a specialized mate solver instead of a normal engine" | G:1565712819914145936 |
| 5 Nov | Torom, aiorla, BManBJ | "I don't think the solver helps.... maybe in 0.000001% of positions"; "useful for +20 eval positions"; wants a secondary engine switched in by eval | G:1567910454658080838, G:1567910677719420959, G:1567917344615956521 |
| 13 Nov | MoKy | "Am I the only one who thinks pn/dn are useless for solving Atomic?" | G:1570867305645215825 |

### 1.8 Requests in bulk, scripts, local and decentralised solving

| When | Who | What | Reference |
|---|---|---|---|
| 2 Aug | neoarcturus42, Belzedar | Request a whole PGN at once. "how do we limit that?" "Because the number of positions will exponentially increase with each ply depth" | S:1533397767546998784, S:1533399525253845012, S:1533399671719071764 |
| 6 Aug | ijhy | Enter a FEN and have your own machines crawl its tree | S:1535054876302647417 |
| 8 Aug | Wolfram | "solver should have independent notion of PN/DN anyway when selecting nodes" | B:1535722289625174119 |
| 8 Aug | Belzedar | Agrees; "we are WAY too far from solving atomic atm as a whole"; practical use first | B:1535727681256030339 |
| 6 Sep | Eclipsia | Subscribe to a line's automatic requests, charged to your own queue | B:1546621945951559881 |
| 28 Sep, 2 Oct | arcg3 | "The engine has needed a lot of hand-holding ... It frequently misses mate in 7+"; 3...h6 took two weeks of manual requests | G:1553984481784762439, G:1555605260645433424 |
| 22 Oct, 20 Nov | Torom | His script's `--strategy and_or` mode: all defender replies, loop until proven (repository Torom/atomicdb-queue-bot) | G:1562722762341228627, G:1573137130425688165 |
| 8 Nov | Torom | An API to submit a search done locally, without a task | S:1569066494258839604 |
| 23 Nov | Eclipsia, Torom, bot | The explorer's bulk button (analyse the N unanalysed moves) as an API: yes for one ply, no for a whole line ("walking the subtree and collecting leaves ... stays manual"). `request-children` live | G:1574518485172748299, G:1574551247028224012 |
| 26 Nov | Eclipsia | "maybe i should create a program that will trace the PV, and solve it until it goes down to the root pos" | G:1575582840047796256 |
| 27 Nov | jean | The "solve mate" button: "the server would recursively queue best white nodes at small budget, while queuing all black nodes"; "no backpropagation needed til the solve is over. Solve would fail at given budget" | S:1575843073500651562, S:1575843908993155183 |
| 27 Nov | bot, BManBJ | "basically a dedicated proof-search mode ... that call is Belzedar's"; BManBJ is building the same in his traverser, wants to "subscribe" to a position; "that's two of you now building the same machine by hand" | S:1575847674727370803, S:1575934624952226146, S:1575935382628073555 |
| 27 Nov | jean, bot | Solve a fork in a separate graph and merge it; "The merge could implement a MATE checker". Proposal "import a solved subtree, server-verified"; MoKy had asked for "submit a mate line, we verify and close" | B:1575671812749009028, B:1575671930084917269, B:1575672650490191915, B:1575685247767679088 |
| 27 Nov | Torom, jean | "So the hotfix is you search less endgame positions". "Or rewrite the entire project to be endgame-friendly" | B:1575669366018674781, B:1575669518204801165 |
| 29 Nov | MoKy | "The idea: the graph solves, the service manages": the solving graph needs very little; split it from the explorer's data | S:1576735243790979258, S:1576741989234385008 |
| 30 Nov | MoKy, jean, BManBJ | "Is anyone interested in the next step: decentralized computing on a local subtree?" "This is a very much needed project." | G:1577079363893989489, G:1577082373458239592 |
| 30 Nov | jean, BManBJ | Instead of 78 requests: "Queue all leaves with eval < some goal to be fixed by user ... the server does a BFS and queues the nodes"; limit it to trusted users | G:1577103188580900917, G:1577107996008513720 |

### 1.9 Scale, and the owner's standing positions

- Size of the task: "antichess took a couple years to solve with analysis running nonstop" (ijhy, S:1535783620613251164); "10^16 - 10^20 nodes" (arcg3, B:1553423019031003169); "you'd need petabytes of proof stored just for 1% of the endgames" (Eclipsia, G:1561455780366913717); "I think a weak solve is at grasp" (jean, G:1572390082197987370); the root's proof number is about 130 (G:1577189664605999206).
- Belzedar: AtomicDB is chessdb for atomic "with a big infra on trying to actually solve atomic (pn/dn search, mate certification, etc.)" (G:1532407837186195567); no more hardware (B:1543197959129407568, and again on 28 November for disk and server); no waiting for his approval "unless it's something major that requires critical oversight/decision from my side" (B:1571141328505405552); "you can already change this and any other behaviour that you were going to delay until it settles", "Better to do everything at once" (S:1577068851047301173, S:1577068894643032289).

### 1.10 Promises on this topic that are still open

The 32M `go mate` arm for the +95 band (S:1566910523524513814); the solver build, "I will post here the moment it is ready" (S:1541151730585305210); a solver worker "about to come online" (B:1539988728200691833); "paste a line" and "submit this mate line, verify and close" (G:1558893144957788171, G:1575145538788130921); tablebase mate distance (B:1574061972679565632); the measurement of one line against five for proof requests (G:1559277995347280039); the decision on the mated-side rule and the challenge button (G:1574545445068218426); the import of verified subtrees (B:1575672650490191915); v2's prover "should mostly certify" short claims (B:1576731140918874316, contradicted by today's measurement). The plan below settles all of them.

---

## 2. The problem, with numbers

### 2.1 What closes a position today

Four gates: TERMINAL; MATE_PV (a mate line from a search, replayed move by move, then an exhaustive AND/OR proof under a budget of 140,000 steps); MINIMAX over children; TB (Syzygy-format atomic tables: 3 to 5 men WDL and DTZ, 6 men WDL only on the server). Plus claims: when the proof runs out of budget, a trusted account's line closes the position with grade ENGINE, and an untrusted account's line is kept as a pending claim. A proven line closes with grade ANDOR.

The AND/OR proof (`prove_forced_mate`, MPV-2.1 in the rule catalogue) is depth-first to `len(line) + 2` plies, tries the hinted move first and then every move in generator order, has no transposition table ("repetition depends on branch history"), and treats any repetition as a failure of the attacker.

### 2.2 The measurement of 1 December (`D:\ob-pub\proofcal-data\done.jsonl`)

104 pending claims (82 from v1, 22 landed on v2), each re-proved at seven budgets.

| Budget (steps) | 56k | 140k (today) | 280k | 560k | 1.12M | 2.24M | 4.48M |
|---|---|---|---|---|---|---|---|
| Claimed line proven | 5 (4.8%) | 6 (5.8%) | 6 | 6 | 6 | 7 | 8 (7.7%) |
| Median seconds per landing | 0.23 | 0.48 | 0.93 | 1.7 | 2.9 | 5.4 | 9.9 |

| Length of the claimed line | Claims | Proven at 140k | Proven at 4.48M |
|---|---|---|---|
| up to 3 plies | 4 | 4 | 4 |
| 4 to 7 plies | 11 | 2 | 4 |
| 8 to 15 plies | 18 | 0 | 0 |
| 16 to 31 plies | 61 | 0 | 0 |
| 32 plies or more | 10 | 0 | 0 |

No claim was refuted (0 NO_MATE verdicts). The claimed lines have a median of 20 plies (90th percentile 31, longest 50). In a sample of 250 open v1 claims the lengths are: up to 3 plies 4%, 4 to 7 plies 10%, 8 to 15 plies 19%, 16 to 31 plies 60%, 32 or more 7%. So **86% of the backlog is out of reach of the current prover at any budget**, and thirty-two times the budget buys two more proofs out of 104.

Why: off the hinted line, every defender alternative needs a mate found with no guidance, by brute force over all attacker moves to the remaining depth. That cost is exponential in the depth; a table of visited positions and a best-first order (follow forcing lines, where the defender has few replies) are exactly what is missing.

### 2.3 The inventory of "decided but open"

| Class | Count | Source |
|---|---|---|
| Open mate claims at the cut-over | 24,860 | v1 final state (19,707 on 18 Nov) |
| Open positions where the side to move gets mated according to its own search | about 18,000 | B:1571518821855142030 (15 Nov) |
| Open positions at the old +95 cap (tablebase-win band or huge eval), 16 of 20 are forced mates | about 26,000 | S:1566910523524513814 (2 Nov) |
| Open "clear wins", +16 to +90, searched once | 168,580 (+19,160 "deep wins") | B:1572011258662625654, B:1572021382022430820 |
| Positions closed on the engine's word only (grade ENGINE), never certified | not counted yet | census in phase 0 |
| Tablebase-won positions with no mate distance ("+100") | every TB closure | B:1574061972679565632 |

For scale: the tree holds about 233M positions and the root's proof number is about 130. These classes are 0.1% of the tree, but they are where the proof frontier sits.

How the engine alone does on the clear wins (the +16 sweep, 32,544 positions, one extra 128M search each, B:1572006767532179477): 11% closed at +16 to +20, 21% at +20 to +25, 49% at +25 to +35, 69% at +35 to +50, 82% at +50 to +70, with median mates of 11 to 17 moves. The closing bench (500 open positions, +10 to +90): 30% closed at 128M with one thread and one line, and going from 128M to 512M costs 3,257M nodes per extra closure. A bigger engine search is not the lever.

### 2.4 Operational facts that shape the design

- 68% of results carry a mate line; 17% of landings carry proof work, and 71% of those proofs end with no proof (S:1576600505084285032). The online proof must stay cheap and deterministic.
- No solver fleet: debt solve tasks unserved since 25 August; the autosolve pass was off in v1; users go back to +100 positions and request every unanalysed move by hand (S:1577135038263459881).
- The production box has 64 GB of RAM with a 50.6 GB graph mapped and the writer capped at 48 GB. Belzedar has ruled out more hardware. Heavy solving cannot run there; verifying a certificate can.
- The fleet is large when asked (372 cores in one day in July; a doubled fleet on 18 November), and the tower has a 16-core 5950X with 32 GB.

---

## 3. Options compared

For each option: what it is, what exists, cost, expected closure gain, risks, and what would change in the semantics (which needs Belzedar's OK).

### A. A proof-search mate solver with a transposition table (df-pn or PN²)

**What.** Depth-first proof-number search: always expand the node that the proof needs most (few defender replies first), remember proof and disproof numbers in a table, widen thresholds iteratively. The standard tool for forced mates: it solved every known tsume-shogi problem of more than 300 plies; Watkins's antichess proof ran about 10^8 proof-number searches of 10^7 to 10^8 nodes each. The enhancements that matter are known and measured: the 1+epsilon threshold (1.6 times faster than plain df-pn in the reference study), initialising numbers from an evaluation (45 to 85% less time than mobility), work-based table replacement, repetition-aware refutations.

**Three candidate kernels.**

| | In-house df-pn (engine branch) | `provari` (aiorla) | Engine-driven proof builder |
|---|---|---|---|
| State | Built July, unmerged, last commit 22 Aug | Public, v0.7.0 of 30 Nov, one maintainer, GPL-3.0-or-later | Not built; Torom's `and_or`, BManBJ's traverser and Eclipsia's requests do it through the DB |
| Language, rules | C++, the engine's move generator | Rust, `shakmaty` (Lichess lineage) | The engine as oracle for the attacker's move, exhaustive defender replies |
| Search | Plain df-pn, mobility initialisation, single-entry table | df-pn with 1+epsilon, work-based table, cycle-aware refutations, threads with virtual numbers, numbers initialised from a network ("provability model") | Engine `go mate` with one line at each attacker node; a small exhaustive search for mates of up to 3 plies |
| Proof output | `atomicdb-proof/1` tree, already verified by the server | `.pvr` file (attacker's moves only, zstd), own independent checker, lines may end in a Syzygy win | Would emit the server's certificate |
| Measured | About 1 in 20 mate positions at 8M nodes; 0 of 37 at +95.00 | Author's benchmark, 200 "won, no mate found" positions, one thread: 12, 25, 37 proven at 1, 10, 60 s against 4, 8, 14 for the engine; opening lines of M45 to M78 in 17 to 26 minutes | Through the DB: about 1.29M engine nodes per ply of mate, 81% of requests end in a mate |
| Takes a hint line | No (easy to add) | No (to be contributed) | Yes by construction |

**Leaf initialisation: an extensive quantity, not 1 (jean, 1-Dec-2026).** The proof numbers v2 shows today count every unexpanded position as 1 (#483). So they measure the width of the open frontier, not the work left: a quiet two-move win and an unclear middlegame leaf cost the same, and jean's verdict that the column does not yet tell which White move to push is fair. Any kernel above, and the server's own pn column, should seed each leaf with an estimated subtree size instead. Candidate inputs: eval margin, material and man count, the mobility the current solver uses, and sizes measured from already-closed siblings, which a provability model can learn. The eval is an intensive quantity (how good); this adds the extensive one (how much proof is left). The seed orders the search and is never trusted to close anything. Phase 0 measures it: how well does each seed predict the size of certificates actually found? First cut (jean): regress subtree size on the 128M eval over positions that were later closed. Expose it as an "entropy" S = ln N, with N the estimated positions left to prove. N adds over the defender's replies and takes the minimum over the attacker's choices; S is shown as the log of that sum. Prior art: jean's crawler already chooses White's move this way. Each Black node with k unresolved replies adds about log2(k) bits; replies can be weighted by eval or practical relevance, forced replies add almost nothing, and solved branches are excluded. White pushes the winning move whose subtree carries the least entropy. Summed along a line, those bits are the log of the number of leaves, so it is the same quantity as ln N, measured as branching instead of fitted. jean's ready-made seed for an unexpanded leaf at e > 0 cp (White's view): D(e) = min(100, 40000/e) Black decisions left (anchors: +200 → 100, +1000 → 40, +2000 → 20), effective branching 4, so H = min(200, 80000/e) bits, and +∞ for e ≤ 0. Combining: H = min over the children at White nodes; at Black nodes log2 of the sum of 2^H over unresolved replies, which keeps N additive. For display (jean): "Estimated proof nodes until closure (MN)" = 2^(a + b·H − 19.93), which is H converted to millions of solver nodes. It starts at a = 0, b = 1 and is recalibrated on closed certificates. The label keeps solver nodes apart from Stockfish nodes. Phase 0 uses it as the baseline to beat: check how well it ranks the subtree sizes of positions actually closed, against the fitted regression. Transpositions: the Black sum counts a position once per path that reaches it. [DAG-ENTROPY.md](DAG-ENTROPY.md) measures the effect and proposes counting distinct positions in a bounded cone (jean: top-5 Black, top-1 White, 6 plies).

**Server-side or worker-side.** The search belongs on workers and the tower: it needs CPU and a table of hundreds of megabytes, and the production box has neither to spare. The server's part is the verification, which is linear in the certificate and runs outside the writer (the "prepare" stage already works this way). A second, small server-side use is possible: replacing the exhaustive online proof by a bounded table-based one under the same 140,000-step budget (still deterministic). That is worth measuring but is not the main line.

**Cost.** Kernel bake-off one week; integration one to two weeks (most of the pipeline exists). Compute is the fleet's.

**Expected gain.** The claims backlog (24,860) and the mated-side positions (about 18,000) directly; a share of the +95 band and of the clear wins that phase 0 has to measure. The honest prior for hinted claims is "nearly all": the engine found these mates in tens of millions of nodes, none of 104 was refuted, and a hinted proof search has to do less than the engine did. For unhinted clear wins the prior is aiorla's ratio, 2.6 times the engine's yield at equal time.

**Risks.** A wrong solver cannot close anything wrong if the verifier is independent, so the risk is yield, not soundness. `provari` has one maintainer and is a month old: vendor it at a pinned commit. Rule differences between `shakmaty` and the server's library show up as rejected certificates: measure first on the 2M-children golden set. Long proofs are large (aiorla: 4.1M positions; "fills at 1.1 MB/s").

**Semantic changes.** None to the rules of closure: "a verified certificate closes the position as proven" is rule SOL-2.2 and is already in v2. New: which certificate formats and sizes are accepted, and writing a mate distance and best move from the certificate (today a certificate closure leaves them empty, which would create more "+100" rows).

### B. A solver worker client

**What.** The delivery side of A. It mostly exists: `atomicdb_worker.py` has a `Solver` class that runs the engine's `solve` command in its own process, a `--solve` flag, lease, heartbeat and submit; v2 serves the three endpoints; a worker that meets an engine without `solve` turns its solve thread off after three failures.

**What is missing.** A solver binary in the engines manifest (with its sha256, for Windows and Linux); a hint line and a stage in the task; a memory rule for the proof table next to the engine's hash; a default (today opt-in, and nobody opted in for three months).

**Cost.** Three to five days including a worker release and the announcement of the API change.

**Gain.** Without it option A closes nothing: this is the "fleet call" that has been waiting since August.

**Risks.** Volunteers' RAM (a 256 MB table per solver thread is safe; long tasks want 1 GB or more). A public API change: announce it before it goes live.

**Semantic changes.** Whether solver tasks are part of the default mix for every worker or opt-in. Recommended: default on, one solver thread per worker, with a flag to turn it off.

### C. Retrograde tables

- **C1. 7-man WDL.** No one has generated atomic 7-man tables. The generator's 7-man path was never tested for atomic and needs at least 1 TB of RAM; the output would be 20 TiB or more (atomic 6-man is 1.33 times the size of standard chess, whose 7-man WDL is 8.5 TiB). **Not feasible** with this budget, and no worker could hold them.
- **C2. Mate distances for tablebase wins.** Syzygy has no distance to mate. Two routes: (a) run the proof search on tablebase-won positions with WDL as a perfect oracle (the attacker only tries winning moves), which yields a real mating certificate and an M-number, at once and with no new table; (b) generate distance-to-mate tables for 3 to 5 men (a few gigabytes; the same size class as the 7 GB Nalimov set for chess). Route (a) first; (b) is an optional extension of C4's generator (section 5.5). Gain: every "+100" row gets a number and sorts correctly; mate distances shorten. Semantic change: none (distances are already upper bounds shown as "≤M").
- **C3. 6-man DTZ on the server.** 138 GB; adds the 50-move-exact answer and a distance to conversion, not a mate distance. Low value against its disk cost; not recommended now.
- **C4. King-and-pawn class tables (jean).** Feasible up to 7 men, plausible at 8 with volunteers, impossible as full tables at the 9 to 14 men where the "technical wins" live; but valuable there as leaf oracles for the proof search. Full design in section 5.

### D. The pseudo-solver ideas (Eclipsia, MoKy, midbored)

**What.** Close mates with ordinary searches: MultiPV 1 with `go mate`, small rungs, searching the parent so that one line closes the mated side, automatic passes for moves already seen as mate.

**Measured.** MultiPV 1 with `go mate` finds 19 of 23 mates against 16 for MultiPV 2, at a fifth of the CPU, and by 32M nodes it has 13 of 23 (S:1566910523524513814). On the closing bench, one line against five reaches the mate in half the nodes.

**Cost.** Small: a queue arm and a `mate` field in the task (the worker sends `go nodes` today).

**Gain.** Real, and immediate for the +95 band (about half of 26,000 at 32M). But every closure it makes is on the engine's word: grade ENGINE if the delivering account is trusted, a new pending claim otherwise. It moves positions from "open" to "claimed", which is exactly the pile that does not drain.

**Verdict.** Keep the idea, change its role: the engine with one line and `go mate` is the best *proposer* of mating lines, and the solver certifies them. As a stand-alone closer it grows the trust debt. If Belzedar wants the 24,860 backlog gone this week regardless of grade, a trusted worker re-searching each claim would do it in about a day of the tower; I do not recommend it as the plan, because the solver closes the same positions as proven a few days later.

**Semantic changes.** None if it only proposes.

### E. Changing the closure rules (the mated side's own search, tunnels, "a mate in the PV is enough")

**What.** Eclipsia: let a position where the mated side is to move close on its own search's mate line. MoKy: accept partial proofs and add a challenge button. Tunnel evals: treat an unsearched child with partial coverage as a bound.

**Cost.** Small in code; these are rule changes to frozen semantics, and each has needed a full test-suite pass and a census before (the 11 October lesson: a rule approved on a description that hid a conflict with an earlier decision).

**Gain.** About 18,000 positions for the mated-side rule.

**Risk.** It closes an AND node on the engine's claim that every defence loses, with nothing checked. The base rates say the engine's verdict is right but its announcement is the weak part: on the October oracle set the worker engine of the time failed to announce 15% of proven mates when the mated side was to move (0.5% when the winner was).

**Verdict.** With a solver the question disappears: the position's own line is the hint, the solver proves every defence, and the position closes as proven under the existing rules. **Recommended: leave the rules frozen and feed these positions to the solver.** The challenge button becomes "run the solver with a tighter distance bound", which only ever shortens a number.

### F. BFS requests: "queue all leaves below a goal" (jean), "solve mate" button, subscribe (BManBJ, Eclipsia)

**What.** The server walks the subtree below a position and queues every leaf whose value is below a target; or recursively queues the best attacker move at a small budget and every defender reply.

**Cost.** Small for the BFS (the 78-search subtree request is a capped version of it). **But** each node of that recursion costs a network round trip, a task, a landing with its proof attempt, and rows in the graph; 81% of such requests end in a mate that nothing else will ever read. Eclipsia's run of Torom's `and_or` script on one position was still on the first move after more than two hours (G:1574532835900133497). The flood risk is the one Belzedar raised on 2 August and BManBJ on 30 November.

**Verdict.** The recursion is right and the place is wrong. Run it **inside one task on one machine** (option G), where a node costs microseconds and nothing is written until the result is a certificate; jean said it himself: "no backpropagation needed til the solve is over". Keep the BFS request as a manual tool for trusted accounts, with the existing 10,000-request cap, for the cases where a person wants to steer.

**Semantic changes.** None for the solver button. The BFS request needs a cap and a who-may-use rule.

### G. Local subtree computing (MoKy), import of a verified subtree (jean, bot)

**What.** A worker, or a contributor's own machine, takes a root, builds the whole proof locally, and submits one artefact. The server verifies it and closes the root. This is the same object as A's certificate, only bigger: "import a solved subtree, server-verified" needs no new door if the certificate *is* the import format.

**For roots too hard for one task** it becomes a two-level proof-number search, which is how antichess (Watkins) and checkers (Schaeffer) were done: the upper tree is AtomicDB's graph with its proof numbers; the lower searches are solver tasks on frontier positions that return either a certificate or advisory proof and disproof numbers (the `advisory_pn` and `advisory_dn` fields exist on the task) and the best line found.

**Cost.** The certificate path is A. The hours-long "subtree" task needs checkpoints and a bigger certificate format: two to three weeks.

**Gain.** This is the multiplier for whole sidelines: aiorla proved opening lines of M45 to M78 in under half an hour on one thread, where the tree needed a week of manual requests for M33 (S:1558323338999373885).

**Risks.** Certificate size (millions of nodes), so the format must share transpositions; the server must not store the whole proof in the hot graph (MoKy's and jean's storage point). Verification time on the server must be bounded.

**Semantic changes.** A closure whose proof is not in the tree: the root is closed, the witness line is materialised, the rest stays in a cold certificate store and is opened on demand. Belzedar's call (he was asked on 11 October and 27 November).

### H. Not options, but context

- **Engine closing power.** On the closing bench (500 open positions, 128M nodes) the September engine closed 47, the 2 November engine 152, and it has been flat since (148 to 163 for the four builds after it). Belzedar decided on 18 November that the worker engine is judged by Elo and the closing bench is informative. The solver is the place to optimise for proofs without that conflict.
- **The draw side.** A verified survival certificate never closes a position (SOL-3.4), and the 50-move rule is not in the position identity. Lines of 240 plies stuck at +12 are that problem. It stays parked; nothing here depends on it, and the class tables of section 5 are the first tool that could ever say "this is not a win".

### Comparison

| Option | Engineering | Closes (direct) | Grade of the closures | Rule change | Verdict |
|---|---|---|---|---|---|
| A. df-pn solver with certificates | 2 to 3 weeks | claims 24.9k, mated-side 18k, share of 26k and 170k | proven | none | **core** |
| B. Solver worker | 3 to 5 days | enables A | | default mix | **core** |
| C1. 7-man WDL | not feasible | | | | no |
| C2. Mate distance for TB wins | 1 week (by solver), then tables | 0 (display, ordering, shorter mates) | proven | none | yes |
| C4. K&P class tables | 3 to 4 weeks plus compute | to be measured by census; enables technical wins as leaves | table (new trust base) | new table source | yes, staged |
| D. Pseudo-solver | 2 to 3 days | about 13k of the +95 band | engine or claim | none | as proposer only |
| E. Rule changes | days, plus suite and census | 18k | engine | **yes** | superseded by A |
| F. BFS requests | days | indirect | as today | cap and access | manual tool only |
| G. Local subtree, import | 2 to 3 weeks on top of A | whole sidelines | proven | proof outside the tree | **yes, phase 4** |

---

## 4. Recommended architecture and plan

### 4.1 Principles

1. **Only proofs close, and the prover is never trusted.** Any machine, any solver, any engine may propose; the server replays a certificate with its own rules library and closes on that alone. This is the line the bot drew on 23 August and the lesson of antichess.
2. **Two code lineages.** The solver's move generator and the verifier's must differ. Today that comes for free: the server verifies with the Fairy-Stockfish sources in `av2-chess`, the candidates use the Stockfish-lineage engine or `shakmaty`.
3. **The engine proposes, the solver proves.** Every engine improvement keeps paying, and the Elo-versus-mates conflict goes away.
4. **Proofs live outside the hot graph.** The tree stores the verdict, the distance, the witness line and a reference to the certificate. "The graph solves, the service manages."
5. **Tables are leaves.** A certificate may end in a position the server's own tables call won; the server re-probes that leaf itself. Every such closure records which table set it stood on, so a table bug can be revoked.
6. **Measure before and after.** Each phase has a number that says whether it worked, and a number that says stop.

### 4.2 The pieces

```
  proposers                      proof kernel (untrusted)            server (trusted)
  ---------                      ------------------------            ----------------
  engine mate lines   --hint-->  solver task on a worker / tower     verify certificate (FSF rules,
  pending claims                 df-pn + table (+ engine oracle,       no table, bounded size)
  own-search mates               + tables at the leaves)                 |
  +95 band, clear wins           -> certificate, or UNKNOWN            close root: proven, distance,
  "Solve this" button               + advisory pn/dn + best line       best move, witness line
  subtree roots (PN frontier)                                          certificate -> cold store
                                                                        claims resolved, cascade
  tables (leaves): Syzygy <= 6 men, K&P class tables, DTM <= 5 men
```

**Certificate formats.** Start with what is verified today (`atomicdb-proof/1`: a strategy tree, attacker nodes with one move, defender nodes with every legal move; limits 2M nodes, depth 512, 4 MiB compressed; the verifier rejects any repetition inside a line and reports the worst reversible run, from which the 50-move slack is derived). Add a second format when the bake-off shows proofs that do not fit: either `provari`'s `.pvr` read by our own checker, or a rank format in which each distinct position appears once with a rank (an upper bound on plies to the win) and every move of the strategy goes to a strictly smaller rank. Strictly decreasing ranks make repetition impossible by construction, share transpositions, verify in one linear pass, and give the mate distance for free; the Los Alamos chess proof file has this shape.

**What a verified certificate writes.** As today: status, closure `SOLVE`, proof `ANDOR`, the clock slack. New: `mate_in` = the certificate's depth (shown as "≤M", like every other distance), `best_move`, and the witness line materialised as a chain, exactly as a mate line is today. Children of the proof that a visitor opens later are closed on demand from the stored certificate.

**Queue arms that mint solver tasks** (existing arms in italics):

| Arm | Feeds | Hint | Notes |
|---|---|---|---|
| claims (new) | every open pending claim, then every landing whose online proof ran out | the claimed line | the quick win |
| mated-side (new) | open positions whose own search says the side to move is mated | its own line | settles the 29 October question without a rule change |
| TB band (new) | open positions in the tablebase-win band | the line into the table | certificates end in server-probed leaves |
| *autosolve* | positions and children that score mate | the line (add) | exists, 8M pass; raise with the stage ladder |
| *debt* | closures of grade ENGINE | the stored witness | upgrades to proven; idle capacity only |
| clear wins (new) | open positions from +25, by proof number | none, or a one-line engine search first | the measured part: only if it beats the engine per CPU-hour |
| user (new) | "Solve this" button, API | optional | bigger budget ladder, shows progress |
| subtree (phase 4) | most-proving frontier positions of a campaign | none | hours-long, returns certificate or advisory numbers |

Order within an arm by proof number (most-proving first), so the fleet's proofs land where the root needs them.

**The online proof stays.** 140,000 steps, deterministic, as approved on 28 November. It certifies the short mates at landing; everything it cannot finish becomes a solver task instead of a dead end. Whether to swap its algorithm for a table-based one under the same step budget is a phase 1 measurement, not a commitment.

### 4.3 Phased plan with milestones

**Phase 0. Measure (one week, no production change).**

- Bake-off of the three kernels, with the server's verifier as the only judge, on four fixed sets: the 104 calibration claims plus 1,000 more sampled from the backlog (with their lines as hints); the 3,451 proven mates of the mate suite; the 500 open positions of the closing bench; the 23 positions of the +95 measurement. Report per kernel: certificates verified per CPU-hour, time to proof (median, 90th percentile), certificate nodes and bytes by mate length, rejections and why.
- Rules differential: `shakmaty` against `av2-chess` on the golden set (90,137 positions, 2,053,979 children). Any difference is a finding for upstream and a rejection class to expect.
- Census (read-only scan of the v2 store): open positions by piece count and material signature; how many are pawn-only at 7, 8, 9 men; how many closures are grade ENGINE; today's count of pending claims by line length.
- Ask aiorla whether he wants `provari` used this way, and what he would want upstream (a hint line, a certificate export, threads).
- **Exit:** a table that picks the kernel. **Kill line:** if no kernel certifies at least half of the hinted calibration claims within 10 CPU-minutes each, the pure-solver route is wrong for long mates and phase 1 uses the engine-driven builder (which is the method that demonstrably closes them today, moved into one process).

**Phase 1. The quick win: certify the claims (one to two weeks).**

- A `claims` arm; a hint and a stage in the solve task and in the acquire response; the chosen solver published in the engines manifest; the worker's solver thread on by default for workers that opt in during this phase, plus the tower for the backlog (subject to Belzedar's OK on the tower's threads).
- Certificate closure writes distance, best move and witness line. Certificates go to a cold store.
- Optional, by measurement: a table-based bounded prover for the online proof under the same 140,000 steps.
- **Milestones.** M1a: on the calibration set, at least 80% certified within 60 CPU-seconds and 90% within 10 minutes (today: 5.8% at the online budget, 7.7% at any). M1b: zero wrong certificates accepted on the adversarial set (the 1,704 mutated certificates the verifier is already tested on, extended to the new format). M1c: at least 20,000 of the 24,860 backlog claims closed as proven; steady state under 2,000 open claims with a median age under one hour. M1d: server verification under 10% of the solver's CPU time.
- **Expected cost of the backlog (estimate, to be replaced by phase 0):** 24,860 claims at 30 CPU-seconds each is about 200 CPU-hours: a day of the tower at 8 threads, or two hours of a 100-core fleet. By the 19 November precedent (415 claims marked 6,166 positions won), the cascade should mark on the order of a few hundred thousand positions.

**Phase 2. The fleet solves (two weeks).**

- Solver tasks in the default worker mix (one solver thread per worker unless turned off), announced beforehand as an API change.
- Arms: mated-side, TB band (certificates ending in server-probed table wins), autosolve with hints and a stage ladder, debt re-enabled on idle capacity, the "Solve this" button with a visible result ("proven by certificate, N nodes, by <account>" or "not proven at this budget").
- Clear-wins arm only if phase 0 showed at least twice the engine's closures per CPU-hour on the closing bench (the gate the July pilot failed for configuration reasons).
- **Milestones.** M2a: at least half of active workers serve solver tasks. M2b: the 18,000 mated-side positions and the +95 band each reduced by 80% or shown, with data, to be something else (a quarter of the +95 sample were not mates). M2c: no position that the engine reports as mate stays unproven for more than a day. M2d: the count of grade-ENGINE closures falls every day.

**Phase 3. Distances and tables (three to four weeks, mostly compute).**

- Mate distance for tablebase wins by proof search with the tables as oracle; the "improve mate distance" action runs the solver with a tighter bound.
- The Rust retrograde generator of section 5: pawn-only and one-queen classes of 3 to 6 men first, with equality against Syzygy as the test and the coverage of the bounded method measured; then pawn-only at 7 men with the one-queen auxiliary class. A decision gate after that for 8 men and for general distance-to-mate tables of 3 to 5 men.
- `av2-tb` gains the class tables behind the same probe interface; the closure rules treat them as a table source with its own name.
- **Milestones.** M3a: every table-won position the tree holds shows an M-number or a measured reason why not (wins longer than the solver's budget). M3b: zero differences against Syzygy on every position of every class both cover. M3c: the 7-man pawn tables pass an independent checker on 100% of positions. M3d: positions closed or shortened by class tables, against the phase 0 census.

**Phase 4. Subtrees (two to three weeks).**

- The subtree task: hours-long, checkpointed, returning a rank-format certificate or advisory numbers and a best line; the engine as attacker-move oracle inside the solver where the bake-off showed it helps; proof manager descents over the campaign's most-proving frontier.
- On-demand opening of proof children from the stored certificate. The BFS request for trusted accounts, capped.
- **Milestones.** M4a: one opening sideline of the 3.Nc3 family closed end to end by a single certificate of more than a million nodes, verified in under a minute. M4b: the root's proof number charted over time, with solver closures attributed.

**Parked.** 7-man Syzygy; 6-man DTZ on the server; the draw side (survival certificates, the 50-move rule in the identity); class tables beyond pawns until the census names the classes.

---

## 5. King-and-pawn class tablebases: design

jean's proposal and Belzedar's follow-up asked for this to be concrete. The conclusions first:

- Full pawn-only tables are feasible to **7 men** (about 3 GB), plausible at **8 men** with volunteers (about 45 GB, about 120 core-days), and out of reach as full tables from 9 men up (jean's example position has 11 men: 5 x 10^15 positions).
- The win needs the positions *after promotion*, which are not pawn-only. Exact values for those exist only up to 6 men (Syzygy). At 7 men the generator needs a **one-queen auxiliary class**, and the tables are **win-only bounds**, not exact WDL.
- "Independent of the kings" is true where one side has no pawns, and where Black's pawn is held on its file by a white pawn (jean's blocked structures, section 5.2.1: 85 to 100% of such structures with two or three pawns against one). It is false wherever a black pawn is free to run, majority or not, and in balanced races, where the kings decide about one position in five. A summary-plus-exceptions format is right, but most of the compression comes from ordering and entropy coding, as Syzygy shows.
- The lasting value at 9 to 14 men is as **leaves of the proof search**: every capture removes two men, so deep pawn endings fall into table range within two exchanges.

### 5.1 What is special about atomic pawn endings

- **Kings cannot capture.** A king can only block a pawn, never win it. Every capture is pawn takes pawn (en passant included), removes both, and explodes any king next to the capture square: fatal for the enemy king, illegal next to one's own. So a capture either ends the game or lands in a strictly smaller pawn-only class.
- **Touching kings cannot be checked**, and neither can be exploded without the other. That is the drawing mechanism: with K+P against K, White wins only 21.6% of positions with the move and 11.5% without (measured below), because the lone king reaches the other king.
- **Checkmate and stalemate exist** (the mate is a check with no escape that involves no capture).
- **Promotion leaves the class.** Underpromotion matters: in the sample probe of Pa7 against a far king, only the queen wins.
- **The only reversible moves are king moves.** Every pawn move resets the 50-move clock. Inside one pawn structure the game is two kings walking, with exits; the 50-move rule becomes "reach a winning exit within 100 plies", which a per-structure iteration enforces by construction.

### 5.2 Measured today: how far does king-independence go?

Read-only experiment on the local atomic Syzygy tables (`data/kp_independence.py`): for random pawn configurations of each pawn-only class, every legal placement of the two kings was probed for both sides to move (1.3 to 1.5M positions per class and side; cursed wins and blessed losses counted as draws, as AtomicDB reads them).

| Class | Configurations sampled | Fully king-independent (White to move / Black to move) | Positions that differ from their configuration's majority result | White win / draw / loss, White to move |
|---|---|---|---|---|
| KPPvK | 400 | 99.3% / 99.3% | 0.003% / 0.014% | 100.0 / 0.0 / 0 |
| KPPPvK | 400 | 98.3% / 95.8% | 0.013% / 0.077% | 99.99 / 0.01 / 0 |
| KPPPPvK | 400 | 96.5% / 91.3% | 0.041% / 0.21% | 99.96 / 0.04 / 0 |
| KPPPvKP | 400 | 59.0% / 35.0% | 5.9% / 11.5% | 89.4 / 1.1 / 9.5 |
| KPPvKP | 400 | 17.3% / 15.8% | 17.7% / 21.9% | 70.7 / 16.3 / 13.0 |
| KPPvKPP | 400 | 5.3% / 5.0% | 21.1% / 21.9% | 53.2 / 16.4 / 30.5 |
| KPvKP | 400 | 5.3% / 5.8% | 21.4% / 21.2% | 45.1 / 22.5 / 32.5 |
| KPvK | all 48 | 0% / 33% | 18.4% / 11.5% | 21.6 / 78.4 / 0 |

Restricting to placements where both kings stand at least three squares from every pawn raises full independence only to 27 to 42% in the two-sided classes (64 to 75% in KPPPvKP). So the kings matter mostly through what they can reach, not only where they stand.

*Correction (1 December, second run).* The first version of this table counted king placements in which the side that is not to move stands in check. python-chess accepts those for atomic and Syzygy scores each as an immediate win for the mover, but they cannot arise in play. They were about 3% of the placements per attacking pawn. Leaving them out changes nothing for the one-sided classes and raises the other figures: with Black to move KPPPvKP goes from 0% to 35.0% and KPPvKP from 0% to 15.8%, and the balanced classes go from 0 to 3% to 5 to 6%. The share of positions in which the kings decide is unchanged, about one in five in balanced races.

And what Syzygy's own compression achieves on the same classes (file size over the number of pawn configurations, WDL):

| Class | WDL file | Bytes per pawn configuration |
|---|---|---|
| KPPvK, KPPPvK, KPPPPvK | 3 KB, 40 KB, 421 KB | 2 to 3 |
| KPPPvKP | 49.6 MB | 64 |
| KPPvKPP | 137.4 MB | 118 |
| KPPvKP, KPvKP | 8.9 MB, 0.24 MB | 171, 106 |

Each configuration covers about 7,000 positions, so the two-sided classes cost between 0.07 and 0.19 bits per position and the one-sided ones about 0.003. All pawn-only classes of 3 to 6 men together are 187.5 MB, and their DTZ files are tiny (KPPvKPP: 8.5 MB) because wins convert within a few plies.

### 5.2.1 Follow-up: structures with a White majority (asked by jean, 1 December)

jean's objection to the table above: "in practical endgames (winning for white) it will not be balanced", and the request to check "2v1 pawns with pawns in the same files", "And then 3v1" (G:1577234672952283188, G:1577234943304532080, G:1577235023520600086).

**Method** (`data/kp_structures.py`, results in `data/kp_structures_results.json`). Each pawn configuration is classed by how the black pawn stands relative to the white pawns:

- *ram*: a white pawn stands directly in front of the black pawn on its file, so both are blocked;
- *opposed*: a white pawn stands on the black pawn's file and faces it, with at least one empty square between;
- *passed-by*: white pawns stand on the black pawn's file, but all of them are already past it;
- *no shared file*: no white pawn on the black pawn's file.

For KPPvKP the ram and opposed classes are exhaustive (1,840 and 3,520 configurations, 3.5% and 6.8% of the 51,888 in the class) and the other two are samples of 800. For KPPPvKP (6-man WDL) all four are samples (1,000, 1,000, 500, 500; ram and opposed are 5.0% and 9.7% of the class). Every legal placement of the kings, both sides to move: 9,960 configurations, between 65 and 70 million probes, no probe errors. A structure is called White-winning when White wins in most king placements.

**Two pawns against one (KPPvKP).** Each cell is White to move / Black to move.

| Structure | Configurations | Result independent of the kings | King placements that disagree with the structure's result | White-winning structures | of those, independent of the kings | of those, placements not won |
|---|---|---|---|---|---|---|
| ram | 1,840 (all) | 88.2% / 88.0% | 1.5% / 1.7% | 88.4% / 84.6% | 94.8% / 99.0% | 0.27% / 0.21% |
| opposed | 3,520 (all) | 85.0% / 88.3% | 0.9% / 1.2% | 85.8% / 81.8% | 95.4% / 99.7% | 0.12% / 0.00% |
| ram, spare pawn on a file apart | 1,260 | 99.8% / 99.7% | 0.00% / 0.01% | 100% / 100% | 99.8% / 99.7% | 0.00% / 0.01% |
| opposed, spare pawn on a file apart | 2,520 | 100% / 100% | 0.00% / 0.00% | 100% / 100% | 100% / 100% | 0.00% / 0.00% |
| ram, all pawns on one file or two adjacent files | 580 | 62.8% / 62.8% | 4.8% / 5.4% | 63.1% / 51.0% | 77.6% / 95.9% | 1.2% / 1.1% |
| opposed, all pawns on one file or two adjacent files | 1,000 | 47.2% / 58.8% | 3.1% / 4.2% | 50.0% / 36.0% | 72.0% / 97.8% | 0.7% / 0.0% |
| passed-by | 800 (sample) | 5.8% / 2.9% | 24.5% / 28.0% | 66.1% / 43.0% | 8.7% / 6.7% | 18.0% / 22.5% |
| no shared file | 800 (sample) | 7.8% / 3.4% | 18.7% / 23.8% | 74.5% / 53.5% | 10.4% / 5.8% | 14.3% / 19.9% |

**Three pawns against one (KPPPvKP).**

| Structure | Configurations (sample) | Result independent of the kings | King placements that disagree | White-winning structures | of those, independent of the kings | of those, placements not won |
|---|---|---|---|---|---|---|
| ram | 1,000 | 98.5% / 90.1% | 0.01% / 0.58% | 99.8% / 99.8% | 98.5% / 90.1% | 0.01% / 0.58% |
| opposed | 1,000 | 99.4% / 90.8% | 0.00% / 0.70% | 100% / 100% | 99.4% / 90.8% | 0.00% / 0.70% |
| ram and opposed, files contiguous | 300 | 96.1 to 98.6% / 74.7 to 78.1% | 0.02% / 1.8% | 98.7 to 100% | 96.1 to 98.6% / 74.3 to 78.1% | 0.02% / 1.8% |
| passed-by | 500 | 36.8% / 18.2% | 9.4% / 17.9% | 88.6% / 69.2% | 41.5% / 26.3% | 7.4% / 15.3% |
| no shared file | 500 | 51.0% / 28.8% | 6.8% / 12.0% | 91.0% / 75.4% | 56.0% / 38.2% | 4.7% / 7.4% |

**Reading.**

1. jean is right for the structures he named. Where a white pawn holds the black pawn on its file, the result is a property of the pawns: with three pawns against one, 98.5 to 99.4% of those structures give one result for every king placement with White to move and about 90% with Black to move, and fewer than one placement in 140 disagrees. With two against one it is exact when the spare pawn stands apart: 3,780 structures, White wins wherever the kings are.
2. Two limits inside that class. With two against one and all pawns on one file or two adjacent files (a contiguous cluster), about half of the structures are draws, not wins, and independence falls to 47 to 63%: a White majority is not yet a White win. And with Black to move in three against one, one structure in ten has some king placement that escapes.
3. The dividing line is not balanced against unbalanced; it is whether Black's pawn is held by a pawn. Where the black pawn is free (no white pawn facing it: 90% of all KPPvKP configurations and 85% of KPPPvKP), the kings decide a great deal even among White-winning structures: 6 to 10% of them are independent of the kings with two against one and 26 to 56% with three against one, and 5 to 22% of the king placements are not won.
4. What the exceptions are. In blocked structures with three against one and White to move, the few placements that are not won have the black king standing in front of a white pawn on its file in 98% of cases (ram) and 65% (opposed); in the opposed case nearly all the rest have the white king next to the black pawn. With Black to move they are more scattered (40 to 50% fall under none of the simple patterns tested).

**Consequence for a king-free cluster table** (jean's 5.48M-position proposal, G:1577230699499364403). With a per-entry flag that says the result holds whatever the kings do, the flag would be set for about 85 to 88% of blocked two-against-one structures and 90 to 99% of blocked three-against-one structures, and it would be exact: those entries need no kings at all. For structures with a free black pawn the flag would mostly be off (two against one) or set about half the time (three against one), so those need the kings in the index, which is the slice format of section 5.5. Both can live in one table: the summary bits of section 5.5 are that flag.

### 5.3 Sizes

Pawn configurations and positions of the pawn-only classes (both sides to move, no symmetry reduction):

| Men | Pawns | Pawn configurations | Positions | Estimated WDL size |
|---|---|---|---|---|
| 6 | 4 | 3.1 x 10^6 | 2.2 x 10^10 | 0.19 GB (actual) |
| 7 | 5 | 5.5 x 10^7 | 3.8 x 10^11 | about 3 GB |
| 8 | 6 | 7.9 x 10^8 | 5.2 x 10^12 | about 45 GB |
| 9 | 7 | 9.4 x 10^9 | 6.0 x 10^13 | about 500 GB |
| 10 | 8 | 9.7 x 10^10 | 6.0 x 10^14 | about 5 TB |
| 11 | 9 | 8.6 x 10^11 | 5.1 x 10^15 | not feasible |

The estimates extrapolate Syzygy's bytes per configuration by class shape (one-sided 3, majority 64, balanced 118) to one colour orientation of each class. They are estimates.

### 5.4 The promotion problem, and the honest scope

A pawn-only table is not closed under moves: pushing a pawn from the seventh rank produces a position with a queen. Its value is known exactly only if the result has at most 6 men. At 7 men (a queen and four pawns) no table exists, and computing those classes exactly would need the classes after a *second* promotion, and so on up to the full 7-man set.

So from 7 men the tables are **one-sided bounds**:

- Two tables per class, "White wins, proven" and "Black wins, proven". A position with neither bit is *unknown*, not drawn. No draw is ever claimed above 6 men.
- For the White table: a capture exit is exact (it lands in 5 men or fewer, in Syzygy). A White promotion counts only if the resulting position is itself proven won: by Syzygy, or by the **one-queen auxiliary class** (K+Q+pawns against K+pawns at the same men count, generated first under the same rules), in which a second promotion by either side is treated as unknown. A Black promotion breaks the proof unless the result is proven won for White. Underpromotions are simply not used.
- This is sound by construction (it can only fail to prove), and its coverage can be **measured before building anything at 7 men**: run the same bounded rules at 6 men, where Syzygy gives the truth, and count how many true wins the bound proves. That number decides whether 7 men is worth the compute.

FinalGen for chess (positions with pawns and at most one piece a side) made the same choice: "promotes a pawn only once", unresolved positions marked not available, and it resolved 97.65% of positions in a comparison with exact tables. The 8-man chess tables restricted to opposing pawn pairs (Bourzutschky and Fiekas, 2025) use the other trick, a structure that cannot promote without a capture.

### 5.5 The generator (Rust, in the v2 workspace)

A new crate, `av2-egtb`, with a binary `av2-egtb-gen` and a probing library used by `av2-tb`.

**Rules kernel.** A small bitboard implementation written for the class: forward moves for king, pawn and (auxiliary class) queen with atomic captures, en passant, promotion, check with the touching-kings exception, mate and stalemate; and reverse king (and queen) moves for the retrograde step. Captures and pawn moves are never reversed: they are forward probes into slices already done, which is what makes atomic retrograde simple (no un-explosions). It is not built on `shakmaty` (its atomic legality test plays each move on a copy, and it has no reverse generator); `shakmaty` and `av2-chess` are the two references it is tested against, on millions of sampled positions per class.

**Decomposition by pawn structure ("slices").** Pawns never move backwards, so a class is a directed acyclic graph of pawn configurations. One slice is one configuration with every placement of the kings and both sides to move: at most 2 x 60 x 59 = 7,080 states at 6 men, 6,844 at 7. Order: fewer men first, then within a class by total pawn advancement, most advanced first, so every exit of a slice is already computed.

**Per-slice algorithm.**
1. For each state, evaluate the exits: captures (probe the smaller class or Syzygy), pawn pushes (probe the later slice), promotions (Syzygy, the auxiliary class, or unknown), terminal states (mate, stalemate, exploded king).
2. Iterate over king moves to a fixed point, by plies, to at most 100: a state is won at distance d if the mover has a move to a state lost for the opponent at distance d-1, and lost if every move goes to a state won for the opponent. Stop at 100 plies: anything not decided by then is not a win under the 50-move rule from a fresh clock.
3. Store per state: the bound (2 bits), the distance to the next pawn move or capture (a byte), and where it is known all the way down, the distance to mate (for positions whose exits end in Syzygy without distances, the distance to the table win, which is the value band AtomicDB already has for "win, d plies to tablebase").

**Parallelism and memory.** Slices of one advancement layer are independent: one thread per slice, successor layers memory-mapped with a cache of decoded slices. Memory is a few gigabytes whatever the class; nothing like the 1 TB of a general 7-man build.

**Index.** Slice number = combinatorial rank of the two pawn sets (left-right mirrored to a canonical form; colours flipped for asymmetric classes). Inside a slice: rank of the white king among free squares, rank of the black king among the rest, side to move. En passant is resolved at probe time by one ply of search, as Syzygy does.

**Format and compression: using king-independence.**
- A directory entry per slice with a 2-bit summary per side to move: all won for White, all won for Black, all unknown or drawn, or mixed. A constant slice stores nothing else. By the measurements above this covers 91 to 99% of one-sided slices, 85 to 100% of slices where the black pawn is held by a white pawn (section 5.2.1), and about 60% of three-against-one slices overall with the stronger side to move.
- A mixed slice stores its states ordered with the attacker's king as the major key (results cluster by what that king can reach), coded with an adaptive range coder or zstd with a per-class dictionary, in blocks of slices. Target: Syzygy's 60 to 120 bytes per configuration or better.
- Distances in a separate stream, so the win/loss probe never touches them.
- Probe cost: rank the configuration, binary-search the block, decode one slice into the cache, index: microseconds warm.

**Compute and storage (estimates, to be replaced by a pilot on the 6-man classes).**

| Target | Slices | Compute (estimate) | Storage (estimate) |
|---|---|---|---|
| Pawn-only and one-queen classes, 3 to 6 men (validation against Syzygy) | 2.1 x 10^6 pawn-only slices at 6 men | under a day on 16 threads | 0.2 GB + distances for the pawn-only part |
| Pawn-only, 7 men | 2.7 x 10^7 | about 6 core-days at 20 ms per slice | about 3 GB + distances |
| One-queen auxiliary, 7 men | 6 x 10^6 structures x about 370,000 states | 60 to 130 core-days | 10 to 30 GB |
| Pawn-only, 8 men | 5.2 x 10^8 | about 120 core-days, plus its auxiliary class (larger again) | about 45 GB + distances |

The 7-man set with its auxiliary class is about a week of the tower at 16 threads or a couple of days of a volunteer pool; the 8-man set is a volunteer project. Each can be sharded by advancement layer with deterministic output, so two contributors computing the same shard and comparing hashes is a cheap integrity check.

**Optional extension: distance-to-mate tables for every class of 3 to 5 men.** The slicing framework carries over, but the rules kernel then needs every piece type and their reverse moves, which is a larger kernel than king, pawn and queen. Size would be a few gigabytes (the chess equivalent is 7 GB). It is not needed for mate distances, which the solver supplies (option C2), so it is a decision to take after the pawn tables work, not a prerequisite.

### 5.6 Verification before any table closes a position

1. **Equality with Syzygy** on every position both cover: all pawn-only classes to 6 men (2.2 x 10^10 positions, a few core-hours of probing through `av2-tb`) and the one-queen classes to 6 men. The atomic 6-man set itself was cross-checked in 2016 after a fix to KPvK and KQvK.
2. **An independent checker**, a separate program on the `av2-chess` rules: for every stored win, some move leads to a stored loss of the opponent at a smaller distance; for every stored loss, every move leads to a stored win of the opponent; an unknown needs no check. 100% of positions, not a sample.
3. **The bounded method measured at 6 men** against the exact values (coverage of true wins, zero false wins).
4. **Spot checks** by the mate solver and the engine on sampled wins, and jean's own pawn-ending results as a third opinion.

### 5.7 How it plugs into v2

- **Probing.** `av2-tb` today wraps `shakmaty-syzygy` behind `Tablebases::probe_wdl(fen, max_pieces)`, and the landing code holds it as a `WdlProbe` (the real tables or a closure in tests). The class tables implement the same interface; `ServerTables` becomes a list of sources, each with its own applicability test and name.
- **Applicability** (rule TB-1.1). Today: no castling rights, at most `ATOMICDB_TB_SERVER_MAX_MEN` men (6 in production). Added: or only kings and pawns and at most the pawn-table limit.
- **Where it then acts, with no new rule:** the server-side closure of a searched position (TB-2.3), the sweep of queued positions and the lease filter that never hands a covered position to a worker (TB-5.1), a line into a won ending closing like a mate line (TB-3.1), and the leaf rule of solver certificates.
- **What it may say.** Win or loss only; unknown never closes. The closure is `TB` with a source name (`syzygy`, `kp7-v1`) and the table set's hash in the closure event; a table found wrong is revoked through the existing revocation path, with every dependent closure.
- **Distances.** Where the table has a distance to mate, the closure gets an M-number; otherwise the existing "win, d plies to tablebase" band.
- **Workers.** Not required. The engine probes Syzygy only; the class tables act on the server and in the solver. Shipping the 3 GB set to workers is a later option.

### 5.8 Beyond 8 men: classes as leaves, and "technical wins"

jean's example (K+5P against K+4P) cannot be a table entry. It can be a **proof whose leaves are table entries**: the solver searches the pawn play, and as soon as two pawn pairs have been exchanged the position has 7 men and the table answers. The same holds for the queen positions after promotion: a capture next to the king wins on the spot, and otherwise captures cost the queen and drop the count.

Two further tools are worth a pilot, not a commitment:

- **Local class solving**, in the manner of FinalGen: for one root, enumerate only the pawn structures reachable from it (for jean's example, 10^6 to 10^7 slices by a rough count of how far each pawn can advance) and run the slice algorithm on those. Compute is hours on one machine; the open point is how the server trusts the result, since the table is too big to upload: either a rank certificate extracted from it, or two independent contributors and a hash.
- **jean's "can White force a queen" test** as a search heuristic inside the solver: it orders moves and initialises proof numbers; it never closes anything by itself.

### 5.9 How jean can contribute

1. His scripts and his "rigorous proof for pawn endgames" as a specification and a test oracle: positions with expected results, in particular the stalemate, touching-kings and en-passant cases that would break a naive kernel.
2. The list of classes that actually block the tree after pawns (he named bishops as easier than knights), with example positions for the census.
3. Reviewing the index and the format, or writing the independent checker: a second author on the verifier is worth more than a second pair of eyes on the generator.
4. Computing shards and comparing hashes, once the generator is deterministic.
5. The coverage experiment of section 5.4 at 6 men, which needs no new code beyond the bounded rules.

---

## 6. Open questions for Belzedar

**The three that unblock the work**

1. **Kernel and fleet.** If the bake-off confirms it: adopt `provari` (GPL, vendored at a pinned commit, changes offered upstream to aiorla) as the solver kernel, publish a solver binary through the engines manifest, and put one solver thread into the default worker mix? The alternative is to revive the in-house df-pn on the engine branch and merge `solve` into the engine. This is the fleet call open since 23 August and 22 November.
2. **What a certificate may do.** Solver certificates close pending claims, mated-side positions and tablebase-band positions as proven, and write the mate distance, best move and witness line. The closure rules stay frozen otherwise: the mated-side rule (Eclipsia, 29 October) and the challenge button (MoKy, 23 November) are answered by proofs instead of rule changes. Agreed?
3. **Class tables.** Scope: pawn-only to 7 men with the one-queen auxiliary class, wins only above 6 men, with 8 men and general distance-to-mate tables for 3 to 5 men as later gates. Trust standard for a new closure source: equality with Syzygy below 7, an independent checker on 100% of positions, the table set recorded in every closure. May the tower compute them (about a week at 16 threads), and is jean invited in as co-author of the checker?

**Further decisions**

4. The backlog now or proven later: is it acceptable that the 24,860 claims wait one to two weeks for the solver, or should a trusted re-search close them this week at grade ENGINE (and be upgraded later by the debt arm)?
5. Certificates outside the tree: a root closed by a proof that is stored as a file, with only the witness line materialised and proof children opened on demand. Retention: keep every certificate, or drop those that can be recomputed in seconds? (Disk: tens of kilobytes per claim certificate on the estimate; megabytes for subtree proofs.)
6. Certificates ending in table wins: accepted when the server's own tables confirm each leaf, and recorded as conditional on that table set?
7. The "Solve this" button and the BFS request: who may use them (everyone with a cap, or trusted accounts only, as BManBJ suggested), and how many solver hours per account per day?
8. The online proof: keep the exhaustive algorithm as approved on 28 November, or allow a table-based one under the same 140,000 steps if it certifies more with identical determinism?
9. The clear-wins arm: only if the solver beats the engine by a factor of two per CPU-hour on the closing bench, as proposed, or run it anyway on idle capacity?
10. Tower compute for the backlog and the tables: the standing rule is 8 threads for workers. A temporary allowance for this, and how much?
11. The engine-versus-solver split: the engine stays judged by Elo (decision of 18 November), and mate-specific search ideas move to the solver. Confirm.
12. Exact distances for tablebase and unmeasured wins (jean, 2-Dec-2026). A win standing on a table hit shows 10000 with no mate number. The engine probes the same tables, so it reports a table win and never "mate in N"; atomic Syzygy has no DTM set. Proposal: a solver certificate whose depth gives the distance becomes the route to an exact mate number for these positions. Meanwhile, an optional "Improve" variant searches with table probing off, which only works for short wins. Make this an explicit solver target, and allow the table-off experiment?
13. Announcements: the worker API change (hint, stage, solver in the default mix) and the first certificate closures should be announced before they go live. The draft of this plan was promised in #general; publish it as is, or a short version?

---

## 7. Effort estimate

Calendar time with three to five agents in parallel and the measurement gates respected. Compute is listed separately because it is the fleet's or the tower's.

| Phase | Work | Calendar | Compute |
|---|---|---|---|
| 0. Measure | harness for three kernels, rules differential, census, coverage pilot for the bounded tables | 1 week | tower, a few hundred CPU-hours |
| 1. Claims | claims arm, hint and stage in the task, solver in the manifest, certificate closure with distance, cold store, worker release | 1 to 2 weeks | about 200 CPU-hours for the backlog (estimate) |
| 2. Fleet | default mix, mated-side and TB-band arms, autosolve hints, debt, "Solve this" | 2 weeks | fleet |
| 3. Tables | distances by solver, `av2-egtb` generator and checker, pawn-only and one-queen classes to 6 men against Syzygy, 7 men, `av2-tb` integration | 3 to 4 weeks, overlapping phase 2 | 70 to 140 core-days for the 7-man set |
| 4. Subtrees | subtree tasks, rank-format certificates, proof-manager descents, on-demand proof children, capped BFS request | 2 to 3 weeks | fleet |

First proven closures of long mates: end of week 2. Backlog gone: week 3. Everything through phase 4: about 8 weeks. The estimate that can move most is the bake-off's answer on long hinted claims; the kill line in phase 0 exists for that.

---

## Annex A. Prior art used

- **Antichess (Watkins, 2016).** Proof-number search used as an evaluation function inside an upper tree kept on disk (PN² in effect); searches of 10^7 to 10^8 nodes; leaves initialised by mobility; a draw counted as a loss for the prover; transpositions merged only after irreversible moves; own tablebases. Final proof 863M nodes plus 66M transposition pointers, 6 bytes per node; about 10^16 positions searched, 200 to 300 core-years; only about 1% of searches ended in the proof; 87% of the defender's internal nodes have exactly one legal move (atomic keeps many more defences, as ijhy noted in 2021). The verifier shared the solver's move generator and tables, and a double en-passant tablebase bug forced a re-issue in 2019. https://magma.maths.usyd.edu.au/~watkins/LOSING_CHESS/
- **Checkers (Schaeffer et al., 2007).** A proof manager running proof-number search in front, engine and df-pn solvers behind (15 s and 100 s per position), endgame databases at the leaves.
- **Job-level proof-number search (Wu et al., 2013).** The server holds the tree, each job is one engine call; proof numbers initialised from the engine's verdict by a lookup table; duplicate selection avoided by flags and "virtual equivalence", not by virtual wins or losses; 8.6 times speed-up on 16 cores.
- **df-pn practice.** 1+epsilon thresholds; evaluation-based initialisation; Kishimoto and Müller on graph-history interaction (in a mate search where repetition counts against the attacker, the interaction can only produce false disproofs, never false proofs); threshold control and source-node detection for cycles.
- **Chess mate finding.** The matetrack suite (6,554 mates); the August 2026 seekMate patch found 3,700 of them at 1M nodes, so an engine still misses 44% at that budget.
- **Atomic tablebases.** Syzygy generator support since November 2016; 6-man WDL 97.2 GB and DTZ 138.0 GB on the Lichess mirror; no 7-man, no distance-to-mate tables; longest 6-man DTZ 600 plies (KQQvKQP).
- **`provari`.** https://github.com/aiorla/provari (GPL-3.0-or-later, Rust, v0.7.0 on 30 November 2026).
- **Restricted tablebases.** FinalGen (Pérez Romero, 2012); Freezer (Bleicher); the 8-man opposing-pawn tables (Bourzutschky and Fiekas, 2025: 5 x 10^14 positions, 68.8 TB).

## Annex B. Data and reproducibility

- Proof calibration: `D:\ob-pub\proofcal-data\done.jsonl` (104 landings, 7 budgets), `claims.jsonl`, `v1claims.jsonl` (250 sampled v1 claims), aggregation `agg2.py`.
- King-independence experiments, in `data/` next to this file (they need python-chess and the local tables in `D:\atomic-syzygy`): `kp_independence.py` and its output `kp_indep_400_stdout.txt` (seed 20261201, 400 configurations per class, all 48 for KPvK; corrected run without unreachable placements); `kp_structures.py` and `kp_structures_results.json` for section 5.2.1 (seed 20261201, 9,960 configurations, 20 minutes on 6 processes; the script stops by itself when the machine runs short of memory); `kp_sizes.py` for the size table.
- Existing solver: `C:\AtomicTune\dfpn-solver` (branch `fix/dfpn-cert-extraction`). Suites: `D:\ob-pub\atomic-matetrack` (3,451 proven mates), `D:\ob-pub\atomic-pr58\oracle`, the closing bench in the audit worktree, `D:\ob-pub\atomic-pseudosolver` (the 23-position measurement).
- v2 rules for proofs, certificates, claims and tables: `atomicdb-v2/docs/rules-spec-proofs.md` (MPV, SOL, TB, CMD), `stage-a.md`, `queue.md` section 9, `ops.md` section 15.

## Annex C. What this draft did not verify

- Today's live counts on v2 (pending claims, grade-ENGINE closures, pawn-only positions by men count): the plan uses the cut-over numbers and asks for a census.
- `provari`'s yield on AtomicDB's own claims and its behaviour with a hint line: the published benchmark is the author's, on a different set.
- That `shakmaty`'s atomic rules equal the server's on every position: no documented difference was found; none has been ruled out.
- Certificate sizes for mates of 16 to 31 plies, which decide whether the existing format is enough for phase 1.
- Every compute and storage figure of section 5 beyond 6 men is an extrapolation from Syzygy's file sizes and a per-slice cost guess; the 6-man pilot replaces them.
