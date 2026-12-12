//! Population search shared by every income floor of a system.
//!
//! A cheap, settled-colony projection can screen thousands of industry and
//! upgrade allocations without scheduling any construction. Only the second
//! population, scored on an actual shared timeline, can supply a solution.
//! Every prefix can win multiple floors, including floors on the other axis.

use super::{should_stop, PlanetScoreInputs, Rng, SystemScoreInputs};
use crate::constants::{AdminType, ColonyItem, FacilityType as F, FACILITY_DATA};
use crate::planet::{upgrade_predecessors, BuildStatus, Planet};
use crate::solver::pareto::{FrontierKind, ParetoPoint, DEFENSE_FLOORS, STABILITY_FLOORS};
use crate::solver::{
    improvement_story_point_cost, progress, Action, Balance, SolverPhase, SolverSettings, State,
};
use crate::system::System;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::{atomic::Ordering::Relaxed, Arc};
use std::time::{Duration, Instant};

// Independent restarts are merged in seed order. Width limits how many
// distinct incomes each target contributes to the next generation.
const POPULATIONS: usize = 3;
const WIDTH: usize = 8;
const N: usize = STABILITY_FLOORS.len() + DEFENSE_FLOORS.len();
const BATCH: usize = 4 * N;
const UNCONSTRAINED: usize = STABILITY_FLOORS.len(); // defense 0

