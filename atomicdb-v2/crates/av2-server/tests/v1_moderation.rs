//! v1's moderation tests on the writer door (`people.rs`, `moderation.rs`):
//! `test_name_votes.py`, `test_hidden_names.py`, `test_name_suggestions.py`
//! and `test_campaigns.py`, the decisions and answers (the page rendering is
//! the web's).  Each test names the v1 test it ports.

use av2_facts::meta::MetaOp;
use av2_model::{Core, Edge, GraphRead, GraphWrite, Key, Move, PosId};
use av2_server::people::{PeopleInput, PeopleOutput, PeopleState};
use av2_view::openings::Catalog;
use serde_json::{Value, json};
use std::sync::Arc;

const CATALOGUED: &str = "King Knight Opening";

fn key_of_line(ucis: &[&str]) -> String {
    let u: Vec<String> = ucis.iter().map(|s| s.to_string()).collect();
    av2_view::routes::validate(&u, None).ok().unwrap().1.last().cloned().unwrap()
}

struct Fx {
    s: PeopleState,
    g: av2_rules::testkit::TestGraph,
    now: i64,
    /// `a2a3 a7a6 a1a2`: unnamed by the catalogue, named "Belfast Gambit" by lesha.
    pos: String,
    /// `g1f3`: the catalogue's King Knight Opening.
    nf3: String,
    /// `h2h3`: no name at all.
    unnamed: String,
}

impl Fx {
    fn new() -> Fx {
        let pos = key_of_line(&["a2a3", "a7a6", "a1a2"]);
        let nf3 = key_of_line(&["g1f3"]);
        let unnamed = key_of_line(&["h2h3"]);
        let mut cat = Catalog::default();
        cat.names.insert(nf3.clone(), CATALOGUED.into());
        let mut s = PeopleState::default();
        s.names.catalog = Arc::new(cat);
        let mut f = Fx { s, g: av2_rules::testkit::TestGraph::new(), now: 1_800_000_000_000, pos, nf3, unnamed };
        for k in [f.pos.clone(), f.nf3.clone(), f.unnamed.clone()] {
            f.add(&k);
        }
        let pos = f.pos.clone();
        f.approved(&pos, "Belfast Gambit", "NEW", "lesha", "");
        f
    }

    fn add(&mut self, key: &str) -> PosId {
        let fp = Key::from_hex(key).unwrap().fingerprint();
        match self.g.lookup(&fp) {
            Some(id) => id,
            None => self.g.create(fp, None, Core::default()).unwrap(),
        }
    }

    fn run(&mut self, i: PeopleInput) -> PeopleOutput {
        self.now += 1000;
        let (o, _) = self.s.apply_in(Some(&mut self.g), &i);
        o
    }

    fn meta(&mut self, op: MetaOp) -> PeopleOutput {
        let now = self.now + 1000;
        self.run(PeopleInput::Meta { now, op })
    }

    /// `_approved(pos, name, kind, suggested_by=...)`.
    fn approved(&mut self, key: &str, name: &str, kind: &str, by: &str, previous: &str) -> u64 {
        let id = self.s.names.suggestions.keys().next_back().map_or(1, |m| m + 1);
        self.meta(MetaOp::NameSuggest {
            id: Some(id),
            key: key.into(),
            proposed_name: name.into(),
            kind: kind.into(),
            previous_name: previous.into(),
            comment: String::new(),
            suggested_by: by.into(),
            ip: "127.0.0.1".into(),
            line: String::new(),
        });
        self.meta(MetaOp::NameResolve { id, status: "APPROVED".into(), resolved_by: "boss".into(), kind: None });
        id
    }

    /// A PENDING row filed by some other path (v1's `objects.create`).
    fn pending(&mut self, key: &str, name: &str, kind: &str, previous: &str) -> u64 {
        let id = self.s.names.suggestions.keys().next_back().map_or(1, |m| m + 1);
        self.meta(MetaOp::NameSuggest {
            id: Some(id),
            key: key.into(),
            proposed_name: name.into(),
            kind: kind.into(),
            previous_name: previous.into(),
            comment: String::new(),
            suggested_by: String::new(),
            ip: "10.0.0.2".into(),
            line: String::new(),
        });
        id
    }

    fn vote(&mut self, key: &str, choice: &str, voter: &str, ip: &str) -> Value {
        let now = self.now + 1000;
        self.run(PeopleInput::NameVote {
            now,
            key: key.into(),
            choice: choice.into(),
            voter: voter.into(),
            ip: ip.into(),
            minted: false,
            merge_voter: None,
            toggle: false,
        })
        .data
        .unwrap()
    }

    fn suggest(&mut self, key: &str, name: &str, comment: &str, line: &str, account: &str, ip: &str) -> &'static str {
        let now = self.now + 1000;
        self.run(PeopleInput::Suggest {
            now,
            key: key.into(),
            name: name.into(),
            comment: comment.into(),
            line: line.into(),
            account: account.into(),
            ip: ip.into(),
        })
        .status
    }

    fn moderate(&mut self, id: u64, action: &str) -> &'static str {
        let now = self.now + 1000;
        self.run(PeopleInput::Moderate { now, approver: "boss".into(), suggestion: Some(id), action: action.into() }).status
    }

    fn flag_of(&mut self, key: &str) -> u64 {
        let (name, entry) = self.s.names.current_name(key);
        let name = name.unwrap();
        let id = self.s.names.flags.keys().next_back().map_or(1, |m| m + 1);
        let community = entry.is_some();
        self.meta(MetaOp::NameFlag {
            id: Some(id),
            key: key.into(),
            name,
            catalogue_name: String::new(),
            named_by: String::new(),
            community,
            up: 0,
            down: 4,
        });
        id
    }

    fn act(&mut self, flag: u64, action: &str, name: &str) -> &'static str {
        let now = self.now + 1000;
        self.run(PeopleInput::ReviewFlag {
            now,
            approver: "boss".into(),
            ip: "10.0.0.7".into(),
            flag: Some(flag),
            action: action.into(),
            name: name.into(),
        })
        .status
    }

    fn hide(&mut self, position: &str, action: &str, comment: &str) -> &'static str {
        let now = self.now + 1000;
        self.run(PeopleInput::HideName {
            now,
            approver: "boss".into(),
            ip: "10.0.0.7".into(),
            position: position.into(),
            comment: comment.into(),
            action: action.into(),
        })
        .status
    }

    fn latest(&self) -> &av2_server::moderation::Suggestion {
        self.s.names.suggestions.values().next_back().unwrap()
    }

    fn name(&self, key: &str) -> Option<String> {
        self.s.names.current_name(key).0
    }
}

