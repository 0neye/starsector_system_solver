use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::Terminal;

use crate::constants::{ColonyItem, FacilityType};
use crate::extract::db::{PlanetRowDb, SystemDiscovery};
use crate::rank::{RankRow, RankSortMode};
use crate::solve::{solve_goal, solve_maximize, SolveOutcome};
use crate::solver::pareto::{
    FrontierKind, ParetoPoint, ParetoSolve, DEFENSE_FLOORS, STABILITY_FLOORS,
};
use crate::solver::state::format_action;
use crate::solver::{Action, Goal, Metric};
use crate::system::System;
use crate::tui::app::{
    filter_scope, format_system_time, group_plan_actions, solve_cache_key, App, Modal,
    PlanetDetail, RankCache, ScopeMode, Screen, SolveFocus, SolveMode, SolveParams, SolveResult,
    SystemDetail,
};
use crate::tui::config::{DiscoveryDefinition, TuiConfig};
use crate::tui::handle_key;
use crate::tui::jobs::{JobEvent, JobOutput};

use super::support::{rich_balance, single_planet_system, PlanetBuilder};

fn render(app: &mut App, width: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
    terminal
        .draw(|frame| crate::tui::screens::draw(frame, app))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn cell_at<'a>(buffer: &'a Buffer, text: &str) -> &'a Cell {
    let cells = buffer
        .content()
        .windows(text.chars().count())
        .find(|cells| {
            cells
                .iter()
                .flat_map(|c| c.symbol().chars())
                .eq(text.chars())
        })
        .unwrap_or_else(|| panic!("Missing {text:?} in {buffer:?}"));
    &cells[0]
}

fn discovery(
    name: &str,
    planet_count: u32,
    surveyed_any: u32,
    surveyed_full: u32,
    is_core: bool,
) -> SystemDiscovery {
    SystemDiscovery {
        system_name: name.to_string(),
        planet_count,
        surveyed_full,
        surveyed_any,
        is_core,
        npc_colonized_planets: 0,
    }
}

fn rank_row(system: &str, score: f64) -> RankRow {
    rank_row_with_planets(system, score, 1)
}

fn rank_row_with_planets(system: &str, score: f64, planet_count: usize) -> RankRow {
    RankRow {
        system: system.to_string(),
        planet_count,
        score,
        score_per_year: score * 0.5,
        peak_income: score * 1000.0,
        seconds: 0.1,
    }
}

fn temp_config_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "system_solver_tui_{name}_{}_{}.toml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

#[test]
fn tui_ctrl_c_quits_from_every_screen_and_modal() {
    for screen in [
        Screen::Saves,
        Screen::Rank,
        Screen::System,
        Screen::Solve,
        Screen::Plan,
    ] {
        for modal in [
            None,
            Some(Modal::Help),
            Some(Modal::Settings),
            Some(Modal::SpoilerConfirm),
            Some(Modal::QuitConfirm),
        ] {
            for (code, modifiers) in [
                ('c', KeyModifiers::CONTROL),
                ('C', KeyModifiers::CONTROL | KeyModifiers::SHIFT),
            ] {
                let mut app = App::new(TuiConfig::default(), None);
                app.active_screen = screen;
                app.modal = modal.clone();

                handle_key(&mut app, KeyEvent::new(KeyCode::Char(code), modifiers));

                assert!(
                    app.should_quit,
                    "screen={screen:?}, modal={modal:?}, key={code}"
                );
            }
        }
    }
}

#[test]
fn tui_ctrl_c_quits_during_text_editing() {
    for editor in 0..3 {
        let mut app = App::new(TuiConfig::default(), None);
        match editor {
            0 => {
                app.active_screen = Screen::Rank;
                app.editing_filter = true;
            }
            1 => {
                app.active_screen = Screen::Solve;
                app.editing_solve_param = true;
            }
            _ => {
                app.modal = Some(Modal::Settings);
                app.settings_editing = true;
            }
        }

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );

        assert!(app.should_quit, "editor={editor}");
        assert!(app.rank_filter.is_empty());
        assert!(app.solve_input.is_empty());
        assert!(app.settings_input.is_empty());
    }
}

