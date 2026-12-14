//! Screen settled layouts in supply space before spending time on schedules.

use super::super::{stats, PlanetScoreInputs, SystemScoreInputs};
use super::*;
use crate::constants::{AdminType, ColonyItem, FACILITY_DATA};
use crate::planet::BuildStatus;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::sync::atomic::Ordering::Relaxed;

#[derive(Clone, Copy)]
pub(super) enum Seed {
    Trade,
    NoFreePort,
    NoCommerce,
    Defend,
    Cheap,
    Rush(bool),
}

#[derive(Clone)]
pub(super) struct Site {
    pub(super) hash: u64,
    pub(super) mandatory: bool,
    pub(super) industries: Vec<F>,
    pub(super) starter: Colony,
    pub(super) menu: Vec<Colony>,
    base: Planet,
    port: Planet,
    /// Time for the settled estimate to grow. Counting the whole horizon
    /// makes it optimistic. A low estimate would look easy to match and
    /// leave later industries out of the plan, ending the search early.
    months: f64,
    pub(super) items: Vec<(ColonyItem, F)>,
    pub(super) memo: FxHashMap<Colony, PlanetScoreInputs>,
}

fn finish(planet: &mut Planet, f: F) {
    if let Some(facility) = planet.get_facility_mut(f) {
        facility.progress_build_days(facility.remaining_build_days().max(0));
    }
}

impl Site {
    pub(super) fn new(mut planet: Planet, balance: &Balance, horizon: i32) -> Self {
        let hash = planet.name_hash();
        let mandatory = planet.has_colony();
        if !mandatory {
            planet.set_has_colony(true);
        }
        // This copy is used only to estimate settled income. The actual
        // simulation starts with the untouched planet and rolls every month.
        let existing: Vec<_> = planet
            .facilities()
            .iter()
            .map(|f| *f.facility_type())
            .collect();
        for f in existing {
            finish(&mut planet, f);
        }
        let available = planet.statically_buildable_facilities();
        let industries: Vec<_> = INDUSTRIES
            .into_iter()
            .filter(|f| available.contains(f))
            .collect();
        let mut items = Vec::new();
        for item in ColonyItem::all() {
            if !balance.colony_items().contains_key(&item) {
                continue;
            }
            for &f in &crate::constants::COLONY_ITEM_DATA[&item].compatible_facilities {
                if available.contains(&f)
                    && crate::planet::Facility::new(f)
                        .unwrap()
                        .accepts_item(item, &planet)
                {
                    items.push((item, f));
                    break;
                }
            }
        }
        items.sort_by_key(|&(item, _)| item == ColonyItem::CorruptedNanoforge);
        let mut port = planet.clone();
        port.set_free_port(true);
        port.mature_free_port();
        let mut site = Self {
            port,
            hash,
            mandatory,
            industries,
            starter: Colony::default(),
            menu: Vec::new(),
            base: planet,
            months: horizon as f64,
            items,
            memo: FxHashMap::default(),
        };
        let mut starter = Colony {
            active: true,
            free_port: true,
            hazard_pay: true,
            build: bit(F::Megaport)
                | bit(F::Waystation)
                | bit(F::PatrolHQ)
                | bit(F::GroundDefenses)
                | bit(F::OrbitalStation)
                | bit(F::BattleStation)
                | bit(F::StarFortress)
                | bit(F::Commerce),
            ..Colony::default()
        };
        for _ in 0..3 {
            let mut best = site.standalone(starter);
            let mut choice = None;
            for &f in &INDUSTRIES {
                if starter.has(f) || !site.industries.contains(&f) {
                    continue;
                }
                let mut trial = starter;
                trial.build |= bit(f);
                let income = site.standalone(trial);
                if income > best {
                    choice = Some(f);
                    best = income;
                }
            }
            if let Some(f) = choice {
                starter.build |= bit(f);
            } else {
                break;
            }
        }
        let unpaid = Colony {
            hazard_pay: false,
            ..starter
        };
        if site.standalone(unpaid) > site.standalone(starter) {
            starter = unpaid;
        }
        site.starter = starter;
        site
    }

    pub(super) fn item_mask(&self) -> u16 {
        self.items
            .iter()
            .fold(0, |m, (item, _)| m | (1 << *item as u8))
    }

