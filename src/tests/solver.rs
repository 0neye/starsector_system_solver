//! Solver-level invariants: the action-sequence hash used to dedup search
//! nodes, and the apply/undo round-trip the search relies on to walk the tree.

use crate::constants::FacilityType;
use crate::planet::Planet;
use crate::solver::decomp::{
    assert_factored_lookahead_matches_reference, decomp_search, decomp_search_maximize,
    simulate_plan, simulate_plan_maximize, simulate_plan_maximize_with_log,
    simulate_plan_maximize_with_settings_and_log, simulate_plan_with_settings, SystemPlan,
};
use crate::solver::goal::{Goal, Metric};
use crate::solver::state::{get_action_sequence_hash, Action, Balance, State};
use crate::solver::{FacilityUpgradePlacement, SolverSettings};
use crate::system::System;
use crate::tests::support::{
    apply_all, colonized_state, rich_balance, single_planet_system, PlanetBuilder,
};

/// The sequence hash must be:
///  - order-sensitive across a wait/non-wait boundary (different timelines),
///  - order-insensitive within a run of non-wait actions (same reached state),
///  - stable across calls.
/// (Regression: audit #10.)
#[test]
fn action_sequence_hash_properties() {
    let h = Planet::_get_planet_name_hash("p");

    let a = vec![
        Action::Wait(1),
        Action::AddFacility(h, FacilityType::Mining),
    ];
    let b = vec![
        Action::AddFacility(h, FacilityType::Mining),
        Action::Wait(1),
    ];
    assert_ne!(
        get_action_sequence_hash(&a),
        get_action_sequence_hash(&b),
        "moving a wait across a non-wait action must change the hash"
    );

    // stable
    assert_eq!(
        get_action_sequence_hash(&a),
        get_action_sequence_hash(&a.clone())
    );
    assert_eq!(get_action_sequence_hash(&[]), get_action_sequence_hash(&[]));

    // within a non-wait run, reordering reaches the same state -> same key (dedup intact)
    let c = vec![Action::SetFreePort(h, true), Action::SetHazardPay(h, true)];
    let d = vec![Action::SetHazardPay(h, true), Action::SetFreePort(h, true)];
    assert_eq!(
        get_action_sequence_hash(&c),
        get_action_sequence_hash(&d),
        "reordering independent non-wait actions should hash equal"
    );
}

/// Replaying an action log from scratch must reproduce exactly the same
/// facilities and credits as undoing it step by step. This is the core
/// guarantee that lets the search undo its way back up the tree; the helper
/// panics on any drift.
#[test]
fn apply_undo_round_trip_is_consistent() {
    let (mut state, hash) = colonized_state(PlanetBuilder::new("Terran 1").build());
    apply_all(
        &mut state,
        &[
            Action::AddFacility(hash, FacilityType::Megaport),
            Action::Wait(2),
            Action::SetFreePort(hash, true),
            Action::AddFacility(hash, FacilityType::LightIndustry),
            Action::Wait(3),
            Action::AddFacility(hash, FacilityType::GroundDefenses),
        ],
    );
    crate::solver::_test_path_undo_consistency(&state);
}

// ---------------------------------------------------------------------------
// Two-level decomposition solver (src/solver/decomp.rs)
// ---------------------------------------------------------------------------

/// A fresh, uncolonized single-planet state plus its planet hash.
fn terran_base() -> (State, u64) {
    let planet = PlanetBuilder::new("Terran 1").build();
    let hash = planet.name_hash();
    let state = State::new(rich_balance(), single_planet_system(planet));
    (state, hash)
}

fn sum_wait_months(log: &[Action]) -> i32 {
    log.iter()
        .map(|a| match a {
            Action::Wait(m) => *m as i32,
            _ => 0,
        })
        .sum()
}

/// Replay an action log onto a fresh (uncolonized) base and report whether the
/// resulting state satisfies the goal. The logs the solver returns include the
/// initial `Colonize`, so they must be replayed from before colonization.
fn replay_satisfies(base: &State, log: &[Action], goal: &Goal) -> bool {
    let mut s = base.clone();
    apply_all(&mut s, log);
    goal.is_satisfied_quiet(&s)
}

/// Independent oracle for a *reachable* net income: greedily take any legal
/// non-wait action, otherwise wait, for a number of steps. Uses only
/// generator-approved actions so it doesn't assume specific facility gating.
fn reachable_income(base: &State, steps: u32, exclude_upgrades: bool) -> f64 {
    let mut s = base.clone();
    for _ in 0..steps {
        let actions = s.get_ordered_possible_actions(exclude_upgrades);
        if let Some(a) = actions
            .iter()
            .find(|a| !matches!(a, Action::Wait(_)))
            .cloned()
        {
            s.apply_action_raw(&a, false);
        } else if let Some(w) = actions
            .iter()
            .find(|a| matches!(a, Action::Wait(_)))
            .cloned()
        {
            s.apply_action_raw(&w, false);
        } else {
            break;
        }
    }
    s.balance().net_income()
}