/// A synthetic key whose first bytes (the graph's fingerprint) differ per `n`.
fn hk(n: u64) -> String {
    format!("{n:016x}{}", "e".repeat(48))
}

fn tally(v: &Value) -> (i64, i64) {
    (v["up"].as_i64().unwrap(), v["down"].as_i64().unwrap())
}

// ------------------------------------------------------------ test_name_votes.py

/// VotingTests::test_a_vote_counts_once_and_can_change_and_be_withdrawn
#[test]
fn a_vote_counts_once_and_can_change_and_be_withdrawn() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    let v = f.vote(&pos, "up", "t:me", "10.0.0.1");
    assert_eq!((v["status"].as_str(), tally(&v), v["mine"].as_str()), (Some("voted"), (1, 0), Some("up")));
    assert_eq!(tally(&f.vote(&pos, "up", "t:me", "10.0.0.1")), (1, 0));
    let v = f.vote(&pos, "down", "t:me", "10.0.0.1");
    assert_eq!((tally(&v), v["mine"].as_str()), ((0, 1), Some("down")));
    let v = f.vote(&pos, "none", "t:me", "10.0.0.1");
    assert_eq!(v, json!({"status": "withdrawn", "up": 0, "down": 0, "mine": null, "under_review": false}));
    assert!(f.s.names.votes.is_empty());
}

/// VotingTests::test_pressing_the_chosen_thumb_again_withdraws
#[test]
fn pressing_the_chosen_thumb_again_withdraws() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    for expect in ["voted", "withdrawn"] {
        let now = f.now + 1000;
        let o = f.run(PeopleInput::NameVote {
            now,
            key: pos.clone(),
            choice: "down".into(),
            voter: "t:me".into(),
            ip: "10.0.0.1".into(),
            minted: false,
            merge_voter: None,
            toggle: true,
        });
        assert_eq!(o.status, expect);
    }
}

/// VotingTests::test_catalogue_names_can_be_voted_on, test_a_position_without_its_own_name_cannot_be_voted
#[test]
fn catalogue_names_are_voted_and_unnamed_positions_are_not() {
    let mut f = Fx::new();
    let (nf3, unnamed, pos) = (f.nf3.clone(), f.unnamed.clone(), f.pos.clone());
    let v = f.vote(&nf3, "down", "t:me", "10.0.0.1");
    assert_eq!((v["status"].as_str(), v["down"].as_i64()), (Some("voted"), Some(1)));
    assert_eq!(f.s.names.votes.values().next().unwrap().name, CATALOGUED);
    assert_eq!(f.vote(&unnamed, "up", "t:me", "10.0.0.1")["status"], "unnamed");
    assert_eq!(f.vote(&pos, "maybe", "t:me", "10.0.0.1")["status"], "invalid");
}

/// VotingTests::test_a_signed_in_voter_counts_by_account_and_absorbs_the_cookie
#[test]
fn a_signed_in_voter_counts_by_account_and_absorbs_the_cookie() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    f.vote(&pos, "up", "t:cookie", "10.0.0.1");
    let now = f.now + 1000;
    let o = f.run(PeopleInput::NameVote {
        now,
        key: pos.clone(),
        choice: "down".into(),
        voter: "u:quasa".into(),
        ip: "10.0.0.1".into(),
        minted: false,
        merge_voter: Some("t:cookie".into()),
        toggle: false,
    });
    assert_eq!(tally(o.data.as_ref().unwrap()), (0, 1));
    let voters: Vec<&str> = f.s.names.votes.keys().map(|(_, v)| v.as_str()).collect();
    assert_eq!(voters, vec!["u:quasa"]);
    // Another browser of the same account is the same vote.
    assert_eq!(tally(&f.vote(&pos, "up", "u:quasa", "10.0.0.5")), (1, 0));
}

/// VotingTests::test_anonymous_votes_from_one_address_are_capped_per_name
#[test]
fn anonymous_votes_from_one_address_are_capped_per_name() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    for i in 0..3 {
        assert_eq!(f.vote(&pos, "down", &format!("t:c{i}"), "10.0.0.1")["status"], "voted");
    }
    let v = f.vote(&pos, "down", "t:c9", "10.0.0.1");
    assert_eq!((v["status"].as_str(), v["down"].as_i64()), (Some("rate-limited"), Some(3)));
    assert_eq!(f.vote(&pos, "down", "t:c10", "10.0.0.2")["status"], "voted");
    assert_eq!(f.vote(&pos, "down", "u:lesha2", "10.0.0.1")["status"], "voted");
}

/// VotingTests::test_a_rename_starts_a_fresh_count
#[test]
fn a_rename_starts_a_fresh_count() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    f.vote(&pos, "down", "t:me", "10.0.0.1");
    f.approved(&pos, "Belfast Attack", "EDIT", "", "Belfast Gambit");
    assert_eq!(tally(&f.vote(&pos, "up", "t:me", "10.0.0.1")), (1, 0));
}

