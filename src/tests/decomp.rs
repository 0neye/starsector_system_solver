//! Event progression and climb cache behavior at the deadline.

use super::*;

fn test_state() -> State {
    let mut system = crate::system::System::new("Cutoff".to_string());
    system.add_planet(Planet::new(
        "Test".to_string(),
        FxHashMap::from_iter([
            ("hazard percent".to_string(), 100.0),
            ("ores".to_string(), 2.0),
        ]),
    ));
    State::new(crate::solver::Balance::new(10_000_000.0, 5, 5), system)
}

#[test]
fn event_wait_stops_at_completion_and_round_trips() {
    let mut state = test_state();
    let h = *state.system().planets().keys().next().unwrap();
    state.apply_action_raw(&Action::Colonize(h), false);
    state.apply_action_raw(&Action::Wait(1), false);
    state.apply_action_raw(&Action::AddFacility(h, FacilityType::GroundDefenses), false);
    let before = state.clone();
    let mut monthly = before.clone();
    for _ in 0..2 {
        monthly.apply_action_raw(&Action::Wait(1), false);
    }
    let mut schedule = Vec::new();
    assert_eq!(state.commit_until_change(12, &mut schedule), 2);
    assert_eq!(state.get_deep_hash(), monthly.get_deep_hash());
    assert!(state.action_log().is_empty());
    assert_eq!(schedule.pop(), Some(Action::Wait(2)));
    assert_eq!(&schedule, before.action_log());

    let mut replay = before.clone();
    replay.apply_action_raw(&Action::Wait(2), false);
    assert_eq!(replay.get_deep_hash(), state.get_deep_hash());
    replay.undo_last_action(false);
    assert_eq!(replay.get_deep_hash(), before.get_deep_hash());
}

#[test]
fn expired_batch_keeps_cached_scores_without_evaluating_misses() {
    let state = test_state();
    let floors = Goal::new(f64::NEG_INFINITY, None, None);
    let objective = Objective::Maximize {
        metric: Metric::Income,
        floors: &floors,
        horizon_months: 12,
    };
    let settings = SolverSettings::default();
    let cache = Mutex::new(FxHashMap::default());
    let cached_plan = SystemPlan::permit_all(&state);
    let cached_score = run_plan_cached(&state, &objective, &cached_plan, settings, &cache);
    let scores = score_plans(
        &state,
        &objective,
        settings,
        &cache,
        vec![SystemPlan::default(), cached_plan.clone()],
        Instant::now(),
        Duration::ZERO,
    );

    assert_eq!(
        cache.lock().unwrap().len(),
        1,
        "expired misses must not run"
    );
    assert_eq!(scores.len(), 1);
    assert_eq!(plan_key(&scores[0].0), plan_key(&cached_plan));
    assert_eq!(scores[0].1.log, cached_score.log);
    assert_eq!(scores[0].1.value, cached_score.value);
}