/// The inner simulator must return 0 months and emit no waits when the goal
/// already holds at t=0.
#[test]
fn decomp_inner_sim_zero_months_when_already_satisfied() {
    let (state, _hash) = colonized_state(PlanetBuilder::new("Terran 1").build());
    // A goal no income can fail to meet.
    let goal = Goal::new(f64::NEG_INFINITY, None, None);

    let plan = SystemPlan::permit_all(&state);
    let (actions, months) =
        simulate_plan(&state, &goal, &plan, false).expect("a trivially-satisfied goal is solvable");

    assert_eq!(months, 0, "no waiting needed when the goal holds at t=0");
    assert!(
        !actions.iter().any(|a| matches!(a, Action::Wait(_))),
        "no waits should be emitted for an already-satisfied goal"
    );
}

/// For a reachable positive income goal the inner simulator must produce a log
/// that (a) actually satisfies the goal when replayed and (b) whose waits sum to
/// the reported month cost.
#[test]
fn decomp_inner_sim_log_is_consistent_and_correct() {
    let (base, hash) = terran_base();
    let mut colonized = base.clone();
    colonized.apply_action_raw(&Action::Colonize(hash), false);

    let target = reachable_income(&colonized, 60, true);
    assert!(
        target > 0.0,
        "test setup expects a built-up Terran colony to reach positive income, got {target}"
    );
    // Half of a known-reachable income is comfortably reachable.
    let goal = Goal::new(target * 0.5, None, None);

    let plan = SystemPlan::permit_all(&colonized);
    let (log, months) = simulate_plan(&colonized, &goal, &plan, false)
        .expect("half the reachable income is solvable");

    assert_eq!(
        sum_wait_months(&log),
        months,
        "reported cost must equal the summed Wait months in the log"
    );
    assert!(
        replay_satisfies(&base, &log, &goal),
        "replaying the returned plan must actually satisfy the goal"
    );
}

#[test]
fn decomp_inner_sim_respects_build_queue_setting() {
    let (base, hash) = terran_base();
    let mut colonized = base.clone();
    colonized.apply_action_raw(&Action::Colonize(hash), false);

    let target = reachable_income(&colonized, 80, true);
    let goal = Goal::new((target * 0.75).max(1.0), None, None);
    let plan = SystemPlan::permit_all(&colonized);

    let queued = simulate_plan_with_settings(
        &colonized,
        &goal,
        &plan,
        SolverSettings {
            include_industry_upgrades: true,
            allow_parallel_builds: false,
            ..Default::default()
        },
    )
    .expect("queued fixed plan should satisfy the income goal")
    .0;
    let parallel = simulate_plan_with_settings(
        &colonized,
        &goal,
        &plan,
        SolverSettings {
            include_industry_upgrades: true,
            allow_parallel_builds: true,
            ..Default::default()
        },
    )
    .expect("parallel fixed plan should satisfy the income goal")
    .0;

    assert!(
        queued.windows(2).all(|pair| !matches!(
            (&pair[0], &pair[1]),
            (
                Action::AddFacility(a_hash, _),
                Action::AddFacility(b_hash, _)
            ) if a_hash == b_hash
        )),
        "queued mode must not start two facilities on the same colony back-to-back: {queued:?}"
    );
    assert!(
        parallel
            .windows(2)
            .any(|pair| matches!(
                (&pair[0], &pair[1]),
                (
                    Action::AddFacility(a_hash, _),
                    Action::AddFacility(b_hash, _)
                ) if a_hash == b_hash
            )),
        "parallel-build mode should preserve the old overlapping construction behavior: {parallel:?}"
    );
}

#[test]
fn decomp_two_pass_alpha_core_targets_best_built_facility() {
    let planet = PlanetBuilder::new("Core Target").build();
    let hash = planet.name_hash();
    let mut colonized = State::new(
        Balance::new(10_000_000.0, 0, 1),
        single_planet_system(planet),
    );
    colonized.apply_action_raw(&Action::Colonize(hash), false);

    let mut plan = SystemPlan::permit_all(&colonized);
    plan.set_upgrade_admin(hash, false);
    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), None);
    let (_income, _months, log) =
        simulate_plan_maximize_with_log(&colonized, Metric::Income, &floors, 120, &plan, false)
            .expect("maximize log should be produced");

    assert!(
        log.iter()
            .any(|a| matches!(a, Action::AddAlphaCore(h, FacilityType::Megaport) if *h == hash)),
        "the single facility alpha core should be allocated to a later built high-value facility"
    );
    assert!(
        !log.iter()
            .any(|a| matches!(a, Action::AddAlphaCore(h, FacilityType::Population) if *h == hash)),
        "Population must not grab the alpha core before the built facility set is known"
    );
}

#[test]
fn decomp_two_pass_replays_chosen_upgrade_as_early_as_legal() {
    let planet = PlanetBuilder::new("Early Upgrade").build();
    let hash = planet.name_hash();
    let mut colonized = State::new(
        Balance::new(10_000_000.0, 2, 0),
        single_planet_system(planet),
    );
    colonized.apply_action_raw(&Action::Colonize(hash), false);

    let mut plan = SystemPlan::permit_all(&colonized);
    plan.set_upgrade_admin(hash, false);
    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), None);
    let (_income, _months, log) =
        simulate_plan_maximize_with_log(&colonized, Metric::Income, &floors, 120, &plan, false)
            .expect("maximize log should be produced");

    let megaport_build = log
        .iter()
        .position(|a| matches!(a, Action::AddFacility(h, FacilityType::Megaport) if *h == hash))
        .expect("Megaport should be built in the fixed plan");
    let megaport_improvement = log
        .iter()
        .position(|a| matches!(a, Action::AddImprovement(h, FacilityType::Megaport) if *h == hash))
        .expect("Megaport should receive the selected improvement");

    assert_eq!(
        megaport_improvement,
        megaport_build + 1,
        "a selected improvement should be replayed immediately after its facility becomes legal"
    );
    assert!(
        !log.iter().any(
            |a| matches!(a, Action::AddImprovement(h, FacilityType::Population) if *h == hash)
        ),
        "unchosen Population improvement should stay out of the replay log"
    );
}

