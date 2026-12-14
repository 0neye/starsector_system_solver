use crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, HighlightSpacing, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::Frame;

use crate::solve::SolveOutcome;
use crate::solver::pareto::ParetoSolve;
use crate::solver::Metric;
use crate::tui::app::{pareto_points, App, Screen, SolveFocus, SolveMode, SolveResult};

use super::{accent, colored_selection, gradient, scale_legend, selected_style, Scale};

pub fn open(app: &mut App) {
    if app.selected_system_name.is_none() {
        app.status = "Open a system first.".into();
        return;
    }
    app.active_screen = Screen::Solve;
    app.restore_solve_cache();
    app.solve_param_selection = param_rows(app).len() - 1;
}

pub(super) fn footer(app: &App) -> String {
    if app.solve_focus == SolveFocus::Results {
        return "Enter open plan · Tab parameters · R run · b back".into();
    }
    let enter = match app.solve_param_selection {
        0 => "change mode",
        1 if app.solve_params.mode == SolveMode::Maximize => "change metric",
        i if i == param_rows(app).len() - 1 => {
            if app.solve_result.is_some() {
                "run again"
            } else {
                "run"
            }
        }
        _ => "edit",
    };
    let results = if app.solve_result_count() > 0 {
        " · Tab results · p plan"
    } else {
        ""
    };
    format!("Enter {enter} · R run · m mode{results} · b back")
}

pub fn draw(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    if app.selected_system_name.is_none() {
        frame.render_widget(
            Paragraph::new("Open a system first, then press 4 or s from System detail.")
                .block(Block::default().title("Solve").borders(Borders::ALL)),
            area,
        );
        return;
    }
    let chunks = if area.width < 80 {
        Layout::vertical([
            Constraint::Length(param_rows(app).len() as u16 + 2),
            Constraint::Fill(1),
        ])
    } else {
        Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)])
    }
    .split(area);
    draw_params(frame, app, chunks[0]);
    draw_results(frame, app, chunks[1]);
}

fn draw_params(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let rows = param_rows(app);
    let selected = if app.solve_focus == SolveFocus::Parameters {
        Some(app.solve_param_selection.min(rows.len().saturating_sub(1)))
    } else {
        None
    };
    let mut state = TableState::default().with_selected(selected);
    let title = format!(
        "Parameters · {}",
        app.selected_system_name.as_deref().unwrap_or("-")
    );
    let table = Table::new(rows, [Constraint::Length(15), Constraint::Fill(1)])
        .block(Block::default().title(title).borders(Borders::ALL))
        .row_highlight_style(selected_style())
        .highlight_spacing(HighlightSpacing::Always)
        .highlight_symbol("> ");
    frame.render_stateful_widget(table, area, &mut state);
}

fn draw_results(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let Some(result) = app.solve_result.as_ref() else {
        frame.render_widget(
            Paragraph::new(
                "Select [Run] and press Enter, or press R from any row. Press x to cancel a running solve.",
            )
            .wrap(Wrap { trim: true })
            .block(Block::default().title("Results").borders(Borders::ALL)),
            area,
        );
        return;
    };
    match result {
        SolveResult::Pareto(solve) => draw_pareto(frame, app, area, solve),
        SolveResult::Goal(outcome) | SolveResult::Maximize(outcome) => {
            let text = match outcome {
                Some(outcome) => result_lines(app, outcome),
                None => vec![Line::from("No solution found within the time limit.")],
            };
            frame.render_widget(
                Paragraph::new(text)
                    .wrap(Wrap { trim: true })
                    .block(Block::default().title("Results").borders(Borders::ALL)),
                area,
            );
        }
    }
}

fn result_lines(app: &App, outcome: &SolveOutcome) -> Vec<Line<'static>> {
    // A single plan has no peers. Show the user's actual targets and objective.
    let p = &app.solve_params;
    let (income, stability, defense) = if p.mode == SolveMode::Goal {
        (p.goal_income, p.goal_stability, p.goal_defense)
    } else {
        (p.floor_income, p.floor_stability, p.floor_defense)
    };
    let metric = |kind: Metric, value: f64, target: f64| {
        let decimals = usize::from(kind != Metric::Income);
        let (style, note) = if p.mode == SolveMode::Maximize && p.maximize_metric == kind {
            (
                accent(Color::Rgb(99, 213, 231)).add_modifier(Modifier::BOLD),
                "  objective".into(),
            )
        } else if target > 0. {
            (
                gradient((value / target).clamp(0., 1.)),
                format!("  min {target}"),
            )
        } else {
            (Style::default(), String::new())
        };
        Line::from(vec![
            Span::raw(format!("{:<11}", kind.as_str())),
            Span::styled(format!("{value:.decimals$}"), style),
            Span::raw(note),
        ])
    };
    vec![
        Line::from(format!(
            "{} months · {} actions",
            outcome.months,
            outcome.actions.len()
        )),
        Line::default(),
        metric(Metric::Income, outcome.achieved_income, income),
        metric(
            Metric::Stability,
            outcome.achieved_stability,
            stability.into(),
        ),
        metric(Metric::Defense, outcome.achieved_defense, defense),
        Line::default(),
        if app.solve_focus == SolveFocus::Results {
            Line::styled("> Open plan · Enter", selected_style())
        } else {
            Line::from("p opens the plan")
        },
    ]
}