    pub(super) fn seed(&self, mode: Seed) -> Colony {
        let mut c = self.starter;
        match mode {
            Seed::Trade => {}
            Seed::NoFreePort => c.free_port = false,
            Seed::NoCommerce => c.build &= !bit(F::Commerce),
            Seed::Cheap => {
                c.set_tier(&STATIONS, 1);
                if !c.has(F::MilitaryBase) {
                    c.build &= !bit(F::PatrolHQ);
                }
            }
            Seed::Defend | Seed::Rush(_) => {
                c.free_port = false;
                c.build &= !bit(F::Commerce);
                c.set_tier(&GROUND, 2);
                c.defend = true;
                if let Seed::Rush(industry_first) = mode {
                    c.improve = bit(F::Population);
                    c.cores = ADMIN;
                    if industry_first {
                        c.first[0] = build_order(self.starter)
                            .find(|&f| industry_mask(self.starter) & bit(f) != 0);
                    }
                }
            }
        }
        c
    }

    fn populate(
        &mut self,
        balance: &Balance,
        settings: SolverSettings,
        start: Instant,
        deadline: Duration,
    ) {
        let mut rng = Rng::new(self.hash);
        let mut menu = Vec::new();
        // Include colonies that need only a core or only an improvement.
        // The best use of those two resources may be on different planets.
        let first = improvement_story_point_cost(0);
        let mut budgets = vec![Balance::new(0., 0, 0)];
        let improve = settings.include_industry_upgrades && balance.story_points() >= first;
        let admin = balance.alpha_cores() > 0;
        if improve {
            budgets.push(Balance::new(0., first, 0));
        }
        if admin {
            budgets.push(Balance::new(0., 0, 1));
        }
        if improve && admin {
            budgets.push(Balance::new(0., first, 1));
        }
        if balance.alpha_cores() > 1
            || (improve && balance.story_points() >= first + improvement_story_point_cost(1))
            || !balance.colony_items().is_empty()
        {
            budgets.push(balance.clone());
        }
        for budget in budgets {
            if should_stop(start, deadline) {
                break;
            }
            let mut pool = Archive::default();
            let slice = std::slice::from_mut(self);
            for mode in 0..4 {
                let mut c = slice[0].starter;
                if mode & 1 != 0 {
                    c.free_port = false;
                }
                if mode & 2 != 0 {
                    c.build &= !bit(F::Commerce);
                }
                let mut seed = vec![c];
                allocate(&mut seed, slice, &budget, settings, &mut rng);
                pool.screen(slice, &seed);
            }
            let mut candidate = Vec::new();
            for i in 0..5500 {
                if should_stop(start, deadline) {
                    break;
                }
                offspring::<false>(
                    &pool,
                    i % N,
                    slice,
                    &budget,
                    settings,
                    &mut rng,
                    &mut candidate,
                );
                if candidate[0].active {
                    pool.screen(slice, &candidate);
                }
            }
            for elite in &pool.elites {
                if let Some(e) = elite.first() {
                    let c = e.plan[0];
                    if !menu.contains(&c) {
                        menu.push(c);
                    }
                }
            }
        }
        self.menu = menu;
    }

    pub(super) fn standalone(&mut self, c: Colony) -> f64 {
        let mut total = SystemScoreInputs::default();
        total.add(self.project(c));
        total.net_income()
    }

    pub(super) fn project(&mut self, mut c: Colony) -> &PlanetScoreInputs {
        c.first = [None; 3];
        c.rush = false;
        c.defend = false;
        // Entries only save work. Bound each local cache independently
        // so a large inventory cannot retain every explored permutation.
        if self.memo.len() >= 6400 {
            self.memo.clear();
        }
        self.memo.entry(c).or_insert_with(|| {
            let mut p = if c.free_port {
                self.port.clone()
            } else {
                self.base.clone()
            };
            if c.cores & ADMIN != 0 {
                p.set_admin(AdminType::AlphaCore);
            }
            p.set_hazard_pay(c.hazard_pay);
            let upgrade = |p: &mut Planet, f| {
                let root = upgrade_root(f);
                let Some(facility) = p.get_facility_mut(f) else {
                    return;
                };
                if c.improve & bit(root) != 0 {
                    facility.add_improvements();
                }
                if c.cores & bit(root) != 0 {
                    facility.add_alpha_core();
                }
                for &(item, target) in &self.items {
                    if root == target && (c.items & (1 << item as u8)) != 0 {
                        facility.add_colony_item_raw(item);
                    }
                }
            };
            upgrade(&mut p, F::Population);
            upgrade(&mut p, F::Spaceport);
            // Ports, stability and the first industry decide how fast the
            // colony grows. Its final size limits the other industries.
            let mut build = |p: &mut Planet| {
                for f in build_order(c) {
                    let free_slot = p.can_add_industry();
                    if p.build_status(f, &FACILITY_DATA[&f], free_slot) == BuildStatus::Ready {
                        p.add_facility(f);
                        finish(p, f);
                    }
                    upgrade(p, f);
                }
            };
            build(&mut p);
            let slots = p.size();
            p.project_growth(self.months);
            if p.size() > slots {
                build(&mut p);
            }
            PlanetScoreInputs::from_planet(&p)
        })
    }
}