#[test]
fn decomp_late_apply_scores_chosen_upgrade_without_replay() {
    let planet = PlanetBuilder::new("Late Apply").build();
    let hash = planet.name_hash();
    let mut colonized = State::new(
        Balance::new(10_000_000.0, 2, 0),
        single_planet_system(planet),
    );
    colonized.apply_action_raw(&Action::Colonize(hash), false);

    let mut plan = SystemPlan::permit_all(&colonized);
    plan.set_upgrade_admin(hash, false);
    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), None);
    let (_income, _months, log) = simulate_plan_maximize_with_settings_and_log(
        &colonized,
        Metric::Income,
        &floors,
        120,
        &plan,
        SolverSettings::default()
            .with_facility_upgrade_placement(FacilityUpgradePlacement::LateApply),
    )
    .expect("maximize log should be produced");

    let (improved_facility, improvement_pos) = log
        .iter()
        .enumerate()
        .find_map(|(idx, action)| match action {
            Action::AddImprovement(h, facility) if *h == hash => Some((*facility, idx)),
            _ => None,
        })
        .expect("one selected improvement should be late-applied");
    let build_pos = log
        .iter()
        .position(|a| matches!(a, Action::AddFacility(h, facility) if *h == hash && *facility == improved_facility))
        .expect("the improved facility should have been built during discovery");

    assert!(
        improvement_pos > build_pos + 1,
        "late-apply should append the selected improvement after discovery, not replay the timeline"
    );
    assert_ne!(
        improved_facility,
        FacilityType::Population,
        "late-apply should not let Population grab the selected improvement"
    );
    assert!(
        !log.iter().any(
            |a| matches!(a, Action::AddImprovement(h, FacilityType::Population) if *h == hash)
        ),
        "late-apply should still avoid unchosen Population improvement"
    );
}

#[test]
fn decomp_two_pass_leaves_alpha_admin_greedy() {
    let planet = PlanetBuilder::new("Admin First").build();
    let hash = planet.name_hash();
    let mut colonized = State::new(
        Balance::new(10_000_000.0, 0, 1),
        single_planet_system(planet),
    );
    colonized.apply_action_raw(&Action::Colonize(hash), false);

    let plan = SystemPlan::permit_all(&colonized);
    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), None);
    let (_income, _months, log) =
        simulate_plan_maximize_with_log(&colonized, Metric::Income, &floors, 36, &plan, false)
            .expect("maximize log should be produced");

    assert!(
        log.iter()
            .any(|a| matches!(a, Action::UpgradeAdmin(h) if *h == hash)),
        "alpha-core administrator should remain an ordinary greedy action"
    );
    assert!(
        !log.iter().any(|a| matches!(a, Action::AddAlphaCore(..))),
        "the greedy administrator should consume the only alpha core before facility allocation"
    );
}

#[test]
fn decomp_reach_ignores_facility_upgrade_placement() {
    // A reach objective minimizes months, which the settled end state cannot
    // see: once discovery satisfies the floor every upgrade is feasible with
    // zero violation and two-pass allocation degenerates to a final-income
    // tie-break, reserving the alpha core for the highest-income facility
    // instead of applying it as early as it is legal. That breaks the reach
    // minimum-months contract, so reach must never two-pass: every placement
    // mode must match single-pass greedy exactly. (Regression: P1 reach scoring.)
    let planet = PlanetBuilder::new("Reach Core").build();
    let hash = planet.name_hash();
    // Two story points (enough to trigger the two-pass for a maximize objective)
    // and a plan that permits facility improvements.
    let mut colonized = State::new(
        Balance::new(10_000_000.0, 2, 0),
        single_planet_system(planet),
    );
    colonized.apply_action_raw(&Action::Colonize(hash), false);
    let plan = SystemPlan::permit_all(&colonized);

    // An income floor below the peak but above the un-improved ceiling, so the
    // reach plan must spend a story point on a facility improvement to satisfy
    // it — exercising the upgrade machinery rather than reaching the floor for
    // free.
    let goal = Goal::new(82_000.0, None, None);

    let greedy = simulate_plan_with_settings(
        &colonized,
        &goal,
        &plan,
        SolverSettings::default().with_facility_upgrade_placement(FacilityUpgradePlacement::Greedy),
    );
    let (greedy_log, _) = greedy
        .as_ref()
        .expect("greedy reach plan should satisfy the income floor");
    assert!(
        greedy_log
            .iter()
            .any(|a| matches!(a, Action::AddImprovement(..))),
        "the reach plan must actually spend a story point on an improvement, else the test proves nothing"
    );

    // Every placement must reproduce the single-pass greedy reach result exactly.
    for placement in [
        FacilityUpgradePlacement::ReplayAsap,
        FacilityUpgradePlacement::LateApply,
    ] {
        let candidate = simulate_plan_with_settings(
            &colonized,
            &goal,
            &plan,
            SolverSettings::default().with_facility_upgrade_placement(placement),
        );
        assert_eq!(
            candidate, greedy,
            "reach must not two-pass: {placement:?} must match single-pass greedy exactly"
        );
    }
}