fn votes(f: &mut Fx, key: &str, ups: usize, downs: usize, base: &str) {
    let ks = key.to_string();
    for (n, v) in std::iter::repeat_n("up", ups).chain(std::iter::repeat_n("down", downs)).enumerate() {
        f.vote(&ks, v, &format!("t:{base}{n}"), &format!("10.{base}.0.{n}"));
    }
}

/// FlagTests::test_three_quarters_down_over_the_minimum_flags_the_name
#[test]
fn three_quarters_down_over_the_minimum_flags_the_name() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    votes(&mut f, &pos, 1, 2, "1");
    assert!(f.s.names.flags.is_empty());
    f.vote(&pos, "down", "t:last", "10.2.0.1");
    let flags: Vec<_> = f.s.names.flags.values().collect();
    assert_eq!(flags.len(), 1);
    assert_eq!((flags[0].key.as_str(), flags[0].name.as_str()), (pos.as_str(), "Belfast Gambit"));
}

/// FlagTests::test_half_down_does_not_flag, test_one_flag_per_name_however_the_votes_move
#[test]
fn half_down_does_not_flag_and_one_flag_per_name() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    votes(&mut f, &pos, 2, 2, "1");
    assert!(f.s.names.flags.is_empty());
    votes(&mut f, &pos, 0, 4, "2");
    votes(&mut f, &pos, 0, 4, "3");
    assert_eq!(f.s.names.flags.len(), 1);
}

/// FlagTests::test_the_minimum_is_a_setting
#[test]
fn the_minimum_is_a_setting() {
    let mut f = Fx::new();
    f.s.names.min_votes = 2;
    let nf3 = f.nf3.clone();
    let now = f.now;
    votes(&mut f, &nf3, 0, 2, "1");
    assert_eq!(f.s.names.flags.values().next().unwrap().name, CATALOGUED);
    let _ = now;
}

/// ApproverActionTests::test_remove_is_an_approved_removal_and_the_name_goes
#[test]
fn remove_is_an_approved_removal_and_the_name_goes() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    let flag = f.flag_of(&pos);
    assert_eq!(f.act(flag, "remove", ""), "removed");
    let row = f.latest();
    assert_eq!(
        (row.kind.as_str(), row.status.as_str(), row.previous_name.as_str(), row.resolved_by.as_str(), row.suggested_by.as_str()),
        ("DEL", "APPROVED", "Belfast Gambit", "boss", "")
    );
    assert_eq!(f.name(&pos), None);
    let fl = &f.s.names.flags[&flag];
    assert_eq!(fl.resolution, "REMOVE");
}

/// ApproverActionTests::test_restore_brings_the_catalogue_name_back
#[test]
fn restore_brings_the_catalogue_name_back() {
    let mut f = Fx::new();
    let nf3 = f.nf3.clone();
    f.approved(&nf3, "Kings Knight Thing", "EDIT", "bob", CATALOGUED);
    let flag = f.flag_of(&nf3);
    assert_eq!(f.act(flag, "restore", ""), "restored");
    let row = f.latest();
    assert_eq!((row.kind.as_str(), row.proposed_name.as_str(), row.resolved_by.as_str()), ("EDIT", CATALOGUED, "boss"));
    assert_eq!(f.s.names.current_name(&nf3), (Some(CATALOGUED.to_string()), None));
}

/// ApproverActionTests::test_rename_is_credited_to_the_approver
#[test]
fn rename_is_credited_to_the_approver() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    let flag = f.flag_of(&pos);
    assert_eq!(f.act(flag, "rename", "Belfast Variation"), "renamed");
    let (name, entry) = f.s.names.current_name(&pos);
    assert_eq!((name.as_deref(), entry.unwrap().suggested_by.as_str()), (Some("Belfast Variation"), "boss"));
    let flag = f.flag_of(&pos);
    assert_eq!(f.act(flag, "rename", "<b>"), "invalid");
}

/// ApproverActionTests::test_keep_closes_the_review_and_changes_nothing
#[test]
fn keep_closes_the_review_and_changes_nothing() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    let flag = f.flag_of(&pos);
    let before = f.s.names.suggestions.len();
    assert_eq!(f.act(flag, "keep", ""), "kept");
    assert_eq!(f.s.names.suggestions.len(), before);
    assert_eq!(f.s.names.flags[&flag].resolution, "KEEP");
    assert_eq!(f.act(flag, "remove", ""), "done");
}

/// ApproverActionTests::test_a_catalogue_name_cannot_be_removed_or_restored,
/// test_a_name_changed_since_the_flag_is_left_alone
#[test]
fn catalogue_names_and_moved_names() {
    let mut f = Fx::new();
    let (nf3, pos) = (f.nf3.clone(), f.pos.clone());
    let flag = f.flag_of(&nf3);
    assert_eq!(f.act(flag, "remove", ""), "invalid");
    assert_eq!(f.act(flag, "restore", ""), "invalid");
    assert_eq!(f.act(flag, "frobnicate", ""), "invalid");
    let flag = f.flag_of(&pos);
    f.approved(&pos, "Belfast Attack", "EDIT", "", "Belfast Gambit");
    assert_eq!(f.act(flag, "remove", ""), "moved");
}

/// ApproverActionTests::test_the_queue_approves_through_the_same_resolver
#[test]
fn the_queue_approves_through_the_same_resolver() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    let id = f.pending(&pos, "Belfast Line", "EDIT", "Belfast Gambit");
    assert_eq!(f.moderate(id, "approve"), "APPROVED");
    assert_eq!(f.name(&pos).as_deref(), Some("Belfast Line"));
}

