use std::collections::HashMap;
use std::time::Instant;

use clap::ValueEnum;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::constants::COLONIZE_COST;
use crate::solver::{cancel, estimate_rank, Balance, SolverSettings};
use crate::system::System;

#[derive(Debug, Clone)]
pub struct RankRow {
    pub system: String,
    pub planet_count: usize,
    pub score: f64,
    pub score_per_year: f64,
    pub peak_income: f64,
    pub seconds: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum RankSortMode {
    #[default]
    ScorePerPlanet,
    ScorePerYear,
    TotalScore,
}

impl RankSortMode {
    pub(crate) fn next(self) -> Self {
        match self {
            Self::TotalScore => Self::ScorePerPlanet,
            Self::ScorePerPlanet => Self::ScorePerYear,
            Self::ScorePerYear => Self::TotalScore,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::TotalScore => "total score",
            Self::ScorePerPlanet => "score/planet",
            Self::ScorePerYear => "score/year",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoRankSystemMatches;

/// Apply the `--rank-system` filter without tying library callers to process
/// exits or terminal output.
pub fn filter_system_names<'a>(
    systems: &'a HashMap<String, System>,
    filters: &[String],
) -> Result<Vec<&'a String>, NoRankSystemMatches> {
    let mut names: Vec<&String> = systems.keys().collect();
    names.sort();

    if filters.is_empty() {
        return Ok(names);
    }

    let needles: Vec<String> = filters.iter().map(|f| f.to_lowercase()).collect();
    names.retain(|name| {
        let lower = name.to_lowercase();
        needles.iter().any(|needle| lower.contains(needle))
    });

    if names.is_empty() {
        Err(NoRankSystemMatches)
    } else {
        Ok(names)
    }
}

/// Best-first ordering used by both CLI and TUI rank presenters.
pub fn sort_rows_best_first(rows: &mut [RankRow], mode: RankSortMode) {
    rows.sort_by(|a, b| {
        rank_value(b, mode)
            .total_cmp(&rank_value(a, mode))
            .then_with(|| a.system.cmp(&b.system))
    });
}

pub fn score_per_planet(row: &RankRow) -> f64 {
    if row.planet_count == 0 {
        0.0
    } else {
        row.score / row.planet_count as f64
    }
}

fn rank_value(row: &RankRow, mode: RankSortMode) -> f64 {
    match mode {
        RankSortMode::ScorePerPlanet => score_per_planet(row),
        RankSortMode::ScorePerYear => row.score_per_year,
        RankSortMode::TotalScore => row.score,
    }
}

pub(crate) fn no_income_hint(rows: &[RankRow], credits: f64) -> Option<String> {
    if rows.iter().any(|row| row.peak_income > 0.0) {
        return None;
    }
    Some(if credits < COLONIZE_COST {
        format!(
            "A first colony costs {:.0}k credits.",
            COLONIZE_COST / 1_000.0
        )
    } else {
        "No positive income within this horizon.".into()
    })
}

/// Score independent systems in parallel. Publish each batch in input order,
/// then return the full list in the default display order.
pub fn rank_systems(
    mut systems: impl ExactSizeIterator<Item = (String, System)>,
    balance: &Balance,
    horizon: i32,
    settings: SolverSettings,
    on_scored: &mut dyn FnMut(&RankRow),
) -> Vec<RankRow> {
    let mut rows = Vec::with_capacity(systems.len());
    // Each worker owns its system's interior-mutable economy caches.
    // Start large systems first, leaving smaller ones to fill gaps as
    // workers finish. Restore input order before reporting any results.
    let width = 8 * rayon::current_num_threads();
    while systems.len() > 0 && !cancel::is_cancelled() {
        let mut batch: Vec<_> = systems.by_ref().take(width).enumerate().collect();
        batch.sort_unstable_by_key(|(_, (_, s))| std::cmp::Reverse(s.planets().len()));
        let mut scored: Vec<_> = batch
            .into_iter()
            .par_bridge()
            .map(|(i, (name, system))| {
                let started = Instant::now();
                let planet_count = system.planets().len();
                let estimate = estimate_rank(system, balance, horizon, settings);
                (
                    i,
                    RankRow {
                        system: name,
                        planet_count,
                        score: estimate.score,
                        score_per_year: estimate.score_per_year(),
                        peak_income: estimate.peak_income(),
                        seconds: started.elapsed().as_secs_f64(),
                    },
                )
            })
            .collect();
        if cancel::is_cancelled() {
            break;
        }
        scored.sort_unstable_by_key(|(i, _)| *i);
        for (_, row) in scored {
            if cancel::is_cancelled() {
                break;
            }
            on_scored(&row);
            rows.push(row);
        }
    }

    sort_rows_best_first(&mut rows, RankSortMode::default());
    rows
}

/// The TUI export also includes planet count and score per planet.
pub fn write_csv(writer: impl std::io::Write, rows: &[RankRow], detailed: bool) -> csv::Result<()> {
    let mut out = csv::Writer::from_writer(writer);
    if detailed {
        out.write_record([
            "system",
            "planets",
            "score",
            "score_per_planet",
            "peak_income",
            "seconds",
            "score_per_year",
        ])?;
    } else {
        out.write_record([
            "system",
            "score",
            "peak_income",
            "seconds",
            "score_per_year",
        ])?;
    }
    for row in rows {
        let score = format!("{:.6}", row.score);
        let annual = format!("{:.6}", row.score_per_year);
        let peak = format!("{:.0}", row.peak_income);
        let time = format!("{:.6}", row.seconds);
        if detailed {
            out.serialize((
                &row.system,
                row.planet_count,
                score,
                format!("{:.6}", score_per_planet(row)),
                peak,
                time,
                annual,
            ))?;
        } else {
            out.serialize((&row.system, score, peak, time, annual))?;
        }
    }
    Ok(out.flush()?)
}
