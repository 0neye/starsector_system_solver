//! Test portfolios against real construction queues and shared resources.

use super::super::{stats, COLONIZE_COST};
use super::*;
use crate::constants::{AdminType, FACILITY_DATA};
use crate::planet::BuildStatus;
use rayon::prelude::*;
use std::sync::atomic::Ordering::Relaxed;

struct Task {
    hash: u64,
    plan: Colony,
    pending: Vec<F>,
}

impl Task {
    fn configure(&self, state: &mut State, settings: SolverSettings, built: Option<F>) {
        let c = self.plan;
        let h = self.hash;
        if built.is_none() {
            if !state.system().planets()[&h].has_hazard_pay() {
                state.apply_unscored(&Action::SetHazardPay(h, true), false);
            }
            if c.free_port && !state.system().planets()[&h].is_free_port() {
                state.apply_unscored(&Action::SetFreePort(h, true), false);
            }
            if c.cores & ADMIN != 0
                && state.system().planets()[&h].admin() == AdminType::Base
                && state.balance().alpha_cores() > 0
            {
                state.apply_unscored(&Action::UpgradeAdmin(h), false);
            }
        }
        // New builds receive their upgrades at the start of the chain.
        // At setup an existing facility may already be a later tier.
        let target = |f| bit(if built.is_none() { upgrade_root(f) } else { f });
        if built.is_some_and(|f| (c.cores | c.improve) & bit(f) == 0) && c.items == 0 {
            return;
        }
        let mut upgrades = Vec::new();
        let p = &state.system().planets()[&h];
        for f in p
            .facilities()
            .iter()
            .filter(|f| built.map_or(true, |new| *f.facility_type() == new))
        {
            f.append_possible_actions(
                p,
                state.balance(),
                settings.exclude_upgrades(),
                &mut upgrades,
            );
        }
        for action in upgrades {
            let wanted = match action {
                Action::AddImprovement(_, f) => {
                    let n = state.system().planets()[&h].get_num_facility_improvements();
                    c.improve & target(f) != 0
                        && state.balance().story_points() >= improvement_story_point_cost(n)
                }
                Action::AddAlphaCore(_, f) => {
                    c.cores & target(f) != 0 && state.balance().alpha_cores() > 0
                }
                Action::InstallItem(_, f, item) => {
                    c.items & (1 << item as u8) != 0
                        && state.balance().colony_items().contains_key(&item)
                        && !state.system().planets()[&h]
                            .get_facility(f)
                            .unwrap()
                            .has_colony_item()
                }
                _ => false,
            };
            if wanted {
                state.apply_unscored(&action, false);
            }
        }
    }
}

pub(super) fn snapshot(state: &State, month: i32, prefix: usize, waits: usize) -> Outcome {
    // Scoring has already refreshed the changing colonies. Read both
    // safety metrics from the same snapshot without scanning facilities.
    let mut count = 0;
    let mut stability = 0;
    let mut defense = 0.;
    for p in state.system().planets().values().filter(|p| p.has_colony()) {
        let e = p.economy();
        count += 1;
        stability += e.stability;
        defense += e.ground_defense;
    }
    let divisor = count.max(1) as f64;
    let len = prefix + state.action_log().len();
    Outcome {
        income: state.balance().net_income(),
        stability: stability as f64 / divisor,
        defense: defense / divisor,
        month,
        // A different grouping of waits is still the same player effort.
        moves: len - waits,
        len,
    }
}

/// The live construction budget and ordering are shared across every
/// candidate. Each worker owns its copy of the mutable starting state.
pub(super) struct Scheduler<'a> {
    pub(super) hashes: &'a [u64],
    pub(super) reserve_funds: bool,
    pub(super) horizon: i32,
    pub(super) settings: SolverSettings,
    pub(super) start: Instant,
    pub(super) deadline: Duration,
}