#[test]
fn tui_action_formatter_covers_every_action_variant() {
    let planet = PlanetBuilder::new("Corvus II");
    let hash = planet.name_hash();
    let names = std::collections::HashMap::from([(hash, "Corvus II".to_string())]);

    assert_eq!(
        format_action(&Action::Colonize(hash), &names),
        "Colonize Corvus II"
    );
    assert_eq!(
        format_action(&Action::AddFacility(hash, FacilityType::Megaport), &names),
        "Build Megaport on Corvus II"
    );
    assert_eq!(
        format_action(
            &Action::InstallItem(
                hash,
                FacilityType::HeavyIndustry,
                ColonyItem::CorruptedNanoforge
            ),
            &names
        ),
        "Install Corrupted Nanoforge in Heavy Industry on Corvus II"
    );
    assert_eq!(
        format_action(
            &Action::AddImprovement(hash, FacilityType::Megaport),
            &names
        ),
        "Improve Megaport on Corvus II"
    );
    assert_eq!(
        format_action(&Action::AddAlphaCore(hash, FacilityType::Megaport), &names),
        "Install alpha core in Megaport on Corvus II"
    );
    assert_eq!(
        format_action(&Action::SetFreePort(hash, true), &names),
        "Enable free port on Corvus II"
    );
    assert_eq!(
        format_action(&Action::SetFreePort(hash, false), &names),
        "Disable free port on Corvus II"
    );
    assert_eq!(
        format_action(&Action::SetHazardPay(hash, true), &names),
        "Enable hazard pay on Corvus II"
    );
    assert_eq!(
        format_action(&Action::SetHazardPay(hash, false), &names),
        "Disable hazard pay on Corvus II"
    );
    assert_eq!(
        format_action(&Action::UpgradeAdmin(hash), &names),
        "Install alpha-core administrator on Corvus II"
    );
    assert_eq!(
        format_action(&Action::BuildMakeshiftCommRelay, &names),
        "Build makeshift comm relay"
    );
    assert_eq!(format_action(&Action::Wait(3), &names), "Wait 3 months");
    assert_eq!(format_action(&Action::Colonize(99), &names), "Colonize 99");
}

#[test]
fn tui_plan_grouping_folds_waits_into_month_headers() {
    let planet = PlanetBuilder::new("Corvus II");
    let hash = planet.name_hash();
    let names = std::collections::HashMap::from([(hash, "Corvus II".to_string())]);
    let rows = group_plan_actions(
        &[
            Action::Colonize(hash),
            Action::Wait(3),
            Action::AddFacility(hash, FacilityType::Megaport),
            Action::Wait(2),
            Action::AddImprovement(hash, FacilityType::Megaport),
        ],
        &names,
    );

    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].month, 0);
    assert_eq!(rows[0].text, "Colonize Corvus II");
    assert_eq!(rows[1].month, 3);
    assert_eq!(rows[1].text, "Build Megaport on Corvus II");
    assert_eq!(rows[2].month, 5);
    assert_eq!(rows[2].text, "Improve Megaport on Corvus II");
}

#[test]
fn tui_scope_filters_discovery_definition_and_core_worlds() {
    let rows = vec![
        discovery("partial", 3, 1, 0, false),
        discovery("full", 2, 2, 2, false),
        discovery("core", 1, 1, 1, true),
        discovery("hidden", 2, 0, 0, false),
    ];

    let names = filter_scope(
        &rows,
        DiscoveryDefinition::AtLeastOneSurveyed,
        false,
        ScopeMode::Discovered,
    );
    assert_eq!(
        names.into_iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["partial", "full"]
    );

    let names = filter_scope(
        &rows,
        DiscoveryDefinition::FullySurveyed,
        true,
        ScopeMode::Discovered,
    );
    assert_eq!(
        names.into_iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["full", "core"]
    );

    let names = filter_scope(
        &rows,
        DiscoveryDefinition::AtLeastOneSurveyed,
        false,
        ScopeMode::All,
    );
    assert_eq!(
        names.into_iter().map(String::as_str).collect::<Vec<_>>(),
        vec!["partial", "full", "hidden"]
    );
}

