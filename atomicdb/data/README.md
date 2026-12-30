# Atomic opening catalogue

`atomic_openings_v1.json` is a deterministic, static catalogue of factual
Atomic opening name/position associations. Serving a name is a read-only
position-key lookup.

The committed artifact contains:

- every legal Encyclopedia of Atomic Openings (EAO) record;
- 31 separately audited modern canonical names and community aliases,
  including the named The House theory index and dedicated studies; and
- when supplied to the compiler, ATOMIX names as lower-priority
  `legacy_alias` evidence.

Display precedence is:

`canonical` > `canonical_candidate` > `community_alias` > EAO `legacy` >
ATOMIX `legacy_alias`.

Lower-priority names and every factual evidence URL/label/hash remain attached
to the position. Source commentary is not copied.

Opening recognition is exact-position-only. Transpositions to a named Atomic
position work, but an unnamed continuation does not inherit an ancestor's
label. Orthodox opening catalogues are not an authority: a name must be
attested specifically for Atomic chess under
[`docs/atomicdb-opening-authority.md`](../../docs/atomicdb-opening-authority.md).

The names people propose and vote for are not here: they live in the site's
database.

The program that built and checked this file (`atomicdb/openings.py`) left the
repository on 30-Dec-2026; commit 9293d343 is the last one with it.