impl Scheduler<'_> {
    pub(super) fn stopped(&self) -> bool {
        should_stop(self.start, self.deadline)
    }

    /// Schedule a portfolio without relying on the projection for legality,
    /// affordability, or the income attached to a reported point.
    pub(super) fn simulate(
        &self,
        mut state: State,
        plan: &[Colony],
        mut observe: impl FnMut(Outcome),
    ) -> Vec<Action> {
        let horizon = self.horizon;
        let settings = self.settings;
        let hashes = self.hashes;
        let mut actions = Vec::new();
        let mut waits = 0;
        observe(snapshot(&state, 0, 0, 0));
        if state.system().can_build_makeshift_comm_relay() {
            state.apply_unscored(&Action::BuildMakeshiftCommRelay, false);
        }
        let mut tasks: Vec<_> = hashes
            .iter()
            .zip(plan)
            .filter(|(_, c)| c.active)
            .map(|(&hash, &c)| Task {
                hash,
                plan: c,
                pending: build_order(c).collect(),
            })
            .collect();
        tasks.sort_by_key(|t| !t.plan.rush);
        for task in &tasks {
            if state.system().planets()[&task.hash].has_colony() {
                task.configure(&mut state, settings, None);
            }
        }

        if !state.action_log().is_empty() {
            state.refresh_income();
        }
        let mut month = 0;
        while month <= horizon {
            observe(snapshot(&state, month, actions.len(), waits));
            if self.stopped() {
                break;
            }
            let mut next_cost = f64::INFINITY;
            let mut pending_upkeep = false;
            'tasks: for task in &mut tasks {
                let h = task.hash;
                if !state.system().planets()[&h].has_colony() {
                    // New construction takes at least two months. Release
                    // the buffer once it can only help settle another colony.
                    let reserve = if !task.plan.rush
                        && horizon - month >= 2
                        && state.system().planets().values().any(Planet::has_colony)
                    {
                        300_000.0
                    } else {
                        0.0
                    };
                    if state.balance().credits() < COLONIZE_COST + reserve {
                        next_cost = next_cost.min(COLONIZE_COST + reserve);
                        continue;
                    }
                    state.apply_unscored(&Action::Colonize(h), false);
                    task.configure(&mut state, settings, None);
                    state.refresh_income();
                    pending_upkeep = false;
                    observe(snapshot(&state, month, actions.len(), waits));
                }

                loop {
                    let p = &state.system().planets()[&h];
                    if task.pending.is_empty() {
                        break;
                    }
                    if !settings.allow_parallel_builds
                        && p.facilities().iter().any(|f| f.remaining_build_days() > 0)
                    {
                        break;
                    }
                    let free_slot = p.can_add_industry();
                    let mut next = None;
                    for (k, &f) in task.pending.iter().enumerate() {
                        let data = &FACILITY_DATA[&f];
                        if data.build_time.div_ceil(30) as i32 > horizon - month
                            || p.build_status(f, data, free_slot) != BuildStatus::Ready
                        {
                            continue;
                        }
                        if state.balance().credits() >= data.build_cost as f64 {
                            next = Some(k);
                            break;
                        }
                        next_cost = next_cost.min(data.build_cost as f64);
                        if self.reserve_funds && task.plan.rush {
                            // Let this priority project accumulate cash before
                            // any cheaper work can draw from the same balance.
                            break 'tasks;
                        }
                    }
                    let Some(k) = next else {
                        break;
                    };
                    let f = task.pending.remove(k);
                    state.apply_unscored(&Action::AddFacility(h, f), false);
                    task.configure(&mut state, settings, Some(f));
                    // A new construction site only adds nonnegative upkeep.
                    // The preceding prefix dominates it. Batch those costs
                    // until the next observation or the end of the month.
                    // A tier upgrade can replace an operational facility.
                    pending_upkeep =
                        upgrade_predecessors(f).is_empty() && FACILITY_DATA[&f].build_time > 0;
                    if !pending_upkeep {
                        state.refresh_income();
                        observe(snapshot(&state, month, actions.len(), waits));
                    }
                    if !settings.allow_parallel_builds {
                        break;
                    }
                }
            }
            if month == horizon {
                break;
            }
            if pending_upkeep {
                state.refresh_income();
            }
            let income = state.balance().net_income().floor();
            let can_fund = income > 0. && next_cost.is_finite();
            let changing = state.system().planets().values().any(|p| {
                p.has_colony()
                    && ((p.size() < 6 && p.calculate_growth_points(None) > 0)
                        || (p.size() > 3 && p.calculate_growth_points(None) < 0)
                        || (p.is_free_port() && p.current_free_port_bucket() < 2)
                        || p.facilities().iter().any(|f| f.remaining_build_days() > 0))
            });
            if !changing && !can_fund {
                break;
            }
            let mut limit = (horizon - month).min(12) as u32;
            if can_fund {
                let months = ((next_cost - state.balance().credits()) / income).ceil() as u32;
                limit = limit.min(months.max(1));
            }
            month += state.commit_until_change(limit, &mut actions) as i32;
            waits += 1;
        }
        actions.append(state.action_log_mut());
        actions
    }

    pub(super) fn neighbors(&self, winners: &[&Plan], seen: &mut FxHashSet<Plan>) -> Vec<Plan> {
        let mut trials = Vec::new();
        let mut try_plan = |plan: Plan| {
            if seen.insert(plan.clone()) {
                trials.push(plan);
            }
        };
        for &source in winners {
            for (k, &c) in source.iter().enumerate() {
                if self.stopped() {
                    return trials;
                }
                // Try substituting this site's schedule from another
                // target, then moving whole queues between sites.
                for &other in winners {
                    if other[k] != c {
                        let mut plan = source.clone();
                        plan[k] = other[k];
                        try_plan(plan);
                    }
                }
                if !c.active {
                    continue;
                }
                for (j, &other) in source.iter().enumerate() {
                    if (!other.active || j < k) && other != c {
                        let mut plan = source.clone();
                        plan.swap(j, k);
                        try_plan(plan);
                    }
                }
                let mut propose = |candidate| {
                    let mut plan = source.clone();
                    plan[k] = candidate;
                    try_plan(plan);
                };
                propose(Colony { rush: !c.rush, ..c });
                propose(Colony {
                    free_port: !c.free_port,
                    ..c
                });
                propose(Colony {
                    defend: !c.defend,
                    ..c
                });
                for f in build_order(c) {
                    propose(Colony {
                        build: c.build & !bit(f),
                        ..c
                    });
                    let mut next = c;
                    next.promote(f);
                    if next != c {
                        propose(next);
                    }
                }
            }
        }
        trials
    }

    // When the horizon or credits bind, an otherwise good plan can
    // spend its last funds on the wrong project. Test moving or dropping
    // each build from the winning schedules, keeping every gain.
    pub(super) fn reorder(&mut self, best: &mut Archive, initial: &State) {
        let mut seen = FxHashSet::default();
        for _ in 0..4 {
            let mut improved = false;
            let previous = best.clone();
            let winners: Vec<_> = previous.winners().map(|e| &e.plan).collect();
            let trials = self.neighbors(&winners, &mut seen);
            for chunk in trials.chunks(BATCH * 2) {
                if self.stopped() {
                    return;
                }
                for reserve in [false, true] {
                    self.reserve_funds = reserve;
                    improved |= self.batch(best, chunk.to_vec(), initial);
                }
            }
            if !improved {
                break;
            }
        }
    }

    pub(super) fn refine_active(
        &mut self,
        best: &mut Archive,
        initial: &State,
        sites: &[Site],
        rng: &mut Rng,
    ) {
        let mut seen = FxHashSet::default();
        // When only a few colonies are viable, mutations on the unused
        // planets mostly propose expansions that dilute the safety average.
        // Re-optimize queues and upgrades within the funded subset.
        for round in 0..300 {
            if self.stopped() {
                break;
            }
            self.reserve_funds = round % 2 != 0;
            let mut trials = Vec::with_capacity(BATCH);
            for i in 0..BATCH {
                let target = if round < 200 {
                    i % N
                } else {
                    N + i % BRIDGES.len()
                };
                let mut plan = best.parent(target, rng).clone();
                let mut active = plan.iter().enumerate().filter(|(_, p)| p.active);
                let count = active.clone().count();
                if count == 0 {
                    continue;
                }
                let (k, _) = active.nth(rng.below(count)).unwrap();
                for _ in 0..=rng.below(3) {
                    mutate(&mut plan[k..=k], &sites[k..=k], rng, true);
                }
                allocate(&mut plan, sites, initial.balance(), self.settings, rng);
                if seen.insert(plan.clone()) {
                    trials.push(plan);
                }
            }
            self.batch(best, trials, initial);
        }
    }

    pub(super) fn evaluate<T: Send>(
        &self,
        plans: Vec<Plan>,
        initial: &State,
        score: impl Fn(State, &[Colony]) -> T + Sync,
    ) -> Vec<(Plan, T)> {
        if self.stopped() || plans.is_empty() {
            return Vec::new();
        }
        let results: Vec<_> = plans
            .into_par_iter()
            .with_min_len(3)
            .map_with(initial.clone(), |st, plan| {
                if self.stopped() {
                    return None;
                }
                let eval = score(st.clone(), &plan);
                Some((plan, eval))
            })
            .flatten_iter()
            .collect();
        stats::RUN_PLAN_CALLS.fetch_add(results.len() as u64, Relaxed);
        results
    }

    pub(super) fn evaluate_plan(&self, state: State, plan: &[Colony]) -> Evaluation {
        let mut eval = Evaluation::default();
        eval.actions = self.simulate(state, plan, |o| eval.observe(o));
        eval
    }

    pub(super) fn batch(&self, archive: &mut Archive, plans: Vec<Plan>, initial: &State) -> bool {
        let results = self.evaluate(plans, initial, |state, plan| {
            self.evaluate_plan(state, plan)
        });
        let mut updated = false;
        for (p, e) in results {
            updated |= archive.insert(p, e);
        }
        updated
    }
}
