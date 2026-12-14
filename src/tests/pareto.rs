//! Exercise the full frontier through the same entry point as the CLI sweep.

use super::support::{single_planet_system, PlanetBuilder};
use crate::constants::ColonyItem;
use crate::solver::pareto::{
    solve_samples, FrontierKind, ParetoPoint, DEFENSE_FLOORS, STABILITY_FLOORS,
};
use crate::solver::{Action, Balance, SolverSettings, State};

// Start the deadline inside a small pool. A concurrent long-running
// hill climb can otherwise occupy every global worker before these
// fixtures get a chance to evaluate even their first seed.
fn search(start: &State, settings: SolverSettings, horizon: i32) -> Vec<ParetoPoint> {
    let state = start.clone();
    rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap()
        .install(move || solve_samples(state.system(), state.balance(), horizon, 60_000, settings))
}

fn check_replay(start: &State, settings: SolverSettings, horizon: i32, point: &ParetoPoint) {
    let mut state = start.clone();
    let mut month = 0;
    for action in &point.actions {
        if let Action::Wait(n) = action {
            assert!(*n > 0);
            month += *n as i32;
        } else {
            assert!(
                state
                    .get_possible_actions(settings.exclude_upgrades())
                    .contains(action),
                "unavailable at month {month}: {action:?}"
            );
            if let Action::AddFacility(hash, _) = action {
                assert!(
                    settings.allow_parallel_builds
                        || state.system().planets()[hash]
                            .facilities()
                            .iter()
                            .all(|f| f.remaining_build_days() <= 0)
                );
            }
        }
        state.apply_action_raw(action, false);
        for colony in state.system().planets().values().filter(|p| p.has_colony()) {
            let cached = colony.economy();
            assert_eq!(cached.stability, colony.stability());
            assert_eq!(cached.ground_defense, colony.ground_defense_strength());
        }
    }
    assert!(month <= horizon);
    assert_eq!(month, point.months);
    assert_eq!(state.system().get_net_income(), point.income);
    assert_eq!(state.system().avg_stability(), point.stability);
    assert_eq!(state.system().avg_ground_defense(), point.defense);
    let achieved = match point.kind {
        FrontierKind::Stability => point.stability,
        FrontierKind::Defense => point.defense,
    };
    assert!(achieved >= point.floor);
}

fn fixtures() -> std::collections::HashMap<String, crate::System> {
    crate::parser::load_game_data(
        "src/tests/fixtures/Planets.csv",
        "src/tests/fixtures/Systems.csv",
        "src/tests/fixtures/Infrastructure.csv",
    )
    .unwrap()
}

#[test]
fn a_full_solve_recovers_the_ranked_peak() {
    // These producers compete for the same markets. The independent
    // schedule search alone can miss the ranker's higher-income plan.
    let systems = fixtures();
    let mut system = crate::System::new("Combined".into());
    for (source, name) in [
        ("Mia Bravos", "Barren 1"),
        ("Epsilon Gamma", "Barren 2"),
        ("Aster Crown", "Garden 1"),
    ] {
        system.add_planet(systems[source].get_planet_by_name(name).unwrap().clone());
    }
    let settings = SolverSettings::default();
    let balance = Balance::new(5_000_000., 5, 1);
    let peak = crate::solver::estimate_rank(system.clone(), &balance, 120, settings).peak_income();
    let start = State::new(balance, system);
    let points = search(&start, settings, 120);
    assert!(peak > 497_000.);
    assert!(points.iter().any(|p| p.income >= peak));
}

#[test]
fn shared_frontier_replays_and_reuses_tighter_floors() {
    let systems = fixtures();
    let mut balance = Balance::new(5_000_000.0, 5, 1);
    for item in [
        ColonyItem::PristineNanoforge,
        ColonyItem::CorruptedNanoforge,
        ColonyItem::DealmakerHolosuite,
        ColonyItem::FullereneSpool,
    ] {
        balance.add_colony_item(item);
    }
    let start = State::new(balance, systems["Mia Bravos"].clone());
    let points = search(&start, SolverSettings::default(), 120);
    assert_eq!(points.len(), STABILITY_FLOORS.len() + DEFENSE_FLOORS.len());
    for point in &points {
        check_replay(&start, SolverSettings::default(), 120, point);
        // Every reported schedule must also compete for every looser
        // target it meets, even across the two axes.
        for other in &points {
            let achieved = match other.kind {
                FrontierKind::Stability => point.stability,
                FrontierKind::Defense => point.defense,
            };
            if achieved >= other.floor {
                assert!(other.income >= point.income);
            }
        }
    }
    let peak = points
        .iter()
        .max_by(|a, b| a.income.total_cmp(&b.income))
        .unwrap();
    assert!(peak.income > 380_000.);
    assert!(peak
        .actions
        .iter()
        .any(|a| matches!(a, Action::InstallItem(..))));
    assert!(peak
        .actions
        .iter()
        .any(|a| matches!(a, Action::AddImprovement(..))));
}