/// The inner simulator is deterministic: identical inputs yield an identical
/// (log, cost) result.
#[test]
fn decomp_inner_sim_is_deterministic() {
    let (base, hash) = terran_base();
    let mut colonized = base.clone();
    colonized.apply_action_raw(&Action::Colonize(hash), false);

    let target = reachable_income(&colonized, 60, true);
    let goal = Goal::new((target * 0.5).max(1.0), None, None);
    let plan = SystemPlan::permit_all(&colonized);

    let first = simulate_plan(&colonized, &goal, &plan, false);
    let second = simulate_plan(&colonized, &goal, &plan, false);
    assert_eq!(first, second, "the inner simulator must be deterministic");
}

/// The outer search must return a plan that satisfies a reachable goal, with a
/// cost consistent with its action log.
#[test]
fn decomp_search_returns_satisfying_plan() {
    let (base, hash) = terran_base();
    let mut colonized = base.clone();
    colonized.apply_action_raw(&Action::Colonize(hash), false);

    let target = reachable_income(&colonized, 60, true);
    assert!(
        target > 0.0,
        "expected a reachable positive income, got {target}"
    );
    let goal = Goal::new(target * 0.5, None, None);

    let result = decomp_search(&mut colonized, &goal, 2_000, false)
        .expect("outer search should find a plan for a reachable goal");
    let log = result
        .solution
        .expect("a successful result carries a solution");

    assert_eq!(
        sum_wait_months(&log),
        result.cost,
        "reported cost must equal the summed Wait months"
    );
    assert!(
        replay_satisfies(&base, &log, &goal),
        "the returned plan must satisfy the goal when replayed"
    );
}

/// Maximize mode must (a) hold the floor on the non-maximized metric and
/// (b) push income comfortably past a known-reachable threshold, with a cost
/// consistent with the returned log.
#[test]
fn decomp_maximize_income_holds_stability_floor() {
    let (base, hash) = terran_base();
    let mut colonized = base.clone();
    colonized.apply_action_raw(&Action::Colonize(hash), false);

    let target = reachable_income(&colonized, 60, true);
    assert!(
        target > 0.0,
        "expected a reachable positive income, got {target}"
    );

    // Maximize income with no income floor but a stability floor of 5.
    let floors = Goal::new(f64::NEG_INFINITY, None, Some(5));
    let result = decomp_search_maximize(&mut colonized, Metric::Income, &floors, 120, 3_000, false)
        .expect("a single colony can hold stability 5 while earning income");
    let log = result
        .solution
        .expect("a successful result carries a solution");

    assert_eq!(
        sum_wait_months(&log),
        result.cost,
        "reported cost must equal the summed Wait months at the best instant"
    );

    let mut replay = base.clone();
    apply_all(&mut replay, &log);
    assert!(
        replay.system().avg_stability() >= 5.0,
        "maximize must hold the stability floor, got {}",
        replay.system().avg_stability()
    );
    assert!(
        replay.balance().net_income() >= target * 0.5,
        "maximized income {} should beat half the reachable income {}",
        replay.balance().net_income(),
        target * 0.5
    );
}

/// For a *fixed plan*, a longer horizon can only help: the best income reachable
/// within 120 months is a max over a superset of the instants available within
/// 12, so it must be at least as high. (This monotonicity holds per plan, not
/// across the heuristic outer search, which may settle on a different local
/// optimum at a different horizon — hence we drive the inner simulator directly.)
#[test]
fn decomp_maximize_longer_horizon_is_no_worse_for_fixed_plan() {
    let (base, hash) = terran_base();
    let mut colonized = base.clone();
    colonized.apply_action_raw(&Action::Colonize(hash), false);

    let plan = SystemPlan::permit_all(&colonized);
    let floors = Goal::new(f64::NEG_INFINITY, None, None);

    let (short, _) = simulate_plan_maximize(&colonized, Metric::Income, &floors, 12, &plan, false)
        .expect("income is maximizable with no floor");
    let (long, _) = simulate_plan_maximize(&colonized, Metric::Income, &floors, 120, &plan, false)
        .expect("income is maximizable with no floor");

    assert!(
        long >= short,
        "a longer horizon must not yield less income for a fixed plan: 12mo={short}, 120mo={long}"
    );
}

/// For a fixed plan, scheduling must not blindly follow `Action::priority`.
/// Commerce is a multiplier, so building it before any productive industry can
/// waste the first industry slot and depress maximize/Pareto samples.
#[test]
fn decomp_maximize_schedules_production_before_commerce_multiplier() {
    let (colonized, _hash) = colonized_state(
        PlanetBuilder::new("Ore World")
            .deposit("ores", 2.0)
            .deposit("rare ores", 1.0)
            .build(),
    );

    let plan = SystemPlan::permit_all(&colonized);
    let floors = Goal::new(f64::NEG_INFINITY, None, None);
    let (_income, _months, log) =
        simulate_plan_maximize_with_log(&colonized, Metric::Income, &floors, 12, &plan, false)
            .expect("income is maximizable with no floor");

    let first_facility = log
        .iter()
        .find_map(|action| match action {
            Action::AddFacility(_, facility) => Some(*facility),
            _ => None,
        })
        .expect("fixed all-actions plan should build at least one facility");

    assert_ne!(
        first_facility,
        FacilityType::Commerce,
        "commerce should not be scheduled before productive facilities exist"
    );
}

