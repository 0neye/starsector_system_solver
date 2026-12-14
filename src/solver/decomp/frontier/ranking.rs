//! Fast, fixed-work sampling of the same schedules as a full Pareto solve.
//! Projected income chooses which queues to try. It never enters a rank score.

use super::super::{PlanetScoreInputs, SystemScoreInputs, COLONIZE_COST};
use super::*;
use crate::constants::FACILITY_DATA;
use crate::solver::pareto::{assemble_solve, ParetoSolve};
use F::*;

// Settled queues usually fit the long horizon. With less time the cost
// of serial builds matters as much as eventual income.
const SETTLED_HORIZON: i32 = 2 * LONG_HORIZON;

// Slow growth decides when each industry slot opens, so schedules need more
// samples than the settled layouts would suggest.
const TRIALS_PER_SITE: usize = 80;

// Sites are ordered by standalone income. Compare spreading the cheap first
// improvement across sites with investing several upgrades in the same exporter.
fn invest(sites: &[Site], balance: &Balance, settings: SolverSettings, concentrate: bool) -> Plan {
    let mut plan: Plan = sites.iter().map(|s| s.starter).collect();
    let mut stock = balance.colony_items().clone();
    let mut sp = if settings.include_industry_upgrades {
        balance.story_points()
    } else {
        0
    };
    let mut cores = balance.alpha_cores();
    let mut improve = |c: &mut Colony, f| {
        let cost = improvement_story_point_cost(c.improve.count_ones());
        if c.improve & bit(f) == 0 && sp >= cost {
            c.improve |= bit(f);
            sp -= cost;
        }
    };
    let mut install = |c: &mut Colony, mask| {
        if cores > 0
            && c.cores & mask == 0
            && (mask == ADMIN || (settings.include_industry_upgrades && c.targets() & mask != 0))
        {
            c.cores |= mask;
            cores -= 1;
        }
    };
    for (site, c) in sites.iter().zip(&mut plan) {
        let mut occupied = 0;
        for &(item, f) in &site.items {
            let count = stock
                .get_mut(&item)
                .expect("site items come from the balance");
            if *count > 0 && occupied & bit(f) == 0 {
                c.items |= 1 << item as u8;
                *count -= 1;
                occupied |= bit(f);
            }
        }
        if concentrate {
            improve(c, Commerce);
            improve(c, Spaceport);
            for mask in [bit(Commerce), ADMIN, bit(Spaceport)] {
                install(c, mask);
            }
        }
    }
    for f in [Commerce, Spaceport, Waystation, Population, OrbitalStation] {
        for c in &mut plan {
            improve(c, f);
        }
    }
    for mask in [bit(Commerce), ADMIN, bit(Spaceport), bit(Population)]
        .into_iter()
        .chain(
            [
                LightIndustry,
                Refining,
                Mining,
                GroundDefenses,
                HeavyIndustry,
                FuelProduction,
                Farming,
                Aquaculture,
                Waystation,
                OrbitalStation,
                PatrolHQ,
            ]
            .map(bit),
        )
    {
        for c in &mut plan {
            install(c, mask);
        }
    }
    plan
}

#[derive(Clone, Copy, Default)]
struct Offer {
    colony: Colony,
    gain: f64,
    stability: i32,
    defense: f64,
    cost: f64,
}

