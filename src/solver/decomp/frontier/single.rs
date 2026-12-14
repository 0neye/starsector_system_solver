//! Optimize one objective on the shared construction timeline.

use super::super::{factored_planet, Objective, COLONIZE_COST};
use super::*;
use crate::constants::FACILITY_DATA;
use crate::solver::{AStarSearchResult, Metric};

// Keep a few near misses alongside the feasible leaders. A lucrative
// colony that's one stability point short is a useful crossover parent.
type Rank = (f64, f64, i32, i32);
const ROLES: usize = 3;
const PARENTS: usize = 14;
const TRIALS: usize = 48;
// Rounds without progress before giving up. Getting from one good queue to
// a better one can take several changes at once, and rounds are cheap.
const STALL: usize = 1000;

#[derive(Clone, Copy)]
struct Target {
    income: f64,
    defense: f64,
    stability: f64,
    metric: Option<Metric>,
}

impl Target {
    fn new(objective: &Objective) -> Self {
        let goal = objective.floors();
        Self {
            income: goal.min_net_income,
            defense: goal.min_ground_defense.unwrap_or(0.0),
            stability: goal.min_stability.unwrap_or(0) as f64,
            metric: objective.metric(),
        }
    }

    fn value(self, o: Outcome) -> f64 {
        match self.metric {
            Some(Metric::Income) => o.income,
            Some(Metric::Defense) => o.defense,
            Some(Metric::Stability) => o.stability,
            None => 0.,
        }
    }

    fn meets(self, o: Outcome) -> bool {
        o.income >= self.income && o.stability >= self.stability && o.defense >= self.defense
    }

    fn ranks(self, o: Outcome) -> [Rank; ROLES] {
        let earnings = o.income / 100_000.;
        let shortfall = (self.income - o.income).max(0.) / 100_000.;
        let safety =
            (self.stability - o.stability).max(0.) / 3. + (self.defense - o.defense).max(0.) / 500.;
        let benefit = match self.metric {
            Some(Metric::Income) | None => earnings,
            Some(Metric::Stability) => o.stability / 3.,
            Some(Metric::Defense) => o.defense / 500.,
        };
        let gap = shortfall + safety;
        let effort = -(o.moves as i32);
        [
            (-gap, self.value(o), -o.month, effort),
            (benefit - gap, earnings, -o.month, effort),
            (earnings - safety * 2., benefit, -o.month, effort),
        ]
    }
}

// Reserving credits only affects a priority queue.
fn has_priority(plan: &Plan) -> bool {
    plan.iter().any(|c| c.active && c.rush)
}

struct Trial {
    ranks: [Rank; ROLES],
    best: Option<Outcome>,
    actions: Vec<Action>,
}

impl Trial {
    fn run(scheduler: &Scheduler, initial: State, plan: &[Colony], target: Target) -> Self {
        let mut ranks = [(f64::NEG_INFINITY, f64::NEG_INFINITY, i32::MIN, i32::MIN); ROLES];
        let mut best = None;
        let actions = scheduler.simulate(initial, plan, |o| {
            let scores = target.ranks(o);
            if target.meets(o) && scores[0] > ranks[0] {
                best = Some(o);
            }
            for (rank, score) in ranks.iter_mut().zip(scores) {
                if score > *rank {
                    *rank = score;
                }
            }
        });
        Self {
            ranks,
            best,
            actions,
        }
    }
}

#[derive(Default)]
struct Population {
    leaders: [Vec<(Rank, Plan)>; ROLES],
}

impl Population {
    fn insert(&mut self, plan: &Plan, ranks: [Rank; ROLES]) {
        for (pool, rank) in self.leaders.iter_mut().zip(ranks) {
            let idx = pool.partition_point(|(other, _)| *other > rank);
            if idx < PARENTS && !pool.get(idx).is_some_and(|(other, _)| *other == rank) {
                pool.insert(idx, (rank, plan.clone()));
                pool.truncate(PARENTS);
            }
        }
    }

    fn parent(&self, rng: &mut Rng) -> &Plan {
        let pool = &self.leaders[rng.below(ROLES + 1).saturating_sub(1)];
        &pool[rng.below(pool.len()).min(rng.below(pool.len()))].1
    }

