use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use crate::rank::{
    filter_system_names, rank_systems, score_per_planet, sort_rows_best_first, RankRow,
    RankSortMode,
};
use crate::solver::{estimate_rank, Balance, SolverSettings};
use crate::system::System;

use super::support::{rich_balance, single_planet_system, PlanetBuilder};

fn named_system(name: &str) -> System {
    single_planet_system(PlanetBuilder::new(&format!("{name} I")).build())
}

fn system_map(names: &[&str]) -> HashMap<String, System> {
    names
        .iter()
        .map(|name| ((*name).to_string(), named_system(name)))
        .collect()
}

#[test]
fn filter_system_names_matches_case_insensitive_any_filter_sorted() {
    let systems = system_map(&["Gamma", "alpha", "Beta"]);
    let filters = vec!["ALP".to_string(), "amm".to_string()];

    let names = filter_system_names(&systems, &filters).expect("filters should match");
    let names: Vec<&str> = names.iter().map(|name| name.as_str()).collect();

    assert_eq!(names, vec!["Gamma", "alpha"]);
}

#[test]
fn filter_system_names_empty_filters_returns_everything_sorted() {
    let systems = system_map(&["Gamma", "alpha", "Beta"]);

    let names = filter_system_names(&systems, &[]).expect("empty filters should match all");
    let names: Vec<&str> = names.iter().map(|name| name.as_str()).collect();

    assert_eq!(names, vec!["Beta", "Gamma", "alpha"]);
}

#[test]
fn filter_system_names_reports_no_match() {
    let systems = system_map(&["Alpha", "Beta"]);
    let filters = vec!["missing".to_string()];

    assert!(filter_system_names(&systems, &filters).is_err());
}

#[test]
fn sort_rows_best_first_breaks_equal_scores_by_name() {
    let mut rows = vec![
        RankRow {
            system: "Beta".to_string(),
            planet_count: 1,
            score: 10.0,
            score_per_year: 5.0,
            peak_income: 0.0,
            seconds: 0.0,
        },
        RankRow {
            system: "Gamma".to_string(),
            planet_count: 1,
            score: 11.0,
            score_per_year: 3.0,
            peak_income: 0.0,
            seconds: 0.0,
        },
        RankRow {
            system: "Alpha".to_string(),
            planet_count: 1,
            score: 10.0,
            score_per_year: 5.0,
            peak_income: 0.0,
            seconds: 0.0,
        },
    ];

    sort_rows_best_first(&mut rows, RankSortMode::TotalScore);
    let names: Vec<&str> = rows.iter().map(|row| row.system.as_str()).collect();

    assert_eq!(names, vec!["Gamma", "Alpha", "Beta"]);

    sort_rows_best_first(&mut rows, RankSortMode::ScorePerYear);
    let names: Vec<&str> = rows.iter().map(|row| row.system.as_str()).collect();
    assert_eq!(names, vec!["Alpha", "Beta", "Gamma"]);
}

#[test]
fn sort_rows_best_first_defaults_to_score_per_planet_shape() {
    let mut rows = vec![
        RankRow {
            system: "Wide".to_string(),
            planet_count: 4,
            score: 20.0,
            score_per_year: 10.0,
            peak_income: 0.0,
            seconds: 0.0,
        },
        RankRow {
            system: "Focused".to_string(),
            planet_count: 1,
            score: 8.0,
            score_per_year: 8.0,
            peak_income: 0.0,
            seconds: 0.0,
        },
    ];

    sort_rows_best_first(&mut rows, RankSortMode::ScorePerPlanet);
    let names: Vec<&str> = rows.iter().map(|row| row.system.as_str()).collect();

    assert_eq!(score_per_planet(&rows[0]), 8.0);
    assert_eq!(names, vec!["Focused", "Wide"]);
}