// Fill up to four industry slots by marginal income. Commerce boosts
// exports, but using its slot for another producer sometimes pays more.
fn industries(
    site: &mut Site,
    base: Colony,
    free_port: bool,
    trade: bool,
    lean: bool,
    price: &impl Fn(&mut Site, Colony) -> Offer,
) -> Vec<Colony> {
    let mut c = Colony { free_port, ..base };
    c.build &= !industry_mask(c);
    if trade {
        c.build |= bit(Commerce);
    } else {
        if c.improve & bit(Commerce) != 0 {
            c.improve ^= bit(Commerce);
            c.improve |= if c.improve & bit(Spaceport) == 0 {
                bit(Spaceport)
            } else {
                bit(Population)
            };
        }
        if c.cores & bit(Commerce) != 0 {
            c.cores ^= bit(Commerce);
            c.cores |= if c.cores & ADMIN == 0 {
                ADMIN
            } else {
                bit(Population)
            };
        }
    }
    let mut best = price(site, c);
    for _ in industry_mask(c).count_ones()..4 {
        for j in 0..site.industries.len() {
            let f = site.industries[j];
            if matches!(f, Commerce | MilitaryBase) || c.has(f) {
                continue;
            }
            let trial = price(
                site,
                Colony {
                    build: c.build | bit(f),
                    ..c
                },
            );
            if trial.gain > best.gain {
                best = trial;
            }
        }
        if best.colony == c {
            break;
        }
        c = best.colony;
    }
    for toggle in [
        |c: &mut Colony| c.build &= !bit(Waystation),
        |c: &mut Colony| c.build &= !bit(Megaport),
        |c: &mut Colony| c.hazard_pay = !c.hazard_pay,
    ] {
        let mut trial = c;
        toggle(&mut trial);
        let trial = price(site, trial);
        if trial.gain > best.gain {
            best = trial;
            c = trial.colony;
        }
    }
    let mut choices = vec![c];
    if base.cores & bit(Commerce) != 0 && base.cores & ADMIN == 0 {
        let alt = if trade {
            c.cores ^ bit(Commerce) ^ ADMIN
        } else {
            c.cores ^ ADMIN ^ bit(Population)
        };
        choices.push(Colony { cores: alt, ..c });
    }
    if c.improve != 0 && c.improve & bit(Population) == 0 {
        let from = [Waystation, Spaceport, Commerce, OrbitalStation]
            .into_iter()
            .map(bit)
            .find(|&mask| c.improve & mask != 0)
            .expect("all improvements originate in invest");
        for j in 0..choices.len() {
            choices.push(Colony {
                improve: c.improve ^ from ^ bit(Population),
                ..choices[j]
            });
        }
    }
    if lean {
        choices.push(Colony {
            build: c.build & !bit(Megaport),
            ..c
        });
        if !trade {
            c.build &= !bit(Waystation);
            if base.cores & bit(Commerce) != 0 {
                c.cores = (c.cores & !ADMIN) | bit(Spaceport);
            }
            let producers = industry_mask(c);
            let mut keep = 0;
            for f in build_order(c).filter(|&f| producers & bit(f) != 0).take(2) {
                keep |= bit(f);
                let build = (c.build & !producers) | keep;
                choices.push(Colony { build, ..c });
                choices.push(Colony {
                    build: build & !bit(Megaport),
                    ..c
                });
            }
        }
    }
    choices
}

// A producer that was excellent on its own can be unprofitable once other
// colonies also export the same goods. Price it against the remaining supply.
fn menu(site: &mut Site, rest: SystemScoreInputs, base: Colony, lean: bool) -> Vec<Offer> {
    let mut out = Vec::new();
    if !site.mandatory {
        out.push(Offer::default());
    }
    let baseline = rest.net_income();
    let price = |site: &mut Site, colony| {
        let mut total = rest;
        let p = site.project(colony);
        total.add(p);
        Offer {
            colony,
            gain: total.net_income() - baseline,
            stability: p.stability,
            defense: p.ground_defense,
            cost: 0.,
        }
    };
    for free_port in [true, false] {
        if lean {
            let mut c = Colony {
                active: true,
                free_port,
                ..Colony::default()
            };
            if base.improve != 0 {
                c.improve = bit(Population);
            }
            if base.cores != 0 {
                c.cores = ADMIN;
            }
            out.push(price(site, c));
            for f in [OrbitalStation, GroundDefenses, PatrolHQ, BattleStation] {
                c.build |= bit(f);
                out.push(price(site, c));
            }
        }
        for trade in [true, false] {
            let choices = industries(site, base, free_port, trade, lean, &price);
            // Economical support tiers and stronger defenses. The station,
            // patrols and ground defenses can compensate for a free port.
            for mut option in choices {
                for (station, ground, patrol) in [
                    (0, 0, false),
                    (1, 0, false),
                    (1, 1, false),
                    (1, 1, true),
                    (2, 1, true),
                    (3, 1, true),
                    (1, 2, true),
                    (2, 2, true),
                    (3, 2, true),
                    (1, 2, false),
                    (2, 2, false),
                    (3, 2, false),
                ] {
                    option.set_tier(&STATIONS, station);
                    option.set_tier(&GROUND, ground);
                    option.build &= !bit(PatrolHQ);
                    if patrol {
                        option.build |= bit(PatrolHQ);
                    }
                    out.push(price(site, option));
                }
            }
        }
    }
    out
}