#[test]
fn rank_scope_counts_each_system_once_and_explains_empty_results() {
    let mut app = App::new(TuiConfig::default(), None);
    app.systems.insert("A".into(), System::new("A".into()));
    app.discovery = vec![
        discovery("A", 1, 0, 0, false),
        discovery("A", 2, 0, 0, false),
    ];
    app.start_rank();
    assert!(app.status.contains("change scope"));
    app.scope_mode = ScopeMode::All;
    assert_eq!(app.visible_scope_names(), ["A"]);

    app.config.credits = 75_000.;
    app.apply_events(vec![JobEvent::Done(JobOutput::RankComplete(
        vec![rank_row("A", 0.)],
        app.config.balance_signature(),
    ))]);
    assert!(app.status.contains("125k"));
    assert_eq!(app.config.credits, 75_000.);
}

#[test]
fn tui_balance_change_invalidates_cached_scores() {
    let config = TuiConfig::default();
    let mut app = App::new(config.clone(), None);
    app.rank_cache.push(RankCache {
        save: "save_alpha".to_string(),
        rows: vec![rank_row("Alpha", 1.0)],
        signature: config.balance_signature(),
    });
    app.select_system("Alpha".into());
    app.solve_params.mode = SolveMode::Goal;
    app.apply_events(vec![JobEvent::Done(JobOutput::SolveComplete {
        key: app.solve_cache_key().unwrap(),
        result: SolveResult::Goal(None),
    })]);
    assert!(app.solve_result.is_some());
    app.config.credits += 1.;
    app.mark_rank_stale();

    assert!(app.rank_cache.is_empty());
    assert!(app.solve_result.is_none());
    assert!(app.status.contains("scores are stale"));
}

/// The Rank-header stale indicator must come on only when there are
/// displayed rows to be stale about, and a balance change must trip it.
#[test]
fn tui_rank_rows_stale_indicator_tracks_displayed_rows() {
    let config = TuiConfig::default();
    let mut app = App::new(config, None);

    // No rows yet: a balance change has nothing to invalidate on screen.
    app.mark_rank_stale();
    assert!(!app.rank_rows_stale);

    app.rank_rows.push(rank_row("Alpha", 1.0));
    app.mark_rank_stale();
    assert!(app.rank_rows_stale);
}

#[test]
fn tui_sort_cycle_keeps_the_filtered_rank_and_saves_the_new_order() {
    let long_name = "Star A in the Outer Reaches";
    let mut app = App::new(TuiConfig::default(), None);
    let path = temp_config_path("rank_sort");
    app.set_config_path_for_test(path.clone());
    app.active_screen = Screen::Rank;
    for (name, score, planets, score_per_year, peak_income) in [
        ("Hidden", 99., 1, 99., 999_999.),
        (long_name, 12., 2, 5.5, 240_000.),
        ("Star B", 14., 3, 1.7, 90_000.),
        ("Star C", 13., 5, 8.5, 180_000.),
    ] {
        app.systems.insert(name.into(), System::new(name.into()));
        app.discovery.push(discovery(name, planets, 1, 1, false));
        app.rank_rows.push(RankRow {
            score_per_year,
            peak_income,
            ..rank_row_with_planets(name, score, planets as usize)
        });
    }
    app.rank_filter = "Star".into();
    app.rank_selection = 1;
    assert_eq!(app.visible_rank_rows()[1].system, "Star B");
    for (expected, order, heading) in [
        (long_name, RankSortMode::ScorePerYear, "score/year ↓"),
        ("Star C", RankSortMode::TotalScore, "total score ↓"),
        ("Star B", RankSortMode::ScorePerPlanet, "per planet ↓"),
    ] {
        handle_key(&mut app, KeyCode::Char('o').into());
        assert_eq!(app.rank_selection, 1);
        assert_eq!(app.visible_rank_rows()[1].system, expected);
        assert_eq!(TuiConfig::load(&path).0.rank_sort, order);
        if order == RankSortMode::ScorePerYear {
            let narrow = render(&mut app, 72);
            cell_at(&narrow, "/year ↓");
            cell_at(&narrow, long_name);
        }
        let screen = render(&mut app, 100);
        cell_at(&screen, heading);
        let low = cell_at(&screen, "low").fg;
        let high = cell_at(&screen, "high").fg;
        assert_ne!(high, low);
        for (lo, hi) in [
            ("12.0", "14.0"),
            ("2.6", "6.0"),
            ("1.7", "8.5"),
            ("90000", "240000"),
        ] {
            assert_eq!(cell_at(&screen, lo).fg, low);
            assert_eq!(cell_at(&screen, hi).fg, high);
        }
        assert!(![low, high].contains(&cell_at(&screen, "13.0").fg));
    }
    std::fs::remove_file(path).unwrap();
    handle_key(&mut app, KeyCode::Enter.into());
    assert_eq!(app.selected_system_name.as_deref(), Some("Star B"));
    for key in ['b', '/', 'o'] {
        handle_key(&mut app, KeyCode::Char(key).into());
    }
    cell_at(&render(&mut app, 72), "Filter: o_");
}

