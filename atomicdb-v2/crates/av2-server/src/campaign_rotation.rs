//! Community rotation of the active campaign (rules-spec-queue Q-11.3).
//!
//! v1: `atomicdb/community_campaign.py:rotate`, run by
//! `manage.py rotate_community_campaign` from
//! `atomicdb-community-campaign.timer` every 10 minutes.  The most-voted open
//! campaign whose root is still unsolved is the ACTIVE one (the selector's
//! campaign bonus pushes it); the others that were ACTIVE are PAUSED (they
//! keep their tags).  Hysteresis: the incumbent keeps its place on a tie, a
//! challenger needs strictly more votes.
//!
//! In v2 the rotation is a writer input ([`PeopleInput::RotateCampaigns`]):
//! the decision reads the writer-owned campaign table ([`PeopleState`]) and
//! the roots' status in the graph, and the activation tags the subtree that
//! already exists (`people::tag_subtree`, as the owner's button does), all
//! in one writer step, as v1's `atomic()`.  Each state change logs one
//! `CampaignState` meta fact, so the projection and recovery see exactly
//! what the campaign door would have logged.  [`spawn`] is the timer: a
//! thread that submits the input every [`ROTATE_EVERY`].

use crate::people::{Ms, OPEN_STATES, PeopleInput, PeopleOutput, PeopleState};
use av2_facts::Fact;
use av2_facts::meta::{Meta, MetaOp};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// v1's timer: `OnCalendar=*:0/10`.
pub const ROTATE_EVERY: Duration = Duration::from_secs(600);

/// v1's summary: `{'active', 'activated', 'paused': [names], 'tagged'}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RotationSummary {
    pub active: Option<String>,
    pub activated: Option<String>,
    pub paused: Vec<String>,
    pub tagged: usize,
}

impl RotationSummary {
    /// The JSON the v1 command printed (`json.dumps(..., sort_keys=True)`).
    pub fn to_json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("activated".into(), serde_json::json!(self.activated));
        m.insert("active".into(), serde_json::json!(self.active));
        m.insert("paused".into(), serde_json::json!(self.paused));
        m.insert("tagged".into(), serde_json::json!(self.tagged));
        serde_json::Value::Object(m)
    }
}

/// Is the root of a campaign an open position of the graph
/// (`root__status='UNKNOWN'`)?  A root the graph does not hold is not a
/// candidate (v1's foreign key always held one).
fn root_unsolved(g: &dyn av2_model::GraphRead, key: &str) -> bool {
    let Ok(k) = av2_model::Key::from_hex(key) else { return false };
    g.lookup(&k.fingerprint()).is_some_and(|id| g.core(id).status() == av2_model::Status::Unknown)
}

