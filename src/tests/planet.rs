//! Planet-level behavior: which facilities a colony can build, and how mining
//! production responds to the presence/richness of resource deposits.

use crate::constants::{AdminType, ColonyItem, FacilityType, Resource, FACILITY_DATA};
use crate::planet::Planet;
use crate::solver::state::{Action, State};
use crate::system::System;
use crate::tests::support::{colonized_state, rich_balance, PlanetBuilder};

/// A finished colony with no other growth than the basics.
fn settled(builder: PlanetBuilder) -> Planet {
    let mut planet = builder.build();
    planet.set_has_colony(true);
    planet.wait(2, false); // finish the spaceport
    planet
}

fn grow_to(planet: &mut Planet, size: u32) {
    while planet.size() < size {
        planet.wait(1, false);
    }
}

#[test]
fn growth_follows_accessibility_and_the_maturing_port() {
    let mut planet = settled(PlanetBuilder::new("Port").prop("accessibility percent", 10.));
    // 60% accessibility and the spaceport itself. Stability 5 adds nothing.
    assert_eq!(planet.calculate_growth_points(0), 6. + 2.);
    planet.set_base_stability(8);
    assert_eq!(planet.calculate_growth_points(0), 8.);
    planet.set_base_stability(2);
    assert_eq!(planet.calculate_growth_points(0), 5.);
    planet.set_base_stability(5);

    // Below stability 5 the free port's penalty counts. Its own bonus
    // rises from 3 to 10 points over the first year.
    planet.set_free_port(true);
    planet.wait(1, false);
    assert_eq!(planet.calculate_growth_points(0), 6. + 2. - 1. + 4.);
    planet.wait(12, false);
    assert_eq!(planet.calculate_growth_points(0), 8. + 2. - 3. + 10.);
    planet.mature_free_port();
    assert_eq!(planet.calculate_growth_points(0), 17.);

    // A larger neighbor's bonus must leave the local rate unchanged.
    assert_eq!(planet.calculate_growth_points(6), 17. + 6.);
    assert_eq!(planet.calculate_growth_points(3), 17.);
    assert_eq!(planet.calculate_growth_points(0), 17.);
}

#[test]
fn each_size_takes_twice_the_growth_of_the_last() {
    // 100% accessibility: 10 points, 2 from the port and size - 1 from the
    // habitable condition. Without any industry sizes 4 and 5 would lose 6
    // and 12 points, so build one first.
    let mut planet = settled(
        PlanetBuilder::new("Garden")
            .prop("habitable", 1.)
            .prop("accessibility percent", 50.)
            .deposit("ores", 0.),
    );
    planet.add_facility(FacilityType::Mining);
    // The spaceport started working after the first month.
    let mut gained = planet.growth_progress();
    assert_eq!(gained, 7. + 14.);
    for (size, needed, rate) in [(3, 300., 14.), (4, 600., 15.), (5, 1200., 17.)] {
        assert_eq!(planet.size(), size);
        assert_eq!(planet.calculate_growth_points(0), rate);
        let months = ((needed - gained) / rate as f64).ceil();
        assert_eq!(planet.months_till_next_size(0), Some(months as u32));
        planet.wait(months as u32 - 1, false);
        assert_eq!(planet.size(), size);
        planet.wait(1, false);
        gained += months * rate - needed;
        assert_eq!(planet.size(), size + 1);
    }
    assert_eq!(planet.months_till_next_size(0), None);
    planet.wait(500, false);
    assert_eq!(planet.size(), 6);
}

#[test]
fn ports_and_industries_count_towards_growth() {
    let mut planet = settled(PlanetBuilder::new("Hub"));
    assert_eq!(planet.calculate_growth_points(0), 5. + 2.);
    // The spaceport keeps working until the megaport opens, with 80%
    // accessibility and a point per size.
    planet.add_facility(FacilityType::Megaport);
    assert_eq!(planet.calculate_growth_points(0), 5. + 2.);
    planet.wait(12, false);
    assert_eq!(planet.size(), 3);
    assert_eq!(planet.calculate_growth_points(0), 8. + 3.);

    // Sizes 4 and 5 stagnate without industry, and a site is enough.
    for (size, penalty) in [(4, 6.), (5, 12.)] {
        while planet.size() < size {
            planet.set_hazard_pay(true);
            planet.wait(1, false);
        }
        planet.set_hazard_pay(false);
        let idle = planet.calculate_growth_points(0);
        let mut busy = planet.clone();
        busy.add_facility(FacilityType::Commerce);
        assert_eq!(busy.calculate_growth_points(0), idle + penalty);
    }
}