// Only the safety metric changes between the axes. Once a layout pays
// less than a safer layout on the *same* planet it cannot help any floor
// on this axis. Keep the option of not settling separate from that test.
fn combinations(menus: &[Vec<Offer>], mut consider: impl FnMut(Plan)) {
    for floors in [0..UNCONSTRAINED, UNCONSTRAINED..N] {
        let (axis, _) = floor(floors.start);
        let step = if axis == FrontierKind::Stability {
            1.
        } else {
            5.
        };
        let short: Vec<Vec<_>> = menus
            .iter()
            .map(|menu| {
                let mut options: Vec<_> = menu
                    .iter()
                    .filter(|o| o.colony.active)
                    .map(|o| {
                        let safety = match axis {
                            FrontierKind::Stability => o.stability,
                            FrontierKind::Defense => (o.defense / step).floor() as i32,
                        };
                        (safety, o)
                    })
                    .collect();
                options.sort_unstable_by(|a, b| {
                    b.0.cmp(&a.0).then_with(|| b.1.gain.total_cmp(&a.1.gain))
                });
                let mut high = f64::NEG_INFINITY;
                options.retain(|(_, o)| {
                    if o.gain > high {
                        high = o.gain;
                        true
                    } else {
                        false
                    }
                });
                if let Some(skip) = menu.first().filter(|o| !o.colony.active) {
                    options.push((0, skip));
                }
                options
            })
            .collect();
        for i in floors {
            if crate::solver::cancel::is_cancelled() {
                return;
            }
            if let Some(p) = combine(&short, (floor(i).1 / step) as i32) {
                consider(p);
            }
        }
    }
}

// Choose one layout per planet. For each surplus above the required average,
// keep the most profitable partial system. Surplus beyond what all remaining
// colonies could consume is equivalent. Simulation checks exact defenses.
fn combine(menus: &[Vec<(i32, &Offer)>], need: i32) -> Option<Plan> {
    let mut states = vec![(0, 0., 0usize)];
    let mut trace = Vec::new();
    for (k, options) in menus.iter().enumerate() {
        let cap = (menus.len() - k - 1) as i32 * need;
        let surplus = |&(s, o): &(i32, &Offer)| if o.colony.active { s - need } else { 0 };
        let hi = cap.min(states.first()?.0 + options.iter().map(surplus).max()?);
        let lo = hi.min(states.last()?.0 + options.iter().map(surplus).min()?);
        let mut next = vec![(f64::NEG_INFINITY, 0, Colony::default()); (hi - lo + 1) as usize];
        for (slack, gain, parent) in states.drain(..) {
            for option @ (_, opt) in options {
                let s = (slack + surplus(option)).min(cap);
                let record = &mut next[(s - lo) as usize];
                if gain + opt.gain > record.0 {
                    *record = (gain + opt.gain, parent, opt.colony);
                }
            }
        }
        let mut high = f64::NEG_INFINITY;
        for (j, (gain, parent, c)) in next.into_iter().enumerate().rev() {
            if gain > high {
                states.push((j as i32 + lo, gain, trace.len()));
                trace.push((parent, c));
                high = gain;
            }
        }
    }
    let mut idx = states.iter().rev().find(|(s, _, _)| *s >= 0)?.2;
    let mut plan = vec![Colony::default(); menus.len()];
    for c in plan.iter_mut().rev() {
        (idx, *c) = trace[idx];
    }
    Some(plan)
}

