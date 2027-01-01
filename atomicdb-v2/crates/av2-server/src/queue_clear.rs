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

use crate::Service;
use crate::pipeline::{PipelineInput, PipelineOutput};
use crate::selector::QueueLook;
use av2_queue::{Input, Ms, Output, Source, TState};
use serde_json::{Value, json};

/// `POST /admin/clear-queue?username=NAME[&budget=NODES][&apply=1]`: withdraws
/// the waiting requests of one account, as its own "Clear my queue" does (a
/// request that others asked for too goes to them, running searches go on).
/// Without `apply=1` it only counts them.  For an account that the owner
/// blocks: the block (`auth_user.is_active`, Django's database) stops new
/// requests, not the ones that already wait.  With `budget` only the requests
/// of that size: somebody had asked for 2B searches without meaning to
/// (1-Jan-2027).
pub fn admin(svc: &Service<PipelineInput, PipelineOutput>, queue: &QueueLook, query: &str) -> Result<Value, (u16, String)> {
    let param = |name: &str| crate::trust_admin::param(query, name);
    let username = param("username").map(|u| u.trim().to_string()).unwrap_or_default();
    if username.is_empty() {
        return Err((400, "username=NAME is required".into()));
    }
    let size = match param("budget").map(|b| b.parse::<u64>()) {
        None => None,
        Some(Ok(nodes)) => Some(nodes),
        Some(Err(_)) => return Err((400, "budget=NODES is a number".into())),
    };
    let mut tasks = Vec::new();
    let mut look = |q: &av2_queue::QueueState| {
        let of = |t: &&av2_queue::Task| t.requested_by == username && t.source == Source::User && t.state == TState::Pending;
        tasks = q.tasks().filter(of).filter(|t| size.is_none_or(|nodes| t.budget == nodes)).map(|t| t.id).collect();
    };
    if !queue(&mut look) {
        return Err((503, "no queue copy".into()));
    }
    let waiting = tasks.len();
    if param("apply").as_deref() != Some("1") {
        return Ok(json!({"username": username, "waiting": waiting, "applied": false}));
    }
    let send = |input| match svc.submit_wait(PipelineInput::Queue(Box::new(input))).map_err(|e| e.to_string())?.output {
        PipelineOutput::Queue(o) => Ok(o),
        other => Err(format!("unexpected writer output {other:?}")),
    };
    let now = crate::trust_admin::now_ms;
    let r = match size {
        None => clear_in_chunks(&username, av2_queue::CLEAR_CHUNK, now, send),
        Some(_) => batch(&username, &tasks, false, now, |inputs| inputs.into_iter().map(send).collect()),
    }
    .map_err(|e| (503, e))?;
    Ok(
        json!({"username": username, "waiting": waiting, "applied": true, "withdrawn": r.withdrawn, "handed": r.handed, "left": r.left, "error": r.error}),
    )
}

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
    /// [`batch`] with `front`: the requests at the front now.
    pub front: u64,
}

/// Requests of a batch sent to the writer before waiting for its answers.
pub const BATCH_CHUNK: usize = 200;