// ------------------------------------------------------------ test_hidden_names.py

/// HideCatalogueNameTests::test_an_approver_hides_a_catalogue_name,
/// test_a_position_without_a_name_cannot_be_hidden,
/// test_an_explorer_link_is_accepted_as_the_position
#[test]
fn an_approver_hides_a_catalogue_name() {
    let mut f = Fx::new();
    let (nf3, unnamed) = (f.nf3.clone(), f.unnamed.clone());
    assert_eq!(f.hide(&format!("https://belzedar.duckdns.org/atomicdb/explore/{nf3}/?play=g1f3"), "hide", ""), "hidden");
    let row = f.latest();
    assert_eq!((row.kind.as_str(), row.previous_name.as_str(), row.comment.as_str()), ("HIDE", CATALOGUED, "Hidden by an approver"));
    assert_eq!(f.name(&nf3), None);
    assert!(f.s.names.is_hidden(&nf3));
    assert_eq!(f.hide(&unnamed, "hide", ""), "unnamed");
    assert_eq!(f.hide("no key here", "hide", ""), "invalid");
    assert_eq!(f.hide(&"f".repeat(64), "hide", ""), "invalid");
}

/// HideCommunityNameTests::test_a_flagged_community_name_is_hidden_from_the_review,
/// test_a_later_edit_names_it_again
#[test]
fn a_flagged_community_name_is_hidden_from_the_review() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    let flag = f.flag_of(&pos);
    assert_eq!(f.act(flag, "hide", ""), "hidden");
    assert_eq!(f.name(&pos), None);
    assert_eq!(f.s.names.flags[&flag].resolution, "HIDE");
    f.approved(&pos, "Belfast Revived", "EDIT", "zed", "");
    assert_eq!(f.name(&pos).as_deref(), Some("Belfast Revived"));
}

/// HideCommunityNameTests::test_show_again_gives_back_the_community_name_and_its_credit
#[test]
fn show_again_gives_back_the_community_name_and_its_credit() {
    let mut f = Fx::new();
    let pos = f.pos.clone();
    assert_eq!(f.hide(&pos, "hide", ""), "hidden");
    assert_eq!(f.hide(&pos, "show", ""), "shown");
    let (name, entry) = f.s.names.current_name(&pos);
    assert_eq!((name.as_deref(), entry.unwrap().suggested_by.as_str()), (Some("Belfast Gambit"), "lesha"));
    assert_eq!(f.hide(&pos, "show", ""), "not-hidden");
}

/// EmptyNameSuggestionTests::test_show_again_gives_back_the_catalogue_name
#[test]
fn show_again_gives_back_the_catalogue_name() {
    let mut f = Fx::new();
    let nf3 = f.nf3.clone();
    f.hide(&nf3, "hide", "");
    assert_eq!(f.hide(&nf3, "show", ""), "shown");
    assert_eq!(f.latest().kind, "DEL");
    assert_eq!(f.name(&nf3).as_deref(), Some(CATALOGUED));
}

/// EmptyNameSuggestionTests::test_an_empty_name_with_a_reason_is_filed_as_a_hide,
/// test_an_empty_name_needs_a_reason, test_the_queue_shows_it_and_approving_it_hides_the_name
#[test]
fn an_empty_name_with_a_reason_is_filed_as_a_hide() {
    let mut f = Fx::new();
    let (nf3, unnamed) = (f.nf3.clone(), f.unnamed.clone());
    assert_eq!(f.suggest(&nf3, "  ", "", "", "", "10.0.0.1"), "hide-why");
    assert_eq!(f.suggest(&unnamed, "", "why", "", "", "10.0.0.1"), "hide-unnamed");
    assert_eq!(f.suggest(&nf3, "", "not a real name", "", "", "10.0.0.1"), "hide-ok");
    let id = f.latest().id;
    assert_eq!((f.latest().kind.as_str(), f.latest().previous_name.as_str()), ("HIDE", CATALOGUED));
    assert_eq!(f.moderate(id, "approve"), "APPROVED");
    assert_eq!(f.name(&nf3), None);
}

/// EmptyNameSuggestionTests::test_a_new_name_after_a_hidden_catalogue_name_is_approved,
/// test_a_new_name_over_a_visible_catalogue_name_is_still_refused
#[test]
fn new_names_over_hidden_and_visible_catalogue_names() {
    let mut f = Fx::new();
    let nf3 = f.nf3.clone();
    let sneaky = f.pending(&nf3, "Not King Knight", "NEW", "");
    assert_eq!(f.moderate(sneaky, "approve"), "REJECTED");
    assert_eq!(f.name(&nf3).as_deref(), Some(CATALOGUED));
    f.hide(&nf3, "hide", "");
    assert_eq!(f.suggest(&nf3, "Nimble Knight", "", "", "", "10.0.0.1"), "ok");
    let id = f.latest().id;
    assert_eq!(f.latest().kind, "NEW");
    assert_eq!(f.moderate(id, "approve"), "APPROVED");
    assert_eq!(f.s.names.suggestions[&id].kind, "EDIT");
    assert_eq!(f.name(&nf3).as_deref(), Some("Nimble Knight"));
}

// ------------------------------------------------------------ test_name_suggestions.py

