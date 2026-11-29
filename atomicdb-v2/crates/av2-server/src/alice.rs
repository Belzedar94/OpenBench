//! The Alice Atomic games (v1 `funquests/views.py`, the Fun side quest) as a
//! people-door input: `PipelineInput::People(PeopleInput::Alice(request))`.
//!
//! v1 decides each game request inside a transaction that locks the row
//! (`select_for_update`).  Here the rows are writer state
//! ([`PeopleState::alice`](crate::people::PeopleState), an
//! [`av2_alice::Games`]); the writer's serial order replaces the lock.  The
//! decision itself is `av2_alice::Games::apply` (pure); a request that
//! changed a game logs the whole row as one `Fact::Meta`
//! (`MetaOp::AliceGame`), which the projection upserts into `alice_game`
//! and [`PeopleState::replay`](crate::people::PeopleState::replay) re-applies.
//!
//! The answer travels in `PeopleOutput::data` (the serialized
//! [`av2_alice::Answer`]); [`answer_of`] reads it back.  `status` is `ok`
//! when a row was logged, `unchanged` otherwise.
//!
//! Reads that change nothing (the state poll, the game page) do not go
//! through the writer: the website reads the shared copy
//! (`SharedPeople`), and sends an `Expire` request only when a game it read
//! is due to be abandoned (v1's `_expire` on a read).

use crate::people::PeopleOutput;
use av2_alice::{Answer, Games, Request};
use av2_facts::Fact;
use av2_facts::meta::{Meta, MetaOp};

/// Decide one game request against the writer's games.
pub fn decide(games: &mut Games, req: &Request) -> (PeopleOutput, Vec<Fact>) {
    let (answer, row) = games.apply(req);
    let facts: Vec<Fact> = row.iter().map(|g| Meta::new(req.now(), MetaOp::AliceGame { row: g.to_row() }).to_fact()).collect();
    let status = if facts.is_empty() { "unchanged" } else { "ok" };
    (PeopleOutput { status, campaign: None, data: serde_json::to_value(&answer).ok() }, facts)
}

/// The game API's answer carried by a people-door output.
pub fn answer_of(out: &PeopleOutput) -> Option<Answer> {
    serde_json::from_value(out.data.clone()?).ok()
}

#[cfg(test)]
mod tests {
    use crate::people::{PeopleInput, PeopleState};
    use av2_alice::{Answer, Request};

    fn create(now: i64) -> PeopleInput {
        PeopleInput::Alice(Box::new(Request::Create {
            now,
            color: "white".into(),
            white_token: "w".repeat(24),
            black_token: "b".repeat(24),
            name: "ann".into(),
            ip: Some("10.0.0.1".into()),
        }))
    }

    /// Every change is one `alice_game` fact; a refusal logs nothing; the
    /// facts rebuild the same games on replay.
    #[test]
    fn games_are_people_state() {
        let mut s = PeopleState::default();
        let mut facts = Vec::new();
        let (o, f) = s.apply(&create(1_000));
        assert_eq!((o.status, f.len()), ("ok", 1));
        assert!(matches!(super::answer_of(&o), Some(Answer::Created { .. })));
        facts.extend(f);
        let join = |token: &str, now| PeopleInput::Alice(Box::new(Request::Join { now, token: token.into(), name: String::new() }));
        facts.extend(s.apply(&join(&"b".repeat(24), 2_000)).1);
        let mv = PeopleInput::Alice(Box::new(Request::Move { now: 3_000, token: "b".repeat(24), text: "Ae7e5".into(), ply: None }));
        let (o, f) = s.apply(&mv);
        assert_eq!((o.status, f.len()), ("unchanged", 0));
        let a = super::answer_of(&o).unwrap();
        assert_eq!(a.status(), 409);
        assert!(a.body().ends_with("\"error\": \"It is not your turn.\"}"));
        let mv =
            PeopleInput::Alice(Box::new(Request::Move { now: 4_000, token: "w".repeat(24), text: "Ae2e4".into(), ply: Some("0".into()) }));
        facts.extend(s.apply(&mv).1);
        assert_eq!(facts.len(), 3);
        let mut r = PeopleState::default();
        for f in &facts {
            r.replay(f);
        }
        assert_eq!(r, s);
        let (g, color) = r.alice.find(&"b".repeat(24)).unwrap();
        assert_eq!((g.moves.as_str(), g.version, color, g.white_name.as_str()), ("Ae2e4", 3, 'b', "ann"));
    }
}
