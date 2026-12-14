use crate::solver::decomp::{decomp_search_maximize_seeded, SystemPlan};
use crate::solver::goal::{Goal, Metric};
use crate::solver::state::{Action, Balance, State};
use crate::solver::{progress, SolverPhase, SolverSettings};
use crate::system::System;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontierKind {
    Stability,
    Defense,
}

impl FrontierKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FrontierKind::Stability => "stability",
            FrontierKind::Defense => "defense",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParetoPoint {
    pub kind: FrontierKind,
    pub floor: f64,
    pub income: f64,
    pub stability: f64,
    pub defense: f64,
    pub months: i32,
    pub actions: Vec<Action>,
}

impl ParetoPoint {
    fn frontier_x(&self) -> f64 {
        match self.kind {
            FrontierKind::Stability => self.stability,
            FrontierKind::Defense => self.defense,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ParetoSolve {
    pub stability_frontier: Vec<ParetoPoint>,
    pub defense_frontier: Vec<ParetoPoint>,
    pub stability_auc: f64,
    pub defense_auc: f64,
    pub score: f64,
    pub recommendation: Option<ParetoPoint>,
}

impl ParetoSolve {
    pub fn points(&self) -> impl Iterator<Item = &ParetoPoint> {
        self.stability_frontier.iter().chain(&self.defense_frontier)
    }

    pub fn peak_income(&self) -> f64 {
        self.points().map(|p| p.income).fold(0.0, f64::max)
    }

    /// Keep the score's frontier weights, dividing each plan's contribution
    /// by its own elapsed years. Instant plans use one simulation month.
    pub fn score_per_year(&self) -> f64 {
        let annual = |p: &ParetoPoint| p.income * 12.0 / f64::from(p.months.max(1));
        combined_score(
            normalized_auc(&self.stability_frontier, FrontierKind::Stability, annual),
            normalized_auc(&self.defense_frontier, FrontierKind::Defense, annual),
        )
    }
}

pub(crate) const STABILITY_FLOORS: [i32; 6] = [5, 6, 7, 8, 9, 10];
pub(crate) const DEFENSE_FLOORS: [f64; 5] = [0.0, 250.0, 500.0, 750.0, 1000.0];
const SCORE_INCOME_UNIT: f64 = 1_000.0;

pub fn solve_pareto(
    system: &System,
    balance: &Balance,
    horizon: i32,
    time_limit: u32,
    include_industry_upgrades: bool,
) -> ParetoSolve {
    solve_pareto_with_settings(
        system,
        balance,
        horizon,
        time_limit,
        SolverSettings::legacy(include_industry_upgrades),
    )
}

/// Search every stability and defense target with one wall-clock budget.
/// The explicit climb and placement experiments solve targets individually.
pub fn solve_pareto_with_settings(
    system: &System,
    balance: &Balance,
    horizon: i32,
    time_limit: u32,
    settings: SolverSettings,
) -> ParetoSolve {
    assemble_solve(solve_samples(
        system, balance, horizon, time_limit, settings,
    ))
}

pub(crate) fn solve_samples(
    system: &System,
    balance: &Balance,
    horizon: i32,
    time_limit: u32,
    settings: SolverSettings,
) -> Vec<ParetoPoint> {
    if settings.uses_schedule_search() {
        return super::decomp::frontier::search(system, balance, horizon, time_limit, settings);
    }
    let mut samples = Vec::new();

    let mut stability_warm = None;
    let first_stability = STABILITY_FLOORS[0];
    let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), Some(first_stability));
    if let Some(point) = measure_point_chained(
        system,
        balance,
        FrontierKind::Stability,
        first_stability as f64,
        &floors,
        horizon,
        time_limit,
        settings,
        &mut stability_warm,
    ) {
        samples.push(point);
    }
    let defense_initial_warm = stability_warm.clone();

    let stability_system = system.clone();
    let stability_balance = balance.clone();
    let defense_system = system.clone();
    let defense_balance = balance.clone();
    let (mut stability_tail, mut defense_samples) = std::thread::scope(|scope| {
        let stability_handle = scope.spawn(move || {
            crate::cpu_affinity::prefer_performance_cores();

            let mut stability_warm = stability_warm;
            let mut points = Vec::new();
            for stability in STABILITY_FLOORS.iter().copied().skip(1) {
                if crate::solver::cancel::is_cancelled() {
                    break;
                }
                let floors = Goal::new(f64::NEG_INFINITY, Some(0.0), Some(stability));
                if let Some(point) = measure_point_chained(
                    &stability_system,
                    &stability_balance,
                    FrontierKind::Stability,
                    stability as f64,
                    &floors,
                    horizon,
                    time_limit,
                    settings,
                    &mut stability_warm,
                ) {
                    points.push(point);
                }
            }
            points
        });

        let defense_handle = scope.spawn(move || {
            crate::cpu_affinity::prefer_performance_cores();

            let mut points = Vec::new();
            let mut defense_warm = defense_initial_warm;
            for defense in DEFENSE_FLOORS {
                if crate::solver::cancel::is_cancelled() {
                    break;
                }
                let floors = Goal::new(f64::NEG_INFINITY, Some(defense), Some(0));
                if let Some(point) = measure_point_chained(
                    &defense_system,
                    &defense_balance,
                    FrontierKind::Defense,
                    defense,
                    &floors,
                    horizon,
                    time_limit,
                    settings,
                    &mut defense_warm,
                ) {
                    points.push(point);
                }
            }
            points
        });

        (
            stability_handle.join().expect("stability chain panicked"),
            defense_handle.join().expect("defense chain panicked"),
        )
    });

    samples.append(&mut stability_tail);
    samples.append(&mut defense_samples);

    samples
}

/// Ranking and full search use the same frontier filtering and area calculation.
pub(crate) fn assemble_solve(samples: Vec<ParetoPoint>) -> ParetoSolve {
    let (stability, defense) = samples
        .into_iter()
        .partition(|p| p.kind == FrontierKind::Stability);
    let stability_frontier = pareto_frontier(stability);
    let defense_frontier = pareto_frontier(defense);

    let stability_auc = normalized_auc(&stability_frontier, FrontierKind::Stability, |p| p.income);
    let defense_auc = normalized_auc(&defense_frontier, FrontierKind::Defense, |p| p.income);
    let score = combined_score(stability_auc, defense_auc);
    let recommendation = recommend_tradeoff(&stability_frontier, &defense_frontier);

    ParetoSolve {
        stability_frontier,
        defense_frontier,
        stability_auc,
        defense_auc,
        score,
        recommendation,
    }
}

#[allow(clippy::too_many_arguments)] // mirrors measure_point_seeded
pub(crate) fn measure_point_chained(
    system: &System,
    balance: &Balance,
    kind: FrontierKind,
    floor: f64,
    floors: &Goal,
    horizon: i32,
    time_limit: u32,
    settings: SolverSettings,
    warm: &mut Option<SystemPlan>,
) -> Option<ParetoPoint> {
    measure_point_seeded(
        system,
        balance,
        kind,
        floor,
        floors,
        horizon,
        time_limit,
        settings,
        warm,
        &[],
    )
}

/// [`measure_point_chained`] plus caller-supplied seed plans beyond the chain's
/// warm plan. The bound sweep cross-seeds each credit-relaxed solve with the
/// same floor's real-budget plan (feasible and no worse under relaxed credits),
/// so `bound >= greedy` holds by construction instead of relying on the relaxed
/// climb to rediscover what the greedy already found.
#[allow(clippy::too_many_arguments)] // mirrors measure_point_chained
pub(crate) fn measure_point_seeded(
    system: &System,
    balance: &Balance,
    kind: FrontierKind,
    floor: f64,
    floors: &Goal,
    horizon: i32,
    time_limit: u32,
    settings: SolverSettings,
    warm: &mut Option<SystemPlan>,
    extra_seeds: &[SystemPlan],
) -> Option<ParetoPoint> {
    let mut state = State::new(balance.clone(), system.clone());
    let base = state.clone();
    let mut seeds: Vec<SystemPlan> = warm.iter().cloned().collect();
    seeds.extend(extra_seeds.iter().cloned());
    let (result, best_plan) = decomp_search_maximize_seeded(
        &mut state,
        Metric::Income,
        floors,
        horizon,
        time_limit,
        settings,
        &seeds,
    );
    *warm = best_plan;
    let result = result?;
    let actions = result.solution.unwrap_or_default();

    progress::emit(SolverPhase::Replaying);
    let mut replay = base;
    for action in &actions {
        replay.apply_action_raw(action, false);
    }

    Some(ParetoPoint {
        kind,
        floor,
        income: replay.balance().net_income(),
        stability: replay.system().avg_stability(),
        defense: replay.system().avg_ground_defense(),
        months: result.cost,
        actions,
    })
}

fn pareto_frontier(points: Vec<ParetoPoint>) -> Vec<ParetoPoint> {
    let mut frontier: Vec<ParetoPoint> = points
        .iter()
        .filter(|candidate| {
            !points.iter().any(|other| {
                other.kind == candidate.kind
                    && other.frontier_x() >= candidate.frontier_x()
                    && other.income >= candidate.income
                    && (other.frontier_x() > candidate.frontier_x()
                        || other.income > candidate.income)
            })
        })
        .cloned()
        .collect();

    frontier.sort_by(|a, b| {
        a.frontier_x()
            .total_cmp(&b.frontier_x())
            .then_with(|| b.income.total_cmp(&a.income))
            .then_with(|| a.months.cmp(&b.months))
    });

    // The dominated-filter above leaves at most one income per x (a higher-income
    // same-x point would have dominated the other), so any same-x survivors are
    // exact income ties. The sort already orders the min-months one first, so
    // keep the first of each (kind, x) group.
    frontier.dedup_by(|a, b| a.kind == b.kind && a.frontier_x() == b.frontier_x());

    frontier
}

fn combined_score(stability_auc: f64, defense_auc: f64) -> f64 {
    ((stability_auc + defense_auc) / 2.0) / SCORE_INCOME_UNIT
}

fn normalized_auc(
    frontier: &[ParetoPoint],
    kind: FrontierKind,
    value: impl Fn(&ParetoPoint) -> f64,
) -> f64 {
    let (min_x, max_x) = frontier_bounds(kind);
    let span = max_x - min_x;
    if span <= 0.0 {
        return 0.0;
    }

    raw_auc(frontier, min_x, max_x, value) / span
}

fn raw_auc(
    frontier: &[ParetoPoint],
    min_x: f64,
    max_x: f64,
    value: impl Fn(&ParetoPoint) -> f64,
) -> f64 {
    // The first frontier point's plan is feasible at every looser floor with
    // the same income, so the curve extends flat from min_x to that point.
    // Without this strip, two equal-income plans score differently purely by
    // the achieved metric of the unconstrained optimum (an artifact that made
    // rank/full ratios incomparable across systems). No flat-right analogue:
    // beyond the last achieved x feasibility is unknown, so it stays zero.
    let left = frontier.first().map_or(0.0, |first| {
        let x0 = first.frontier_x().clamp(min_x, max_x);
        (x0 - min_x).max(0.0) * value(first).max(0.0)
    });
    left + frontier
        .windows(2)
        .map(|pair| {
            let x0 = pair[0].frontier_x().clamp(min_x, max_x);
            let x1 = pair[1].frontier_x().clamp(min_x, max_x);
            let y0 = value(&pair[0]).max(0.0);
            let y1 = value(&pair[1]).max(0.0);
            (x1 - x0).max(0.0) * (y0 + y1) / 2.0
        })
        .sum::<f64>()
}

fn frontier_bounds(kind: FrontierKind) -> (f64, f64) {
    match kind {
        FrontierKind::Stability => (
            STABILITY_FLOORS[0] as f64,
            STABILITY_FLOORS[STABILITY_FLOORS.len() - 1] as f64,
        ),
        FrontierKind::Defense => (DEFENSE_FLOORS[0], DEFENSE_FLOORS[DEFENSE_FLOORS.len() - 1]),
    }
}

fn recommend_tradeoff(
    stability_frontier: &[ParetoPoint],
    defense_frontier: &[ParetoPoint],
) -> Option<ParetoPoint> {
    let all: Vec<&ParetoPoint> = stability_frontier
        .iter()
        .chain(defense_frontier.iter())
        .collect();

    let max_income = all
        .iter()
        .map(|p| p.income.max(0.0))
        .fold(0.0_f64, f64::max);
    let max_stability = all.iter().map(|p| p.stability).fold(0.0_f64, f64::max);
    let max_defense = all.iter().map(|p| p.defense).fold(0.0_f64, f64::max);

    all.into_iter()
        .max_by(|a, b| {
            let score_a = balanced_point_score(a, max_income, max_stability, max_defense);
            let score_b = balanced_point_score(b, max_income, max_stability, max_defense);
            score_a
                .total_cmp(&score_b)
                .then_with(|| a.income.total_cmp(&b.income))
                .then_with(|| b.months.cmp(&a.months))
        })
        .cloned()
}

fn balanced_point_score(
    point: &ParetoPoint,
    max_income: f64,
    max_stability: f64,
    max_defense: f64,
) -> f64 {
    let income = normalized(point.income.max(0.0), max_income);
    let stability = normalized(point.stability, max_stability);
    let defense = normalized(point.defense, max_defense);

    income * 0.5 + stability * 0.25 + defense * 0.25
}

fn normalized(value: f64, max: f64) -> f64 {
    if max <= 0.0 {
        0.0
    } else {
        value / max
    }
}

#[cfg(test)]
mod tests {
    use super::{
        assemble_solve, normalized_auc, pareto_frontier, raw_auc, FrontierKind, ParetoPoint,
    };