#[test]
fn rank_systems_streams_callback_in_name_order_before_returning() {
    let systems = system_map(&["Beta", "Alpha"]);
    let names = filter_system_names(&systems, &[]).expect("systems should be present");
    let returned = Cell::new(false);
    let streamed = RefCell::new(Vec::new());

    let rows = rank_systems(
        names
            .into_iter()
            .map(|name| (name.clone(), systems[name].clone())),
        &rich_balance(),
        0,
        SolverSettings::default(),
        &mut |row| {
            assert!(!returned.get(), "callback should fire before return");
            streamed.borrow_mut().push(row.system.clone());
        },
    );
    returned.set(true);

    assert_eq!(streamed.into_inner(), vec!["Alpha", "Beta"]);
    assert_eq!(rows.len(), 2);
}

#[test]
fn ranking_counts_existing_income_and_respects_the_colonization_budget() {
    let settings = SolverSettings::default();
    let balance = Balance::new(0., 5, 1);
    let mut planet = PlanetBuilder::new("Home")
        .deposit("ores", 3.)
        .prop("accessibility percent", 100.)
        .build();
    for system in [
        System::new("Empty".into()),
        single_planet_system(planet.clone()),
    ] {
        let empty = estimate_rank(system, &balance, 120, settings);
        assert_eq!(
            (empty.score, empty.score_per_year(), empty.peak_income()),
            (0., 0., 0.)
        );
    }
    planet.set_has_colony(true);
    planet.add_facility(crate::constants::FacilityType::Mining);
    let system = single_planet_system(planet);
    let now = estimate_rank(system.clone(), &balance, 0, settings);
    let later = estimate_rank(system, &balance, 24, settings);
    assert!(later.score > 0. && later.peak_income() > now.peak_income());
    assert!((now.score_per_year() - 12. * now.score).abs() < 1e-9);
}

#[test]
fn rank_scores_are_independent_of_batching_and_worker_count() {
    let run = |threads| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap()
            .install(|| {
                let mut systems = system_map(&["A", "B", "C", "D", "E"]);
                systems.get_mut("A").unwrap().add_planet(
                    PlanetBuilder::new("A II")
                        .deposit("ores", 2.)
                        .prop("accessibility percent", 90.)
                        .build(),
                );
                let names = filter_system_names(&systems, &[]).unwrap();
                let mut balance = Balance::new(5_000_000., 7, 2);
                balance.add_colony_item(crate::constants::ColonyItem::DealmakerHolosuite);
                rank_systems(
                    names
                        .into_iter()
                        .map(|name| (name.clone(), systems[name].clone())),
                    &balance,
                    120,
                    SolverSettings::default(),
                    &mut |_| {},
                )
                .into_iter()
                .map(|row| (row.system, row.score, row.score_per_year, row.peak_income))
                .collect::<Vec<_>>()
            })
    };
    let expected = run(1);
    assert!(expected
        .iter()
        .any(|(_, score, annual, peak)| *score > 0. && *annual > 0. && *peak > 0.));
    assert_eq!(expected, run(3));
}

#[test]
fn csv_preserves_names_and_subsecond_times() {
    let row = RankRow {
        system: "Corvus, East".into(),
        planet_count: 2,
        score: 123.456,
        score_per_year: 41.152,
        peak_income: 432100.,
        seconds: 0.000983,
    };
    for detailed in [false, true] {
        let mut data = Vec::new();
        crate::rank::write_csv(&mut data, std::slice::from_ref(&row), detailed).unwrap();
        let mut reader = csv::Reader::from_reader(data.as_slice());
        let parsed = reader
            .deserialize::<HashMap<String, String>>()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(parsed["system"], row.system);
        assert_eq!(
            parsed["score_per_year"].parse::<f64>().unwrap(),
            row.score_per_year
        );
        assert_eq!(parsed["seconds"].parse::<f64>().unwrap(), row.seconds);
        if detailed {
            assert_eq!(parsed["score_per_planet"].parse::<f64>().unwrap(), 61.728);
        }
    }
}