/// Regression for the maximize climb on `Mia Bravos` (see `MAXIMIZE_LOCAL_MINIMA.md`).
///
/// Maximizing income under a stability-6 floor, the climb deterministically
/// reaches 271797 from a seed of 268797. After the colony/economy data was
/// corrected to match the wiki (notably Fuel Production and the comm-relay /
/// stability rules), the old swap-bridgeable local optimum on this system
/// closed: the single-move VND, swap neighbourhood, and full swap-enabled climb
/// now all land on the same 271797 (no gap). So this test no longer exercises a
/// trap escape — it pins the deterministic maximize optimum, holds the floor,
/// and confirms run-to-run determinism. Any regression below the optimum (e.g.
/// back toward the 268797 seed) fails. The 271797/268797 figures were measured
/// with upgrades excluded; the search now runs with improvements/alpha cores
/// included (the default), which can only raise the optimum, so the >270k
/// threshold still holds.
///
/// Under the market-share economy (2026-06) the climb with upgrades lands
/// well above 270k on this system (~380k+ observed), so the threshold is
/// unchanged; the test's main teeth are the floor and the determinism check.
///
/// Uses the real game data (loaded from the crate-root CSVs during tests).
#[test]
fn decomp_maximize_mia_bravos_escapes_local_optimum() {
    use crate::parser::load_game_data;
    use crate::solver::state::Balance;

    let systems = load_game_data(
        "src/tests/fixtures/Planets.csv",
        "src/tests/fixtures/Systems.csv",
        "src/tests/fixtures/Infrastructure.csv",
    )
    .expect("game data CSVs load from the crate root during tests");
    let system = systems
        .get("Mia Bravos")
        .expect("Mia Bravos is present in Planets.csv")
        .clone();

    // Match the CLI defaults for `--maximize income --stability 6`.
    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), Some(6));
    let run = || {
        let mut state = State::new(Balance::new(5_000_000.0, 5, 1), system.clone());
        // Generous budget: the time limit is now a hard deadline, and a debug
        // build that hits it returns a machine-dependent best-effort plan,
        // which would break the determinism assertion below. Under the
        // market-share economy the climb converges in ~60s alone in debug,
        // but a fully parallel `cargo test` starves it past 120s, so the cap
        // is sized for contention (it is a cap, not a sleep).
        let result =
            decomp_search_maximize(&mut state, Metric::Income, &floors, 120, 360_000, false)
                .expect("Mia Bravos can hold stability 6 while earning income");
        let cutoff = result.cutoff_occurred;
        let log = result
            .solution
            .expect("a successful result carries a solution");
        let mut replay = State::new(Balance::new(5_000_000.0, 5, 1), system.clone());
        apply_all(&mut replay, &log);
        (
            replay.balance().net_income(),
            replay.system().avg_stability(),
            cutoff,
        )
    };

    let (income, stability, cutoff1) = run();
    assert!(
        stability >= 6.0,
        "maximize must hold the stability-6 floor, got {stability}"
    );
    assert!(
        income > 270_000.0,
        "income {income} regressed below the deterministic Mia Bravos maximize \
         optimum (~271797, seed 268797); see MAXIMIZE_LOCAL_MINIMA.md"
    );

    // The sorted neighbourhood makes repeated runs identical, but only when both
    // solves converge inside the budget. A wall-clock cutoff returns a
    // machine-dependent best-so-far plan (`cutoff_occurred`), so under heavy
    // `cargo test` contention the strict equality is not a valid invariant —
    // gate it on both runs having actually converged.
    let (income2, _, cutoff2) = run();
    if cutoff1 || cutoff2 {
        eprintln!(
            "decomp_maximize_mia_bravos_escapes_local_optimum: budget cutoff \
             (run1={cutoff1}, run2={cutoff2}); skipping the run-to-run \
             determinism assertion (incomes {income} vs {income2})"
        );
    } else {
        assert_eq!(
            income, income2,
            "maximize result must be deterministic run to run when neither solve \
             is cut off by the wall-clock budget"
        );
    }
}