// Share changes across targets, but avoid visiting an identical winner
// repeatedly. Each site starts with all gains found at earlier sites.
fn visit_leaders(
    pool: &mut Archive,
    clock: &Scheduler,
    mut visit: impl FnMut(&mut Archive, Plan, usize),
) {
    let mut seen = FxHashSet::default();
    for i in std::iter::once(UNCONSTRAINED).chain((0..N).rev()) {
        let Some(winner) = pool.elites[i].first() else {
            continue;
        };
        if !seen.insert(winner.plan.clone()) {
            continue;
        }
        for k in 0..clock.hashes.len() {
            if clock.stopped() {
                return;
            }
            visit(pool, pool.elites[i][0].plan.clone(), k);
        }
    }
}

// Check industry substitutions and transfers against pooled export income.
fn exchange(pool: &mut Archive, sites: &mut [Site], clock: &Scheduler) {
    visit_leaders(pool, clock, |pool, mut p, a| {
        let old = p[a];
        if !old.active {
            return;
        }
        for b in a + 1..p.len() {
            let other = p[b];
            if !other.active {
                continue;
            }
            if old.improve != other.improve {
                p[a].improve = other.improve;
                p[b].improve = old.improve;
                pool.screen(sites, &p);
            }
            if old.cores != other.cores {
                p[a].cores = other.cores;
                p[b].cores = old.cores;
                pool.screen(sites, &p);
                if old.improve != other.improve {
                    p[a].improve = old.improve;
                    p[b].improve = other.improve;
                    pool.screen(sites, &p);
                }
            }
            p[a] = old;
            p[b] = other;
        }
        let producers = industry_mask(old) & !bit(Commerce);
        let room = industry_mask(old).count_ones() < 4;
        let choices = sites[a]
            .industries
            .iter()
            .filter(|&&f| !matches!(f, Commerce | MilitaryBase) && !old.has(f))
            .fold(0, |m, &f| m | bit(f));
        for add in flags(choices).chain([0]) {
            for drop in flags(producers).chain([0]) {
                let build = (old.build & !drop) | add;
                if build != old.build && (drop != 0 || room) {
                    p[a].build = build;
                    pool.screen(sites, &p);
                }
            }
        }
    });
}

fn flags(mut mask: u32) -> impl Iterator<Item = u32> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let flag = mask & mask.wrapping_neg();
        mask ^= flag;
        Some(flag)
    })
}

// Try each compatible destination for scarce items, and redirect an
// improvement or core without changing that colony's allocation.
fn relocate(pool: &mut Archive, sites: &mut [Site], clock: &Scheduler) {
    visit_leaders(pool, clock, |pool, mut p, k| {
        let old = p[k];
        if !old.active {
            return;
        }
        let targets = old.targets();
        for j in 0..sites[k].items.len() {
            let (item, f) = sites[k].items[j];
            let mask = 1 << item as u8;
            if old.items & mask != 0 || targets & bit(f) == 0 {
                continue;
            }
            let donor = p.iter().position(|c| c.items & mask != 0);
            if let Some(d) = donor {
                p[d].items &= !mask;
            }
            // A nanoforge and its alternative compete for a single slot.
            for &(other, target) in &sites[k].items {
                if target == f {
                    p[k].items &= !(1 << other as u8);
                }
            }
            p[k].items |= mask;
            pool.screen(sites, &p);
            p[k] = old;
            if let Some(d) = donor {
                p[d].items |= mask;
            }
        }
        if !clock.settings.include_industry_upgrades {
            return;
        }
        let options = targets
            & (bit(Commerce)
                | bit(Spaceport)
                | bit(Waystation)
                | bit(Population)
                | bit(LightIndustry)
                | bit(GroundDefenses));
        for from in flags(old.cores) {
            for to in flags((options | ADMIN) & !old.cores) {
                p[k].cores = old.cores ^ from ^ to;
                pool.screen(sites, &p);
            }
        }
        p[k] = old;
        for from in flags(old.improve) {
            for to in flags(options & !old.improve) {
                p[k].improve = old.improve ^ from ^ to;
                pool.screen(sites, &p);
            }
        }
    });
}