#[test]
fn tui_planet_colors_survive_selection_and_compact_layouts() {
    let mut app = App::new(TuiConfig::default(), None);
    let mut system = SystemDetail {
        name: "Alpha".into(),
        planets: Vec::new(),
        infrastructure: vec![],
    };
    for (name, kind, hazard, survey, owner) in [
        ("Alpha Haojing IV", "terran", 100., "FULL", "player"),
        ("Alpha Haojing IV-A", "lava", 300., "SEEN", "hegemony"),
        (
            "North",
            "US_waterAtoll",
            200.,
            "PRELIMINARY",
            "tahlan_legioinfernalis",
        ),
        ("South", "rocky_ice", 125., "NONE", "neutral"),
    ] {
        system.planets.push(PlanetDetail {
            row: PlanetRowDb {
                name: name.into(),
                planet_type: kind.into(),
                hazard_percent: hazard,
                accessibility_percent: Some(50.),
                survey_level: Some(survey.into()),
                owner_faction: Some(owner.into()),
                ..Default::default()
            },
            conditions: vec![],
        });
    }
    app.select_system(system.name.clone());
    app.system_details.insert(system.name.clone(), system);
    handle_key(&mut app, KeyCode::Char('3').into());
    let compact = render(&mut app, 72);
    cell_at(&compact, " IV-A");
    handle_key(&mut app, KeyCode::Down.into());
    let wide = render(&mut app, 120);
    for labels in [
        ["terran", "lava", "US_waterAtoll", "rocky_ice"],
        ["100%", "300%", "200%", "125%"],
        ["FULL", "SEEN", "PRELIMINARY", "NONE"],
        ["player", "hegemony", "tahlan_legioinfernalis", "neutral"],
    ] {
        let colors = labels.map(|text| {
            let color = cell_at(&compact, text).fg;
            assert_eq!(cell_at(&wide, text).fg, color);
            color
        });
        assert_eq!(colors.into_iter().collect::<HashSet<_>>().len(), 4);
    }
    assert_eq!(cell_at(&compact, "100%").fg, cell_at(&compact, "FULL").fg);
    assert_eq!(cell_at(&wide, "200%").fg, cell_at(&wide, "PRELIMINARY").fg);
    // The best base accessibility in the game.
    assert_eq!(cell_at(&wide, "50%").fg, cell_at(&wide, "FULL").fg);
}

