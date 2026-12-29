//! The rule diet (docs/rule-diet.md): the numbers the value rules read on
//! every climb, derived once from the text blobs when they are written.
//!
//! Two rules read text on hot paths:
//!
//! - BKD-4.1 the showcase bound, read for every row of a level with a gap
//!   (not expanded, or a child uninformed or a floor), parsed from the
//!   `last_analysis` JSON;
//! - DTM-4.1 the own witness, read for every `MATE_PV` position the
//!   cascade's distance refresh (and the repetition check's support walk)
//!   touches, parsed from the `won_line` text.
//!
//! Both become a 16-bit word of the ext record (`Ext::showcase_word`,
//! `Ext::witness_word`, encoding in `av2_model::record::derived`), which the
//! store derives from the blob in `Batch::put_ext` whenever the blob
//! reference changes (or the word is not derived yet).  The result is the
//! same by construction: the word is a function of the blob, and a reader
//! that finds 0 ("not derived": a record from before the words, or a graph
//! that does not derive them) parses the text as before.  The text is still
//! read, only where a rule needs more than the number:
//!
//! - the moves heading the showcase lines (BKD-3.2), only when a floor child
//!   beats the bound (BKD-3.3 then needs to know whether its move is one of
//!   them);
//! - the first move of the witness line, only when the own witness gives
//!   the distance and the best move has to be set from it (DTM-1.1, DTM-2.1).

use crate::backed::{ChildValue, Showcase, showcase_from_graph, showcase_of};
use crate::conv::better_for_mover;
use crate::read::won_line_of_text;
use av2_model::record::derived::{NOT_DERIVED, bound_of, bound_word, witness_word};
use av2_model::{BlobRef, Ext, GraphRead, PosId};

/// The showcase word of an `analysis` blob (BKD-4.1).
pub fn showcase_word_of(bytes: &[u8]) -> u16 {
    let show = match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(v) => showcase_of(Some(&v)),
        Err(_) => Showcase::default(),
    };
    bound_word(show.bound)
}

/// The witness word of a `won_line` blob (DTM-4.1).
pub fn witness_word_of(bytes: &[u8]) -> u16 {
    witness_word(won_line_of_text(&String::from_utf8_lossy(bytes)).plies)
}

/// What the store does in `put_ext`: derive the words of `ext` that its
/// blobs call for, given the record it replaces (`old`, default when new)
/// and a way to read blobs (the batch's own included).  A word is derived
/// again when its blob reference changed or it is not derived; it is 0 when
/// there is no blob or the blob cannot be read (readers then read nothing,
/// or the text, as before).
pub fn derive_words(ext: &mut Ext, old: &Ext, blob: &dyn Fn(BlobRef) -> Option<Vec<u8>>) {
    if ext.analysis.is_none() {
        ext.showcase_word = NOT_DERIVED;
    } else if ext.analysis != old.analysis || ext.showcase_word == NOT_DERIVED {
        ext.showcase_word = blob(ext.analysis).map(|b| showcase_word_of(&b)).unwrap_or(NOT_DERIVED);
    }
    if ext.won_line.is_none() {
        // Without a line the word may hold a proof's length (`read::proof_length`).
        if !old.won_line.is_none() {
            ext.witness_word = NOT_DERIVED;
        }
    } else if ext.won_line != old.won_line || ext.witness_word == NOT_DERIVED {
        ext.witness_word = blob(ext.won_line).map(|b| witness_word_of(&b)).unwrap_or(NOT_DERIVED);
    }
}

/// BKD-4.1 / BKD-3.2 for one row of a level with a gap: the bound from the
/// derived word, and the moves heading the lines from the text only when a
/// child is a floor that beats the bound (the only case BKD-3.3 reads them).
/// The same [`Showcase`] as `showcase_from_graph` wherever the rules look:
/// with no bound the lines are empty in both; with a bound and no floor
/// above it, `beats_certificate` is false whatever the lines.
pub fn showcase_for_row(g: &dyn GraphRead, id: PosId, kids: &[ChildValue], stm_white: bool) -> Showcase {
    let Some(ext) = g.ext(id) else { return Showcase::default() };
    if ext.analysis.is_none() {
        return Showcase::default();
    }
    match bound_of(ext.showcase_word) {
        None => showcase_from_graph(g, id),
        Some(None) => Showcase::default(),
        Some(Some(bound)) => {
            let floor_above = kids.iter().any(|c| c.floor && c.value.is_some_and(|v| better_for_mover(v, bound, stm_white)));
            if floor_above { showcase_from_graph(g, id) } else { Showcase { bound: Some(bound), lines: Vec::new() } }
        }
    }
}