// Re-price saved choices against the current leaders. Only consider
// affordable replacements and recheck the exact pooled income afterwards.
fn polish(pool: &mut Archive, sites: &mut [Site], clock: &Scheduler) {
    for i in 0..N {
        let Some(winner) = pool.elites[i].first() else {
            continue;
        };
        let mut plan = winner.plan.clone();
        let (axis, target) = floor(i);
        let mut best = winner.eval.best[i].unwrap().income;
        let (mut total, held) = projection::portfolio(sites, &plan);
        for ((c, site), score) in plan.iter_mut().zip(sites.iter()).zip(&held) {
            if clock.stopped() {
                return;
            }
            let before = *c;
            let mut rest = total;
            rest.sub(score);
            let mut try_site = |alt: &Colony, v: &PlanetScoreInputs| {
                if alt.improve.count_ones() > before.improve.count_ones()
                    || alt.cores.count_ones() > before.cores.count_ones()
                    || alt.items & !before.items != 0
                {
                    return;
                }
                let mut t = rest;
                t.add(v);
                if match axis {
                    FrontierKind::Stability => t.avg_stability(),
                    FrontierKind::Defense => t.avg_ground_defense(),
                } < target
                {
                    return;
                }
                let value = t.net_income();
                if value > best + 1e-6 {
                    best = value;
                    *c = *alt;
                    total = t;
                }
            };
            if !site.mandatory {
                try_site(&Colony::default(), &PlanetScoreInputs::default());
            }
            for (alt, v) in &site.memo {
                try_site(alt, v);
            }
        }
        pool.screen(sites, &plan);
    }
}

fn remember(sites: &mut [Site], p: &[Colony]) {
    for (site, &c) in sites.iter_mut().zip(p) {
        if c.active && !site.menu.contains(&c) {
            site.menu.push(c);
        }
    }
}

// Price sites in income order so later sites see earlier producers.
// With several upgrades, compare spreading and concentrating them.
fn portfolios(
    sites: &mut [Site],
    balance: &Balance,
    clock: &Scheduler,
    rng: &mut Rng,
) -> (Archive, Vec<Vec<Offer>>) {
    let mut total = SystemScoreInputs::default();
    let mut held = vec![PlanetScoreInputs::default(); sites.len()];
    let mut pool = Archive::default();
    let mut offers = Vec::new();
    let can_stack = clock.settings.include_industry_upgrades
        && (balance.story_points()
            >= improvement_story_point_cost(0) + improvement_story_point_cost(1)
            || balance.alpha_cores() > 1);
    let passes = if sites.len() == 1 { 1 } else { 2 };
    let mut plan = invest(sites, balance, clock.settings, false);
    for round in 0..passes + usize::from(can_stack) {
        if round == passes {
            plan = invest(sites, balance, clock.settings, true);
        }
        let lean =
            round == 0 && (clock.horizon < SETTLED_HORIZON || balance.credits() < 2_000_000.);
        let mut menus = Vec::with_capacity(sites.len());
        for ((site, &c), score) in sites.iter_mut().zip(&plan).zip(&mut held) {
            if clock.stopped() {
                return (pool, offers);
            }
            total.sub(score);
            let options = menu(site, total, c, lean);
            let best = options
                .iter()
                .max_by(|a, b| a.gain.total_cmp(&b.gain))
                .unwrap()
                .colony;
            *score = if best.active {
                *site.project(best)
            } else {
                PlanetScoreInputs::default()
            };
            total.add(score);
            menus.push(options);
        }
        combinations(&menus, |p| {
            remember(sites, &p);
            pool.screen(sites, &p);
        });
        if round == 0 {
            offers = menus;
        }
    }
    exchange(&mut pool, sites, clock);
    let mut child = Vec::new();
    // A small, seeded search can move upgrades and industries together.
    let trials = if can_stack || !balance.colony_items().is_empty() {
        320
    } else {
        96
    };
    for _ in 0..trials * sites.len() {
        if clock.stopped() || pool.elites[UNCONSTRAINED].is_empty() {
            break;
        }
        offspring::<false>(
            &pool,
            rng.below(N),
            sites,
            balance,
            clock.settings,
            rng,
            &mut child,
        );
        pool.screen(sites, &child);
    }
    relocate(&mut pool, sites, clock);
    polish(&mut pool, sites, clock);
    (pool, offers)
}