/// SuggestionFormTests: a new name, validation, the limits, the 404
#[test]
fn suggestions_are_filed_and_validated() {
    let mut f = Fx::new();
    let unnamed = f.unnamed.clone();
    for bad in ["x", "y".repeat(81).as_str(), "<script>alert(1)</script>"] {
        assert_eq!(f.suggest(&unnamed, bad, "", "", "", "127.0.0.1"), "invalid");
    }
    assert_eq!(f.suggest(&unnamed, "Fine", &"c".repeat(281), "", "", "127.0.0.1"), "invalid");
    assert_eq!(f.suggest(&unnamed, &"z".repeat(80), "", "", "", "127.0.0.1"), "ok");
    assert_eq!((f.latest().kind.as_str(), f.latest().status.as_str()), ("NEW", "PENDING"));
    assert_eq!(f.suggest(&unnamed, "Gambit à la Évora", "", "", "", "127.0.0.2"), "ok");
    let now = f.now + 1000;
    let o = f.run(PeopleInput::Suggest {
        now,
        key: "f".repeat(64),
        name: "Ghost Opening".into(),
        comment: String::new(),
        line: String::new(),
        account: String::new(),
        ip: "127.0.0.1".into(),
    });
    assert_eq!(o.status, "missing");
}

/// SuggestionFormTests::test_the_same_ip_cannot_pile_up_on_one_position,
/// test_a_resolved_suggestion_reopens_the_position_for_that_ip,
/// test_a_daily_cap_bounds_one_ip, test_yesterdays_suggestions_do_not_count
#[test]
fn one_pending_row_per_address_and_a_daily_cap() {
    let mut f = Fx::new();
    let unnamed = f.unnamed.clone();
    assert_eq!(f.suggest(&unnamed, "Belfast Gambit", "", "", "", "127.0.0.1"), "ok");
    assert_eq!(f.suggest(&unnamed, "Another Try", "", "", "", "127.0.0.1"), "updated");
    let id = f.latest().id;
    assert_eq!(f.s.names.suggestions.len(), 2); // the fixture's approved row + this one
    assert_eq!(f.latest().proposed_name, "Another Try");
    f.moderate(id, "reject");
    assert_eq!(f.suggest(&unnamed, "Second Attempt", "", "", "", "127.0.0.1"), "ok");
    // Nine more rows elsewhere fill the cap of ten a day for that address.
    for i in 0..9 {
        let k = hk(0x1000 + i);
        f.add(&k);
        f.suggest(&k, &format!("Name Number {i}"), "", "", "", "127.0.0.1");
    }
    let k = hk(0x2000);
    f.add(&k);
    assert_eq!(f.suggest(&k, "One Too Many", "", "", "", "127.0.0.1"), "rate-limited");
    // A day later they no longer count.
    f.now += 86_400_000 + 1;
    assert_eq!(f.suggest(&k, "One Too Many", "", "", "", "127.0.0.1"), "ok");
}

/// EditSuggestionFormTests::test_a_correction_freezes_the_name_it_was_written_against,
/// test_proposing_the_name_it_already_has_is_not_a_correction,
/// test_a_community_name_is_editable_the_same_way
#[test]
fn a_correction_freezes_the_name_it_was_written_against() {
    let mut f = Fx::new();
    let (nf3, pos) = (f.nf3.clone(), f.pos.clone());
    assert_eq!(f.suggest(&nf3, CATALOGUED, "", "", "", "127.0.0.1"), "unchanged");
    assert_eq!(f.suggest(&nf3, "Nimble Knight", "", "", "", "127.0.0.1"), "ok");
    let row = f.latest();
    assert_eq!((row.kind.as_str(), row.previous_name.as_str(), row.status.as_str()), ("EDIT", CATALOGUED, "PENDING"));
    assert_eq!(f.suggest(&pos, "Belfast Countergambit", "", "", "", "127.0.0.9"), "ok");
    assert_eq!((f.latest().kind.as_str(), f.latest().previous_name.as_str()), ("EDIT", "Belfast Gambit"));
}

/// EditOwnPendingSuggestionTests: the author's row is edited (address
/// without an account, the account from anywhere), nobody else's.
#[test]
fn the_author_edits_their_own_pending_row() {
    let mut f = Fx::new();
    let (unnamed, nf3) = (f.unnamed.clone(), f.nf3.clone());
    let line = "h2h3";
    assert_eq!(f.suggest(&unnamed, "Belfast Gambit", "seen on Discord", "", "", "127.0.0.1"), "ok");
    let (id, created) = (f.latest().id, f.latest().created);
    assert_eq!(f.suggest(&unnamed, "Belfast Countergambit", "the name in the 1931 book", line, "", "127.0.0.1"), "updated");
    let row = &f.s.names.suggestions[&id];
    assert_eq!((row.created, row.proposed_name.as_str(), row.line.as_str()), (created, "Belfast Countergambit", "h2h3"));
    // Another address files its own row.
    assert_eq!(f.suggest(&unnamed, "Hijacked Gambit", "", "", "", "10.9.9.9"), "ok");
    // An edit to an empty name becomes a hide; kind and previous name are decided here.
    assert_eq!(f.suggest(&nf3, "Nimble Knight", "", "", "bmanbj", "10.0.0.1"), "ok");
    assert_eq!(f.suggest(&nf3, "", "not a real name", "", "bmanbj", "10.0.0.2"), "updated");
    assert_eq!(
        (f.latest().kind.as_str(), f.latest().previous_name.as_str(), f.latest().suggested_by.as_str()),
        ("HIDE", CATALOGUED, "bmanbj")
    );
    // Another member on the same address bounces; on another address files a row.
    assert_eq!(f.suggest(&nf3, "Mallory Knight", "", "", "mallory", "10.0.0.1"), "duplicate");
    assert_eq!(f.suggest(&nf3, "Mallory Knight", "", "", "mallory", "10.0.0.3"), "ok");
    // Anonymous cannot edit a row filed while signed in.
    assert_eq!(f.suggest(&nf3, "Anon Knight", "", "", "", "10.0.0.3"), "duplicate");
    // A line that does not end on the position.
    assert_eq!(f.suggest(&unnamed, "Lined Gambit", "", "e2e4", "", "127.0.0.1"), "line-invalid");
}

