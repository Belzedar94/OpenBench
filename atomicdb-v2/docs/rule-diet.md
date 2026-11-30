# The rule diet: rules that read text

Promised after the cut-over (v2.1 item 2) and approved by the owner on
30-Nov-2026 (Discord, 21:08 UTC): "replace the rules that read text with
numbers the tree already has where the result doesn't change"; what would
change values is listed for the owner, with an example and a measurement.

The stored text of a position is three blobs: `last_analysis` (the showcase:
the engine lines of the search the page stands behind, JSON),
`analysis_passes` (the pass history, JSON) and `won_line` (the mate line of
a `MATE_PV` closure, moves separated by spaces).  This file lists every rule
that reads them, what it reads, and what it reads now.

## 1. Done: the hot paths read numbers (same result by construction)

Two value rules read text on every climb.  Each now reads a 16-bit word of
the ext record that the **store derives from the blob when it writes it**
(`Ext::showcase_word`, `Ext::witness_word`, in the 4 bytes the record had
reserved for this; `av2_model::record::derived`, `av2_rules::derived`,
`Batch::put_ext`).  The word is a function of the blob, so the result cannot
change; a record whose word is 0 (written before this change, or by a graph
that does not derive) is read from the text as before, and gets its word the
first time the store writes the record again (every climb that rewrites its
backed value does), so production fills them in as it runs.  The text is
still read where a rule needs more than the number, which is rare:

| Rule | Hot path | Number now | Text still read when |
|---|---|---|---|
| BKD-4.1 showcase bound | every row of a backed level with a gap (not expanded, or a child uninformed or a floor), and every row the loop rules value on a line (LOOP-2.2) | `showcase_word` (the bound, or "no bound") | a child is a floor whose value beats the bound: BKD-3.3 then needs the moves heading the lines (BKD-3.2) |
| DTM-4.1 own witness | every `MATE_PV` position the cascade's distance refresh (DTM-1.1, DTM-2.1) or the repetition check's support walk (DTM-3.1) touches | `witness_word` (the line's length in plies) | the own witness sets the best move (DTM-1.1 when no child gives the distance and it changed; DTM-2.1 when the stored move was excluded) |

Not moved (the pointer-loop rules, LOOP-3.1/4.1, value a ring's members with
children they rebuild; they keep reading the full showcase, and they are
rare).

Tests: `crates/av2-rules/tests/derived_words.rs` (properties: the word is the
text's bound on random showcases; the ascent with and without the loop rules
ends in the same state, with the same events and purchases, whether the graph
derives the words or not; the distance refresh is the same; the derivation
follows its blob).  `TestGraph` derives the words like the store, so every
rules test now runs the number path; `Fixture::forget_derived_words` gives the
text path.  The store digest leaves the words out (they are derived).

## 2. Kept: rules whose job is the text itself

| Rule | Reads | Why it stays |
|---|---|---|
| EXP-2.3 showcase arbitration, EXP-2.4 pass history | `_budget` and the number of current lines of the stored showcase | it decides which text the page keeps; it is the cold layer's own housekeeping, once per landing |
| CLM-2.1 `seed_arbitrates` | `_budget` of the stored showcase | once per landing, same field as EXP-2.3 (see 3.3 for the number that could replace it) |
| MPV-6 Verify PV walk | the current lines' PVs | it walks the engine's line itself |
| PN-2 solve gate features | the first line's PV (reversible moves, branching) | it measures the line; a heuristic on whether to try a proof, never a value |
| CMD-2 `recertify_mates` | the showcase, to recover a lost witness | it recovers text from text |
| VIEW-*, API, web | everything | display |

## 3. Alternatives that would change values (not done: the owner's call)

Each replaces text with a number the tree already has, with no new field.
Measured on production with `av2-impact` (read-only, beside the writer; the
numbers below are the sample's counts scaled to the store).

### 3.1 Drop the showcase bound (BKD-4.1/4.3, BKD-3.3)

Without the multipv certificate a row with a gap is decided on partial
coverage: the directional guard keeps the row's own eval unless a child beats
it, and floors are never refused.  Example: a row whose showcase has two
lines (+40, +12) and a third, unsearched move whose borrowed floor reads +300
would back +300 through the floor (the case #62 fixed); with the bound it
keeps the lines' value and buys a search of that move.  **Measured:** see the
PR's comment (`showcase_bound_dropped`).

### 3.2 Own witness = stored `mate_in` (DTM-4.1)

`mate_in` is `min(own witness, 1 + shortest child)`, so it equals the line
length until a child gives a shorter mate.  Reading `mate_in` instead of the
line would make the distance unable to grow back when that shorter child is
revoked (v1 test `test_the_witness_comes_back_when_the_short_child_goes_away`
would fail): a stale, too-short mate distance.  **Measured:**
`own_witness_as_mate_in`.

### 3.3 Showcase `_budget` = the queue's deepest completed search (CLM-2.1, EXP-2.3)

`Ext::searched_nodes()` (the deepest completed search folded out of the
queue) is a number the record already has.  It differs from `_budget` when
the showcase pass ran with a mate stop (`_budget` is the task's budget), was
a free or visitor search, or when the queue has not folded the task.  A
different budget changes which pass keeps the page, whether a pass's eval is
discarded as shallower (EXP-2.6) and whether claims are refreshed.
**Measured:** `showcase_budget_as_searched_nodes`.

### 3.4 Claimed mate = the eval's mate band (PRI-5.4, scheduling only)

The queue sizes a short-mate budget from the first line's `mate`; the row's
`eval_cp` usually holds the same mate in its band.  It differs after a
restricted or shallower pass (the eval is not written, the showcase may be).
Only budgets change, never a value.  **Measured:**
`first_line_mate_as_eval_band`.