#[test]
fn only_habitable_planets_get_the_habitable_bonus() {
    // Loaders store the flag on every planet, as 1 or 0.
    for (flag, bonus) in [(0., 0.), (1., 2.)] {
        let planet = settled(PlanetBuilder::new("World").prop("habitable", flag));
        assert_eq!(planet.calculate_growth_points(0), 5. + 2. + bonus);
    }
}

#[test]
fn a_drone_replicator_suppresses_the_decivilized_population() {
    use FacilityType::{GroundDefenses, HeavyBatteries};
    let colony = |decivilized| {
        settled(
            PlanetBuilder::new("Ruins")
                .hazard(150.)
                .prop("decivilized", decivilized),
        )
    };
    let (peaceful, mut planet) = (colony(0.), colony(1.));
    assert_eq!(planet.stability(), peaceful.stability() - 2);
    // A point per size, less 2 for stability 3.
    assert_eq!(
        planet.calculate_growth_points(0),
        peaceful.calculate_growth_points(0) + 3. - 2.
    );
    assert_eq!(planet.total_upkeep(), peaceful.total_upkeep());

    planet.add_facility(GroundDefenses);
    planet
        .get_facility_mut(GroundDefenses)
        .unwrap()
        .add_colony_item_raw(ColonyItem::DroneReplicator);
    assert_eq!(planet.stability(), peaceful.stability() - 2);
    let building = planet.total_upkeep();
    planet.wait(4, false);
    let check = |planet: &Planet| {
        // The defenses themselves add a point.
        assert_eq!(planet.stability(), peaceful.stability() + 1);
        // The hazard rating drops to 125%, so 5 of 10 points come back.
        assert_eq!(
            planet.calculate_growth_points(0),
            peaceful.calculate_growth_points(0) + 5.
        );
        assert!((planet.total_upkeep() - building * 125. / 150.).abs() < 1e-9);
    };
    check(&planet);
    planet.add_facility(HeavyBatteries);
    check(&planet);
}

#[test]
fn population_income_does_not_need_accessibility() {
    for base in [-51., -50., -49.] {
        let planet = settled(PlanetBuilder::new("Remote").prop("accessibility percent", base));
        assert_eq!(planet.calculate_accessibility(), base + 50.);
        assert_eq!(planet.get_gross_income(), 10_000.);
    }
}

#[test]
fn hazard_stalls_growth_without_shrinking_the_colony() {
    let mut planet = settled(
        PlanetBuilder::new("Furnace")
            .hazard(200.)
            .deposit("ores", 0.),
    );
    planet.add_facility(FacilityType::Mining);
    // 50% accessibility and the port against one point per 5% hazard.
    assert_eq!(planet.calculate_growth_points(0), 7. - 20.);
    planet.wait(24, false);
    assert_eq!((planet.size(), planet.growth_progress()), (3, 0.));
    // The penalty itself cancels out, whatever the size.
    planet.set_hazard_pay(true);
    assert_eq!(planet.calculate_growth_points(0), 12.);
    grow_to(&mut planet, 4);
    planet.set_hazard_pay(false);
    assert_eq!(planet.calculate_growth_points(0), 7. - 30.);
    planet.wait(24, false);
    assert_eq!((planet.size(), planet.growth_progress()), (4, 0.));
}

/// Monthly costs read from colonies in real saves (0.98a and 0.98.5a).
#[test]
fn hazard_pay_costs_match_saved_colonies() {
    for (hazard, size, cost) in [
        (100., 3, 5_000.),
        (100., 4, 5_000.),
        (100., 5, 5_000.),
        (200., 4, 35_000.),
        (200., 5, 45_000.),
    ] {
        let mut planet = settled(
            PlanetBuilder::new("Hive 2")
                .hazard(hazard)
                .deposit("ores", 0.),
        );
        planet.add_facility(FacilityType::Mining);
        planet.set_hazard_pay(true);
        grow_to(&mut planet, size);
        let paid = planet.total_upkeep();
        planet.set_hazard_pay(false);
        assert!(
            (paid - planet.total_upkeep() - cost).abs() < 1e-6,
            "hazard {hazard}, size {size}"
        );
    }

    // At the maximum size the game switches it off.
    let mut planet = settled(PlanetBuilder::new("Grown").deposit("ores", 0.));
    planet.add_facility(FacilityType::Mining);
    planet.set_hazard_pay(true);
    grow_to(&mut planet, 6);
    let upkeep = planet.total_upkeep();
    planet.set_hazard_pay(false);
    assert_eq!(upkeep, planet.total_upkeep());
    let actions = planet.get_possible_actions(&rich_balance(), false, 0);
    assert!(!actions
        .iter()
        .any(|a| matches!(a, Action::SetHazardPay(..))));
}