fn cheaper_plans(offers: &mut [Vec<Offer>], clock: &Scheduler, mut test: impl FnMut(Plan)) {
    for menu in offers.iter_mut() {
        menu.retain_mut(|o| {
            if !o.colony.active {
                return true;
            }
            o.cost = COLONIZE_COST;
            let mut months = 0;
            for f in build_order(o.colony) {
                let data = &FACILITY_DATA[&f];
                months += data.build_time.div_ceil(30) as i32;
                o.cost += data.build_cost as f64;
            }
            clock.settings.allow_parallel_builds || months <= clock.horizon
        });
    }
    // Successive penalties ask for faster payback. The simulator handles
    // the actual costs, including anything the colony already owns.
    for penalty in [0., 0.018, 0.022] {
        for o in offers.iter_mut().flatten() {
            o.gain -= penalty * o.cost;
        }
        combinations(offers, &mut test);
    }
}

// At short horizons spend the initial cash on a few productive sites,
// before multipliers or infrastructure can consume the entire budget.
fn openings(sites: &[Site], mut test: impl FnMut(Plan)) {
    let producers = bit(Mining) | bit(Farming) | bit(Aquaculture) | bit(Refining);
    for free_port in [true, false] {
        let mut p = vec![Colony::default(); sites.len()];
        for (k, site) in sites.iter().enumerate() {
            p[k] = Colony {
                active: true,
                free_port,
                hazard_pay: site.starter.hazard_pay,
                rush: true,
                build: site.starter.build
                    & (producers | bit(Megaport) | bit(OrbitalStation) | bit(LightIndustry)),
                improve: bit(Spaceport),
                cores: bit(Spaceport),
                items: site.item_mask(),
                ..Colony::default()
            };
            test(p.clone());
            let mut q = p.clone();
            for c in &mut q[..=k] {
                c.build &= producers;
            }
            test(q.clone());
            for c in &mut q[..=k] {
                c.build |= bit(GroundDefenses) | bit(OrbitalStation);
            }
            test(q.clone());
            for c in &mut q[..=k] {
                c.defend = true;
                c.improve = bit(Population);
                c.cores = ADMIN;
            }
            test(q);
        }
    }
}