/// `community_campaign.rotate()`: the summary and the facts to log.  Pure:
/// no clock, no I/O; `now` stamps the state changes (`activated_at`).
pub fn rotate(s: &mut PeopleState, g: &mut dyn av2_model::GraphWrite, now: Ms) -> (RotationSummary, Vec<Fact>) {
    let mut summary = RotationSummary::default();
    // `_candidates()`: open campaigns on an unsolved root, most voted first,
    // oldest (lowest id) first.
    let mut candidates: Vec<(u64, u64)> = s
        .campaigns
        .iter()
        .filter(|(_, c)| OPEN_STATES.contains(&c.state.as_str()) && root_unsolved(&*g, &c.root))
        .map(|(id, c)| (*id, c.voters.len() as u64))
        .collect();
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let is_active = |s: &PeopleState, id: u64| s.campaigns.get(&id).is_some_and(|c| c.state == "ACTIVE");
    let actives: Vec<(u64, u64)> = candidates.iter().copied().filter(|(id, _)| is_active(s, *id)).collect();
    // ACTIVE campaigns that are not candidates (a solved root that slipped
    // past the ingest's CAMPAIGN_CLOSED): paused below.
    let stale: Vec<u64> =
        s.campaigns.iter().filter(|(id, c)| c.state == "ACTIVE" && !candidates.iter().any(|(k, _)| k == *id)).map(|(id, _)| *id).collect();
    let leader = candidates.first().copied();
    let incumbent = actives.first().copied();
    let winner = match (leader, incumbent) {
        (Some(l), Some(i)) if l.1 <= i.1 => Some(i),
        _ => leader,
    };
    let winner_id = winner.map(|w| w.0);
    let mut to_pause: Vec<u64> = actives.iter().skip(1).map(|a| a.0).collect();
    to_pause.extend(stale);
    if let Some(i) = incumbent.filter(|i| Some(i.0) != winner_id) {
        to_pause.push(i.0);
    }
    let mut facts = Vec::new();
    let mut set_state = |s: &mut PeopleState, id: u64, state: &str| {
        let op = MetaOp::CampaignState { id, state: state.into() };
        s.change(now, &op);
        facts.push(Meta::new(now, op).to_fact());
    };
    for id in to_pause {
        if is_active(s, id) {
            set_state(s, id, "PAUSED");
            summary.paused.push(s.campaigns[&id].name.clone());
        }
    }
    if let Some(id) = winner_id {
        if !is_active(s, id) {
            set_state(s, id, "ACTIVE");
            let (tagged, _visited) = crate::people::tag_subtree(g, &s.campaigns[&id].root, id);
            summary.activated = Some(s.campaigns[&id].name.clone());
            summary.tagged = tagged;
        }
        summary.active = Some(s.campaigns[&id].name.clone());
    }
    (summary, facts)
}

/// The writer's side of [`PeopleInput::RotateCampaigns`]: `ok` when a
/// campaign changed state (and was logged), `unchanged` otherwise; `data`
/// is v1's summary.  Without the graph nothing can be decided (`no-graph`).
pub fn decide(s: &mut PeopleState, g: Option<&mut dyn av2_model::GraphWrite>, now: Ms) -> (PeopleOutput, Vec<Fact>) {
    let Some(g) = g else {
        return (PeopleOutput { status: "no-graph", campaign: None, data: None }, Vec::new());
    };
    let (summary, facts) = rotate(s, g, now);
    let status = if facts.is_empty() { "unchanged" } else { "ok" };
    (PeopleOutput { status, campaign: None, data: Some(summary.to_json()) }, facts)
}

/// How the timer hands the input to the writer (`Service::submit_wait`).
pub type Submit = Box<dyn Fn(PeopleInput) -> Result<PeopleOutput, String> + Send + Sync>;

/// One pass of the timer: submit the rotation and report what it did.
pub fn run_once(submit: &Submit, now: Ms) -> Result<PeopleOutput, String> {
    let out = submit(PeopleInput::RotateCampaigns { now })?;
    if out.logged() {
        let summary = out.data.as_ref().map(|d| d.to_string()).unwrap_or_default();
        eprintln!("av2-campaigns: rotation {summary}");
    }
    Ok(out)
}