    fn proposals(
        &self,
        rng: &mut Rng,
        sites: &[Site],
        balance: &Balance,
        settings: SolverSettings,
        schedule: bool,
    ) -> Vec<Plan> {
        let mut next = Vec::with_capacity(TRIALS);
        for _ in 0..TRIALS {
            let mut plan = self.parent(rng).clone();
            if plan.len() > 1 && rng.below(4) == 0 {
                let other = self.parent(rng);
                for (c, &alt) in plan.iter_mut().zip(other) {
                    if rng.flip() {
                        *c = alt;
                    }
                }
            }
            for _ in 0..=rng.below(3) {
                if rng.flip() {
                    let active = plan.iter().filter(|c| c.active).count();
                    if active > 0 {
                        let (k, _) = plan
                            .iter()
                            .enumerate()
                            .filter(|(_, c)| c.active)
                            .nth(rng.below(active))
                            .unwrap();
                        mutate(&mut plan[k..=k], &sites[k..=k], rng, schedule);
                        continue;
                    }
                }
                mutate(&mut plan, sites, rng, schedule);
            }
            allocate(&mut plan, sites, balance, settings, rng);
            next.push(plan);
        }
        next
    }
}

struct Winner {
    outcome: Outcome,
    plan: Plan,
    actions: Vec<Action>,
}

impl Winner {
    // Concentrate local changes on what the winner actually paid for.
    // Its original layout may also include several unbuilt queues.
    fn funded(&self, initial: &State, hashes: &[u64]) -> Plan {
        let mut plan = self.plan.clone();
        for (c, h) in plan.iter_mut().zip(hashes) {
            c.active = initial.system().planets()[h].has_colony();
            c.build = 0;
            c.cores = 0;
            c.improve = 0;
            c.items = 0;
        }
        for action in &self.actions[..self.outcome.len] {
            let Some(hash) = factored_planet(action) else {
                continue;
            };
            let c = &mut plan[hashes.iter().position(|&h| h == hash).unwrap()];
            match *action {
                Action::Colonize(_) => c.active = true,
                Action::AddFacility(_, f) => c.build |= bit(f),
                Action::AddImprovement(_, f) => c.improve |= bit(upgrade_root(f)),
                Action::AddAlphaCore(_, f) => c.cores |= bit(upgrade_root(f)),
                Action::UpgradeAdmin(_) => c.cores |= ADMIN,
                Action::InstallItem(_, _, item) => c.items |= 1 << item as u8,
                _ => {}
            }
        }
        plan
    }

    // A goal can be reached while other queues are still building. Remove
    // purchases and upgrades backwards, so a dependent action disappears
    // before its prerequisite. Keep only improvements on a legal replay.
    fn trim(&mut self, initial: &State, scheduler: &Scheduler, target: Target) {
        for skip in (0..self.outcome.len).rev() {
            if scheduler.stopped() {
                break;
            }
            if skip >= self.outcome.len || matches!(self.actions[skip], Action::Wait(_)) {
                continue;
            }
            let mut state = initial.clone();
            let mut log = Vec::new();
            let (mut month, mut waits) = (0, 0);
            let mut best = self.outcome;
            let mut consider = |o| {
                if target.meets(o) && target.ranks(o)[0] > target.ranks(best)[0] {
                    best = o;
                }
            };
            for (i, action) in self.actions[..self.outcome.len].iter().enumerate() {
                if let Action::Wait(n) = action {
                    let mut remaining = *n;
                    while remaining > 0 {
                        let elapsed = state.commit_until_change(remaining, &mut log);
                        remaining -= elapsed;
                        month += elapsed as i32;
                        waits += 1;
                        if i > skip {
                            consider(snapshot(&state, month, log.len(), waits));
                        }
                    }
                } else {
                    if i > skip && !legal(&state, action, scheduler.settings) {
                        break;
                    }
                    if i != skip {
                        state.apply_action_raw(action, false);
                    }
                    if i >= skip {
                        consider(snapshot(&state, month, log.len(), waits));
                    }
                }
            }
            if target.ranks(best)[0] > target.ranks(self.outcome)[0] {
                log.append(state.action_log_mut());
                self.actions = log;
                self.outcome = best;
            }
        }
    }
}

struct Search<'a> {
    initial: &'a State,
    scheduler: Scheduler<'a>,
    target: Target,
    winner: Option<Winner>,
    nodes: u32,
    parents: Population,
}

