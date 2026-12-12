//! Screen settled layouts in supply space before spending time on schedules.

use super::super::{stats, PlanetScoreInputs, SystemScoreInputs};
use super::*;
use crate::constants::{AdminType, ColonyItem};
use crate::planet::upgrade_predecessors;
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
    pub(super) items: Vec<(ColonyItem, F)>,
    memo: FxHashMap<Colony, PlanetScoreInputs>,
}

impl Site {
    pub(super) fn new(mut planet: Planet, balance: &Balance) -> Self {
        let hash = planet.name_hash();
        let mandatory = planet.has_colony();
        if !mandatory {
            planet.set_has_colony(true);
        }
        planet.set_hazard_pay(true);
        // This copy is used only to estimate settled income. The actual
        // simulation starts with the untouched planet and rolls every month.
        for _ in 0..60 {
            if planet.size() == 6 {
                break;
            }
            planet.advance_month();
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
        for _ in 0..12 {
            port.advance_month();
        }
        let mut site = Self {
            port,
            hash,
            mandatory,
            industries,
            starter: Colony::default(),
            menu: Vec::new(),
            base: planet,
            items,
            memo: FxHashMap::default(),
        };
        let mut starter = Colony {
            active: true,
            free_port: true,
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
        site.starter = starter;
        site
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
                pool.screen(slice, seed);
            }
            for i in 0..5500 {
                if should_stop(start, deadline) {
                    break;
                }
                let p = offspring(&pool, i % N, slice, &budget, settings, &mut rng, false);
                if !p[0].active {
                    continue;
                }
                pool.screen(slice, p);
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

    fn project(&mut self, mut c: Colony) -> &PlanetScoreInputs {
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
            for f in build_order(c) {
                if !p.has_facility_or_upgrade(f) {
                    p.add_facility(f);
                }
            }
            for f in [F::Population, F::Spaceport]
                .into_iter()
                .chain(build_order(c))
            {
                let root = upgrade_predecessors(f).last().copied().unwrap_or(f);
                let Some(facility) = p.get_facility_mut(f) else {
                    continue;
                };
                facility.progress_build_days(facility.remaining_build_days().max(0));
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
            }
            PlanetScoreInputs::from_planet(&p)
        })
    }
}

impl Archive {
    pub(super) fn screen(&mut self, sites: &mut [Site], plan: Plan) -> bool {
        let estimate = project(sites, &plan);
        // Almost all trials trail the population. Keep them off the heap.
        if self.elites.iter().enumerate().any(|(i, pool)| {
            (pool.len() < WIDTH || estimate.income > pool[WIDTH - 1].eval.best[i].unwrap().income)
                && estimate.meets(i)
        }) {
            let mut eval = Evaluation::default();
            eval.observe(estimate);
            self.insert(plan, eval)
        } else {
            false
        }
    }
}

fn project(sites: &mut [Site], plan: &[Colony]) -> Outcome {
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
        let mut total = SystemScoreInputs::default();
        let mut held: Vec<_> = sites
            .iter_mut()
            .zip(&plan)
            .map(|(s, &c)| {
                let score = if c.active {
                    *s.project(c)
                } else {
                    PlanetScoreInputs::default()
                };
                total.add(&score);
                score
            })
            .collect();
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
                let key = match axis {
                    FrontierKind::Stability => score.stability as f64,
                    FrontierKind::Defense => score.ground_defense,
                }
                .to_bits();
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
        pool.screen(sites, plan);
    }
}

/// Improve the layout seeds in independent populations. A truncated
/// projection is a weak stopping criterion for the schedule search.
pub(super) fn improve(
    sites: &mut [Site],
    templates: &mut Archive,
    balance: &Balance,
    settings: SolverSettings,
    rng: &mut Rng,
    start: Instant,
    deadline: Duration,
) -> bool {
    let n = sites.len();
    // Reserve the majority of even a short budget for actual schedules.
    // Local portfolios are a starting point, never an acceptance criterion.
    let projection_limit = deadline.mul_f64(0.45);
    let local_limit = deadline.mul_f64(0.13);
    sites.par_iter_mut().for_each(|s| {
        if !should_stop(start, local_limit) {
            s.populate(balance, settings, start, local_limit)
        }
    });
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
            for iter in 0..(40000 * n) {
                if should_stop(start, projection_limit) || stall > 8000 * n {
                    break;
                }
                let plan = offspring(&local, iter % N, &sites, balance, settings, &mut rng, false);
                stall += 1;
                screened += 1;
                if local.screen(&mut sites, plan) {
                    stall = 0;
                }
            }
            refine(&mut local, &mut sites, start, projection_limit);
            (screened, local)
        })
        .collect();
    let projected_fully = !should_stop(start, projection_limit);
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