/// Total multipliers stored on markets in real saves.
#[test]
fn ground_defense_multipliers_match_saved_markets() {
    use FacilityType::*;
    let defended = |facilities: &[FacilityType], core: bool| {
        let mut planet = settled(PlanetBuilder::new("Fort"));
        for &f in facilities {
            planet.add_facility(f);
            planet.wait(12, false);
        }
        if core {
            planet
                .get_facility_mut(HeavyBatteries)
                .unwrap()
                .add_alpha_core();
        }
        planet
    };
    let factor = |planet: &Planet| {
        let base = if planet.size() == 3 {
            50.
        } else {
            100. * (planet.size() - 3) as f64
        };
        planet.ground_defense_strength() / (base * (0.25 + 0.075 * planet.stability() as f64))
    };
    let batteries = [
        GroundDefenses,
        HeavyBatteries,
        OrbitalStation,
        BattleStation,
    ];
    let mut fortress = batteries.to_vec();
    fortress.extend([StarFortress, PatrolHQ, MilitaryBase]);
    let base = defended(&fortress, false);
    assert!((factor(&base) - 10.8).abs() < 1e-9);
    let outpost = [
        GroundDefenses,
        OrbitalStation,
        BattleStation,
        PatrolHQ,
        MilitaryBase,
    ];
    assert!((factor(&defended(&outpost, false)) - 4.8).abs() < 1e-9);
    fortress.push(HighCommand);
    let mut command = defended(&fortress, true);
    assert!((factor(&command) - 17.55).abs() < 1e-9);

    // The administrator is one more factor.
    command.set_admin(AdminType::AlphaCore);
    assert!((factor(&command) - 17.55 * 1.5).abs() < 1e-9);
}

#[test]
fn an_upgrade_keeps_the_old_tier_working_until_it_is_done() {
    use FacilityType::*;
    for (from, to) in [
        (Spaceport, Megaport),
        (GroundDefenses, HeavyBatteries),
        (OrbitalStation, BattleStation),
        (PatrolHQ, MilitaryBase),
    ] {
        let mut planet = settled(PlanetBuilder::new("Site").hazard(150.));
        if from != Spaceport {
            planet.add_facility(from);
            planet.wait(4, false);
        }
        planet.get_facility_mut(from).unwrap().add_alpha_core();
        let effects = |p: &Planet| {
            (
                p.calculate_accessibility(),
                p.stability(),
                p.ground_defense_strength(),
                p.total_upkeep(),
                p.get_net_income(),
            )
        };
        let before = effects(&planet);
        planet.add_facility(to);
        let months = (FACILITY_DATA[&to].build_time as u32).div_ceil(30);
        assert!(months > 1);
        assert_eq!(effects(&planet), before, "{to:?} at the start");
        // Recompute what the upgrade left cached.
        planet.set_hazard_pay(false);
        assert_eq!(effects(&planet), before, "{to:?} from scratch");
        planet.wait(months - 1, false);
        assert_eq!(effects(&planet), before, "{to:?} a month early");
        planet.wait(1, false);
        assert_ne!(effects(&planet), before, "{to:?} finished");
    }
}

#[test]
fn undoing_upgrades_restores_every_tier() {
    use FacilityType::*;
    let (mut state, hash) = colonized_state(PlanetBuilder::new("Fort").build());
    let mut before = Vec::new();
    for action in [
        Action::AddFacility(hash, PatrolHQ),
        Action::Wait(4),
        Action::AddFacility(hash, MilitaryBase),
        Action::AddAlphaCore(hash, MilitaryBase),
        Action::Wait(1), // the patrols still work here
        Action::Wait(7),
        Action::AddFacility(hash, HighCommand),
        Action::Wait(2),
        Action::Wait(12),
    ] {
        before.push(state.clone());
        state.apply_action_raw(&action, false);
    }
    while let Some(old) = before.pop() {
        state.undo_last_action(false);
        let (now, then) = (
            &state.system().planets()[&hash],
            &old.system().planets()[&hash],
        );
        assert_eq!(now, then);
        assert_eq!(
            now.ground_defense_strength(),
            then.ground_defense_strength()
        );
        assert_eq!(now.total_upkeep(), then.total_upkeep());
        assert_eq!(state.get_deep_hash(), old.get_deep_hash());
    }
}