    fn point(x: f64, income: f64) -> ParetoPoint {
        ParetoPoint {
            kind: FrontierKind::Stability,
            floor: x,
            income,
            stability: x,
            defense: 0.0,
            months: 0,
            actions: Vec::new(),
        }
    }

    #[test]
    fn frontier_removes_dominated_points() {
        let frontier = pareto_frontier(vec![point(5.0, 100.0), point(6.0, 90.0), point(5.0, 80.0)]);
        assert_eq!(frontier.len(), 2);
        assert_eq!(frontier[0].stability, 5.0);
        assert_eq!(frontier[0].income, 100.0);
        assert_eq!(frontier[1].stability, 6.0);
        assert_eq!(frontier[1].income, 90.0);
    }

    #[test]
    fn auc_uses_trapezoids() {
        let frontier = vec![point(5.0, 100.0), point(6.0, 50.0), point(8.0, 25.0)];
        assert_eq!(raw_auc(&frontier, 5.0, 10.0, |p| p.income), 150.0);
    }

    #[test]
    fn normalized_auc_divides_by_frontier_domain() {
        let frontier = vec![point(5.0, 100.0), point(10.0, 50.0)];
        assert_eq!(
            normalized_auc(&frontier, FrontierKind::Stability, |p| p.income),
            75.0
        );
    }

    #[test]
    fn score_per_year_weights_each_winning_plan_by_its_own_duration() {
        let solve = assemble_solve(vec![
            ParetoPoint {
                months: 1,
                ..point(6., 110_000.)
            }, // dominated on income
            ParetoPoint {
                months: 12,
                ..point(7., 120_000.)
            },
            ParetoPoint {
                months: 24,
                ..point(10., 80_000.)
            },
            ParetoPoint {
                kind: FrontierKind::Defense,
                defense: 1_000.,
                months: 36,
                ..point(5., 60_000.)
            },
        ]);
        // Stability contributes (2 × 120 + 3 × 80) / 5 = 96 per year, defense 20.
        assert_eq!(solve.score, 84.);
        assert_eq!(solve.score_per_year(), 58.);
        assert_eq!(
            assemble_solve(vec![point(10., 1_000.)]).score_per_year(),
            6.
        );
    }
}