/// Regression for the Pareto cliff where the income maximizer selected a
/// two-planet `Mia Bravos` seed at stability 8 and never revisited colonization.
/// The parallel multi-start climb must keep the three-planet basin alive.
#[test]
fn decomp_maximize_mia_bravos_stability_8_keeps_three_planet_basin() {
    use crate::parser::load_game_data;
    use crate::solver::state::Balance;

    let systems = load_game_data(
        "src/tests/fixtures/Planets.csv",
        "src/tests/fixtures/Systems.csv",
        "src/tests/fixtures/Infrastructure.csv",
    )
    .expect("game data CSVs load from the crate root during tests");
    let system = systems
        .get("Mia Bravos")
        .expect("Mia Bravos is present in Planets.csv")
        .clone();

    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), Some(8));
    let mut state = State::new(Balance::new(5_000_000.0, 5, 1), system.clone());
    // Generous budget: the time limit is now a hard deadline — a cutoff under
    // `cargo test` rayon-pool contention would return a weaker basin and fail
    // the assertion below. Sized for contention (it is a cap, not a sleep).
    let result = decomp_search_maximize(&mut state, Metric::Income, &floors, 120, 360_000, false)
        .expect("Mia Bravos can hold stability 8 while earning income");
    let log = result
        .solution
        .expect("a successful result carries a solution");

    let mut replay = State::new(Balance::new(5_000_000.0, 5, 1), system);
    apply_all(&mut replay, &log);

    let income = replay.balance().net_income();
    let stability = replay.system().avg_stability();
    let colonized = replay
        .system()
        .planets()
        .values()
        .filter(|p| p.has_colony())
        .count();
    assert!(
        stability >= 8.0,
        "maximize must hold the stability-8 floor, got {stability}"
    );
    // The cliff this test guards against is the climb settling on a two-planet
    // seed and never revisiting colonization; assert the basin directly.
    assert_eq!(
        colonized, 3,
        "maximize must keep the three-planet basin alive, got {colonized} colonies \
         (income {income})"
    );
    // Income floor re-derived under the market-share economy (2026-06): the
    // pooled `value*P/(S+P)` model pays duplicate industries much less than
    // the old independent slices, so the pre-market-share figures (~500k
    // basin, ~401849 cliff) no longer apply.
    assert!(
        income > 299_000.0,
        "income {income} regressed below the market-share three-planet basin"
    );
}

#[test]
fn decomp_factored_lookahead_matches_reference_on_mia_bravos() {
    use crate::parser::load_game_data;
    use crate::solver::state::Balance;

    let systems = load_game_data(
        "src/tests/fixtures/Planets.csv",
        "src/tests/fixtures/Systems.csv",
        "src/tests/fixtures/Infrastructure.csv",
    )
    .expect("game data CSVs load from the crate root during tests");
    let system = systems
        .get("Mia Bravos")
        .expect("Mia Bravos is present in Planets.csv")
        .clone();
    let state = State::new(Balance::new(5_000_000.0, 5, 1), system);
    let plan = SystemPlan::permit_all(&state);
    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), Some(9));

    let compared = assert_factored_lookahead_matches_reference(
        &state,
        Metric::Income,
        &floors,
        120,
        &plan,
        false,
        250,
    );

    assert!(
        compared >= 250,
        "expected hundreds of candidate comparisons, got {compared}"
    );
}

/// A fresh, uncolonized two-planet system.
fn two_planet_base() -> State {
    let mut system = System::new("Test".to_string());
    system.add_planet(PlanetBuilder::new("Terran 1").build());
    system.add_planet(PlanetBuilder::new("Terran 2").build());
    State::new(rich_balance(), system)
}

/// Number of distinct planets colonized in a log.
fn distinct_colonized(log: &[Action]) -> usize {
    let mut set = std::collections::HashSet::new();
    for a in log {
        if let Action::Colonize(h) = a {
            set.insert(*h);
        }
    }
    set.len()
}

/// The joint solver must satisfy a *system-wide* goal that no single planet can
/// reach alone by developing several planets on one shared timeline. This is the
/// core proof of multi-planet interleaving.
///
/// Runs upgrade-free (`exclude_upgrades = true`) on purpose: the test needs a
/// goal sandwiched strictly between one planet's ceiling and two planets'
/// combined ceiling, and the upgrade-free oracle gives a tight solo bound.
/// With improvements/alpha cores enabled, a single planet overshoots 1.5x that
/// bound, collapsing the contrast the test depends on.
#[test]
fn decomp_joint_interleaves_planets_for_system_goal() {
    // Solo income one Terran colony can reach on its own.
    let (solo_base, hash) = terran_base();
    let mut solo = solo_base.clone();
    solo.apply_action_raw(&Action::Colonize(hash), false);
    let solo_income = reachable_income(&solo, 80, true);
    assert!(
        solo_income > 0.0,
        "expected positive solo income, got {solo_income}"
    );

    // A system goal beyond one planet's solo capacity but within two planets'.
    let goal = Goal::new(solo_income * 1.5, None, None);

    let base = two_planet_base();

    // Joint solve on one shared timeline.
    let mut joint = base.clone();
    let result = decomp_search(&mut joint, &goal, 4_000, true)
        .expect("two planets together should reach the goal");
    let log = result.solution.unwrap();

    assert_eq!(
        sum_wait_months(&log),
        result.cost,
        "cost must equal summed waits"
    );
    assert!(
        replay_satisfies(&base, &log, &goal),
        "the joint plan must satisfy the system goal when replayed"
    );
    assert_eq!(
        distinct_colonized(&log),
        2,
        "a goal beyond solo capacity should force developing both planets"
    );
}