#[test]
fn tui_frontiers_compare_each_metric_across_all_plans_including_the_selection() {
    let mut app = App::new(TuiConfig::default(), None);
    app.selected_system_name = Some("Mia".into());
    handle_key(&mut app, KeyCode::Char('4').into());
    let defense_frontier: Vec<_> = DEFENSE_FLOORS
        .into_iter()
        .map(|floor| ParetoPoint {
            kind: FrontierKind::Defense,
            floor,
            income: 193216.,
            stability: 9.1,
            defense: floor.max(897.4),
            months: 39,
            actions: vec![],
        })
        .collect();
    app.solve_result = Some(SolveResult::Pareto(ParetoSolve {
        stability_frontier: STABILITY_FLOORS
            .into_iter()
            .map(|floor| ParetoPoint {
                kind: FrontierKind::Stability,
                floor: floor.into(),
                income: 237450.,
                stability: f64::from(floor).max(6.5),
                defense: 1721.5,
                months: 32,
                actions: vec![],
            })
            .collect(),
        recommendation: defense_frontier.last().cloned(),
        defense_frontier,
        stability_auc: 0.,
        defense_auc: 0.,
        score: 0.,
    }));
    handle_key(&mut app, KeyCode::Tab.into());
    for width in [72, 80, 120] {
        let screen = render(&mut app, width);
        cell_at(&screen, ">  stability");
        cell_at(&screen, "*defense");
        cell_at(&screen, "1/11");
        for (lo, hi) in [("193216", "237450"), ("6.5", "10.0"), ("897.4", "1721.5")] {
            assert_eq!(cell_at(&screen, lo).fg, cell_at(&screen, "low").fg);
            assert_eq!(cell_at(&screen, hi).fg, cell_at(&screen, "high").fg);
        }
    }
    // A rerun finishing while we browse must not change what Enter does.
    handle_key(&mut app, KeyCode::Down.into());
    app.apply_events(vec![JobEvent::Done(JobOutput::SolveComplete {
        key: app.solve_cache_key().unwrap(),
        result: app.solve_result.clone().unwrap(),
    })]);
    assert_eq!(app.solve_result_selection, 1);
    handle_key(&mut app, KeyCode::Enter.into());
    assert_eq!(app.active_screen, Screen::Plan);
}

#[test]
fn tui_single_result_opens_a_color_coded_checklist_across_waits() {
    let mut app = App::new(TuiConfig::default(), None);
    app.selected_system_name = Some("Mia".into());
    app.solve_params.mode = SolveMode::Maximize;
    app.solve_params.floor_stability = 8;
    handle_key(&mut app, KeyCode::Char('4').into());
    app.solve_result = Some(SolveResult::Maximize(Some(SolveOutcome {
        months: 6,
        achieved_income: 182245.,
        achieved_stability: 8.1,
        achieved_defense: 423.5,
        actions: vec![
            Action::Colonize(1),
            Action::Wait(3),
            Action::AddFacility(1, FacilityType::Megaport),
            Action::Wait(3),
            Action::AddImprovement(1, FacilityType::Megaport),
        ],
    })));
    handle_key(&mut app, KeyCode::Tab.into());
    let screen = render(&mut app, 80);
    cell_at(&screen, "> Open plan");
    assert_ne!(cell_at(&screen, "182245").fg, cell_at(&screen, "8.1").fg);
    handle_key(&mut app, KeyCode::Enter.into());
    handle_key(&mut app, KeyCode::Char(' ').into());
    handle_key(&mut app, KeyCode::Char('n').into());
    let screen = render(&mut app, 80);
    cell_at(&screen, "[x]");
    cell_at(&screen, "> month 3");
    let build = cell_at(&screen, "Build Megaport").fg;
    assert_ne!(build, cell_at(&screen, "Colonize").fg);
    assert_ne!(build, cell_at(&screen, "Improve Megaport").fg);

    // Revisit this checklist after inspecting another system.
    app.systems
        .insert("Other".into(), System::new("Other".into()));
    app.discovery.push(discovery("Other", 1, 1, 1, false));
    app.rank_rows.push(rank_row("Other", 1.));
    for key in [
        KeyCode::Char('2'),
        KeyCode::Enter,
        KeyCode::Char('5'),
        KeyCode::Char('b'),
    ] {
        handle_key(&mut app, key.into());
    }
    assert_eq!(app.selected_system_name.as_deref(), Some("Other"));
    assert_eq!(app.active_screen, Screen::Solve);
    assert!(app.solve_result.is_none());
}

