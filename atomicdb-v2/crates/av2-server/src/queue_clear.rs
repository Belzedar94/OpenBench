//! "Clear my queue" as a run of writer inputs.
//!
//! One `Input::ClearQueue` for a whole queue logs every withdrawn request
//! in one record: 40,000 of them made 24.5 MB, over the 16 MB a log frame
//! holds (`av2_store::log::MAX_FRAME`), so the writer refused it and
//! nothing was withdrawn (2-dec).  The site sends `ClearQueue` with
//! `max = CLEAR_CHUNK` again and again until nothing of the account waits.
//! Each input commits on its own (atomically); when one fails after others
//! went through, the answer says how many went and how many are left,
//! never that the queue is clear.

use av2_queue::{Input, Ms, Output};

/// More inputs than a full queue can need (the trusted cap is 50,000, so
/// 25 chunks of 2,000): a stop for a queue that somehow keeps refilling.
pub const MAX_CHUNKS: u32 = 1_000;

/// What a chunked clear did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClearReport {
    pub withdrawn: u64,
    pub handed: u64,
    /// Waiting requests still in the queue when it stopped (0 when done).
    pub left: u64,
    /// Inputs the writer committed.
    pub inputs: u32,
    /// Why it stopped with `left > 0`.
    pub error: Option<String>,
}

/// Clear `account`'s waiting requests `chunk` at a time through `submit`
/// (one writer input each, `now()` read per input).  `Err` only when the
/// first input fails (nothing changed); a later failure is a partial
/// `Ok` with `error` set.
pub fn clear_in_chunks(
    account: &str,
    chunk: usize,
    mut now: impl FnMut() -> Ms,
    mut submit: impl FnMut(Input) -> Result<Output, String>,
) -> Result<ClearReport, String> {
    let chunk = chunk.max(1);
    let mut r = ClearReport::default();
    loop {
        let fail = match submit(Input::ClearQueue { now: now(), account: account.to_string(), max: Some(chunk) }) {
            Ok(Output::Cleared { withdrawn, handed, remaining }) => {
                r.withdrawn += withdrawn as u64;
                r.handed += handed as u64;
                r.left = remaining as u64;
                r.inputs += 1;
                if remaining == 0 {
                    return Ok(r);
                }
                if withdrawn + handed == 0 {
                    "the queue did not get shorter".to_string()
                } else if r.inputs >= MAX_CHUNKS {
                    format!("stopped after {MAX_CHUNKS} rounds")
                } else {
                    continue;
                }
            }
            Ok(other) => format!("unexpected writer answer {other:?}"),
            Err(e) => e,
        };
        if r.inputs == 0 {
            return Err(fail);
        }
        r.error = Some(fail);
        return Ok(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake writer over `waiting` requests that fails input `fail_at`
    /// (0-based) without changing anything, as a refused frame does.
    fn writer(mut waiting: usize, fail_at: Option<u32>) -> impl FnMut(Input) -> Result<Output, String> {
        let mut n = 0u32;
        move |input| {
            let Input::ClearQueue { max: Some(max), .. } = input else { panic!("{input:?}") };
            let i = n;
            n += 1;
            if Some(i) == fail_at {
                return Err("Busy(\"frame too large\")".into());
            }
            let take = waiting.min(max);
            waiting -= take;
            Ok(Output::Cleared { withdrawn: take, handed: 0, remaining: waiting })
        }
    }

    #[test]
    fn more_than_one_chunk_is_cleared_entirely() {
        let r = clear_in_chunks("t", 2_000, || 1, writer(40_000, None)).unwrap();
        assert_eq!(r, ClearReport { withdrawn: 40_000, handed: 0, left: 0, inputs: 20, error: None });
    }

    #[test]
    fn an_empty_queue_is_one_input() {
        let r = clear_in_chunks("t", 2_000, || 1, writer(0, None)).unwrap();
        assert_eq!((r.withdrawn, r.left, r.inputs, r.error), (0, 0, 1, None));
    }

    #[test]
    fn a_later_failure_is_reported_as_partial() {
        let r = clear_in_chunks("t", 2_000, || 1, writer(5_000, Some(2))).unwrap();
        assert_eq!(r.withdrawn, 4_000);
        assert_eq!(r.left, 1_000);
        assert_eq!(r.inputs, 2);
        assert!(r.error.as_deref().unwrap().contains("frame too large"));
    }

    #[test]
    fn a_first_failure_changes_nothing_and_is_an_error() {
        assert!(clear_in_chunks("t", 2_000, || 1, writer(5_000, Some(0))).is_err());
    }

    #[test]
    fn a_queue_that_does_not_shrink_stops() {
        let stuck = |_: Input| Ok(Output::Cleared { withdrawn: 0, handed: 0, remaining: 7 });
        let r = clear_in_chunks("t", 2_000, || 1, stuck).unwrap();
        assert_eq!((r.inputs, r.left), (1, 7));
        assert!(r.error.is_some());
    }

    #[test]
    fn every_input_is_bounded_and_reads_the_clock() {
        let mut clock = 0;
        let mut seen = vec![];
        let r = clear_in_chunks(
            "t",
            3,
            || {
                clock += 1;
                clock
            },
            |input| {
                let Input::ClearQueue { now, max, .. } = input else { unreachable!() };
                seen.push((now, max));
                let left = 7usize.saturating_sub(3 * seen.len());
                Ok(Output::Cleared { withdrawn: 3.min(7 - 3 * (seen.len() - 1)), handed: 0, remaining: left })
            },
        )
        .unwrap();
        assert_eq!(seen, vec![(1, Some(3)), (2, Some(3)), (3, Some(3))]);
        assert_eq!((r.withdrawn, r.left), (7, 0));
    }
}