/// ModerationFlowTests::test_a_decision_is_taken_once, test_the_audited_catalogue_keeps_precedence,
/// EditModerationTests::test_a_correction_is_undone_by_correcting_it_back
#[test]
fn decisions_are_taken_once_and_the_catalogue_keeps_precedence() {
    let mut f = Fx::new();
    let nf3 = f.nf3.clone();
    let id = f.pending(&nf3, "Nimble Knight", "EDIT", CATALOGUED);
    assert_eq!(f.moderate(id, "approve"), "APPROVED");
    assert_eq!(f.moderate(id, "reject"), "ignored");
    assert_eq!(f.s.names.suggestions[&id].status, "APPROVED");
    assert_eq!(f.name(&nf3).as_deref(), Some("Nimble Knight"));
    let back = f.pending(&nf3, CATALOGUED, "EDIT", "Nimble Knight");
    f.moderate(back, "approve");
    assert_eq!(f.s.names.current_name(&nf3), (Some(CATALOGUED.to_string()), None));
    assert_eq!(f.moderate(back, "frobnicate"), "ignored");
}

// ------------------------------------------------------------ declared lines

/// `test_opening_routes.py` approver actions (`declare_line`).
#[test]
fn an_approver_declares_and_clears_a_line() {
    let mut f = Fx::new();
    let nf3 = f.nf3.clone();
    let line = |f: &mut Fx, position: &str, line: &str, clear: bool| {
        let now = f.now + 1000;
        f.run(PeopleInput::DeclareLine { now, approver: "boss".into(), position: position.into(), line: line.into(), clear }).status
    };
    assert_eq!(line(&mut f, "", "1. Nf3", false), "set");
    assert_eq!(f.s.names.routes[&nf3], "g1f3");
    assert_eq!(line(&mut f, &nf3, "g1f3", false), "unchanged");
    assert_eq!(line(&mut f, &nf3, "e2e4", false), "elsewhere");
    assert_eq!(line(&mut f, "", "h2h3", false), "unnamed");
    assert_eq!(line(&mut f, "", "not chess", false), "invalid");
    assert_eq!(line(&mut f, &nf3, "", true), "cleared");
    assert_eq!(line(&mut f, &nf3, "", true), "missing");
    assert_eq!(line(&mut f, "", "", true), "missing");
}

/// An approved suggestion's line becomes the declared line (`_declare_line`).
#[test]
fn an_approved_name_declares_its_line() {
    let mut f = Fx::new();
    let unnamed = f.unnamed.clone();
    assert_eq!(f.suggest(&unnamed, "Clarus Gambit", "", "1. h3", "", "127.0.0.1"), "ok");
    let id = f.latest().id;
    f.moderate(id, "approve");
    assert_eq!(f.s.names.routes[&unnamed], "h2h3");
}

// ------------------------------------------------------------ test_campaigns.py

fn propose(f: &mut Fx, key: &str, title: &str, token: &str) -> Value {
    let now = f.now + 1000;
    f.run(PeopleInput::ProposeCampaign {
        now,
        key: key.into(),
        title: title.into(),
        line_san: "1. Nf3".into(),
        proposed_by: String::new(),
        token: token.into(),
        minted: false,
        ip: String::new(),
    })
    .data
    .unwrap()
}

/// ProposeTests: public proposal, dedup by root (paused too), a DONE line
/// again, three a day per cookie, an unknown position.
#[test]
fn proposals() {
    let mut f = Fx::new();
    let (pos, nf3, unnamed) = (f.pos.clone(), f.nf3.clone(), f.unnamed.clone());
    let a = propose(&mut f, &nf3, "", "tok");
    assert_eq!(a["status"], "ok");
    let id = a["id"].as_u64().unwrap();
    assert_eq!(f.s.campaigns[&id].state, "PROPOSED");
    assert_eq!(f.s.campaigns[&id].name, "1. Nf3");
    assert_eq!(propose(&mut f, &nf3, "", "other"), json!({"status": "exists", "id": id}));
    let now = f.now + 1000;
    f.run(PeopleInput::CampaignAction { now, campaign: id, action: "pause".into(), staff: true });
    assert_eq!(propose(&mut f, &nf3, "", "other")["status"], "exists");
    let now = f.now + 1000;
    f.run(PeopleInput::CampaignAction { now, campaign: id, action: "done".into(), staff: true });
    // Archived: proposable again (its derived name gets a suffix).
    let b = propose(&mut f, &nf3, "", "tok2");
    assert_eq!(b["status"], "ok");
    assert_eq!(f.s.campaigns[&b["id"].as_u64().unwrap()].name, "1. Nf3 #2");
    // Three a day per cookie.
    assert_eq!(propose(&mut f, &pos, "", "tok")["status"], "ok");
    assert_eq!(propose(&mut f, &unnamed, "", "tok")["status"], "ok");
    let k = hk(0x3000);
    f.add(&k);
    assert_eq!(propose(&mut f, &k, "", "tok"), json!({"status": "rate-limited", "id": null}));
    assert_eq!(propose(&mut f, &k, "", "fresh")["status"], "ok");
    assert_eq!(propose(&mut f, &"f".repeat(64), "", "fresh"), json!({"status": "unknown-position", "id": null}));
}