impl Archive {
    pub(super) fn screen(&mut self, sites: &mut [Site], plan: &[Colony]) -> bool {
        let estimate = project(sites, plan);
        // Almost all trials trail the population. Keep them off the heap.
        if self.elites.iter().enumerate().any(|(i, pool)| {
            (pool.len() < WIDTH || estimate.income > pool[WIDTH - 1].eval.best[i].unwrap().income)
                && estimate.meets(i)
        }) {
            let mut eval = Evaluation::default();
            eval.observe(estimate);
            self.insert(plan.to_vec(), eval)
        } else {
            false
        }
    }
}

pub(super) fn project(sites: &mut [Site], plan: &[Colony]) -> Outcome {
    let mut total = SystemScoreInputs::default();
    for (site, &c) in sites.iter_mut().zip(plan) {
        if c.active {
            total.add(site.project(c));
        }
    }
    Outcome {
        income: total.net_income(),
        stability: total.avg_stability(),
        defense: total.avg_ground_defense(),
        month: 0,
        moves: 0,
        len: 0,
    }
}

pub(super) fn portfolio(
    sites: &mut [Site],
    plan: &[Colony],
) -> (SystemScoreInputs, Vec<PlanetScoreInputs>) {
    let mut total = SystemScoreInputs::default();
    let mut held = Vec::with_capacity(plan.len());
    for (site, &c) in sites.iter_mut().zip(plan) {
        let score = if c.active {
            *site.project(c)
        } else {
            PlanetScoreInputs::default()
        };
        total.add(&score);
        held.push(score);
    }
    (total, held)
}

fn safety(axis: FrontierKind, score: &PlanetScoreInputs) -> f64 {
    match axis {
        FrontierKind::Stability => score.stability as f64,
        FrontierKind::Defense => score.ground_defense,
    }
}

/// Reuse the local options already evaluated during evolution. Keep the
/// most profitable replacement at each safety level given the other sites'
/// exports. Two sites can then exchange safety without taking an infeasible
/// intermediate step. Re-score both together in supply space before moving.
fn refine(pool: &mut Archive, sites: &mut [Site], start: Instant, deadline: Duration) {
    for i in 0..N {
        let Some(winner) = pool.elites[i].first() else {
            continue;
        };
        let mut plan = winner.plan.clone();
        let mut best = winner.eval.best[i].unwrap().income;
        let (axis, target) = floor(i);
        let (mut total, mut held) = portfolio(sites, &plan);
        let mut menus = Vec::new();
        for (k, site) in sites.iter().enumerate() {
            if should_stop(start, deadline) {
                return;
            }
            let c = plan[k];
            let mut rest = total;
            rest.sub(&held[k]);
            let mut options = FxHashMap::default();
            let mut consider = |cand: Colony, score: PlanetScoreInputs| {
                let mut trial = rest;
                trial.add(&score);
                let key = safety(axis, &score).to_bits();
                let income = trial.net_income();
                let top = options
                    .entry(key)
                    .or_insert((f64::NEG_INFINITY, cand, score));
                if income > top.0 {
                    *top = (income, cand, score);
                }
            };
            consider(c, held[k]);
            if !site.mandatory {
                consider(Colony::default(), PlanetScoreInputs::default());
            }
            for (&cand, &score) in &site.memo {
                if cand.improve.count_ones() <= c.improve.count_ones()
                    && cand.cores.count_ones() <= c.cores.count_ones()
                    && cand.items & !c.items == 0
                {
                    consider(cand, score);
                }
            }
            menus.push(options.into_values().collect::<Vec<_>>());
        }
        for a in 0..sites.len() {
            if should_stop(start, deadline) {
                return;
            }
            for b in 0..=a {
                let mut rest = total;
                rest.sub(&held[a]);
                if a != b {
                    rest.sub(&held[b]);
                }
                for &(_, x, sx) in &menus[a] {
                    let mut first = rest;
                    first.add(&sx);
                    let n = if a == b { 1 } else { menus[b].len() };
                    for &(_, y, sy) in &menus[b][..n] {
                        let mut trial = first;
                        if a != b {
                            trial.add(&sy);
                        }
                        let level = match axis {
                            FrontierKind::Stability => trial.avg_stability(),
                            FrontierKind::Defense => trial.avg_ground_defense(),
                        };
                        if level < target {
                            continue;
                        }
                        let income = trial.net_income();
                        if income <= best + 1e-6 {
                            continue;
                        }
                        best = income;
                        plan[a] = x;
                        held[a] = sx;
                        if a != b {
                            plan[b] = y;
                            held[b] = sy;
                        }
                        total = trial;
                    }
                }
            }
        }
        pool.screen(sites, &plan);
    }
}