impl Search<'_> {
    fn run(&mut self, plans: Vec<Plan>) -> bool {
        let scheduler = &self.scheduler;
        let target = self.target;
        let trials = scheduler.evaluate(plans, self.initial, |st, plan| {
            Trial::run(scheduler, st, plan, target)
        });
        self.nodes += trials.len() as u32;
        let mut improved = false;
        for (plan, trial) in trials {
            self.parents.insert(&plan, trial.ranks);
            let Some(outcome) = trial.best else { continue };
            if self
                .winner
                .as_ref()
                .map_or(true, |w| trial.ranks[0] > target.ranks(w.outcome)[0])
            {
                self.winner = Some(Winner {
                    outcome,
                    plan,
                    actions: trial.actions,
                });
                improved = true;
            }
        }
        improved
    }

    // Once the solution is feasible, search the deadline just before
    // it. This gives a gradient even when *all* parents currently win
    // at the same month. Rescore them as the deadline moves forward.
    fn tighten(&mut self) -> bool {
        let Some(winner) = &self.winner else {
            return false;
        };
        let earliest = match self.target.metric {
            None => true,
            Some(Metric::Stability) => winner.outcome.stability == 10.,
            _ => false,
        };
        if !earliest || self.scheduler.horizon < winner.outcome.month {
            return false;
        }
        self.scheduler.horizon = winner.outcome.month - 1;
        if self.scheduler.horizon >= 0 {
            let mut plans = vec![winner.plan.clone()];
            for (_, plan) in std::mem::take(&mut self.parents)
                .leaders
                .into_iter()
                .flatten()
            {
                if !plans.contains(&plan) {
                    plans.push(plan);
                }
            }
            self.run(plans);
        }
        true
    }

    // At a high income floor a small change in colony count can make the
    // best average defense or stability jump. Explore those tradeoffs on
    // settled colonies before spending the budget on their build order.
    fn project(&mut self, sites: &mut [Site], rng: &mut Rng, limit: Duration) {
        let mut pool = Population::default();
        let consider = |pool: &mut Population, sites: &mut [Site], plan: &Plan| {
            let outcome = projection::project(sites, plan);
            let mut ranks = self.target.ranks(outcome);
            ranks[0].2 = outcome.income as i32;
            pool.insert(plan, ranks);
        };
        for (_, plan) in self.parents.leaders.iter().flatten() {
            consider(&mut pool, sites, plan);
        }
        if pool.leaders[0].is_empty() {
            return;
        }
        let mut stall = 0;
        for _ in 0..(160 * sites.len()) {
            if should_stop(self.scheduler.start, limit) || stall >= 80 {
                break;
            }
            let prev = pool.leaders[0][0].0;
            let proposals = pool.proposals(
                rng,
                sites,
                self.initial.balance(),
                self.scheduler.settings,
                false,
            );
            for plan in proposals {
                consider(&mut pool, sites, &plan);
            }
            stall = if pool.leaders[0][0].0 > prev {
                0
            } else {
                stall + 1
            };
        }
        let mut plans = Vec::new();
        for (_, plan) in pool.leaders.into_iter().flatten() {
            if !plans.contains(&plan) {
                plans.push(plan);
            }
        }
        self.run(plans);
    }

    // On a tight budget the cheapest available build can starve a more
    // profitable one. For a single active queue, test reserving cash for
    // each opening pair when the starting balance cannot fund the layout.
    fn openings(&self, plan: &Plan, mut propose: impl FnMut(Plan)) {
        let mut active = plan.iter().enumerate().filter(|(_, c)| c.active);
        let Some((k, &c)) = active.next() else { return };
        if active.next().is_some() {
            return;
        }
        let cost: f64 = build_order(c)
            .map(|f| FACILITY_DATA[&f].build_cost as f64)
            .sum();
        if self.initial.balance().credits() >= cost + COLONIZE_COST {
            return;
        }
        for first in build_order(c) {
            for second in build_order(c).filter(|&f| f != first) {
                let mut trial = plan.clone();
                trial[k].rush = true;
                trial[k].promote(second);
                trial[k].promote(first);
                propose(trial);
            }
        }
    }

    // Reuse a productive queue on a different site without duplicating
    // its upgrades. Also try moving each funded improvement or core.
    fn transfers(&self, plan: &Plan, mut propose: impl FnMut(Plan)) {
        for &c in plan.iter().filter(|c| c.active) {
            for (k, &other) in plan.iter().enumerate() {
                let replacement = Colony {
                    cores: other.cores,
                    improve: other.improve,
                    items: other.items,
                    ..c
                };
                if replacement != other {
                    let mut trial = plan.clone();
                    trial[k] = replacement;
                    propose(trial);
                }
            }
        }
        for core in [false, true] {
            let mut used = Vec::new();
            let mut free = Vec::new();
            for (k, &c) in plan.iter().enumerate().filter(|(_, c)| c.active) {
                let mut targets = if self.scheduler.settings.include_industry_upgrades {
                    c.targets()
                } else {
                    0
                };
                if core {
                    targets |= ADMIN;
                }
                let mask = if core { c.cores } else { c.improve };
                while targets != 0 {
                    let flag = targets & targets.wrapping_neg();
                    targets ^= flag;
                    if flag & mask == 0 {
                        free.push((k, flag));
                    } else {
                        used.push((k, flag));
                    }
                }
            }
            for (i, from) in used {
                if self.scheduler.stopped() {
                    return;
                }
                for &(j, to) in &free {
                    let mut trial = plan.clone();
                    if core {
                        trial[i].cores ^= from;
                        trial[j].cores |= to;
                    } else {
                        trial[i].improve ^= from;
                        trial[j].improve |= to;
                    }
                    propose(trial);
                }
            }
        }
    }

    // Early access and stability upgrades can let a single trade colony
    // meet a demanding floor before a larger portfolio finishes building.
    fn trade(&mut self, sites: &[Site]) {
        let mut plans = Vec::new();
        for (i, site) in sites.iter().enumerate() {
            if self.scheduler.stopped() {
                return;
            }
            let mut consider = |colony| {
                let mut plan = vec![Colony::default(); sites.len()];
                plan[i] = colony;
                plans.push(plan);
            };
            let mut c = site.seed(Seed::NoFreePort);
            c.improve = bit(F::Population) | bit(F::OrbitalStation);
            c.cores = ADMIN | bit(F::Spaceport) | bit(F::Commerce);
            c.items = site.item_mask();
            c.promote(F::Megaport);
            c.build &= !industry_mask(c);
            c.build |= bit(F::Commerce);
            for (j, &a) in site.industries.iter().enumerate() {
                for (k, &b) in site.industries[..j].iter().enumerate() {
                    for &d in &site.industries[..k] {
                        let trade = Colony {
                            build: c.build | bit(a) | bit(b) | bit(d),
                            ..c
                        };
                        consider(trade);
                        if self.scheduler.horizon < LONG_HORIZON {
                            for first in [a, b, d] {
                                short_trade(trade, first, self.target.defense > 0., &mut consider);
                            }
                        }
                    }
                }
            }
        }
        self.run(plans);
    }

    // A small economy can pay for strong defenses sooner than a whole
    // portfolio. Try one or two producers beside each defensive complex.
    fn garrisons(&mut self, sites: &[Site], rng: &mut Rng) {
        let mut plans = Vec::new();
        let mut consider = |mut plan: Plan, k: usize| {
            plans.push(plan.clone());
            plan[k].build |= bit(F::MilitaryBase) | bit(F::HighCommand);
            plans.push(plan);
        };
        for (i, site) in sites.iter().enumerate() {
            if self.scheduler.stopped() {
                return;
            }
            let producers = site
                .industries
                .iter()
                .copied()
                .filter(|f| !matches!(f, F::MilitaryBase | F::Commerce));
            for a in producers.clone() {
                for b in producers.clone() {
                    let mut c = Colony {
                        active: true,
                        hazard_pay: site.starter.hazard_pay,
                        build: bit(a) | bit(b) | bit(F::PatrolHQ),
                        improve: bit(F::GroundDefenses),
                        cores: bit(F::GroundDefenses),
                        ..Colony::default()
                    };
                    c.set_tier(&STATIONS, STATIONS.len());
                    c.set_tier(&GROUND, GROUND.len());
                    c.promote(a);
                    let mut plan = vec![Colony::default(); sites.len()];
                    plan[i] = c;
                    consider(plan, i);
                }
            }
            // With room to finish two full queues, a trading partner can
            // meet the income floor without diluting average defense much.
            if self.target.income <= 0. || self.scheduler.horizon < 30 {
                continue;
            }
            let fort = |site: &Site| {
                let mut c = site.seed(Seed::Defend);
                c.improve = bit(F::GroundDefenses);
                c.build &= !bit(F::Waystation);
                c
            };
            let mut primary = fort(site);
            primary.build |= bit(F::MilitaryBase) | bit(F::HighCommand);
            for (j, other) in sites.iter().enumerate() {
                if i == j {
                    continue;
                }
                for core in [ADMIN, bit(F::GroundDefenses)] {
                    primary.cores = core;
                    for port in [false, true] {
                        primary.free_port = port;
                        let mut plan = vec![Colony::default(); sites.len()];
                        plan[i] = primary;
                        plan[j] = fort(other);
                        consider(plan, j);
                    }
                }
            }
        }
        // Only revisit production choices if the new sites improved the result.
        if self.run(plans) {
            self.evolve(sites, rng);
        }
    }

    fn polish(&mut self, sites: &[Site], short_income: bool) {
        let mut seen = FxHashSet::default();
        for _ in 0..4 {
            if self.scheduler.stopped() {
                break;
            }
            if self.tighten() {
                seen.clear();
            }
            let Some((rank, parent)) = self.parents.leaders[0].first() else {
                break;
            };
            if self.scheduler.horizon < 0 {
                break;
            }
            let prev = *rank;
            let winner = self.winner.as_ref().filter(|w| !w.plan.is_empty());
            let funded = winner.map(|w| w.funded(self.initial, self.scheduler.hashes));
            let mut sources = vec![parent];
            for plan in winner.map(|w| &w.plan).into_iter().chain(&funded) {
                if !sources.contains(&plan) {
                    sources.push(plan);
                }
            }
            let mut trials = self.scheduler.neighbors(&sources, &mut seen);
            let mut propose = |trial: Plan| {
                if seen.insert(trial.clone()) {
                    trials.push(trial);
                }
            };
            let plan = funded.as_ref().unwrap_or(parent);
            self.transfers(plan, &mut propose);
            // On a short horizon, swapping a funded industry can free
            // enough time for another build. Offer its compatible items too.
            if short_income {
                for (k, (&c, site)) in plan.iter().zip(sites).enumerate() {
                    if !c.active {
                        continue;
                    }
                    for &from in site.industries.iter().filter(|&&f| c.has(f)) {
                        for &to in site.industries.iter().filter(|&&f| !c.has(f)) {
                            let mut trial = plan.clone();
                            trial[k].build ^= bit(from) | bit(to);
                            trial[k].items |= site.item_mask();
                            propose(trial);
                        }
                    }
                }
            }
            for plan in sources {
                self.openings(plan, &mut propose);
            }
            let reserved = trials.iter().filter(|p| has_priority(p)).cloned().collect();
            self.scheduler.reserve_funds = false;
            let mut better = self.run(trials);
            self.scheduler.reserve_funds = true;
            better |= self.run(reserved);
            if !better && self.parents.leaders[0][0].0 <= prev {
                break;
            }
        }
    }

    fn evolve(&mut self, sites: &[Site], rng: &mut Rng) {
        let mut seen = FxHashSet::default();
        let mut stall = 0;
        for round in 0..3 * STALL {
            if self.scheduler.stopped() {
                break;
            }
            if self.tighten() {
                stall = 0;
                seen.clear();
            }
            if self.scheduler.horizon < 0 || self.parents.leaders[0].is_empty() || stall >= STALL {
                break;
            }
            self.scheduler.reserve_funds = round % 3 == 1;
            let mut trials = self.parents.proposals(
                rng,
                sites,
                self.initial.balance(),
                self.scheduler.settings,
                true,
            );
            trials.retain(|p| {
                seen.insert((self.scheduler.reserve_funds && has_priority(p), p.clone()))
            });
            let prev = self.parents.leaders[0][0].0;
            if self.run(trials) || self.parents.leaders[0][0].0 > prev {
                stall = 0;
            } else {
                stall += 1;
            }
        }
    }
}