#[test]
fn tui_solve_opens_on_run_even_after_viewing_another_systems_results() {
    let mut app = App::new(TuiConfig::default(), None);
    app.selected_system_name = Some("First".into());
    app.solve_params.mode = SolveMode::Goal;
    let key = app.solve_cache_key().unwrap();
    for mode in [SolveMode::Pareto, SolveMode::Goal, SolveMode::Maximize] {
        app.selected_system_name = Some("Next".into());
        app.solve_params.mode = mode;
        app.active_screen = Screen::System;
        app.solve_focus = SolveFocus::Results;
        handle_key(&mut app, KeyCode::Char('s').into());
        assert_eq!(app.active_screen, Screen::Solve);
        handle_key(&mut app, KeyCode::Tab.into());
        let screen = render(&mut app, 80);
        cell_at(&screen, "> [Run]");
        cell_at(&screen, "Enter run");
    }
    // A previous system's job may finish after the switch.
    app.apply_events(vec![JobEvent::Done(JobOutput::SolveComplete {
        key,
        result: SolveResult::Goal(None),
    })]);
    assert!(app.solve_result.is_none());
    app.selected_system_name = Some("First".into());
    app.solve_params.mode = SolveMode::Goal;
    handle_key(&mut app, KeyCode::Char('4').into());
    assert!(app.solve_result.is_some());
    cell_at(&render(&mut app, 80), "> [Run]");
}

#[test]
fn tui_solve_cache_key_includes_mode_params_and_balance() {
    let config = TuiConfig::default();
    let mut params = SolveParams::from_config(&config);
    let base = solve_cache_key("Alpha", &params, &config.balance_signature());

    params.mode = SolveMode::Goal;
    let changed_mode = solve_cache_key("Alpha", &params, &config.balance_signature());
    params.goal_income += 1.0;
    let changed_param = solve_cache_key("Alpha", &params, &config.balance_signature());

    let mut changed_config = config.clone();
    changed_config.credits += 1.0;
    let changed_balance = solve_cache_key("Alpha", &params, &changed_config.balance_signature());

    assert_ne!(base, changed_mode);
    assert_ne!(changed_mode, changed_param);
    assert_ne!(changed_param, changed_balance);
}

#[test]
fn solve_wrappers_replay_tiny_fixture_results() {
    let system = single_planet_system(PlanetBuilder::new("Tiny I").build());
    let balance = rich_balance();
    // Test replay behavior with room for shared worker contention in CI.
    let time_limit_ms = 300_000;

    let goal = Goal::new(0.0, None, None);
    let goal_outcome = solve_goal(&system, &balance, &goal, time_limit_ms, true)
        .expect("goal should be reachable");
    assert!(goal_outcome.achieved_income >= 0.0);

    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), Some(0));
    let max_outcome = solve_maximize(
        &system,
        &balance,
        Metric::Income,
        &floors,
        1,
        time_limit_ms,
        true,
    )
    .expect("maximize should return a tiny result");
    assert!(max_outcome.months >= 0);
}

#[test]
fn tui_format_system_time_renders_utc_date() {
    assert_eq!(format_system_time(std::time::UNIX_EPOCH), "1970-01-01");
    let recent = std::time::UNIX_EPOCH + Duration::from_secs(1_717_200_000);
    assert_eq!(format_system_time(recent), "2024-06-01");
}

#[test]
fn tui_config_round_trips_toml() {
    let path = temp_config_path("config_test");
    let config = TuiConfig {
        credits: 123.0,
        story_points: 7,
        discovery_definition: DiscoveryDefinition::FullySurveyed,
        include_core_worlds: true,
        colony_items: BTreeMap::from([("soil nanites".to_string(), 2)]),
        starsector_dir: Some(PathBuf::from(r"C:\Games\Starsector")),
        ..Default::default()
    };

    config.save(&path).unwrap();
    let (loaded, status) = TuiConfig::load(&path);
    let _ = std::fs::remove_file(&path);

    assert_eq!(status, None);
    assert_eq!(loaded, config);
}

