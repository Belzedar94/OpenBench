//! The trusted re-search of a pending claim (Eclipsia, 7-Dec-2026):
//! `Input::ClaimReanalysis` puts the searched position back as a row only a
//! trusted account's worker leases (`Task::trusted_only`).

mod common;
use av2_model::Status;
use av2_queue::consts::*;
use av2_queue::*;
use common::*;

/// The claim's own task, completed on `pos` at generation 0 (`visits` 1).
fn delivered(h: &mut H, budget: u64) -> (u64, u64) {
    let pos = h.pos();
    h.env.info(pos).visits = 1;
    let task = h.row(budget, |t| {
        t.pos = pos;
        t.state = TState::Completed;
        t.completed = Some(t.created);
        t.machine = "stranger-box".into();
        t.nodes_searched = budget;
    });
    (pos, task)
}

#[test]
fn only_a_trusted_worker_leases_the_re_search() {
    let mut h = H::new();
    h.env.trusted.insert("eclipsia".into());
    let (pos, task) = delivered(&mut h, B512);
    let out = h.apply(Input::ClaimReanalysis { now: h.now, pos, task: Some(task) }).output;
    let Output::Reanalysis { task: id, created: true } = out else { panic!("{out:?}") };
    let t = h.t(id);
    assert_eq!((t.pos, t.generation, t.budget, t.source, t.trusted_only), (pos, 1, B512, Source::Auto, true));
    // An untrusted worker (and an anonymous one) is not handed it...
    assert_eq!(h.lease("stranger", "stranger-box"), None);
    assert_eq!(h.lease("", "anon-box"), None);
    // ...a trusted one is.
    assert_eq!(h.lease("eclipsia", "eclipsia-box"), Some(id));
}

#[test]
fn an_untrusted_worker_still_gets_the_other_rows() {
    let mut h = H::new();
    h.env.trusted.insert("eclipsia".into());
    let (pos, task) = delivered(&mut h, B128);
    h.apply(Input::ClaimReanalysis { now: h.now, pos, task: Some(task) });
    let other = h.auto(B128);
    assert_eq!(h.lease("stranger", "stranger-box"), Some(other));
}

#[test]
fn a_pending_row_is_raised_not_duplicated() {
    let mut h = H::new();
    let (pos, task) = delivered(&mut h, B2);
    let waiting = h.row(B128, |t| {
        t.pos = pos;
        t.generation = 1;
        t.source = Source::User;
        t.requested_by = "someone".into();
    });
    let out = h.apply(Input::ClaimReanalysis { now: h.now, pos, task: Some(task) }).output;
    assert_eq!(out, Output::Reanalysis { task: waiting, created: false });
    let t = h.t(waiting);
    assert_eq!((t.trusted_only, t.budget, t.source), (true, B2, Source::User));
    assert_eq!(h.q.live_tasks_of(pos).len(), 1, "no second row");
}

#[test]
fn nothing_on_a_closed_position_or_past_the_cap() {
    let mut h = H::new();
    let (pos, task) = delivered(&mut h, B128);
    h.env.close(pos, Status::WhiteWin);
    assert_eq!(h.apply(Input::ClaimReanalysis { now: h.now, pos, task: Some(task) }).output, Output::Ok);
    assert!(h.q.live_tasks_of(pos).is_empty());

    let mut h = H::new();
    for _ in 0..CLAIM_REANALYSIS_CAP {
        let (pos, task) = delivered(&mut h, B128);
        assert!(matches!(h.apply(Input::ClaimReanalysis { now: h.now, pos, task: Some(task) }).output, Output::Reanalysis { .. }));
    }
    let (pos, task) = delivered(&mut h, B128);
    assert_eq!(h.apply(Input::ClaimReanalysis { now: h.now, pos, task: Some(task) }).output, Output::Ok);
    assert!(h.q.live_tasks_of(pos).is_empty());
}

#[test]
fn without_the_delivering_task_the_budget_is_the_first_rung() {
    let mut h = H::new();
    let pos = h.pos();
    let out = h.apply(Input::ClaimReanalysis { now: h.now, pos, task: None }).output;
    let Output::Reanalysis { task: id, created: true } = out else { panic!("{out:?}") };
    assert_eq!(h.t(id).budget, BUDGET_LADDER[0]);
}

#[test]
fn only_a_trusted_landing_absorbs_the_re_search() {
    let mut h = H::new();
    let (pos, task) = delivered(&mut h, B128);
    let out = h.apply(Input::ClaimReanalysis { now: h.now, pos, task: Some(task) }).output;
    let Output::Reanalysis { task: id, .. } = out else { panic!("{out:?}") };
    // Another untrusted pass over the position leaves it waiting...
    h.apply(Input::Landed { now: h.now, pos, task: None, arbiter: B2, trusted: false });
    assert_eq!(h.t(id).state, TState::Pending);
    // ...a trusted one covers it.
    h.apply(Input::Landed { now: h.now, pos, task: None, arbiter: B2, trusted: true });
    assert_eq!(h.t(id).state, TState::Completed);
}

#[test]
fn old_rows_and_inputs_read_as_before() {
    // A row logged before the flag existed has no `trusted_only` key, and a
    // row without the flag is written without it (byte-identical logs).
    let t = Task::new(7, 3, 0, B128, T0);
    let json = serde_json::to_string(&t).unwrap();
    assert!(!json.contains("trusted_only"), "{json}");
    let back: Task = serde_json::from_str(&json).unwrap();
    assert!(!back.trusted_only);
    let mut flagged = t.clone();
    flagged.trusted_only = true;
    let json = serde_json::to_string(&flagged).unwrap();
    assert!(json.contains("\"trusted_only\":true"), "{json}");
    // `Landed` without `trusted` (every frame before) reads as untrusted.
    let landed = Input::Landed { now: T0, pos: 3, task: None, arbiter: B128, trusted: false };
    let json = serde_json::to_string(&landed).unwrap();
    assert!(!json.contains("trusted"), "{json}");
    assert_eq!(serde_json::from_str::<Input>(&json).unwrap(), landed);
}