fn draw_pareto(frame: &mut Frame<'_>, app: &App, area: Rect, solve: &ParetoSolve) {
    let summary = format!(
        " Score {:.1} · AUC  stab {:.0}  def {:.0} ",
        solve.score, solve.stability_auc, solve.defense_auc
    );
    let recommendation = solve.recommendation.as_ref();
    let income = Scale::new(pareto_points(solve).map(|p| p.income));
    let stability = Scale::new(pareto_points(solve).map(|p| p.stability));
    let defense = Scale::new(pareto_points(solve).map(|p| p.defense));
    let rows = pareto_points(solve).map(|point| {
        let mark = if recommendation
            .map(|rec| {
                rec.kind == point.kind
                    && (rec.floor - point.floor).abs() < f64::EPSILON
                    && rec.months == point.months
            })
            .unwrap_or(false)
        {
            "*"
        } else {
            " "
        };
        Row::new(vec![
            Cell::from(format!("{mark}{}", point.kind.as_str())),
            Cell::from(Line::from(format!("{:.0}", point.floor)).right_aligned()),
            income.cell(point.income, 0),
            stability.cell(point.stability, 1),
            defense.cell(point.defense, 1),
            Cell::from(Line::from(point.months.to_string()).right_aligned()),
        ])
    });
    let selected = (app.solve_focus == SolveFocus::Results).then_some(app.solve_result_selection);
    let mut state = TableState::default().with_selected(selected);
    let count = app.solve_result_count();
    let position = match selected {
        Some(i) => format!("{}/{count}", i + 1),
        None => format!("{count} plans"),
    };
    let star = if recommendation.is_some() {
        " · * recommended"
    } else {
        ""
    };
    let compact = area.width < 60;
    let table = Table::new(
        rows,
        [
            Constraint::Length(if compact { 10 } else { 12 }),
            Constraint::Length(5),
            Constraint::Length(if compact { 8 } else { 10 }),
            Constraint::Length(9),
            Constraint::Length(if compact { 7 } else { 9 }),
            Constraint::Length(if compact { 4 } else { 5 }),
        ],
    )
    .header(Row::new([
        Line::from(" frontier"),
        Line::from("floor").right_aligned(),
        Line::from("income").right_aligned(),
        Line::from("stability").right_aligned(),
        Line::from("defense").right_aligned(),
        Line::from(if compact { "mo." } else { "month" }).right_aligned(),
    ]))
    .block(
        Block::default()
            .title(summary)
            .borders(Borders::ALL)
            .title_bottom(format!(" {position}{star} "))
            .title_bottom(scale_legend()),
    )
    .row_highlight_style(colored_selection())
    .highlight_spacing(HighlightSpacing::Always)
    .highlight_symbol("> ");
    frame.render_stateful_widget(table, area, &mut state);
}

pub fn handle_key(app: &mut App, code: KeyCode) {
    if app.editing_solve_param {
        match code {
            KeyCode::Esc => app.editing_solve_param = false,
            KeyCode::Enter => commit_edit(app),
            KeyCode::Backspace => {
                app.solve_input.pop();
            }
            KeyCode::Char(c) => app.solve_input.push(c),
            _ => {}
        }
        return;
    }

    match code {
        KeyCode::Tab if app.solve_result_count() > 0 => {
            app.solve_focus = match app.solve_focus {
                SolveFocus::Parameters => SolveFocus::Results,
                SolveFocus::Results => SolveFocus::Parameters,
            }
        }
        KeyCode::Char('b') => app.active_screen = Screen::System,
        KeyCode::Char('R') | KeyCode::Char('r') => app.start_solve(),
        KeyCode::Char('m') => {
            cycle_mode(app, 1);
            app.solve_param_selection = param_rows(app).len() - 1;
        }
        KeyCode::Enter if app.solve_focus == SolveFocus::Results => app.open_plan(),
        KeyCode::Char('p') => app.open_plan(),
        KeyCode::Enter => activate_param(app),
        KeyCode::Char('j') | KeyCode::Down => move_selection(app, 1),
        KeyCode::Char('k') | KeyCode::Up => move_selection(app, -1),
        KeyCode::Left | KeyCode::Right => {
            let delta = if code == KeyCode::Left { -1 } else { 1 };
            if app.solve_focus == SolveFocus::Parameters && app.solve_param_selection == 0 {
                cycle_mode(app, delta);
            } else if app.solve_focus == SolveFocus::Parameters
                && app.solve_params.mode == SolveMode::Maximize
                && app.solve_param_selection == 1
            {
                cycle_metric(app, delta);
            }
        }
        _ => {}
    }
}