/// Move `tasks` to the front of the account's own queue, in this order, or
/// withdraw them.  `submit` sends some inputs and gives their answers.
/// `Err` only when nothing was done; a later failure stops with `error` set.
pub fn batch(
    account: &str,
    tasks: &[u64],
    front: bool,
    mut now: impl FnMut() -> Ms,
    mut submit: impl FnMut(Vec<Input>) -> Vec<Result<Output, String>>,
) -> Result<ClearReport, String> {
    let mut r = ClearReport { left: tasks.len() as u64, ..Default::default() };
    // Each one goes before the last: the first of them is the last to move.
    let order: Vec<u64> = if front { tasks.iter().rev().copied().collect() } else { tasks.to_vec() };
    for some in order.chunks(BATCH_CHUNK) {
        let now = now();
        let account = || account.to_string();
        let inputs = some
            .iter()
            .map(|&task| match front {
                true => Input::Bump { now, account: account(), task, lift: true },
                false => Input::Withdraw { now, account: account(), task },
            })
            .collect();
        for answer in submit(inputs) {
            match answer {
                Ok(Output::Status { status }) => {
                    match status.as_str() {
                        "moved" | "already-first" => r.front += 1,
                        "cancelled" => r.withdrawn += 1,
                        "handed-over" => r.handed += 1,
                        // Started or gone since the page was made.
                        _ => {}
                    }
                    r.left -= 1;
                    r.inputs += 1;
                }
                Ok(other) => r.error = Some(format!("unexpected writer answer {other:?}")),
                Err(e) => r.error = Some(e),
            }
        }
        match r.error.take() {
            Some(e) if r.inputs == 0 => return Err(e),
            Some(e) => {
                r.error = Some(e);
                return Ok(r);
            }
            None => {}
        }
    }
    Ok(r)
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

    /// Max, 27-Dec-2026: a whole batch to the front, in the order asked.
    #[test]
    fn a_batch_moves_in_its_own_order() {
        let mut seen = Vec::new();
        let r = batch(
            "ana",
            &[4, 7, 9],
            true,
            || 5,
            |inputs| {
                inputs
                    .into_iter()
                    .map(|i| {
                        let Input::Bump { account, task, lift: true, .. } = i else { panic!("{i:?}") };
                        seen.push((account, task));
                        let status = if task == 7 { "not-yours" } else { "moved" };
                        Ok(Output::Status { status: status.into() })
                    })
                    .collect()
            },
        );
        let r = r.unwrap();
        assert_eq!((r.front, r.left, r.error), (2, 0, None));
        assert_eq!(seen.iter().map(|s| s.1).collect::<Vec<_>>(), [9, 7, 4]);
        // Refused at once: nothing was done.  Refused later: it says how many are left.
        assert!(batch("ana", &[4], false, || 5, |i| i.iter().map(|_| Err("busy".into())).collect()).is_err());
        let many: Vec<u64> = (0..BATCH_CHUNK as u64 + 3).collect();
        let mut calls = 0;
        let r = batch(
            "ana",
            &many,
            false,
            || 5,
            |inputs| {
                calls += 1;
                inputs
                    .iter()
                    .map(|_| if calls == 1 { Ok(Output::Status { status: "cancelled".into() }) } else { Err("stop".into()) })
                    .collect()
            },
        );
        let r = r.unwrap();
        assert_eq!((r.withdrawn, r.left, r.error.as_deref()), (BATCH_CHUNK as u64, 3, Some("stop")));
    }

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
        assert_eq!(r, ClearReport { withdrawn: 40_000, handed: 0, left: 0, inputs: 20, error: None, front: 0 });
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

    /// The operator's command: a count changes nothing; `apply=1` withdraws
    /// the account's request, or hands it to the other account that asked.
    #[test]
    fn the_operator_clears_one_account() {
        use av2_queue::{QueueState, RequestReq};
        use std::sync::{Arc, Mutex};
        let d = tempfile::tempdir().unwrap();
        let cfg = av2_store::Config {
            durable: false,
            background_checkpoint: false,
            prealloc: false,
            shard_bits: 2,
            initial_positions: 1024,
            ..Default::default()
        };
        let store = av2_store::Store::create(d.path(), cfg).unwrap();
        let mut rules = crate::pipeline::PipelineRules::with_defaults(av2_model::PosId(0));
        let copy = Arc::new(Mutex::new((QueueState::default(), 0)));
        let to = copy.clone();
        rules.publish = Some(Box::new(move |q, seq| *to.lock().unwrap() = (q.clone(), seq)));
        let svc: Arc<Service<PipelineInput, PipelineOutput>> = Service::start(store, rules, crate::ServiceConfig::default()).unwrap();
        let new = av2_expand::NewPosition::from_fen(&av2_chess::start_fen()).unwrap();
        let create = crate::landing::Door::Create { now: 1, new, campaign: None, moves: Vec::new() };
        svc.submit_wait(PipelineInput::Door(Box::new(create))).unwrap();
        // Two addresses: from one, the second request within the hour joins nothing.
        let ask = |now, account: &str| {
            let req = Input::Request(RequestReq { now, account: account.into(), ip: account.into(), pos: 0, ..Default::default() });
            svc.submit_wait(PipelineInput::Queue(Box::new(req))).unwrap();
        };
        ask(1_000, "alice");
        ask(2_000, "bob");
        // The writer answers first and publishes the copy right after: wait for
        // the copy of the last answered batch.
        let writer = svc.clone();
        let look: QueueLook = Arc::new(move |f| {
            for _ in 0..2_000 {
                let copy = copy.lock().unwrap();
                if copy.1 as f64 >= writer.metrics.last_seq.get() {
                    f(&copy.0);
                    return true;
                }
                drop(copy);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            false
        });
        let call = |q: &str| admin(&svc, &look, q).unwrap();
        assert_eq!(admin(&svc, &look, "apply=1").unwrap_err().0, 400);
        for _ in 0..2 {
            assert_eq!(call("username=alice"), json!({"username": "alice", "waiting": 1, "applied": false}));
        }
        let v = call("username=alice&apply=1");
        assert_eq!((v["withdrawn"].as_u64(), v["handed"].as_u64(), v["left"].as_u64()), (Some(0), Some(1), Some(0)), "{v}");
        assert_eq!((call("username=alice")["waiting"].as_u64(), call("username=bob")["waiting"].as_u64()), (Some(0), Some(1)));
        assert_eq!(call("username=bob&apply=1")["withdrawn"], 1);
        assert_eq!(call("username=bob")["waiting"], 0);
        // Only one size: a request of another size stays.
        ask(3_000, "carol");
        assert_eq!(admin(&svc, &look, "username=carol&budget=2B").unwrap_err().0, 400);
        let v = call("username=carol&budget=2000000000&apply=1");
        assert_eq!((v["waiting"].as_u64(), v["withdrawn"].as_u64()), (Some(0), Some(0)), "{v}");
        assert_eq!(call("username=carol")["waiting"], 1);
        let v = call("username=carol&budget=64000000&apply=1");
        assert_eq!((v["waiting"].as_u64(), v["withdrawn"].as_u64(), v["left"].as_u64()), (Some(1), Some(1), Some(0)), "{v}");
        assert_eq!(call("username=carol")["waiting"], 0);
    }
}