// The port and final station tier compete for the same queue. Compare
// ways to finance each from the first industry that comes online.
fn short_trade(mut c: Colony, first: F, defend: bool, mut offer: impl FnMut(Colony)) {
    use F::*;
    c.first = [Some(first), None, None];
    c.improve = bit(Spaceport) | bit(Commerce);
    c.build &= !bit(Waystation);
    if defend {
        c.set_tier(&GROUND, GROUND.len());
    }
    let basic = c.build & !bit(Megaport);
    offer(Colony {
        build: basic & !bit(PatrolHQ),
        ..c
    });
    if !defend {
        return;
    }
    let mut port = Colony {
        build: c.build & !bit(StarFortress),
        cores: ADMIN | bit(Commerce) | bit(GroundDefenses),
        ..c
    };
    offer(port);
    if matches!(first, Commerce | MilitaryBase) {
        return;
    }

    // If the floor only needs the first defensive tiers, leave enough
    // room to finish Commerce and put a core in its first supplier.
    offer(Colony {
        build: c.build
            & !(bit(PatrolHQ) | bit(BattleStation) | bit(StarFortress) | bit(HeavyBatteries)),
        improve: bit(Population) | bit(Commerce),
        cores: ADMIN | bit(first) | bit(Commerce),
        ..c
    });

    // Improving Population helps offset the free port penalty. A shorter
    // production queue can fit a patrol HQ for extra stability as well.
    let mut free = Colony {
        free_port: true,
        build: basic,
        improve: bit(Population) | bit(Commerce),
        cores: ADMIN | bit(Population) | bit(Commerce),
        ..c
    };
    if industry_mask(c).count_ones() > 3 {
        free.build &= !bit(PatrolHQ);
    }
    offer(free);
    free.first = [Some(first), Some(GroundDefenses), Some(HeavyBatteries)];
    offer(free);

    // A waystation saves time over a megaport. If cash is tight, boosting
    // the first producer can pay for Commerce sooner.
    port.build = (port.build & !bit(Megaport)) | bit(Waystation);
    port.first = [Some(first), Some(Waystation), Some(OrbitalStation)];
    offer(port);
    port.cores = ADMIN | bit(first) | bit(GroundDefenses);
    port.improve = bit(Spaceport) | bit(first);
    port.first[2] = Some(Commerce);
    offer(port);
}