#[test]
fn frontier_respects_short_horizon_and_no_facility_upgrades() {
    let planet = PlanetBuilder::new("Mine")
        .deposit("ores", 3.0)
        .prop("accessibility percent", 90.0)
        .build();
    let start = State::new(Balance::new(600_000., 8, 2), single_planet_system(planet));
    let settings = SolverSettings {
        include_industry_upgrades: false,
        allow_parallel_builds: true,
        ..SolverSettings::default()
    };
    let points = search(&start, settings, 9);
    assert!(points.iter().any(|p| p.income > 0. && p.months > 0));
    for point in &points {
        check_replay(&start, settings, 9, point);
    }
}

#[test]
fn final_colony_can_spend_the_construction_reserve() {
    let mut system = single_planet_system(
        PlanetBuilder::new("Farm")
            .prop("accessibility percent", 45.)
            .prop("habitable", 1.)
            .deposit("farmland", 2.)
            .deposit("organics", 2.)
            .build(),
    );
    system.add_planet(
        PlanetBuilder::new("Mine")
            .hazard(175.)
            .prop("accessibility percent", 85.)
            .prop("no atmosphere", 1.)
            .deposit("ores", 2.)
            .deposit("rare ores", 1.)
            .deposit("volatiles", 1.)
            .build(),
    );
    let start = State::new(Balance::new(320_000., 0, 0), system);
    let settings = SolverSettings::default();
    let points = search(&start, settings, 4);
    let peak = points.iter().find(|p| p.floor == 0.).unwrap();
    check_replay(&start, settings, 4, peak);
    // Exhaustive search with monthly waits: mine first, then use the
    // proceeds to settle the other planet in the final month.
    assert!((peak.income - 29_264.315_974_757_308).abs() < 1e-6);
    assert_eq!(peak.months, 4);

    let ranked_peak =
        crate::solver::estimate_rank(start.system().clone(), start.balance(), 4, settings)
            .peak_income();
    assert!((ranked_peak - peak.income).abs() < 1e-6);
}

#[test]
fn existing_colony_can_fund_builds_from_an_empty_balance() {
    let mut planet = PlanetBuilder::new("Home")
        .deposit("ores", 3.0)
        .prop("accessibility percent", 100.0)
        .build();
    let settings = SolverSettings::default();
    let balance = Balance::new(0., 0, 0);
    let idle = solve_samples(
        &single_planet_system(planet.clone()),
        &balance,
        24,
        5000,
        settings,
    );
    assert_eq!(idle.len(), 1);
    assert_eq!(
        (idle[0].kind, idle[0].floor, idle[0].income),
        (FrontierKind::Defense, 0., 0.)
    );
    assert!(idle[0].actions.is_empty());

    planet.set_has_colony(true);
    planet.add_facility(crate::constants::FacilityType::Mining);
    let start = State::new(balance, single_planet_system(planet));
    let points = search(&start, settings, 24);
    assert!(points
        .iter()
        .flat_map(|p| &p.actions)
        .any(|a| matches!(a, Action::AddFacility(..))));
    for point in &points {
        check_replay(&start, settings, 24, point);
    }
}

#[test]
fn upgraded_port_can_still_receive_the_planned_improvement() {
    use crate::constants::FacilityType::{Megaport, Mining};
    let mut planet = PlanetBuilder::new("Established")
        .deposit("ores", 3.)
        .prop("accessibility percent", 70.)
        .build();
    planet.set_has_colony(true);
    planet.add_facility(Megaport);
    planet.add_facility(Mining);
    planet.wait(30, false);
    let port = Action::AddImprovement(planet.name_hash(), Megaport);
    let start = State::new(Balance::new(0., 14, 0), single_planet_system(planet));
    let settings = SolverSettings::default();
    let points = search(&start, settings, 0);
    assert!(points.iter().any(|p| p.actions.contains(&port)));
    for point in &points {
        check_replay(&start, settings, 0, point);
    }
}

#[test]
#[ignore = "uses process-global cancellation and progress; run alone"]
fn cancelling_projection_preserves_scheduled_seeds() {
    use crate::solver::{cancel, progress, SolverPhase};
    let system = single_planet_system(PlanetBuilder::new("Cutoff").deposit("ores", 1.).build());
    let start = State::new(Balance::new(1_000_000., 0, 0), system);
    progress::set_sink(Box::new(|phase| {
        if phase == SolverPhase::Evolving {
            cancel::request();
        }
    }));
    let points = solve_samples(
        start.system(),
        start.balance(),
        24,
        30_000,
        SolverSettings::default(),
    );
    progress::clear();
    let cancelled = cancel::is_cancelled();
    cancel::clear();
    assert!(cancelled && !points.is_empty());
    for point in &points {
        check_replay(&start, SolverSettings::default(), 24, point);
    }
}