fn move_selection(app: &mut App, delta: i32) {
    if app.solve_focus == SolveFocus::Results {
        let max = app.solve_result_count().saturating_sub(1);
        app.solve_result_selection = if delta < 0 {
            app.solve_result_selection.saturating_sub(1)
        } else {
            (app.solve_result_selection + 1).min(max)
        };
    } else {
        let max = param_rows(app).len().saturating_sub(1);
        app.solve_param_selection = if delta < 0 {
            app.solve_param_selection.saturating_sub(1)
        } else {
            (app.solve_param_selection + 1).min(max)
        };
    }
}

fn activate_param(app: &mut App) {
    let last = param_rows(app).len().saturating_sub(1);
    if app.solve_param_selection == 0 {
        cycle_mode(app, 1);
    } else if app.solve_params.mode == SolveMode::Maximize && app.solve_param_selection == 1 {
        cycle_metric(app, 1);
    } else if app.solve_param_selection == last {
        app.start_solve();
    } else {
        app.solve_input = current_param_value(app);
        app.editing_solve_param = true;
    }
}

fn cycle_metric(app: &mut App, delta: i32) {
    let metrics = [Metric::Income, Metric::Stability, Metric::Defense];
    let current = metrics
        .iter()
        .position(|metric| *metric == app.solve_params.maximize_metric)
        .unwrap_or(0);
    let next = if delta < 0 {
        current.saturating_sub(1)
    } else {
        (current + 1) % metrics.len()
    };
    app.solve_params.maximize_metric = metrics[next];
    app.restore_solve_cache();
}

fn cycle_mode(app: &mut App, delta: i32) {
    let modes = [SolveMode::Pareto, SolveMode::Goal, SolveMode::Maximize];
    let current = modes
        .iter()
        .position(|mode| *mode == app.solve_params.mode)
        .unwrap_or(0);
    let next = if delta < 0 {
        current.saturating_sub(1)
    } else {
        (current + 1) % modes.len()
    };
    app.solve_params.mode = modes[next];
    app.restore_solve_cache();
}

fn commit_edit(app: &mut App) {
    let value = app.solve_input.trim();
    let ok = match (app.solve_params.mode, app.solve_param_selection) {
        (SolveMode::Goal, 1) => parse_f64(value, &mut app.solve_params.goal_income),
        (SolveMode::Goal, 2) => parse_i32(value, &mut app.solve_params.goal_stability),
        (SolveMode::Goal, 3) => parse_f64(value, &mut app.solve_params.goal_defense),
        (SolveMode::Goal, 4) | (SolveMode::Pareto, 1) | (SolveMode::Maximize, 4) => {
            parse_i32(value, &mut app.solve_params.horizon)
        }
        (SolveMode::Goal, 5) | (SolveMode::Pareto, 2) | (SolveMode::Maximize, 5) => {
            parse_u32(value, &mut app.solve_params.time_limit)
        }
        (SolveMode::Maximize, selection) => match max_floor_field(app, selection) {
            Some(MaxFloorField::Income) => parse_f64(value, &mut app.solve_params.floor_income),
            Some(MaxFloorField::Stability) => {
                parse_i32(value, &mut app.solve_params.floor_stability)
            }
            Some(MaxFloorField::Defense) => parse_f64(value, &mut app.solve_params.floor_defense),
            None => true,
        },
        _ => true,
    };
    if !ok {
        // Keep editing so the user can fix the value; Esc still cancels.
        app.status = format!("invalid number: {value}");
        return;
    }
    app.editing_solve_param = false;
    app.restore_solve_cache();
}

fn parse_f64(value: &str, target: &mut f64) -> bool {
    match value.parse() {
        Ok(parsed) => {
            *target = parsed;
            true
        }
        Err(_) => false,
    }
}