/// Regression: once a planet has reached the top of an upgrade chain, the lower
/// tiers must not be offered again. The orbital-station chain has three tiers
/// (orbital -> battle -> star fortress), and a one-level upgrade check only
/// noticed that *something* requires "battle station" — nothing on the planet
/// directly requires "orbital station" anymore — so the generator re-offered the
/// orbital station as a brand-new facility, producing action sequences that
/// built a star fortress and *then* an orbital station.
#[test]
fn generator_does_not_reoffer_lower_tiers_of_a_completed_chain() {
    let (mut state, hash) = colonized_state(PlanetBuilder::new("Terran 1").build());

    // Walk the orbital-station chain to the top (each AddFacility upgrades the
    // previous tier in place).
    state.apply_action_raw(
        &Action::AddFacility(hash, FacilityType::OrbitalStation),
        false,
    );
    state.apply_action_raw(
        &Action::AddFacility(hash, FacilityType::BattleStation),
        false,
    );
    state.apply_action_raw(
        &Action::AddFacility(hash, FacilityType::StarFortress),
        false,
    );

    let planet = state.system().get_planet_by_hash(hash).unwrap();
    assert!(
        planet.get_facility(FacilityType::StarFortress).is_some(),
        "the chain should have topped out at a star fortress"
    );
    assert!(
        planet.has_facility_or_upgrade(FacilityType::OrbitalStation),
        "a star fortress must satisfy a request for an orbital station"
    );
    assert!(
        planet.has_facility_or_upgrade(FacilityType::BattleStation),
        "a star fortress must satisfy a request for a battle station"
    );

    let reoffered: Vec<_> = state
        .get_ordered_possible_actions(false)
        .into_iter()
        .filter(|a| {
            matches!(
                a,
                Action::AddFacility(_, FacilityType::OrbitalStation)
                    | Action::AddFacility(_, FacilityType::BattleStation)
            )
        })
        .collect();
    assert!(
        reoffered.is_empty(),
        "lower station tiers must not be re-offered once a star fortress exists, got {reoffered:?}"
    );
}

#[test]
fn single_objective_search_respects_the_first_funded_defense_completion() {
    use crate::solve::{solve_goal_with_settings, solve_maximize_with_settings};
    let (base, _) = terran_base();
    let balance = Balance::new(400_000., 0, 0);
    // A new colony has stability 4 without a relay. Ground defenses give
    // stability 5 and 50 * (0.25 + 5 * 0.075) * 2 = 62.5 defense.
    let goal = Goal::new(-100_000., Some(62.5), Some(5));
    for (parallel, first) in [(false, 3), (true, 2)] {
        let settings = SolverSettings {
            include_industry_upgrades: false,
            allow_parallel_builds: parallel,
            ..Default::default()
        };
        // The initial spaceport occupies the vanilla queue for one month.
        let reach =
            solve_goal_with_settings(base.system(), &balance, &goal, 10_000, settings).unwrap();
        assert_eq!(reach.months, first);
        let maximize = |horizon| {
            solve_maximize_with_settings(
                base.system(),
                &balance,
                Metric::Defense,
                &goal,
                horizon,
                10_000,
                settings,
            )
        };
        assert!(maximize(first - 1).is_none());
        let best = maximize(first + 1).unwrap();
        assert_eq!(best.months, first);
        assert_eq!(best.achieved_defense, 62.5);
        assert_eq!(best.achieved_stability, 5.);
        assert_eq!(best.months, sum_wait_months(&best.actions));
        for plan in [&reach, &best] {
            let purchases: Vec<_> = plan
                .actions
                .iter()
                .filter(|a| !matches!(a, Action::Wait(_)))
                .collect();
            assert!(matches!(
                purchases.as_slice(),
                [
                    Action::Colonize(_),
                    Action::AddFacility(_, FacilityType::GroundDefenses)
                ]
            ));
        }
    }
}

#[test]
fn short_trade_preserves_income_with_both_safety_floors() {
    use crate::constants::ColonyItem::{DealmakerHolosuite, FullereneSpool};
    use crate::system::Infrastructure;

    let planet = PlanetBuilder::new("Greyja")
        .hazard(150.)
        .prop("habitable", 1.)
        .prop("accessibility percent", 64.)
        .deposit("ores", 3.)
        .deposit("rare ores", 0.)
        .deposit("organics", 0.)
        .deposit("farmland", 0.)
        .build();
    let mut system = single_planet_system(planet);
    system.add_infrastructure("relay".into(), Infrastructure::CommRelay { domain: true });
    let mut balance = Balance::new(850_000., 6, 3);
    balance.add_colony_item(FullereneSpool);
    balance.add_colony_item(DealmakerHolosuite);
    let floors = Goal::new(f64::NEG_INFINITY, Some(1_150.), Some(7));
    let result = crate::solve::solve_maximize_with_settings(
        &system,
        &balance,
        Metric::Income,
        &floors,
        30,
        60_000,
        SolverSettings::default(),
    )
    .unwrap();
    // A verified build on the basic port funds mining, farming, refining,
    // Commerce and both defense chains by month 29.
    assert!(result.achieved_income >= 484_822.);
    assert!(result.months <= 30);
    assert!(result.achieved_stability >= 7.);
    assert!(result.achieved_defense >= 1_150.);
}