pub(super) fn schedule(mut sites: Vec<Site>, initial: &State, clock: &Scheduler) -> Archive {
    let sites = sites.as_mut_slice();
    let rng = &mut Rng::new(0x5EED_C0DE_1234_9ABC);
    let balance = initial.balance();
    let (mut estimates, mut offers) = portfolios(sites, balance, clock, rng);
    let mut bank = Archive::default();
    let mut seen = FxHashSet::default();
    let mut test = |bank: &mut Archive, p: Plan| {
        if !clock.stopped() && seen.insert(p.clone()) {
            let eval = clock.evaluate_plan(initial.clone(), &p);
            bank.insert(p, eval);
        }
    };
    for e in estimates.winners() {
        test(&mut bank, e.plan.clone());
    }
    if clock.stopped() || bank.matches_projection(&estimates) {
        return bank;
    }

    // The settled layouts could not finish. Keep low-cost colonies available
    // as parents, even when their only job is to fund the next settlement.
    for site in sites.iter_mut() {
        site.menu.push(Colony {
            active: true,
            ..Colony::default()
        });
    }
    for e in estimates.winners() {
        remember(sites, &e.plan);
    }
    cheaper_plans(&mut offers, clock, |p| test(&mut bank, p));
    if clock.stopped() || bank.matches_projection(&estimates) {
        return bank;
    }

    if clock.horizon < LONG_HORIZON {
        for p in clock.seeds(sites, balance, &mut estimates, rng) {
            test(&mut bank, p);
        }
        openings(sites, |p| test(&mut bank, p));
    }
    // Let one exporter go first and try the core in each high-impact role.
    for e in estimates.winners() {
        for (k, site) in sites.iter().take(2).enumerate() {
            for core in [bit(Spaceport), ADMIN, bit(Commerce)] {
                let mut p = e.plan.clone();
                let c = &mut p[k];
                if !c.active {
                    *c = site.starter;
                }
                c.free_port = true;
                c.rush = true;
                c.first = [Some(Farming), Some(Mining), Some(Refining)];
                c.improve |= bit(Spaceport);
                c.cores = core;
                if core == bit(Commerce) {
                    c.build |= bit(Waystation);
                    c.promote(Waystation);
                    c.improve |= bit(Waystation);
                }
                c.items = site.item_mask();
                test(&mut bank, p);
            }
        }
    }

    for i in 0..TRIALS_PER_SITE * (sites.len() + 2) {
        if clock.stopped() || bank.elites[UNCONSTRAINED].is_empty() {
            return bank;
        }
        let mut trial = Vec::new();
        offspring::<true>(
            &bank,
            i % N,
            sites,
            balance,
            clock.settings,
            rng,
            &mut trial,
        );
        test(&mut bank, trial);
    }
    visit_leaders(&mut bank, clock, |bank, mut p, k| {
        let c = p[k];
        let mut change = |v| {
            p[k] = v;
            test(bank, p.clone());
        };
        if !sites[k].mandatory {
            change(Colony::default());
        }
        change(Colony {
            active: true,
            ..Colony::default()
        });
        if !c.active {
            change(sites[k].starter);
            return;
        }
        change(Colony {
            free_port: !c.free_port,
            ..c
        });
        change(Colony {
            hazard_pay: !c.hazard_pay,
            ..c
        });
        change(Colony { rush: !c.rush, ..c });
        change(Colony {
            defend: !c.defend,
            ..c
        });
        // With only a few builds per site, spend part of the search on
        // direct substitutions for early income, growth and safety.
        if clock.horizon < LONG_HORIZON {
            for f in [
                OrbitalStation,
                Mining,
                Megaport,
                GroundDefenses,
                PatrolHQ,
                Refining,
            ] {
                change(Colony {
                    build: c.build ^ bit(f),
                    ..c
                });
            }
            if balance.alpha_cores() > 0 {
                change(Colony { cores: ADMIN, ..c });
                if clock.settings.include_industry_upgrades {
                    change(Colony {
                        cores: bit(Spaceport),
                        ..c
                    });
                }
            }
            if clock.settings.include_industry_upgrades
                && balance.story_points() >= improvement_story_point_cost(0)
            {
                for f in [Population, Spaceport, OrbitalStation] {
                    change(Colony {
                        improve: bit(f),
                        ..c
                    });
                }
            }
        }
    });
    bank
}

/// Estimate both frontiers with a fixed proposal stream. Keep action replay
/// available for validation.
pub(crate) fn estimate(
    system: System,
    balance: &Balance,
    horizon: i32,
    settings: SolverSettings,
) -> ParetoSolve {
    if horizon < 0
        || system.planets().is_empty()
        || (balance.credits() < COLONIZE_COST && !system.planets().values().any(Planet::has_colony))
    {
        return ParetoSolve::default();
    }
    let start = Instant::now();
    let deadline = Duration::MAX;
    let sites = ordered_sites(&system, balance, horizon, start, deadline);
    if sites.is_empty() {
        return ParetoSolve::default();
    }
    let initial = initial_state(system, balance);
    let hashes: Vec<_> = sites.iter().map(|s| s.hash).collect();
    let clock = Scheduler {
        hashes: &hashes,
        reserve_funds: false,
        horizon,
        settings,
        start,
        deadline,
    };
    let winners = schedule(sites, &initial, &clock);
    if clock.stopped() {
        return ParetoSolve::default();
    }
    let trace = std::env::var_os("SYSTEM_SOLVER_RANK_POINTS").is_some();
    let points = if trace || cfg!(any(test, debug_assertions)) {
        winners.points(&initial, settings)
    } else {
        winners.samples(|_, _| Vec::new())
    };
    if trace {
        for p in &points {
            eprintln!(
                "{} {:?} floor={} income={:.0} months={}",
                initial.system().name(),
                p.kind,
                p.floor,
                p.income,
                p.months
            );
        }
    }
    assemble_solve(points)
}