/// Improve the layout seeds in independent populations. A truncated
/// projection is a weak stopping criterion for the schedule search.
pub(super) fn improve(
    sites: &mut [Site],
    templates: &mut Archive,
    balance: &Balance,
    rng: &mut Rng,
    scheduler: &Scheduler,
    trials_per_site: usize,
) -> bool {
    let Scheduler {
        start,
        deadline,
        settings,
        ..
    } = *scheduler;
    let trials = trials_per_site * sites.len();
    // Reserve the majority of even a short budget for actual schedules.
    // Local portfolios are a starting point, never an acceptance criterion.
    let projection_limit = deadline.mul_f64(0.45);
    let local_limit = deadline.mul_f64(0.13);
    sites.par_iter_mut().for_each(|s| {
        if !should_stop(start, local_limit) {
            s.populate(balance, settings, start, local_limit)
        }
    });
    let populated = !should_stop(start, local_limit);
    let islands: Vec<_> = (0..POPULATIONS)
        .take_while(|_| !should_stop(start, projection_limit))
        .map(|i| {
            let seed = if i == 0 { rng.0 } else { rng.next_u64() };
            (sites.to_vec(), templates.clone(), Rng::new(seed))
        })
        .collect();
    let results: Vec<_> = islands
        .into_par_iter()
        .map(|(mut sites, mut local, mut rng)| {
            let mut stall = 0;
            let mut screened = 0;
            let mut plan = Vec::new();
            for iter in 0..trials {
                if should_stop(start, projection_limit) || stall > trials / 5 {
                    break;
                }
                offspring::<false>(
                    &local,
                    iter % N,
                    &sites,
                    balance,
                    settings,
                    &mut rng,
                    &mut plan,
                );
                stall += 1;
                screened += 1;
                if local.screen(&mut sites, &plan) {
                    stall = 0;
                }
            }
            refine(&mut local, &mut sites, start, projection_limit);
            (screened, local)
        })
        .collect();
    let projected_fully = populated && !should_stop(start, projection_limit);
    let mut screened = 0;
    for (count, pop) in results {
        screened += count;
        for entry in pop.elites.into_iter().flatten() {
            templates.keep(entry);
        }
    }
    stats::CAND_SCORES.fetch_add(screened as u64, Relaxed);
    projected_fully
}

struct Choice {
    plan: Colony,
    gain: f64,
    sp: u32,
    cores: u32,
    surplus: i32,
}