/// The timer (v1's `atomicdb-community-campaign.timer`): a first pass at
/// start (v1's `Persistent=true` catches up a missed run), then one every
/// `every`.  Stops when `stop` is set.
pub fn spawn(
    submit: Submit,
    clock: Arc<dyn Fn() -> Ms + Send + Sync>,
    every: Duration,
    stop: Arc<AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("av2-campaigns".into()).spawn(move || {
        let mut last: Option<Instant> = None;
        while !stop.load(Ordering::Acquire) {
            if last.is_none_or(|t| t.elapsed() >= every) {
                last = Some(Instant::now());
                if let Err(e) = run_once(&submit, clock()) {
                    eprintln!("av2-campaigns: rotation failed: {e}");
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::people::CampaignRow;
    use av2_model::{Closure, Edge, GraphRead, GraphWrite, Key, Move, PosId, Proof, Status};
    use av2_rules::testkit::TestGraph;

    fn k(c: char) -> String {
        c.to_string().repeat(64)
    }

    /// Positions `a` (root of 1. Nf3), `b` and `c` below it (as v1's `_line`),
    /// plus `d` a child of `b` (the subtree the activation tags).
    fn graph() -> TestGraph {
        let mut g = TestGraph::new();
        for c in ['a', 'b', 'c', 'd'] {
            g.create(Key::from_hex(&k(c)).unwrap().fingerprint(), None, av2_model::Core::default()).unwrap();
        }
        let e = |child: u64, uci: &str| Edge { child: PosId(child), mv: Move::parse(uci).unwrap() };
        g.set_children(PosId(0), &[e(1, "e7e5"), e(2, "f7f6")]).unwrap();
        g.set_children(PosId(1), &[e(3, "e2e4")]).unwrap();
        g
    }

    fn id_of(g: &TestGraph, c: char) -> PosId {
        g.lookup(&Key::from_hex(&k(c)).unwrap().fingerprint()).unwrap()
    }

    /// `_campaign_on(pos, state, votes=n, name=...)`.
    fn campaign_on(s: &mut PeopleState, id: u64, root: char, state: &str, votes: usize, name: &str) {
        let voters = (0..votes).map(|i| format!("{name}-{i}")).collect();
        s.campaigns.insert(id, CampaignRow { name: name.into(), root: k(root), state: state.into(), voters, ..CampaignRow::default() });
        s.next_campaign = s.next_campaign.max(id + 1);
    }

    fn state(s: &PeopleState, id: u64) -> &str {
        &s.campaigns[&id].state
    }

    #[test]
    fn the_most_voted_proposal_becomes_active() {
        let (mut s, mut g) = (PeopleState::default(), graph());
        campaign_on(&mut s, 1, 'a', "PROPOSED", 2, "low");
        campaign_on(&mut s, 2, 'b', "PROPOSED", 9, "high");
        let (summary, facts) = rotate(&mut s, &mut g, 10);
        assert_eq!(summary.activated.as_deref(), Some("high"));
        assert_eq!(summary.active.as_deref(), Some("high"));
        assert_eq!((state(&s, 2), state(&s, 1)), ("ACTIVE", "PROPOSED"));
        assert_eq!(facts.len(), 1);
        // The subtree below the root is tagged as the owner's button does
        // (b and its child d; a and c are outside it).
        assert_eq!(summary.tagged, 2);
        assert_eq!(g.ext(id_of(&g, 'b')).map(|e| e.campaign), Some(2));
        assert_eq!(g.ext(id_of(&g, 'd')).map(|e| e.campaign), Some(2));
        assert!(g.ext(id_of(&g, 'a')).is_none_or(|e| e.campaign == 0));
    }

    #[test]
    fn a_tie_keeps_the_incumbent() {
        let (mut s, mut g) = (PeopleState::default(), graph());
        campaign_on(&mut s, 1, 'a', "ACTIVE", 5, "inc");
        campaign_on(&mut s, 2, 'b', "PROPOSED", 5, "ch");
        let (summary, facts) = rotate(&mut s, &mut g, 10);
        assert_eq!(summary.active.as_deref(), Some("inc"));
        assert_eq!(summary.activated, None);
        assert_eq!(state(&s, 2), "PROPOSED");
        assert!(facts.is_empty(), "nothing changed, nothing is logged");
    }

    #[test]
    fn more_votes_take_over_and_the_old_one_is_paused() {
        let (mut s, mut g) = (PeopleState::default(), graph());
        campaign_on(&mut s, 1, 'a', "ACTIVE", 5, "old");
        campaign_on(&mut s, 2, 'b', "PROPOSED", 6, "new");
        let (summary, _) = rotate(&mut s, &mut g, 10);
        assert_eq!((state(&s, 2), state(&s, 1)), ("ACTIVE", "PAUSED"));
        assert_eq!(summary.paused, vec!["old".to_string()]);
    }

    #[test]
    fn a_solved_root_never_wins() {
        let (mut s, mut g) = (PeopleState::default(), graph());
        let c = id_of(&g, 'c');
        let mut core = g.core(c);
        core.set_status(Status::WhiteWin, Closure::Minimax, Proof::None);
        g.put_core(c, core).unwrap();
        campaign_on(&mut s, 1, 'c', "PROPOSED", 50, "solved");
        campaign_on(&mut s, 2, 'a', "PROPOSED", 1, "open");
        rotate(&mut s, &mut g, 10);
        assert_eq!((state(&s, 2), state(&s, 1)), ("ACTIVE", "PROPOSED"));
    }

    #[test]
    fn a_stale_active_on_a_solved_root_is_paused() {
        let (mut s, mut g) = (PeopleState::default(), graph());
        let c = id_of(&g, 'c');
        let mut core = g.core(c);
        core.set_status(Status::Draw, Closure::Minimax, Proof::None);
        g.put_core(c, core).unwrap();
        campaign_on(&mut s, 1, 'c', "ACTIVE", 50, "stale");
        let (summary, _) = rotate(&mut s, &mut g, 10);
        assert_eq!(state(&s, 1), "PAUSED");
        assert_eq!(summary, RotationSummary { paused: vec!["stale".into()], ..RotationSummary::default() });
    }

    #[test]
    fn only_one_stays_active() {
        let (mut s, mut g) = (PeopleState::default(), graph());
        campaign_on(&mut s, 1, 'a', "ACTIVE", 3, "one");
        campaign_on(&mut s, 2, 'b', "ACTIVE", 7, "two");
        rotate(&mut s, &mut g, 10);
        assert_eq!(s.active().count(), 1);
        assert_eq!((state(&s, 2), state(&s, 1)), ("ACTIVE", "PAUSED"));
    }

    #[test]
    fn done_campaigns_and_equal_votes_order_by_id() {
        let (mut s, mut g) = (PeopleState::default(), graph());
        campaign_on(&mut s, 1, 'a', "DONE", 99, "done");
        campaign_on(&mut s, 3, 'c', "PAUSED", 4, "later");
        campaign_on(&mut s, 2, 'b', "PROPOSED", 4, "older");
        let (summary, _) = rotate(&mut s, &mut g, 10);
        assert_eq!(summary.activated.as_deref(), Some("older"));
        assert_eq!((state(&s, 1), state(&s, 3)), ("DONE", "PAUSED"));
    }

    /// v1's command output (`"active": "cmd"`), keys sorted.
    #[test]
    fn the_summary_prints_as_v1() {
        let (mut s, mut g) = (PeopleState::default(), graph());
        campaign_on(&mut s, 1, 'a', "PROPOSED", 1, "cmd");
        let (out, _) = decide(&mut s, Some(&mut g), 10);
        assert_eq!(out.status, "ok");
        let text = out.data.unwrap().to_string();
        assert!(text.contains(r#""active":"cmd""#), "{text}");
        assert_eq!(text.find("activated"), Some(2));
        let (again, facts) = decide(&mut s, Some(&mut g), 20);
        assert_eq!((again.status, facts.len()), ("unchanged", 0));
        assert_eq!(decide(&mut s, None, 30).0.status, "no-graph");
    }

    /// The facts logged rebuild the same campaign states on replay.
    #[test]
    fn replay_gives_the_same_states() {
        let (mut s, mut g) = (PeopleState::default(), graph());
        campaign_on(&mut s, 1, 'a', "ACTIVE", 5, "old");
        campaign_on(&mut s, 2, 'b', "PROPOSED", 6, "new");
        let mut r = s.clone();
        let (_, facts) = rotate(&mut s, &mut g, 10);
        assert_eq!(facts.len(), 2);
        for f in &facts {
            r.replay(f);
        }
        assert_eq!(r, s);
    }

    /// The timer submits the input and stops on request.
    #[test]
    fn the_timer_submits_and_stops() {
        use std::sync::atomic::AtomicUsize;
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let submit: Submit = Box::new(move |i| {
            assert!(matches!(i, PeopleInput::RotateCampaigns { now: 42 }));
            n2.fetch_add(1, Ordering::SeqCst);
            Ok(PeopleOutput { status: "unchanged", campaign: None, data: None })
        });
        let stop = Arc::new(AtomicBool::new(false));
        let h = spawn(submit, Arc::new(|| 42), Duration::from_secs(3600), stop.clone()).unwrap();
        let t0 = Instant::now();
        while n.load(Ordering::SeqCst) == 0 && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Release);
        h.join().unwrap();
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }
}