fn specialists(
    sites: &[Site],
    balance: &Balance,
    scheduler: &Scheduler,
    rng: &mut Rng,
) -> Vec<Plan> {
    let mut seeds = Vec::new();
    for i in 0..sites.len() {
        if scheduler.stopped() {
            break;
        }
        for (defense, spread) in [(true, false), (true, true), (false, false), (false, true)] {
            let mut plan = Vec::new();
            for (k, site) in sites.iter().enumerate() {
                if k != i && !site.mandatory && (k > i || !spread) {
                    plan.push(Colony::default());
                    continue;
                }
                let mut c = site.seed(Seed::Rush(!defense));
                if defense {
                    c.build |= bit(F::MilitaryBase) | bit(F::HighCommand);
                    c.improve = bit(F::GroundDefenses);
                    c.cores = bit(F::GroundDefenses);
                } else {
                    c.defend = false;
                    c.promote(F::GroundDefenses);
                }
                c.rush = true;
                plan.push(c);
            }
            allocate(&mut plan, sites, balance, scheduler.settings, rng);
            seeds.push(plan);
        }
    }
    seeds
}

pub(in crate::solver::decomp) fn search(
    state: &State,
    objective: &Objective,
    time_limit: u32,
    settings: SolverSettings,
) -> Option<AStarSearchResult> {
    let start = Instant::now();
    let deadline = Duration::from_millis(time_limit as u64);
    let horizon = objective.horizon_months();
    if horizon < 0 || should_stop(start, deadline) {
        return None;
    }
    progress::emit(SolverPhase::Seeding);
    let balance = state.balance();
    let initial = initial_state(state.system().clone(), balance);
    let target = Target::new(objective);
    let initial_outcome = snapshot(&initial, 0, 0, 0);
    let winner = target.meets(initial_outcome).then(|| Winner {
        outcome: initial_outcome,
        plan: Vec::new(),
        actions: Vec::new(),
    });
    let can_develop = balance.credits() >= COLONIZE_COST
        || state.system().planets().values().any(Planet::has_colony);
    let mut sites = if can_develop && (winner.is_none() || target.metric.is_some()) {
        ordered_sites(state.system(), balance, horizon, start, deadline)
    } else {
        Vec::new()
    };
    let hashes: Vec<_> = sites.iter().map(|s| s.hash).collect();
    let mut search = Search {
        initial: &initial,
        scheduler: Scheduler {
            hashes: &hashes,
            reserve_funds: false,
            horizon,
            settings,
            start,
            deadline,
        },
        target,
        winner,
        nodes: 0,
        parents: Population::default(),
    };
    // Hitting a phase budget also affects which plans made it into the
    // population, even if the final schedule search converges early.
    let mut cutoff_occurred = false;
    if !sites.is_empty() {
        let mut rng = Rng::new(0x5EED_C0DE_1234_9ABC);
        let mut templates = Archive::default();
        let mut seeds = search
            .scheduler
            .seeds(&mut sites, balance, &mut templates, &mut rng);
        let mut random = Rng::new(0xF17E_57A7);
        seeds.extend(specialists(&sites, balance, &search.scheduler, &mut random));
        progress::emit(SolverPhase::ScoringSeeds);
        search.run(seeds);
        progress::emit(SolverPhase::Evolving);
        if !search.scheduler.stopped()
            && horizon >= 20
            && (target.metric == Some(Metric::Income)
                || search.winner.is_none()
                || (target.metric == Some(Metric::Stability)
                    && search
                        .winner
                        .as_ref()
                        .is_some_and(|w| w.outcome.stability < 10.)))
        {
            // A single target needs fewer general layouts. Spend the
            // remaining effort crossing its particular combination of floors.
            cutoff_occurred |= !projection::improve(
                &mut sites,
                &mut templates,
                balance,
                &mut rng,
                &search.scheduler,
                if target.metric == Some(Metric::Income) && horizon >= LONG_HORIZON {
                    12_000
                } else {
                    4_000
                },
            );
            let mut layouts = Vec::new();
            for e in templates.elites.iter().flatten() {
                if !layouts.contains(&e.plan) {
                    layouts.push(e.plan.clone());
                }
            }
            search.run(layouts);
            if !search.scheduler.stopped() {
                let limit = deadline.mul_f64(0.55);
                let more = projection::regroup(&templates, &mut sites, balance, start, limit);
                cutoff_occurred |= should_stop(start, limit);
                search.run(more);
            }
        }
        if !search.scheduler.stopped()
            && horizon >= 20
            && (target.metric == Some(Metric::Income)
                || (target.metric.is_some() && target.income > 0.))
            && !search.winner.as_ref().is_some_and(|w| {
                target.metric == Some(Metric::Stability) && w.outcome.stability == 10.
            })
        {
            let limit = deadline.mul_f64(0.60);
            search.project(&mut sites, &mut rng, limit);
            cutoff_occurred |= should_stop(start, limit);
        }
        search.evolve(&sites, &mut random);
        progress::emit(SolverPhase::Polishing);
        if target.metric == Some(Metric::Income) && !search.scheduler.stopped() {
            search.trade(&sites);
        }
        if target.metric == Some(Metric::Defense) && !search.scheduler.stopped() {
            search.garrisons(&sites, &mut random);
        }
        let short_income = target.metric == Some(Metric::Income) && horizon < LONG_HORIZON;
        search.polish(&sites, short_income);
        if short_income && !search.scheduler.stopped() {
            // Restart from the purchases that fit. This lets colonies trade
            // jobs without protecting queues that never got funded.
            let built = search.winner.as_ref().map(|w| w.funded(&initial, &hashes));
            if let Some(plan) = built.filter(|p| p.iter().filter(|c| c.active).count() > 1) {
                search.parents = Population::default();
                search.run(vec![plan]);
                search.evolve(&sites, &mut random);
                search.polish(&sites, short_income);
            }
        }
    }
    let mut winner = search.winner?;
    progress::emit(SolverPhase::Confirming);
    winner.trim(&initial, &search.scheduler, target);
    cutoff_occurred |= search.scheduler.stopped();
    progress::emit(SolverPhase::Replaying);
    let mut actions = state.action_log().clone();
    actions.extend(winner.outcome.replay(&winner.actions, &initial, settings));
    Some(AStarSearchResult {
        solution: Some(actions),
        cost: winner.outcome.month,
        cutoff_occurred,
        nodes_searched: search.nodes,
        nodes_pruned_by_bound: 0,
    })
}