/// Price one colony against the rest of the current portfolio. Items stay
/// with their assigned colony. Cores and story points can move between them.
fn choices(
    site: &mut Site,
    k: usize,
    pool: &Archive,
    items: u16,
    rest: SystemScoreInputs,
    axis: FrontierKind,
    target: f64,
) -> Vec<Choice> {
    let base = rest.net_income();
    let mut options = FxHashMap::default();
    let mut consider = |plan: Colony, score: &PlanetScoreInputs| {
        if plan.items & !items != 0 {
            return;
        }
        let mut trial = rest;
        trial.add(score);
        // Stability is integral. Round defense surplus down to 25-point
        // steps to bound the number of distinct sums conservatively.
        let surplus = if plan.active {
            ((safety(axis, score) - target) / safety_step(axis)).floor() as i32
        } else {
            0
        };
        let sp = (0..plan.improve.count_ones())
            .map(improvement_story_point_cost)
            .sum();
        let cores = plan.cores.count_ones();
        let gain = trial.net_income() - base;
        let top = options.entry((sp, cores, surplus)).or_insert(Choice {
            plan,
            gain,
            sp,
            cores,
            surplus,
        });
        if gain > top.gain {
            top.gain = gain;
            top.plan = plan;
        }
    };
    for j in 0..site.menu.len() {
        let c = site.menu[j];
        consider(c, site.project(c));
    }
    for (&c, score) in &site.memo {
        consider(c, score);
    }
    for entry in pool.elites.iter().flatten() {
        let c = entry.plan[k];
        if c.active {
            consider(c, site.project(c));
        }
    }
    if !site.mandatory {
        consider(Colony::default(), &PlanetScoreInputs::default());
    }
    // For a fixed cost, discard an option if one with at least as much
    // safety already earns as much.
    let mut options: Vec<_> = options.into_values().collect();
    options.sort_unstable_by_key(|c| (c.sp, c.cores, -c.surplus));
    let mut high = f64::NEG_INFINITY;
    let mut budget = None;
    options.retain(|c| {
        if budget != Some((c.sp, c.cores)) {
            budget = Some((c.sp, c.cores));
            high = f64::NEG_INFINITY;
        }
        if c.gain <= high {
            return false;
        }
        high = c.gain;
        true
    });
    options
}

fn safety_step(axis: FrontierKind) -> f64 {
    match axis {
        FrontierKind::Stability => 1.,
        FrontierKind::Defense => 25.,
    }
}

/// Use a multiple-choice knapsack to combine layouts across all colonies.
/// Marginal income guides the search. Only a funded schedule with actual
/// pooled income can displace a winner.
pub(super) fn regroup(
    pool: &Archive,
    sites: &mut [Site],
    balance: &Balance,
    start: Instant,
    deadline: Duration,
) -> Vec<Plan> {
    let mut plans = Vec::new();
    'floor: for (i, elite) in pool.elites.iter().enumerate() {
        if should_stop(start, deadline) {
            return plans;
        }
        let Some(winner) = elite.first() else {
            continue;
        };
        let (axis, target) = floor(i);
        let (total, held) = portfolio(sites, &winner.plan);
        // (SP, cores, safety surplus) -> (estimated gain, backpointer).
        let mut states = FxHashMap::default();
        states.insert((0, 0, 0), (0., 0));
        let mut trace = Vec::new();
        let n = sites.len();
        for (k, site) in sites.iter_mut().enumerate() {
            let mut rest = total;
            rest.sub(&held[k]);
            let options = choices(site, k, pool, winner.plan[k].items, rest, axis, target);
            // An uncolonized site contributes zero surplus. No remaining
            // colony can consume more than the entire floor.
            let cap = ((n - k - 1) as f64 * target / safety_step(axis)) as i32;
            let mut next = FxHashMap::default();
            for ((sp, cores, slack), (income, idx)) in states.drain() {
                if should_stop(start, deadline) {
                    return plans;
                }
                for c in &options {
                    if sp + c.sp > balance.story_points() || cores + c.cores > balance.alpha_cores()
                    {
                        continue;
                    }
                    let key = (sp + c.sp, cores + c.cores, (slack + c.surplus).min(cap));
                    let candidate = (income + c.gain, idx, c.plan);
                    let best = next.entry(key).or_insert(candidate);
                    if candidate.0 > best.0 {
                        *best = candidate;
                    }
                }
                // Skip this optional refinement for very large inventories.
                if next.len() > 6000 {
                    continue 'floor;
                }
            }
            for (key, (income, parent, c)) in next {
                states.insert(key, (income, trace.len()));
                trace.push((parent, c));
            }
        }
        if let Some(&(_, mut index)) = states
            .iter()
            .filter(|(key, _)| key.2 >= 0)
            .map(|(_, val)| val)
            .max_by(|a, b| a.0.total_cmp(&b.0))
        {
            let mut plan = winner.plan.clone();
            for c in plan.iter_mut().rev() {
                (index, *c) = trace[index];
            }
            if plan != winner.plan {
                plans.push(plan);
            }
        }
    }
    let mut candidates = pool.clone();
    for plan in &plans {
        candidates.screen(sites, plan);
    }
    refine(&mut candidates, sites, start, deadline);
    for e in candidates.winners() {
        if !plans.contains(&e.plan) {
            plans.push(e.plan.clone());
        }
    }
    plans
}