/// ProposalTitleTests: a title names the campaign, a taken title is refused
/// without creating anything, an overlong one is cut, a blank one is none.
#[test]
fn proposal_titles() {
    let mut f = Fx::new();
    let (pos, nf3, unnamed) = (f.pos.clone(), f.nf3.clone(), f.unnamed.clone());
    let a = propose(&mut f, &nf3, "  The   Knight  Line ", "t1");
    assert_eq!(f.s.campaigns[&a["id"].as_u64().unwrap()].name, "The Knight Line");
    let before = f.s.campaigns.len();
    assert_eq!(propose(&mut f, &pos, "The Knight Line", "t2"), json!({"status": "name-taken", "id": null}));
    assert_eq!(f.s.campaigns.len(), before);
    let long = propose(&mut f, &pos, &"T".repeat(100), "t3");
    assert_eq!(f.s.campaigns[&long["id"].as_u64().unwrap()].name, "T".repeat(64));
    let blank = propose(&mut f, &unnamed, "   ", "t4");
    assert_eq!(f.s.campaigns[&blank["id"].as_u64().unwrap()].name, "1. Nf3");
}

/// VoteTests: a vote counts once; the count is the rows; an unknown campaign says so.
#[test]
fn campaign_votes() {
    let mut f = Fx::new();
    let nf3 = f.nf3.clone();
    let id = propose(&mut f, &nf3, "", "tok")["id"].as_u64().unwrap();
    let vote = |f: &mut Fx, c: u64, token: &str| {
        let now = f.now + 1000;
        f.run(PeopleInput::VoteCampaign { now, campaign: c, token: token.into(), name: String::new() }).data.unwrap()
    };
    assert_eq!(vote(&mut f, id, "a"), json!({"status": "voted", "votes": 1}));
    assert_eq!(vote(&mut f, id, "a"), json!({"status": "already", "votes": 1}));
    assert_eq!(vote(&mut f, id, "b"), json!({"status": "voted", "votes": 2}));
    assert_eq!(vote(&mut f, 99, "a"), json!({"status": "unknown-campaign", "votes": 0}));
}

/// OwnerGateTests and ActivationTaggingTests: only staff decide; activation
/// tags the subtree that exists, never a position another campaign owns.
#[test]
fn the_owner_activates_and_the_subtree_is_tagged() {
    let mut f = Fx::new();
    let nf3 = f.nf3.clone();
    let root = f.add(&nf3);
    let kids: Vec<PosId> = (0..3).map(|i| f.add(&hk(0x4000 + i))).collect();
    let grandkid = f.add(&hk(0x5000));
    let e = |c: PosId, i: u8| Edge { child: c, mv: Move::new(i, i + 8, 0) };
    f.g.set_children(root, &[e(kids[0], 0), e(kids[1], 1), e(kids[2], 2)]).unwrap();
    f.g.set_children(kids[0], &[e(grandkid, 3)]).unwrap();
    let mut owned = f.g.ext(kids[2]).unwrap_or_default();
    owned.campaign = 9;
    f.g.put_ext(kids[2], owned).unwrap();
    let id = propose(&mut f, &nf3, "", "tok")["id"].as_u64().unwrap();
    let act = |f: &mut Fx, action: &str, staff: bool| {
        let now = f.now + 1000;
        f.run(PeopleInput::CampaignAction { now, campaign: id, action: action.into(), staff }).data.unwrap()
    };
    assert_eq!(act(&mut f, "activate", false), json!({"status": "forbidden"}));
    assert_eq!(f.s.campaigns[&id].state, "PROPOSED");
    assert_eq!(act(&mut f, "activate", true), json!({"status": "activated", "id": id, "tagged": 4, "visited": 5}));
    assert_eq!(f.s.campaigns[&id].state, "ACTIVE");
    assert_eq!(f.g.ext(grandkid).unwrap().campaign, id as u32);
    assert_eq!(f.g.ext(kids[2]).unwrap().campaign, 9);
    assert_eq!(act(&mut f, "pause", true), json!({"status": "paused", "id": id}));
    assert_eq!(f.g.ext(root).unwrap().campaign, id as u32, "pausing hands nothing back");
    assert_eq!(act(&mut f, "explode", true), json!({"status": "bad-action"}));
    assert_eq!(act(&mut f, "done", true), json!({"status": "done", "id": id}));
    let now = f.now + 1000;
    let o = f.run(PeopleInput::CampaignAction { now, campaign: 77, action: "done".into(), staff: true });
    assert_eq!(o.status, "unknown-campaign");
}

// ------------------------------------------------------------ replay

// ------------------------------------------------------------ descriptions of openings (29-Dec-2026)

impl Fx {
    fn describe(&mut self, key: &str, text: &str, link: &str, account: &str, ip: &str) -> &'static str {
        let now = self.now + 1000;
        self.run(PeopleInput::Describe {
            now,
            key: key.into(),
            text: text.into(),
            link: link.into(),
            account: account.into(),
            ip: ip.into(),
        })
        .status
    }

    fn decide(&mut self, id: u64, action: &str) -> &'static str {
        let now = self.now + 1000;
        self.run(PeopleInput::ModerateDescription { now, approver: "boss".into(), id: Some(id), action: action.into() }).status
    }

    fn shown(&self, key: &str) -> Option<&str> {
        self.s.names.description(key).map(|d| d.text.as_str())
    }
}