fn floor(i: usize) -> (FrontierKind, f64) {
    if let Some(&s) = STABILITY_FLOORS.get(i) {
        (FrontierKind::Stability, s as f64)
    } else {
        (
            FrontierKind::Defense,
            DEFENSE_FLOORS[i - STABILITY_FLOORS.len()],
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct Outcome {
    income: f64,
    stability: f64,
    defense: f64,
    month: i32,
    moves: usize,
    len: usize,
}

impl Outcome {
    fn meets(self, i: usize) -> bool {
        let (kind, target) = floor(i);
        match kind {
            FrontierKind::Stability => self.stability >= target,
            FrontierKind::Defense => self.defense >= target,
        }
    }

    fn better(self, other: Self) -> bool {
        self.income > other.income
            || (self.income == other.income
                && (self.month, self.moves) < (other.month, other.moves))
    }
}

#[derive(Default)]
struct Evaluation {
    best: [Option<Outcome>; N],
    waits: usize,
    actions: Vec<Action>,
}

impl Evaluation {
    fn observe(&mut self, outcome: Outcome) {
        for (i, best) in self.best.iter_mut().enumerate() {
            if best.map_or(true, |old| outcome.better(old)) && outcome.meets(i) {
                *best = Some(outcome);
            }
        }
    }
}

type Plan = Vec<Colony>;

struct Entry {
    plan: Plan,
    eval: Evaluation,
}

/// Keep alternatives with distinct outcomes so that neutral changes to
/// construction order cannot crowd a different industry mix out of the pool.
#[derive(Default, Clone)]
struct Archive {
    elites: [Vec<Arc<Entry>>; N],
}

impl Archive {
    fn screen(&mut self, sites: &mut [Site], plan: Plan) -> bool {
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

    fn insert(&mut self, plan: Plan, eval: Evaluation) -> bool {
        self.keep(Arc::new(Entry { plan, eval }))
    }

    fn keep(&mut self, entry: Arc<Entry>) -> bool {
        let mut improved = false;
        for (i, elite) in self.elites.iter_mut().enumerate() {
            let Some(new) = entry.eval.best[i] else {
                continue;
            };
            let index = elite.partition_point(|old| !new.better(old.eval.best[i].unwrap()));
            if index >= WIDTH
                || (index > 0 && elite[index - 1].eval.best[i].unwrap().income == new.income)
            {
                continue;
            }
            if index < elite.len() && elite[index].eval.best[i].unwrap().income == new.income {
                elite.remove(index);
            }
            if index == 0 {
                improved = true;
            }
            elite.insert(index, Arc::clone(&entry));
            elite.truncate(WIDTH);
        }
        improved
    }

    fn parent(&self, i: usize, rng: &mut Rng) -> &Plan {
        // An unreached target needs a bridge. Start from the tightest
        // feasible floor on that axis and mutate toward the next one.
        let first = if i < STABILITY_FLOORS.len() {
            0
        } else {
            STABILITY_FLOORS.len()
        };
        let elite = self.elites[first..=i]
            .iter()
            .rev()
            .find(|e| !e.is_empty())
            .unwrap_or(&self.elites[UNCONSTRAINED]);
        &elite[rng.below(elite.len()).min(rng.below(elite.len()))].plan
    }

    fn matches_projection(&self, projected: &Archive) -> bool {
        projected.elites.iter().enumerate().all(|(i, pool)| {
            pool.first().map_or(true, |estimate| {
                self.elites[i].first().is_some_and(|actual| {
                    actual.eval.best[i].unwrap().income + 0.01
                        >= estimate.eval.best[i].unwrap().income
                })
            })
        })
    }

    fn points(self, initial: &State, settings: SolverSettings) -> Vec<ParetoPoint> {
        self.elites
            .iter()
            .enumerate()
            .filter_map(|(i, elite)| {
                let entry = elite.first()?;
                let best = entry.eval.best[i]?;
                let (kind, floor) = floor(i);
                // Only return the winning prefix, including a partial wait
                // if income peaked before the next construction event.
                let mut actions = Vec::new();
                for action in &entry.eval.actions[..best.len] {
                    match (actions.last_mut(), action) {
                        (Some(Action::Wait(months)), Action::Wait(n)) => *months += n,
                        _ => actions.push(action.clone()),
                    }
                }
                let mut replay = initial.clone();
                let mut month = 0;
                for action in &actions {
                    if let Action::Wait(n) = action {
                        month += *n as i32;
                    } else {
                        assert!(super::queue_allows_action(&replay, action, settings));
                        assert!(
                            replay
                                .get_possible_actions(settings.exclude_upgrades())
                                .contains(action),
                            "Illegal action at month {month}: {action:?}"
                        );
                    }
                    replay.apply_action_raw(action, false);
                }
                assert_eq!(best.month, month);
                assert_eq!(best.income, replay.balance().net_income());
                assert_eq!(best.stability, replay.system().avg_stability());
                assert_eq!(best.defense, replay.system().avg_ground_defense());
                Some(ParetoPoint {
                    kind,
                    floor,
                    income: best.income,
                    stability: best.stability,
                    defense: best.defense,
                    months: best.month,
                    actions,
                })
            })
            .collect()
    }
}

// Facility flags are indexed by FacilityType, as in the decomposition memo.
// The two default facilities are present even on an undeveloped planet.
const fn bit(f: F) -> u32 {
    1 << f as u8
}
const ADMIN: u32 = 1 << 31;
const INDUSTRIES: [F; 9] = [
    F::Mining,
    F::Farming,
    F::Aquaculture,
    F::Refining,
    F::LightIndustry,
    F::HeavyIndustry,
    F::FuelProduction,
    F::Commerce,
    F::MilitaryBase,
];
const STATIONS: [F; 3] = [F::OrbitalStation, F::BattleStation, F::StarFortress];
const GROUND: [F; 2] = [F::GroundDefenses, F::HeavyBatteries];

#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
struct Colony {
    active: bool,
    free_port: bool,
    build: u32,
    improve: u32,
    cores: u32,
    items: u16,
    first: [Option<F>; 3],
    rush: bool,
    defend: bool,
}

impl Colony {
    fn has(self, f: F) -> bool {
        self.build & bit(f) != 0
    }

    fn set_tier(&mut self, chain: &[F], count: usize) {
        for (idx, &f) in chain.iter().enumerate() {
            if idx < count {
                self.build |= bit(f);
            } else {
                self.build &= !bit(f);
            }
        }
    }

    fn targets(self) -> u32 {
        // Place an upgrade on the earliest member of its chain. Upgrading
        // the facility preserves installed cores, improvements and items.
        (self.build | bit(F::Population) | bit(F::Spaceport))
            & !(bit(F::Megaport)
                | bit(F::BattleStation)
                | bit(F::StarFortress)
                | bit(F::HeavyBatteries)
                | bit(F::MilitaryBase)
                | bit(F::HighCommand))
    }
}

#[derive(Clone, Copy)]
enum Seed {
    Trade,
    NoFreePort,
    NoCommerce,
    Defend,
    Cheap,
    Rush(bool),
}

#[derive(Clone)]
struct Site {
    hash: u64,
    mandatory: bool,
    industries: Vec<F>,
    starter: Colony,
    menu: Vec<Colony>,
    base: Planet,
    port: Planet,
    items: Vec<(ColonyItem, F)>,
    memo: FxHashMap<Colony, PlanetScoreInputs>,
}

impl Site {
    fn new(mut planet: Planet, balance: &Balance) -> Self {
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

    fn seed(&self, mode: Seed) -> Colony {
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

    fn standalone(&mut self, c: Colony) -> f64 {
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

// An industry that can fund the rest comes before multipliers. A colony
// may use its queue for another build while it waits for an industry slot.
fn build_order(c: Colony) -> impl Iterator<Item = F> {
    use F::*;
    const ORDER: [F; 18] = [
        Mining,
        Farming,
        Aquaculture,
        Megaport,
        OrbitalStation,
        Refining,
        LightIndustry,
        HeavyIndustry,
        FuelProduction,
        GroundDefenses,
        PatrolHQ,
        MilitaryBase,
        HighCommand,
        Waystation,
        BattleStation,
        Commerce,
        HeavyBatteries,
        StarFortress,
    ];
    const DEFEND: [F; 18] = [
        GroundDefenses,
        OrbitalStation,
        HeavyBatteries,
        PatrolHQ,
        Megaport,
        MilitaryBase,
        HighCommand,
        BattleStation,
        StarFortress,
        Mining,
        Farming,
        Aquaculture,
        Refining,
        LightIndustry,
        HeavyIndustry,
        FuelProduction,
        Waystation,
        Commerce,
    ];
    let order = if c.defend { DEFEND } else { ORDER };
    c.first
        .into_iter()
        .flatten()
        .chain(
            order
                .into_iter()
                .filter(move |f| !c.first.contains(&Some(*f))),
        )
        .filter(move |&f| c.has(f))
}

fn pick_flag(mut mask: u32, rng: &mut Rng) -> u32 {
    if mask == 0 {
        return 0;
    }
    for _ in 0..rng.below(mask.count_ones() as usize) {
        mask &= mask - 1;
    }
    mask & mask.wrapping_neg()
}

fn industry_mask(c: Colony) -> u32 {
    INDUSTRIES.iter().fold(0, |mask, &f| mask | bit(f)) & c.build
}

/// Crossover can combine two parents' claims on the same scarce resource.
/// Retain legal allocations, then fill any free slots. Randomizing the
/// starting colony makes transfers possible even at a fully spent budget.
fn allocate(
    plan: &mut [Colony],
    sites: &[Site],
    balance: &Balance,
    settings: SolverSettings,
    rng: &mut Rng,
) {
    let mut sp = if settings.include_industry_upgrades {
        balance.story_points()
    } else {
        0
    };
    let mut cores = balance.alpha_cores();
    let mut items = [0u32; u16::BITS as usize];
    for (&item, &amount) in balance.colony_items() {
        items[item as usize] = amount;
    }
    let count = plan.len();
    let offset = rng.below(count);
    for fill in [false, true] {
        for j in 0..plan.len() {
            let i = (offset + j) % plan.len();
            let c = &mut plan[i];
            if !c.active {
                *c = Colony::default();
                continue;
            }
            let targets = c.targets();
            if !fill {
                c.improve &= targets;
                c.cores &= if settings.include_industry_upgrades {
                    targets | ADMIN
                } else {
                    ADMIN
                };
                while c.cores.count_ones() > cores {
                    c.cores ^= pick_flag(c.cores, rng);
                }
                cores -= c.cores.count_ones();
                let mut paid = 0;
                for n in 0..c.improve.count_ones() {
                    let cost = improvement_story_point_cost(n);
                    if sp < cost {
                        break;
                    }
                    sp -= cost;
                    paid += 1;
                }
                while c.improve.count_ones() > paid {
                    c.improve ^= pick_flag(c.improve, rng);
                }
            } else {
                let mut improve = targets & !c.improve;
                while improve != 0 && sp >= improvement_story_point_cost(c.improve.count_ones()) {
                    let m = preferred(improve, rng);
                    sp -= improvement_story_point_cost(c.improve.count_ones());
                    c.improve |= m;
                    improve ^= m;
                    // Spread low-cost first improvements over multiple colonies.
                    if j + 1 < count {
                        break;
                    }
                }
                let mut core = (if settings.include_industry_upgrades {
                    targets | ADMIN
                } else {
                    ADMIN
                }) & !c.cores;
                while cores > 0 && core != 0 {
                    let m = preferred(core, rng);
                    cores -= 1;
                    c.cores |= m;
                    core ^= m;
                    if j + 1 < count {
                        break;
                    }
                }
            }
            let mut occupied = 0;
            if fill {
                for &(item, target) in &sites[i].items {
                    if c.items & (1 << item as u8) != 0 {
                        occupied |= bit(target);
                    }
                }
            }
            for &(item, target) in &sites[i].items {
                let mask = 1 << item as u8;
                let stock = &mut items[item as usize];
                if fill && c.items & mask != 0 {
                    continue;
                }
                if (fill || c.items & mask != 0)
                    && targets & bit(target) != 0
                    && *stock > 0
                    && occupied & bit(target) == 0
                {
                    c.items |= mask;
                    occupied |= bit(target);
                    *stock -= 1;
                } else {
                    c.items &= !mask;
                }
            }
        }
    }
}

fn preferred(mask: u32, rng: &mut Rng) -> u32 {
    if rng.below(4) != 0 {
        for f in [
            bit(F::Commerce),
            ADMIN,
            bit(F::Spaceport),
            bit(F::Waystation),
            bit(F::LightIndustry),
        ] {
            if mask & f != 0 {
                return f;
            }
        }
    }
    pick_flag(mask, rng)
}

fn mutate(plan: &mut [Colony], sites: &[Site], rng: &mut Rng, schedule: bool) {
    let mut i = rng.below(plan.len());
    if !plan[i].active && rng.below(4) != 0 {
        for _ in 0..4 {
            i = rng.below(plan.len());
            if plan[i].active {
                break;
            }
        }
    }
    let site = &sites[i];
    let c = &mut plan[i];
    if !c.active || (!site.menu.is_empty() && rng.below(6) == 0) {
        let old = *c;
        *c = if site.menu.is_empty() {
            site.starter
        } else {
            site.menu[rng.below(site.menu.len())]
        };
        if old.active && rng.flip() {
            c.cores = old.cores;
            c.improve = old.improve;
            c.items = old.items;
        }
        return;
    }
    match rng.below(if schedule { 25 } else { 17 }) {
        0 if !site.mandatory => *c = Colony::default(),
        1 => c.free_port = !c.free_port,
        2 => c.build ^= bit(F::Waystation),
        3 => c.build ^= bit(F::Megaport),
        4 if c.has(F::MilitaryBase) => c.build ^= bit(F::HighCommand),
        4 => c.build ^= bit(F::PatrolHQ),
        5 | 6 => c.set_tier(&STATIONS, rng.below(STATIONS.len() + 1)),
        7 | 8 => c.set_tier(&GROUND, rng.below(GROUND.len() + 1)),
        9 | 10 => {
            if c.improve != 0 {
                c.improve ^= pick_flag(c.improve, rng);
            }
            if rng.flip() {
                c.improve |= pick_flag(c.targets() & !c.improve, rng);
            }
        }
        11 | 12 => {
            if c.cores != 0 {
                c.cores ^= pick_flag(c.cores, rng);
            }
            if rng.flip() {
                c.cores |= pick_flag((c.targets() | ADMIN) & !c.cores, rng);
            }
        }
        13 if !site.items.is_empty() => {
            c.items = if rng.flip() {
                0
            } else {
                site.items
                    .iter()
                    .fold(0, |m, (item, _)| m | (1 << *item as u8))
            }
        }
        23 | 24 => c.rush = !c.rush,
        21 | 22 => c.defend = !c.defend,
        17..=20 => {
            let actions: Vec<_> = build_order(*c).collect();
            if actions.is_empty() || rng.below(5) == 0 {
                c.first = [None; 3];
            } else {
                let f = actions[rng.below(actions.len())];
                let slot = c
                    .first
                    .iter()
                    .position(|&v| v == Some(f))
                    .unwrap_or(c.first.len() - 1);
                c.first[..=slot].rotate_right(1);
                c.first[0] = Some(f);
            }
        }
        _ => {
            let f = site.industries[rng.below(site.industries.len())];
            let previous = industry_mask(*c);
            if !c.has(f) && previous.count_ones() == 4 {
                c.build ^= pick_flag(previous, rng);
            }
            c.build ^= bit(f);
        }
    }
    if c.has(F::MilitaryBase) {
        c.build |= bit(F::PatrolHQ);
    } else {
        c.build &= !bit(F::HighCommand);
    }
    c.first = c.first.map(|v| v.filter(|&f| c.has(f)));
}

fn offspring(
    archive: &Archive,
    i: usize,
    sites: &[Site],
    balance: &Balance,
    settings: SolverSettings,
    rng: &mut Rng,
    schedule: bool,
) -> Plan {
    let mut plan = archive.parent(i, rng).clone();
    if plan.len() > 1 && rng.below(3) == 0 {
        let other = archive.parent(rng.below(N), rng);
        for (c, alt) in plan.iter_mut().zip(other) {
            if rng.flip() {
                *c = *alt;
            }
        }
    }
    for _ in 0..1 + rng.below(3) {
        mutate(&mut plan, sites, rng, schedule);
    }
    allocate(&mut plan, sites, balance, settings, rng);
    plan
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
                state.apply_action_raw(&Action::SetHazardPay(h, true), false);
            }
            if c.free_port && !state.system().planets()[&h].is_free_port() {
                state.apply_action_raw(&Action::SetFreePort(h, true), false);
            }
            if c.cores & ADMIN != 0
                && state.system().planets()[&h].admin() == AdminType::Base
                && state.balance().alpha_cores() > 0
            {
                state.apply_action_raw(&Action::UpgradeAdmin(h), false);
            }
        }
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
                    c.improve & bit(f) != 0
                        && state.balance().story_points() >= improvement_story_point_cost(n)
                }
                Action::AddAlphaCore(_, f) => {
                    c.cores & bit(f) != 0 && state.balance().alpha_cores() > 0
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
                state.apply_action_raw(&action, false);
            }
        }
    }
}

fn record(eval: &mut Evaluation, state: &State, month: i32) {
    eval.observe(Outcome {
        income: state.balance().net_income(),
        stability: state.system().avg_stability(),
        defense: state.system().avg_ground_defense(),
        month,
        // A different grouping of waits is still the same player effort.
        moves: state.action_log().len() - eval.waits,
        len: state.action_log().len(),
    });
}

/// The live construction budget and ordering are shared across every
/// candidate. Each worker owns its copy of the mutable starting state.
struct Scheduler<'a> {
    hashes: &'a [u64],
    reserve_funds: bool,
    horizon: i32,
    settings: SolverSettings,
    start: Instant,
    deadline: Duration,
}

impl Scheduler<'_> {
    fn stopped(&self) -> bool {
        should_stop(self.start, self.deadline)
    }

    /// Schedule a portfolio without relying on the projection for legality,
    /// affordability, or the income attached to a reported point.
    fn simulate(&self, mut state: State, plan: &[Colony]) -> Evaluation {
        let horizon = self.horizon;
        let settings = self.settings;
        let hashes = self.hashes;
        let mut eval = Evaluation::default();
        record(&mut eval, &state, 0);
        if state.system().can_build_makeshift_comm_relay() {
            state.apply_action_raw(&Action::BuildMakeshiftCommRelay, false);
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

        let mut month = 0;
        while month <= horizon {
            record(&mut eval, &state, month);
            if self.stopped() {
                break;
            }
            let mut next_cost = f64::INFINITY;
            'tasks: for task in &mut tasks {
                let h = task.hash;
                if !state.system().planets()[&h].has_colony() {
                    let reserve = if !task.plan.rush
                        && state.system().planets().values().any(Planet::has_colony)
                    {
                        300_000.0
                    } else {
                        0.0
                    };
                    if state.balance().credits() < super::COLONIZE_COST + reserve {
                        next_cost = next_cost.min(super::COLONIZE_COST + reserve);
                        continue;
                    }
                    state.apply_action_raw(&Action::Colonize(h), false);
                    task.configure(&mut state, settings, None);
                    record(&mut eval, &state, month);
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
                    state.apply_action_raw(&Action::AddFacility(h, f), false);
                    task.configure(&mut state, settings, Some(f));
                    record(&mut eval, &state, month);
                    if !settings.allow_parallel_builds {
                        break;
                    }
                }
            }
            if month == horizon {
                break;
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
            month += state.wait_until_change(limit) as i32;
            eval.waits += 1;
        }
        eval.actions = std::mem::take(state.action_log_mut());
        eval
    }

    fn batch(&self, archive: &mut Archive, plans: Vec<Plan>, initial: &State) -> bool {
        if self.stopped() || plans.is_empty() {
            return false;
        }
        let work: Vec<_> = plans
            .into_iter()
            .map(|plan| (initial.clone(), plan))
            .collect();
        let results: Vec<_> = work
            .into_par_iter()
            .filter_map(|(st, plan)| {
                if self.stopped() {
                    return None;
                }
                let eval = self.simulate(st, &plan);
                Some((plan, eval))
            })
            .collect();
        super::stats::RUN_PLAN_CALLS.fetch_add(results.len() as u64, Relaxed);
        let mut updated = false;
        for (p, e) in results {
            updated |= archive.insert(p, e);
        }
        updated
    }
}

pub(crate) fn search(
    system: &System,
    balance: &Balance,
    horizon: i32,
    time_limit: u32,
    settings: SolverSettings,
) -> Vec<ParetoPoint> {
    let start = Instant::now();
    let deadline = Duration::from_millis(time_limit as u64);
    if system.planets().is_empty() || should_stop(start, deadline) {
        return Vec::new();
    }
    progress::emit(SolverPhase::Seeding);
    let mut initial = State::new(balance.clone(), system.clone());
    let (gross, upkeep) = system.gross_income_and_upkeep();
    initial.balance_mut().update_income(gross, gross - upkeep);
    if balance.credits() < super::COLONIZE_COST
        && !system.planets().values().any(Planet::has_colony)
    {
        // Waiting cannot fund the first colony without an income source.
        let mut schedules = Archive::default();
        let mut eval = Evaluation::default();
        record(&mut eval, &initial, 0);
        schedules.insert(Vec::new(), eval);
        return schedules.points(&initial, settings);
    }
    let mut projected = system.clone();
    projected.add_makeshift_comm_relay();
    let mut order = Vec::new();
    for (_, planet) in projected.planets_mut().drain() {
        if should_stop(start, deadline) {
            return Vec::new();
        }
        let mut site = Site::new(planet, balance);
        order.push((site.standalone(site.starter), site));
    }
    // Profitable colonies tend to finance expansion. The scheduler can
    // move any other colony ahead of this default order.
    order.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.hash.cmp(&b.1.hash)));
    let mut sites: Vec<_> = order.into_iter().map(|(_, s)| s).collect();
    let hashes: Vec<_> = sites.iter().map(|s| s.hash).collect();
    let n = sites.len();
    let mut scheduler = Scheduler {
        hashes: &hashes,
        reserve_funds: false,
        horizon,
        settings,
        start,
        deadline,
    };
    let mut rng = Rng::new(0x5EED_C0DE_1234_9ABC);
    let mut templates = Archive::default();
    let mut schedules = Archive::default();
    let mut seeds = Vec::new();
    // In short games an economic build queue can use up the horizon
    // before any defenses finish. Give those schedules their own seeds.
    let ordinary = [
        Seed::Trade,
        Seed::NoFreePort,
        Seed::NoCommerce,
        Seed::Defend,
        Seed::Cheap,
    ];
    let rush = [Seed::Rush(false), Seed::Rush(true)];
    let groups = if horizon < 40 {
        [&ordinary[..], &rush[..]]
    } else {
        [&ordinary[..], &[]]
    };
    for modes in groups {
        for k in 1..=n {
            if scheduler.stopped() {
                break;
            }
            for &mode in modes {
                let mut plan: Plan = sites
                    .iter()
                    .enumerate()
                    .map(|(idx, site)| {
                        if idx < k || site.mandatory {
                            site.seed(mode)
                        } else {
                            Colony::default()
                        }
                    })
                    .collect();
                allocate(&mut plan, &sites, balance, settings, &mut rng);
                if !matches!(mode, Seed::Rush(_)) {
                    templates.screen(&mut sites, plan.clone());
                }
                seeds.push(plan);
            }
        }
    }
    progress::emit(SolverPhase::ScoringSeeds);
    scheduler.batch(&mut schedules, seeds, &initial);
    if schedules.elites[UNCONSTRAINED].is_empty() {
        return Vec::new();
    }
    progress::emit(SolverPhase::Evolving);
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
            (sites.clone(), templates.clone(), Rng::new(seed))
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
    super::stats::CAND_SCORES.fetch_add(screened as u64, Relaxed);
    let mut seen = FxHashSet::default();
    let mut batch = Vec::new();
    for rank in 0..WIDTH {
        for elite in &templates.elites {
            if let Some(e) = elite.get(rank) {
                if seen.insert(e.plan.clone()) {
                    batch.push(e.plan.clone());
                }
            }
        }
    }
    scheduler.batch(&mut schedules, batch, &initial);

    progress::emit(SolverPhase::Polishing);
    // Give the queue a chance to shorten ties even when every projected
    // target is immediately reachable. Hard cases get a longer search.
    let seed_schedules = schedules;
    let mut best = Archive::default();
    for (reserve_funds, rounds) in [(false, 750), (true, 500)] {
        scheduler.reserve_funds = reserve_funds;
        let mut schedules = seed_schedules.clone();
        let mut stall = 0;
        for round in 0..rounds {
            if scheduler.stopped()
                || stall > 125
                || (projected_fully && round >= 25 && schedules.matches_projection(&templates))
            {
                break;
            }
            let mut next = Vec::with_capacity(BATCH);
            for j in 0..2 * BATCH {
                let p = offspring(
                    &schedules,
                    (round + j) % N,
                    &sites,
                    balance,
                    settings,
                    &mut rng,
                    true,
                );
                if seen.insert(p.clone()) {
                    next.push(p);
                }
                if next.len() == BATCH {
                    break;
                }
            }
            if scheduler.batch(&mut schedules, next, &initial) {
                stall = 0;
            } else {
                stall += 1;
            }
        }
        for entry in schedules.elites.iter().filter_map(|v| v.first()) {
            best.keep(entry.clone());
        }
        if scheduler.stopped() || best.matches_projection(&templates) {
            break;
        }
        // Retry from the seeds with a different purchasing policy. An
        // identical portfolio can produce a different schedule in this pass.
        seen.clear();
    }
    progress::emit(SolverPhase::Replaying);
    best.points(&initial, settings)
}
