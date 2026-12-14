//! Population search shared by every income floor of a system.
//!
//! A cheap, settled-colony projection can screen thousands of industry and
//! upgrade allocations without scheduling any construction. Only the second
//! population, scored on an actual shared timeline, can supply a solution.
//! Every prefix can win multiple floors, including floors on the other axis.

mod projection;
pub(crate) mod ranking;
mod schedule;
pub(super) mod single;

use self::projection::{Seed, Site};
use self::schedule::{snapshot, Scheduler};
use super::should_stop;
use crate::constants::FacilityType as F;
use crate::planet::{upgrade_predecessors, Planet};
use crate::solver::pareto::{FrontierKind, ParetoPoint, DEFENSE_FLOORS, STABILITY_FLOORS};
use crate::solver::{
    improvement_story_point_cost, progress, Action, Balance, SolverPhase, SolverSettings, State,
};
use crate::system::System;
use rustc_hash::FxHashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// SplitMix64 keeps the proposal stream reproducible for a fixed budget.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (n must be > 0).
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    fn flip(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

// Independent restarts are merged in seed order. Width limits how many
// distinct incomes each target contributes to the next generation.
const POPULATIONS: usize = 3;
const WIDTH: usize = 8;
// Shorter horizons favor immediate production over a fully developed layout.
const LONG_HORIZON: i32 = 40;
const N: usize = STABILITY_FLOORS.len() + DEFENSE_FLOORS.len();
// Keep profitable intermediate defenses available as parents. A plan
// just below 1,000 can otherwise lose every slot to less defended
// colonies before a second mutation gets it across the threshold.
const BRIDGES: [f64; 3] = [625., 875., 950.];
const POOLS: usize = N + BRIDGES.len();
const BATCH: usize = 4 * N;
const UNCONSTRAINED: usize = STABILITY_FLOORS.len(); // defense 0

fn floor(i: usize) -> (FrontierKind, f64) {
    if i >= N {
        (FrontierKind::Defense, BRIDGES[i - N])
    } else if let Some(&s) = STABILITY_FLOORS.get(i) {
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

fn legal(state: &State, action: &Action, settings: SolverSettings) -> bool {
    super::queue_allows_action(state, action, settings)
        && state
            .get_possible_actions(settings.exclude_upgrades())
            .contains(action)
}

impl Outcome {
    fn replay(self, log: &[Action], initial: &State, settings: SolverSettings) -> Vec<Action> {
        // Only return the winning prefix, including a partial wait
        // if income peaked before the next construction event.
        let mut actions = Vec::new();
        for action in &log[..self.len] {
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
                assert!(
                    legal(&replay, action, settings),
                    "Illegal action at month {month}: {action:?}"
                );
            }
            replay.apply_action_raw(action, false);
        }
        assert_eq!(self.month, month);
        assert_eq!(self.income, replay.balance().net_income());
        assert_eq!(self.stability, replay.system().avg_stability());
        assert_eq!(self.defense, replay.system().avg_ground_defense());
        actions
    }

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
    best: [Option<Outcome>; POOLS],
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
    bridges: [Vec<Arc<Entry>>; BRIDGES.len()],
}

impl Archive {
    fn insert(&mut self, plan: Plan, eval: Evaluation) -> bool {
        self.keep(Arc::new(Entry { plan, eval }))
    }

    fn keep(&mut self, entry: Arc<Entry>) -> bool {
        let mut improved = false;
        for (i, elite) in self.elites.iter_mut().chain(&mut self.bridges).enumerate() {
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
            if index == 0 && i < N {
                improved = true;
            }
            elite.insert(index, Arc::clone(&entry));
            elite.truncate(WIDTH);
        }
        improved
    }

    fn winners(&self) -> impl Iterator<Item = &Arc<Entry>> {
        self.elites.iter().filter_map(|v| v.first())
    }

    fn parent(&self, i: usize, rng: &mut Rng) -> &Plan {
        // An unreached target needs a bridge. Start from the tightest
        // feasible floor on that axis and mutate toward the next one.
        let first = if i < STABILITY_FLOORS.len() {
            0
        } else {
            STABILITY_FLOORS.len()
        };
        let elite = self.elites[first..N.min(i + 1)]
            .iter()
            .chain(&self.bridges[..(i + 1).saturating_sub(N)])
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
        self.samples(|best, log| best.replay(log, initial, settings))
    }

    fn samples(self, actions: impl Fn(Outcome, &[Action]) -> Vec<Action>) -> Vec<ParetoPoint> {
        self.elites
            .iter()
            .enumerate()
            .filter_map(|(i, elite)| {
                let entry = elite.first()?;
                let best = entry.eval.best[i]?;
                let (kind, floor) = floor(i);
                let actions = actions(best, &entry.eval.actions);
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

// A colony can already own a higher tier when the solve begins. All
// tiers share the improvement and core allocation of the first one.
fn upgrade_root(f: F) -> F {
    upgrade_predecessors(f).last().copied().unwrap_or(f)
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
    hazard_pay: bool,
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

    fn promote(&mut self, f: F) {
        let slot = self
            .first
            .iter()
            .position(|&v| v == Some(f))
            .unwrap_or(self.first.len() - 1);
        self.first[..=slot].rotate_right(1);
        self.first[0] = Some(f);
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
        if fill
            && sp < improvement_story_point_cost(0)
            && cores == 0
            && balance.colony_items().is_empty()
        {
            break;
        }
        for (j, i) in (offset..count).chain(0..offset).enumerate() {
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
    match rng.below(if schedule { 26 } else { 18 }) {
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
        13 if !site.items.is_empty() => c.items = if rng.flip() { 0 } else { site.item_mask() },
        14 => c.hazard_pay = !c.hazard_pay,
        24 | 25 => c.rush = !c.rush,
        22 | 23 => c.defend = !c.defend,
        18..=21 => {
            let actions: Vec<_> = build_order(*c).collect();
            if actions.is_empty() || rng.below(5) == 0 {
                c.first = [None; 3];
            } else {
                let f = actions[rng.below(actions.len())];
                c.promote(f);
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

fn offspring<const SCHEDULE: bool>(
    archive: &Archive,
    i: usize,
    sites: &[Site],
    balance: &Balance,
    settings: SolverSettings,
    rng: &mut Rng,
    plan: &mut Plan,
) {
    plan.clone_from(archive.parent(i, rng));
    if plan.len() > 1 && rng.below(3) == 0 {
        let other = archive.parent(rng.below(N), rng);
        for (c, alt) in plan.iter_mut().zip(other) {
            if rng.flip() {
                *c = *alt;
            }
        }
    }
    for _ in 0..1 + rng.below(3) {
        mutate(plan, sites, rng, SCHEDULE);
    }
    allocate(plan, sites, balance, settings, rng);
}

fn ordered_sites(
    system: &System,
    balance: &Balance,
    horizon: i32,
    start: Instant,
    deadline: Duration,
) -> Vec<Site> {
    let mut projected = system.clone();
    projected.add_makeshift_comm_relay();
    let mut order = Vec::new();
    for (_, planet) in projected.planets_mut().drain() {
        if should_stop(start, deadline) {
            return Vec::new();
        }
        let mut site = Site::new(planet, balance, horizon);
        order.push((site.standalone(site.starter), site));
    }
    // Profitable colonies tend to finance expansion. The scheduler can
    // move any other colony ahead of this default order.
    order.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.hash.cmp(&b.1.hash)));
    order.into_iter().map(|(_, s)| s).collect()
}

impl Scheduler<'_> {
    fn seeds(
        &self,
        sites: &mut [Site],
        balance: &Balance,
        templates: &mut Archive,
        rng: &mut Rng,
    ) -> Vec<Plan> {
        let n = sites.len();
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
        let groups = if self.horizon < LONG_HORIZON {
            [&ordinary[..], &rush[..]]
        } else {
            [&ordinary[..], &[]]
        };
        for modes in groups {
            for k in 1..=n {
                if self.stopped() {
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
                    allocate(&mut plan, sites, balance, self.settings, rng);
                    if !matches!(mode, Seed::Rush(_)) {
                        templates.screen(sites, &plan);
                    }
                    seeds.push(plan);
                }
            }
        }
        seeds
    }
}

fn initial_state(system: System, balance: &Balance) -> State {
    let mut state = State::new(balance.clone(), system);
    state.refresh_income();
    state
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
    let initial = initial_state(system.clone(), balance);
    if balance.credits() < super::COLONIZE_COST
        && !system.planets().values().any(Planet::has_colony)
    {
        // Waiting cannot fund the first colony without an income source.
        let mut schedules = Archive::default();
        let mut eval = Evaluation::default();
        eval.observe(snapshot(&initial, 0, 0, 0));
        schedules.insert(Vec::new(), eval);
        return schedules.points(&initial, settings);
    }
    let mut sites = ordered_sites(system, balance, horizon, start, deadline);
    if sites.is_empty() {
        return Vec::new();
    }
    let hashes: Vec<_> = sites.iter().map(|s| s.hash).collect();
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
    // Rank with the original site menus and projection caches. Keep the
    // two proposal streams independent so neither displaces the other's seeds.
    let rank_sites = sites.clone();
    let seeds = scheduler.seeds(&mut sites, balance, &mut templates, &mut rng);
    progress::emit(SolverPhase::ScoringSeeds);
    scheduler.batch(&mut schedules, seeds, &initial);
    if schedules.elites[UNCONSTRAINED].is_empty() {
        return Vec::new();
    }
    progress::emit(SolverPhase::Evolving);
    let ranked = ranking::schedule(rank_sites, &initial, &scheduler);
    let projected_fully = projection::improve(
        &mut sites,
        &mut templates,
        balance,
        &mut rng,
        &scheduler,
        40_000,
    );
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
                let mut p = Vec::new();
                offspring::<true>(
                    &schedules,
                    (round + j) % N,
                    &sites,
                    balance,
                    settings,
                    &mut rng,
                    &mut p,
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
        for entry in schedules.winners() {
            best.keep(entry.clone());
        }
        if scheduler.stopped() || best.matches_projection(&templates) {
            break;
        }
        // Retry from the seeds with a different purchasing policy. An
        // identical portfolio can produce a different schedule in this pass.
        seen.clear();
    }
    if !scheduler.stopped() && !best.matches_projection(&templates) {
        scheduler.reorder(&mut best, &initial);
        scheduler.refine_active(&mut best, &initial, &sites, &mut rng);
    }
    if !scheduler.stopped() {
        let mix = projection::regroup(&templates, &mut sites, balance, start, deadline);
        scheduler.reserve_funds = false;
        scheduler.batch(&mut best, mix, &initial);
    }
    for entry in ranked.winners() {
        best.keep(entry.clone());
    }
    progress::emit(SolverPhase::Replaying);
    best.points(&initial, settings)
}