#[test]
fn smaller_colonies_draw_growth_from_the_largest() {
    let mut home = settled(
        PlanetBuilder::new("Home")
            .prop("accessibility percent", 100.)
            .deposit("ores", 0.),
    );
    home.add_facility(FacilityType::Mining);
    grow_to(&mut home, 5);
    let outpost = settled(PlanetBuilder::new("Outpost"));
    let (home_hash, hash) = (home.name_hash(), outpost.name_hash());
    let mut system = System::new("Pair".into());
    system.add_planet(home);
    system.add_planet(outpost);
    assert_eq!(system.largest_colony(), 5);
    let mut state = State::new(rich_balance(), system);
    let (big, small) = (
        state.system().planets()[&home_hash].growth_progress(),
        state.system().planets()[&hash].growth_progress(),
    );
    state.apply_action_raw(&Action::Wait(1), false);
    let planets = state.system().planets();
    // Two sizes apart. No comm relay costs a point of stability.
    let gain = planets[&hash].growth_progress() - small;
    assert_eq!(gain, 5. + 2. - 1. + 4.);
    let home = &planets[&home_hash];
    assert_eq!(
        home.growth_progress() - big,
        home.calculate_growth_points(0)
    );
}

#[test]
fn facility_data_matches_the_game() {
    for (kind, cost, days) in [
        (FacilityType::OrbitalStation, 250_000, 90),
        (FacilityType::LightIndustry, 225_000, 90),
    ] {
        let data = &FACILITY_DATA[&kind];
        assert_eq!((data.build_cost, data.build_time), (cost, days), "{kind:?}");
    }
}

/// Mining is buildable when *any* mineable deposit is present, and unavailable
/// when the planet has none. (Regression: audit #3 — was requiring *all*.)
#[test]
fn mining_requires_any_deposit_not_all() {
    let (state, hash) = colonized_state(
        PlanetBuilder::new("Test 1")
            .deposit("organics", 2.0)
            .build(),
    );
    let planet = state.system().get_planet_by_hash(hash).unwrap();
    let actions = planet.get_possible_actions(state.balance(), false, 0);
    assert!(
        actions.contains(&Action::AddFacility(hash, FacilityType::Mining)),
        "mining should be buildable with only one deposit (organics) present"
    );

    let (state2, hash2) = colonized_state(PlanetBuilder::new("Test 2").build());
    let planet2 = state2.system().get_planet_by_hash(hash2).unwrap();
    let actions2 = planet2.get_possible_actions(state2.balance(), false, 0);
    assert!(
        !actions2.contains(&Action::AddFacility(hash2, FacilityType::Mining)),
        "mining should NOT be buildable with no deposits present"
    );
}

/// Extraction production = base size formula + the deposit's richness modifier,
/// and a resource whose deposit column is absent produces nothing.
/// (Regression: audit #4.)
#[test]
fn extraction_adds_deposit_modifier_bonus() {
    let (mut state, hash) = colonized_state(
        PlanetBuilder::new("Test 1")
            .deposit("organics", 2.0)
            .build(),
    );
    state.apply_action_raw(&Action::AddFacility(hash, FacilityType::Mining), false);
    state.apply_action_raw(&Action::Wait(3), false); // mining build_time 60d -> finishes

    let planet = state.system().get_planet_by_hash(hash).unwrap();
    let size = planet.size() as f64;
    // organics base formula is `size`; with deposit modifier +2 -> size + 2.
    assert_eq!(
        planet.calculate_resource_production(Resource::Organics),
        size + 2.0,
        "organics should be size + deposit modifier (+2)"
    );
    assert_eq!(
        planet.calculate_resource_production(Resource::Ore),
        0.0,
        "ore must be gated out when no ore deposit column is present"
    );
}

/// A deposit that is present but with a low (0 or -1) modifier still produces.
/// (Regression: audit #4 — wiki behavior; presence, not richness, gates output.)
#[test]
fn low_modifier_deposit_still_produces() {
    // ore column present with modifier 0; organics column absent entirely.
    let (mut state, hash) =
        colonized_state(PlanetBuilder::new("Test 1").deposit("ores", 0.0).build());
    state.apply_action_raw(&Action::AddFacility(hash, FacilityType::Mining), false);
    state.apply_action_raw(&Action::Wait(3), false);

    let planet = state.system().get_planet_by_hash(hash).unwrap();
    let size = planet.size() as f64;
    // ore = size + 0 (deposit present, modifier 0) -> still produces.
    assert_eq!(
        planet.calculate_resource_production(Resource::Ore),
        size,
        "an ore deposit with modifier 0 must still produce (size + 0)"
    );
    assert_eq!(
        planet.calculate_resource_production(Resource::Organics),
        0.0,
        "organics has no deposit column -> absent -> no production"
    );
}
