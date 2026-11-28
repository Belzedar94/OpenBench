//! A writer in miniature for the certificate and revocation tests: a fixture
//! graph, the doors' environment, and the queue half the writer runs for the
//! doors' intents (tombstones, the disputed reanalysis, CAS-7.1 absorption),
//! with `settle_revocation_event` as the contract says.
#![allow(dead_code)]

use av2_closure::revoke::{Reanalysis, plan_disputed_reanalysis, settle_revocation_event};
use av2_closure::{Intent, Out};
use av2_model::{PosId, Status};
use av2_rules::climb::ClimbEnv;
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Attribution, Effects, Event, NodeClosed};
use av2_rules::exact::BoardZeroing;
use av2_rules::loops::NoLoops;
use av2_rules::purchase::MemTasks;
use av2_rules::testkit::Fixture;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemTask {
    pub pos: PosId,
    pub generation: i32,
    pub budget: u64,
    pub multipv: u32,
    pub pending: bool,
    pub source: &'static str,
}

/// The task model and tombstones (the queue's state, in memory).
#[derive(Clone, Debug, Default)]
pub struct MemQueue {
    pub tasks: BTreeMap<u64, MemTask>,
    pub dead: BTreeSet<PosId>,
    pub next_id: u64,
}

impl MemQueue {
    pub fn add_task(&mut self, pos: PosId, generation: i32, budget: u64, multipv: u32, pending: bool, source: &'static str) -> u64 {
        self.next_id += 1;
        self.tasks.insert(self.next_id, MemTask { pos, generation, budget, multipv, pending, source });
        self.next_id
    }

    /// `Input::Revive`: how many of these were tombstones (v1's `revived`).
    pub fn revive(&mut self, positions: &[PosId]) -> u64 {
        positions.iter().filter(|p| self.dead.remove(p)).count() as u64
    }

    /// `Intent::DisputedReanalysis` with REV-3.1's rule; the task id.
    pub fn disputed_reanalysis(&mut self, pos: PosId, visits: i32) -> u64 {
        let pending =
            self.tasks.iter().filter(|(_, t)| t.pos == pos && t.pending).max_by_key(|(_, t)| t.generation).map(|(id, t)| (*id, t.budget));
        let generations: BTreeSet<i32> = self.tasks.values().filter(|t| t.pos == pos).map(|t| t.generation).collect();
        match plan_disputed_reanalysis(pending, visits, &generations) {
            Reanalysis::Raise { task, budget, multipv } => {
                let t = self.tasks.get_mut(&task).unwrap();
                t.budget = budget;
                t.multipv = multipv;
                task
            }
            Reanalysis::Create { generation, budget, multipv } => self.add_task(pos, generation, budget, multipv, true, "AUTO"),
        }
    }
}

/// One call on the effect sink or one door event, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Logged {
    Closed(NodeClosed),
    Rules(Event),
    ProofRefresh(Vec<PosId>),
}

/// The effect sink: records, and absorbs the closed position's PENDING
/// tasks (the writer's `Input::PositionClosed`, CAS-7.1).
pub struct Sink {
    pub log: Vec<Logged>,
    pub q: Rc<RefCell<MemQueue>>,
}

impl Effects for Sink {
    fn node_closed(&mut self, closed: NodeClosed) {
        for t in self.q.borrow_mut().tasks.values_mut() {
            if t.pos == closed.pos {
                t.pending = false;
            }
        }
        self.log.push(Logged::Closed(closed));
    }
    fn event(&mut self, e: Event) {
        self.log.push(Logged::Rules(e));
    }
    fn proof_refresh(&mut self, s: &[PosId]) {
        self.log.push(Logged::ProofRefresh(s.to_vec()));
    }
}

pub struct W {
    pub f: Fixture,
    pub q: Rc<RefCell<MemQueue>>,
    pub sink: Sink,
    pub out: Out,
    pub cfg: RulesConfig,
    pub attribution: Attribution,
}

impl W {
    pub fn new() -> W {
        let q = Rc::new(RefCell::new(MemQueue::default()));
        W {
            f: Fixture::new(),
            sink: Sink { log: Vec::new(), q: q.clone() },
            q,
            out: Out::default(),
            cfg: RulesConfig::default(),
            attribution: Attribution::default(),
        }
    }

    /// Run one door with the doors' environment, then apply its intents as
    /// the writer does and settle `CLOSURE_REVOKED`.
    pub fn door<T>(&mut self, op: impl FnOnce(&mut av2_rules::testkit::TestGraph, &mut ClimbEnv, &mut Out) -> T) -> T {
        let mut z = BoardZeroing;
        let mut loops = NoLoops;
        let mut tasks = MemTasks::default();
        let start = self.out.intents.len();
        let r = {
            let mut env = ClimbEnv {
                cfg: &self.cfg,
                effects: &mut self.sink,
                zeroing: &mut z,
                tasks: &mut tasks,
                loops: &mut loops,
                attribution: &self.attribution,
            };
            op(&mut self.f.g, &mut env, &mut self.out)
        };
        self.apply_intents(start);
        r
    }

    /// The writer's half of the intents from `start` on.
    pub fn apply_intents(&mut self, start: usize) {
        let intents: Vec<Intent> = self.out.intents[start..].to_vec();
        let (mut revived, mut requeued, mut revoked_any) = (0u64, None, false);
        for i in &intents {
            match i {
                Intent::Revive { positions } => {
                    if revoked_any {
                        settle_revocation_event(&mut self.out, revived, requeued);
                        requeued = None;
                    }
                    revived = self.q.borrow_mut().revive(positions);
                    revoked_any = true;
                }
                Intent::DisputedReanalysis { pos } => {
                    let visits = self.f.ext(*pos).visits;
                    let id = self.q.borrow_mut().disputed_reanalysis(*pos, visits);
                    if revoked_any {
                        requeued = Some(id);
                    }
                }
                _ => {}
            }
        }
        if revoked_any {
            settle_revocation_event(&mut self.out, revived, requeued);
        }
    }

    pub fn events(&self, kind: &str) -> Vec<serde_json::Value> {
        self.out.events.iter().filter(|e| e.kind == kind).map(|e| e.payload.clone()).collect()
    }

    pub fn kinds(&self) -> Vec<&'static str> {
        self.out.events.iter().map(|e| e.kind).collect()
    }

    pub fn closed(&self) -> Vec<&NodeClosed> {
        self.sink.log.iter().filter_map(|l| if let Logged::Closed(c) = l { Some(c) } else { None }).collect()
    }

    pub fn status(&self, id: PosId) -> Status {
        self.f.core(id).status()
    }
}