#[test]
fn tui_config_migrates_the_saved_rank_order() {
    let mut table = toml::Table::try_from(TuiConfig::default()).unwrap();
    table.remove("rank_sort");
    let read = |table: &toml::Table| -> TuiConfig { table.clone().try_into().unwrap() };
    assert_eq!(read(&table).rank_sort, RankSortMode::ScorePerPlanet);
    for (per_planet, expected) in [
        (false, RankSortMode::TotalScore),
        (true, RankSortMode::ScorePerPlanet),
    ] {
        table.insert("rank_by_score_per_planet".into(), per_planet.into());
        assert_eq!(read(&table).rank_sort, expected);
    }
}

#[test]
fn tui_startup_starsector_dir_override_is_saved_to_config() {
    let path = temp_config_path("startup_config_test");
    let starsector_dir = PathBuf::from(r"C:\Games\Starsector");

    let (config, status) = crate::tui::load_config_for_start(Some(starsector_dir.clone()), &path);
    let (loaded, load_status) = TuiConfig::load(&path);
    let _ = std::fs::remove_file(&path);

    assert_eq!(status, None);
    assert_eq!(load_status, None);
    assert_eq!(config.starsector_dir, Some(starsector_dir.clone()));
    assert_eq!(loaded.starsector_dir, Some(starsector_dir));
}

#[test]
fn tui_streaming_rank_follows_best_then_preserves_selection_and_checks_settings() {
    let mut app = App::new(TuiConfig::default(), None);
    for name in ["A", "B", "C", "D"] {
        app.systems.insert(name.into(), System::new(name.into()));
        app.discovery.push(discovery(name, 1, 1, 1, false));
    }
    let original = app.config.balance_signature();
    app.apply_events(vec![JobEvent::RankRow(rank_row("A", 1.))]);
    app.apply_events(vec![JobEvent::RankRow(rank_row("B", 2.))]);
    assert_eq!(app.visible_rank_rows()[app.rank_selection].system, "B");
    app.rank_selection = 1;
    app.apply_events(vec![
        JobEvent::RankRow(rank_row("C", 3.)),
        JobEvent::RankRow(rank_row("D", 4.)),
    ]);
    assert_eq!(app.visible_rank_rows()[app.rank_selection].system, "A");
    app.config.horizon_months = 8;
    app.apply_events(vec![JobEvent::Done(JobOutput::RankComplete(
        app.rank_rows.clone(),
        original,
    ))]);
    assert!(app.rank_rows_stale);
    assert!(app.rank_cache.is_empty());
}

#[test]
#[ignore = "uses process-global cancellation and progress; run alone"]
fn cancelling_a_rerank_restores_the_last_complete_results() {
    let mut app = App::new(TuiConfig::default(), None);
    app.active_save = Some(crate::extract::db::SaveRow {
        id: 1,
        dir_name: "campaign".into(),
        path: String::new(),
        character_name: String::new(),
        save_date: String::new(),
        game_version: String::new(),
        character_level: 1,
        extracted_at: String::new(),
    });
    app.systems.insert(
        "A".into(),
        single_planet_system(PlanetBuilder::new("A I").build()),
    );
    app.discovery.push(discovery("A", 1, 1, 1, false));
    let previous = rank_row("A", 15.);
    app.apply_events(vec![JobEvent::Done(JobOutput::RankComplete(
        vec![previous.clone()],
        app.config.balance_signature(),
    ))]);
    app.start_rank();
    app.cancel_job();
    let start = std::time::Instant::now();
    while app.job.is_running() {
        app.tick();
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    crate::solver::cancel::clear();
    assert_eq!(app.status, "cancelled");
    assert_eq!(app.visible_rank_rows()[0].score, previous.score);
}
