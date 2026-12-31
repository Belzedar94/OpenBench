//! The single entry point of the writer: one input in, one output and its
//! deltas out.

use crate::env::QueueEnv;
use crate::input::*;
use crate::model::*;
use crate::selector::Refill;
use crate::state::{Delta, Event, QueueState};

/// The result of applying one input.
#[derive(Clone, Debug, PartialEq)]
pub struct Applied {
    pub output: Output,
    /// Every row the input changed, as logged (see `state`).
    pub deltas: Vec<Delta>,
    /// Events for the projection (v1 `DBEvent` rows).
    pub events: Vec<Event>,
    /// Ladder fields the writer must put in these positions' ext records in
    /// the same batch, before the next input (`state::Ladder::store_in`).
    pub ladder: Vec<(u64, crate::state::Ladder)>,
}

impl QueueState {
    /// Apply one input.  Pure: the result depends only on the state, the
    /// input, the graph as `env` reads it and what `refill` proposes from
    /// them.  The deltas reproduce the change without any of those.
    pub fn apply(&mut self, input: &Input, env: &dyn QueueEnv, refill: &mut dyn Refill) -> Applied {
        self.forget_tx();
        let output = match input {
            Input::Lease(r) => Output::Lease(self.lease(r, env, refill)),
            Input::Heartbeat(r) => Output::Heartbeat(self.heartbeat(r)),
            Input::Submit(r) => Output::Submit(self.submit(r, env)),
            Input::Release(r) => Output::Release { released: self.release(r, env) },
            Input::SolveAcquire(r) => Output::SolveAcquire { task: self.solve_acquire(r) },
            Input::SolveHeartbeat(r) => Output::SolveHeartbeat { ok: self.solve_heartbeat(r) },
            Input::SolveSubmit(r) => Output::SolveSubmit(self.solve_submit(r)),
            Input::Request(r) => match self.queue_request(r, env) {
                Ok(out) => Output::Request(out),
                Err(positions) => Output::Expand { positions },
            },
            Input::Withdraw { now, account, task } => Output::Status { status: self.withdraw(account, *task, *now, env).into() },
            Input::TakeBack { now, account, task } => {
                let status = match self.tasks.get(task) {
                    Some(t) if !t.background => "by-hand",
                    _ => self.withdraw(account, *task, *now, env),
                };
                Output::Status { status: status.into() }
            }
            Input::Undo { account, task, .. } => Output::Status { status: self.undo(account, *task, env).into() },
            Input::ClearQueue { now, account, max } => {
                let (withdrawn, handed, remaining) = self.clear_own_queue(account, *now, *max, env);
                Output::Cleared { withdrawn, handed, remaining }
            }
            Input::Bump { account, task, lift, .. } => Output::Status { status: self.bump(account, *task, *lift).into() },
            Input::SetPref { account, pref, .. } => {
                if !account.is_empty() {
                    self.prefs.insert(account.clone(), pref.clone());
                    self.tx.prefs.insert(account.clone());
                }
                Output::Ok
            }
            Input::SetServing { account, machine, serving, .. } => {
                if !account.is_empty() {
                    let base: String = machine_base(machine).chars().take(64).collect();
                    self.serving.insert((account.clone(), base.clone()), serving.clone());
                    self.tx.serving.insert((account.clone(), base));
                }
                Output::Ok
            }
            Input::Backfill { now } => {
                let (closed, shadowed) = self.backfill(*now, env);
                Output::Backfill { closed, shadowed }
            }
            Input::AbsorbCovered { now, tasks } => Output::Absorbed { count: self.absorb_covered(tasks, *now, env) },
            Input::PositionClosed { now, pos } => {
                // CAS-7: every closure absorbs all PENDING tasks of the position.
                let ids: Vec<u64> = self.live_tasks_of(*pos).iter().map(|t| t.id).collect();
                Output::Absorbed { count: self.absorb(&ids, *now) }
            }
            Input::Landed { now, pos, task, arbiter, trusted } => {
                // EXP-5.2 / Q-3.13: PENDING tasks of the position the pass covers
                // (a `trusted_only` row only by a trusted pass).
                let ids: Vec<u64> = self
                    .live_tasks_of(*pos)
                    .iter()
                    .filter(|t| Some(t.id) != *task && t.budget <= *arbiter && (*trusted || !t.trusted_only))
                    .map(|t| t.id)
                    .collect();
                Output::Absorbed { count: self.absorb(&ids, *now) }
            }
            // PRI-1.7: v1 rewrites `priority = 0.0` only where
            // `priority <= DEAD / 2` (`ingest.py` revive paths); any other
            // position keeps its stored value.  A tombstone is one of the
            // queue's (`dead`) or one the stored priorities carry.
            Input::Revive { positions, .. } => {
                for &p in positions {
                    if self.dead.contains(&p) || env.queue_rank(p) <= crate::consts::DEAD / 2.0 {
                        self.revive(p);
                    }
                }
                Output::Ok
            }
            Input::Mint { now, plan } => {
                let (created, pending) = self.apply_mint(plan, *now, env);
                Output::Minted { created, pending }
            }
            Input::Pool { now, target } => Output::Made { count: self.top_up_pool(env, refill, *now, *target) },
            Input::Arm { now, step } => Output::Made { count: self.arm_step(step, *now, env) },
            Input::Purchases { .. } | Input::Import { .. } => Output::Ok,
            Input::Cascade { now, pos, open_before } => Output::Made { count: self.queue_value_cascade(*pos, *open_before, *now, env) },
            Input::BulkChildren { now, account, pos, route, source, children } => Output::Made {
                count: self.enqueue_unexplored_children(
                    *pos,
                    crate::consts::UNEXPLORED_CLICK_CAP,
                    *source,
                    account,
                    route,
                    children.clone(),
                    *now,
                    env,
                ),
            },
            Input::VerifyBuy { now, account, pos, route } => {
                let (state, budget) = self.buy_verification(*pos, account, route, *now, env);
                Output::VerifyBuy { state, budget }
            }
            Input::Tick { now } => {
                let recycled_solves = self.recycle_stale_solve_leases(*now);
                let pruned = self.prune(*now, env);
                Output::Tick { recycled_solves, pruned }
            }
            Input::SetConfig { config, .. } => {
                self.config = (**config).clone();
                self.tx.config = true;
                Output::Ok
            }
            Input::UncertaintyExpand { now, keys } => Output::Made { count: self.uncertainty_expand(keys, *now, env) },
            Input::WitnessRefuted { now, pos, parents } => Output::Made { count: self.witness_refuted_revisit(*pos, parents, *now, env) },
            Input::BacklogLoad { now, backlog, positions } => self.backlog_load(backlog, positions, *now),
            Input::BacklogAdopt { now, account, backlog, size } => Output::Adoption(self.backlog_adopt(account, backlog, *size, *now, env)),
            Input::BacklogSubscribe { now, account, backlog, size } => {
                Output::Status { status: self.backlog_subscribe(account, backlog, *size, *now).into() }
            }
            Input::BacklogUnsubscribe { account, backlog, .. } => {
                Output::Status { status: self.backlog_unsubscribe(account, backlog).into() }
            }
            Input::BacklogTopUp { now, active_accounts, max_subscriptions, step_budget } => {
                Output::TopUp(self.backlog_top_up(active_accounts, *max_subscriptions, *step_budget, *now, env))
            }
            Input::BacklogHouse { now, lists, cap } => Output::Adoption(self.backlog_house(lists, *cap, *now, env)),
            Input::Sweep16 { now, sweep } => self.sweep_op(sweep, *now, env),
            Input::LandingArms { now, pos, parents, interior } => {
                // Q-8.23, v1 order after the value cascade: idle repair, then autosolve.
                let repaired = self.repair_from_landing(*pos, parents, *interior, *now, env);
                let autosolved = self.autosolve_from_landing(*pos, *now, env);
                Output::LandingArms { repaired, autosolved }
            }
            Input::HistoryWalk { now, step } => Output::Made { count: self.history_walk_step(step, *now, env) },
            Input::BacklogLoadClearWins { now, rows } => self.backlog_load_clear_wins(rows, *now),
            Input::BacklogTier { moves, .. } => self.backlog_tier(moves),
            Input::BacklogHeld { now, backlog, rows, gone } => self.backlog_held(backlog, rows, gone, *now),
            Input::ResetBacklogState { arm, .. } => {
                self.reset_backlog_state(*arm);
                Output::Ok
            }
            Input::DisputedReanalysis { now, pos } => {
                let (task, created) = self.disputed_reanalysis(*pos, *now, env);
                Output::Reanalysis { task, created }
            }
            Input::ClaimReanalysis { now, pos, task } => match self.claim_reanalysis(*pos, *task, *now, env) {
                Some((task, created)) => Output::Reanalysis { task, created },
                None => Output::Ok,
            },
            Input::AccountCap { now, account } => {
                let full = self.account_queue_full(account, env);
                if full {
                    self.lane_cap_receipt(account, env.request_queue_cap(account), *now);
                }
                Output::Status { status: if full { "queue-full-account" } else { "ok" }.into() }
            }
            Input::RequestReceipt { now, ip, pos } => {
                self.log_request(ip, *pos, *now);
                Output::Ok
            }
            Input::LabelRoute { task, route, .. } => Output::Status { status: self.label_route(*task, route).into() },
            Input::DescendFrontier { now, pos, account, route, background } => {
                match self.descend_frontier(*pos, account, route, *background, *now, env) {
                    crate::request::Outcome::NeedsExpansion(positions) => Output::Expand { positions },
                    o => {
                        let detail = match &o {
                            crate::request::Outcome::Walked { detail, .. } => detail.clone(),
                            _ => serde_json::Map::new(),
                        };
                        Output::Walked { status: o.status().to_string(), detail }
                    }
                }
            }
        };
        let (deltas, events, ladder) = self.finish();
        Applied { output, deltas, events, ladder }
    }
}