/// Only an opening has one, and only what an approver let in shows.
#[test]
fn a_description_shows_once_it_is_approved() {
    let mut f = Fx::new();
    let (pos, unnamed) = (f.pos.clone(), f.unnamed.clone());
    assert_eq!(f.describe(&unnamed, "A position nobody named.", "", "", "1.1.1.1"), "unnamed");
    assert_eq!(f.describe(&"f".repeat(64), "A position not in the tree.", "", "", "1.1.1.1"), "missing");
    assert_eq!(f.describe(&pos, "too short", "", "", "1.1.1.1"), "invalid");
    assert_eq!(f.describe(&pos, &"a".repeat(401), "", "", "1.1.1.1"), "invalid");
    assert_eq!(f.describe(&pos, "The rook lift nobody expects.", "lichess.org/abcd1234", "", "1.1.1.1"), "bad-link");
    assert!(f.s.names.descriptions.is_empty());
    // The spaces and line ends are made one space each.
    assert_eq!(f.describe(&pos, "  The rook lift\n\n nobody expects. ", "https://lichess.org/abcd1234", "", "1.1.1.1"), "ok");
    assert_eq!(f.s.names.descriptions[&1].text, "The rook lift nobody expects.");
    assert_eq!(f.shown(&pos), None, "it waits for an approver");
    assert_eq!(f.decide(1, "remove"), "ignored", "it is not shown yet");
    assert_eq!(f.decide(1, "approve"), "APPROVED");
    assert_eq!(f.decide(1, "reject"), "ignored", "already decided");
    assert_eq!(f.shown(&pos), Some("The rook lift nobody expects."));
    assert_eq!(f.describe(&pos, "The rook lift nobody expects.", "https://lichess.org/abcd1234", "", "2.2.2.2"), "unchanged");

    // A better one takes its place; taking that one off brings nothing back.
    assert_eq!(f.describe(&pos, "The rook lift Lesha found.", "", "eve", "3.3.3.3"), "ok");
    assert_eq!(f.decide(2, "approve"), "APPROVED");
    assert_eq!(f.shown(&pos), Some("The rook lift Lesha found."));
    assert_eq!(f.s.names.descriptions[&1].status, "REPLACED");
    assert_eq!(f.decide(2, "remove"), "REMOVED");
    assert_eq!(f.shown(&pos), None);
}

/// The author's own waiting text is replaced; one address cannot fill the
/// list.
#[test]
fn a_waiting_description_is_rewritten_by_its_author_only() {
    let mut f = Fx::new();
    let (pos, nf3) = (f.pos.clone(), f.nf3.clone());
    assert_eq!(f.describe(&pos, "First words of eve.", "", "eve", "1.1.1.1"), "ok");
    assert_eq!(f.describe(&pos, "Second words of eve.", "", "eve", "9.9.9.9"), "updated", "from another address too");
    assert_eq!(f.describe(&pos, "Words without an account.", "", "", "9.9.9.9"), "duplicate");
    assert_eq!(f.describe(&pos, "Words of someone else.", "", "", "2.2.2.2"), "ok");
    assert_eq!(f.describe(&pos, "Better words of someone else.", "", "", "2.2.2.2"), "updated");
    let texts: Vec<&str> = f.s.names.descriptions.values().map(|d| d.text.as_str()).collect();
    assert_eq!(texts, ["Second words of eve.", "Better words of someone else."]);
    for i in 0..10 {
        let id = f.s.names.descriptions.keys().next_back().unwrap() + 1;
        assert_eq!(f.describe(&nf3, &format!("The King Knight Opening, take {i}."), "", "", "4.4.4.4"), "ok");
        assert_eq!(f.decide(id, "reject"), "REJECTED");
    }
    assert_eq!(f.describe(&nf3, "The King Knight Opening, one more.", "", "", "4.4.4.4"), "rate-limited");
    f.now += 86_400_000;
    assert_eq!(f.describe(&nf3, "The King Knight Opening, one more.", "", "", "4.4.4.4"), "ok");
}

/// Every decision above is logged as `Meta` facts: replaying them rebuilds
/// the writer's state.
#[test]
fn the_logged_facts_rebuild_the_state() {
    let mut f = Fx::new();
    let (pos, nf3, unnamed) = (f.pos.clone(), f.nf3.clone(), f.unnamed.clone());
    let mut facts = Vec::new();
    let inputs = vec![
        PeopleInput::Suggest {
            now: 10,
            key: unnamed.clone(),
            name: "Clarus Gambit".into(),
            comment: String::new(),
            line: "h2h3".into(),
            account: String::new(),
            ip: "1.1.1.1".into(),
        },
        PeopleInput::Moderate { now: 11, approver: "boss".into(), suggestion: Some(2), action: "approve".into() },
        PeopleInput::NameVote {
            now: 12,
            key: pos.clone(),
            choice: "down".into(),
            voter: "t:x".into(),
            ip: "1.1.1.1".into(),
            minted: true,
            merge_voter: None,
            toggle: false,
        },
        PeopleInput::HideName {
            now: 13,
            approver: "boss".into(),
            ip: String::new(),
            position: nf3.clone(),
            comment: String::new(),
            action: "hide".into(),
        },
        PeopleInput::ProposeCampaign {
            now: 14,
            key: nf3.clone(),
            title: String::new(),
            line_san: "1. Nf3".into(),
            proposed_by: "eve".into(),
            token: "tok".into(),
            minted: false,
            ip: String::new(),
        },
        PeopleInput::VoteCampaign { now: 15, campaign: 1, token: "v".into(), name: String::new() },
        PeopleInput::Describe {
            now: 16,
            key: pos.clone(),
            text: "Where the name comes from.".into(),
            link: String::new(),
            account: "eve".into(),
            ip: "1.1.1.1".into(),
        },
        PeopleInput::ModerateDescription { now: 17, approver: "boss".into(), id: Some(1), action: "approve".into() },
    ];
    let start = f.s.clone();
    for i in &inputs {
        let (_, fs) = f.s.apply_in(Some(&mut f.g), i);
        facts.extend(fs);
    }
    let mut r = start;
    for fact in &facts {
        r.replay(fact);
    }
    assert_eq!(r, f.s);
    assert_eq!(f.s.names.routes[&unnamed], "h2h3");
    assert_eq!(f.shown(&pos), Some("Where the name comes from."));
}