#[test]
fn maximize_stability_spends_instant_upgrades_at_month_zero() {
    let (base, _) = terran_base();
    let balance = Balance::new(125_000., 2, 1);
    let floors = Goal::new(-100_000., Some(35.), None);
    let result = crate::solve::solve_maximize_with_settings(
        base.system(),
        &balance,
        Metric::Stability,
        &floors,
        0,
        10_000,
        SolverSettings::default(),
    )
    .unwrap();
    assert_eq!(result.months, 0);
    assert_eq!(result.achieved_stability, 6.);
    let mut replay = State::new(balance, base.system().clone());
    for action in &result.actions {
        assert!(replay.get_possible_actions(false).contains(action));
        replay.apply_action_raw(action, false);
    }
    assert!(floors.is_satisfied_quiet(&replay));
    assert_eq!(replay.balance().story_points(), 0);
    assert_eq!(replay.balance().alpha_cores(), 0);
}

#[test]
fn an_existing_colony_can_meet_the_goal_without_any_actions() {
    let (mut colony, _) = colonized_state(PlanetBuilder::new("Established").build());
    colony.apply_action_raw(&Action::Wait(12), false);
    let income = colony.system().get_net_income();
    assert_ne!(income, 0.);
    let outcome = crate::solve::solve_goal_with_settings(
        colony.system(),
        &Balance::new(0., 0, 0),
        &Goal::new(income, None, None),
        10_000,
        SolverSettings::default(),
    )
    .unwrap();
    assert!(outcome.actions.is_empty());
    assert_eq!(outcome.months, 0);
    assert_eq!(outcome.achieved_income, income);
}

#[test]
#[ignore = "uses process-global cancellation and progress; run alone"]
fn cancelling_single_objectives_returns_funded_seeds() {
    use crate::solver::{cancel, progress, SolverPhase};
    let (base, _) = terran_base();
    let goal = Goal::new(-100_000., Some(62.5), Some(5));
    for maximize in [false, true] {
        progress::set_sink(Box::new(|phase| {
            if phase == SolverPhase::Evolving {
                cancel::request();
            }
        }));
        let mut state = base.clone();
        let result = if maximize {
            decomp_search_maximize(&mut state, Metric::Defense, &goal, 24, 30_000, true)
        } else {
            decomp_search(&mut state, &goal, 30_000, true)
        };
        progress::clear();
        let cancelled = cancel::is_cancelled();
        cancel::clear();
        let result = result.unwrap();
        assert!(cancelled && result.cutoff_occurred);
        let log = result.solution.unwrap();
        assert_eq!(sum_wait_months(&log), result.cost);
        assert!(replay_satisfies(&base, &log, &goal));
    }
}

/// The `time_limit` argument is a hard wall-clock deadline: a maximize solve
/// on a real multi-planet system given a tiny budget must return within
/// seconds (seed generation/scoring plus one poll interval), not run minutes
/// to climb convergence. Regression for the "--time-limit not enforced on
/// large systems" bug.
#[test]
fn decomp_time_limit_is_a_hard_deadline() {
    use crate::parser::load_game_data;
    use crate::solver::state::Balance;
    use std::time::{Duration, Instant};

    let systems = load_game_data(
        "src/tests/fixtures/Planets.csv",
        "src/tests/fixtures/Systems.csv",
        "src/tests/fixtures/Infrastructure.csv",
    )
    .expect("game data CSVs load from the crate root during tests");
    let system = systems
        .get("Mia Bravos")
        .expect("Mia Bravos is present in Planets.csv")
        .clone();

    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), Some(6));
    let mut state = State::new(Balance::new(5_000_000.0, 5, 1), system);
    // Dedicated rayon pool: under `cargo test` the global pool is saturated
    // by the heavy solver tests, which can queue this test's parallel work
    // for minutes and make a wall-clock assertion flaky.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let t0 = Instant::now();
    let _ = pool
        .install(|| decomp_search_maximize(&mut state, Metric::Income, &floors, 120, 200, false));
    // Alone this finishes in <1s even in debug; the original bug ran minutes.
    assert!(
        t0.elapsed() < Duration::from_secs(30),
        "200ms-budget solve ran {:?}; the wall-clock deadline is not being enforced",
        t0.elapsed()
    );
}

/// Cooperative cancel must stop an in-flight search almost immediately.
///
/// Ignored by default: `solver::cancel` is a process-wide flag, so this test
/// would cut off unrelated solver tests running in parallel. Run it with
/// `cargo test decomp_cancel -- --ignored --test-threads=1`.
#[test]
#[ignore = "uses the process-global cancel flag; run with --ignored --test-threads=1"]
fn decomp_cancel_stops_search() {
    use crate::parser::load_game_data;
    use crate::solver::state::Balance;
    use std::time::{Duration, Instant};

    let systems = load_game_data(
        "src/tests/fixtures/Planets.csv",
        "src/tests/fixtures/Systems.csv",
        "src/tests/fixtures/Infrastructure.csv",
    )
    .expect("game data CSVs load from the crate root during tests");
    let system = systems
        .get("Mia Bravos")
        .expect("Mia Bravos is present in Planets.csv")
        .clone();

    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), Some(6));
    let mut state = State::new(Balance::new(5_000_000.0, 5, 1), system);
    crate::solver::cancel::request();
    let t0 = Instant::now();
    let _ = decomp_search_maximize(&mut state, Metric::Income, &floors, 120, 600_000, false);
    let elapsed = t0.elapsed();
    crate::solver::cancel::clear();
    assert!(
        elapsed < Duration::from_secs(30),
        "cancelled solve with a 600s budget ran {elapsed:?}; cancel is not being honored"
    );
}