fn parse_i32(value: &str, target: &mut i32) -> bool {
    match value.parse() {
        Ok(parsed) => {
            *target = parsed;
            true
        }
        Err(_) => false,
    }
}

fn parse_u32(value: &str, target: &mut u32) -> bool {
    match value.parse() {
        Ok(parsed) => {
            *target = parsed;
            true
        }
        Err(_) => false,
    }
}

fn current_param_value(app: &App) -> String {
    match (app.solve_params.mode, app.solve_param_selection) {
        (SolveMode::Goal, 1) => app.solve_params.goal_income.to_string(),
        (SolveMode::Goal, 2) => app.solve_params.goal_stability.to_string(),
        (SolveMode::Goal, 3) => app.solve_params.goal_defense.to_string(),
        (SolveMode::Goal, 4) | (SolveMode::Pareto, 1) | (SolveMode::Maximize, 4) => {
            app.solve_params.horizon.to_string()
        }
        (SolveMode::Goal, 5) | (SolveMode::Pareto, 2) | (SolveMode::Maximize, 5) => {
            app.solve_params.time_limit.to_string()
        }
        (SolveMode::Maximize, selection) => match max_floor_field(app, selection) {
            Some(MaxFloorField::Income) => app.solve_params.floor_income.to_string(),
            Some(MaxFloorField::Stability) => app.solve_params.floor_stability.to_string(),
            Some(MaxFloorField::Defense) => app.solve_params.floor_defense.to_string(),
            None => String::new(),
        },
        _ => String::new(),
    }
}

fn param_rows(app: &App) -> Vec<Row<'_>> {
    let p = &app.solve_params;
    let mut rows = vec![Row::new(vec![
        Cell::from("mode"),
        Cell::from(p.mode.as_str()),
    ])];
    let editing = |index: usize, value: String| -> String {
        if app.editing_solve_param && app.solve_param_selection == index {
            format!("{}_", app.solve_input)
        } else {
            value
        }
    };
    match p.mode {
        SolveMode::Pareto => {}
        SolveMode::Goal => {
            rows.push(Row::new(vec![
                Cell::from("income"),
                Cell::from(editing(1, format!("{:.0}", p.goal_income))),
            ]));
            rows.push(Row::new(vec![
                Cell::from("stability"),
                Cell::from(editing(2, p.goal_stability.to_string())),
            ]));
            rows.push(Row::new(vec![
                Cell::from("defense"),
                Cell::from(editing(3, format!("{:.0}", p.goal_defense))),
            ]));
        }
        SolveMode::Maximize => {
            rows.push(Row::new(vec![
                Cell::from("metric"),
                Cell::from(p.maximize_metric.as_str()),
            ]));
            if p.maximize_metric != Metric::Income {
                rows.push(Row::new(vec![
                    Cell::from("income floor"),
                    Cell::from(editing(rows.len(), format!("{:.0}", p.floor_income))),
                ]));
            }
            if p.maximize_metric != Metric::Stability {
                rows.push(Row::new(vec![
                    Cell::from("stability floor"),
                    Cell::from(editing(rows.len(), p.floor_stability.to_string())),
                ]));
            }
            if p.maximize_metric != Metric::Defense {
                rows.push(Row::new(vec![
                    Cell::from("defense floor"),
                    Cell::from(editing(rows.len(), format!("{:.0}", p.floor_defense))),
                ]));
            }
        }
    }
    rows.push(Row::new(vec![
        Cell::from("horizon"),
        Cell::from(editing(rows.len(), p.horizon.to_string())),
    ]));
    rows.push(Row::new(vec![
        Cell::from("time budget ms"),
        Cell::from(editing(rows.len(), p.time_limit.to_string())),
    ]));
    rows.push(Row::new(vec![
        Cell::from("[Run]").style(
            Style::default()
                .add_modifier(Modifier::BOLD)
                .fg(Color::Green),
        ),
        Cell::from("Enter, R"),
    ]));
    rows
}

#[derive(Clone, Copy)]
enum MaxFloorField {
    Income,
    Stability,
    Defense,
}

fn max_floor_field(app: &App, selection: usize) -> Option<MaxFloorField> {
    let fields: Vec<MaxFloorField> = [
        (Metric::Income, MaxFloorField::Income),
        (Metric::Stability, MaxFloorField::Stability),
        (Metric::Defense, MaxFloorField::Defense),
    ]
    .into_iter()
    .filter_map(|(metric, field)| (metric != app.solve_params.maximize_metric).then_some(field))
    .collect();
    selection
        .checked_sub(2)
        .and_then(|index| fields.get(index).copied())
}
