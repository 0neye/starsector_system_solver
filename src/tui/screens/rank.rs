use crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Style};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState};
use ratatui::Frame;

use crate::rank::{score_per_planet, RankSortMode};

use super::super::app::{App, Modal, ScopeMode};
use super::selected_style;

pub fn draw(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let visible = app.visible_rank_rows();
    let total = app.systems.len();
    let scope_count = app.visible_scope_names().len();
    let header = format!(
        "Rank{} · scope: {} ({} of {}) · sort: {} · {}",
        if app.rank_rows_stale {
            " [STALE - r to re-rank]"
        } else {
            ""
        },
        match app.scope_mode {
            ScopeMode::Discovered => "discovered",
            ScopeMode::All => "all",
        },
        scope_count,
        total,
        if app.config.rank_by_score_per_planet {
            "score/planet"
        } else {
            "score"
        },
        if scope_count == 0 && !app.job.is_running() {
            "u to change scope".to_string()
        } else if visible.len() < scope_count && !app.job.is_running() && app.rank_filter.is_empty()
        {
            format!("{} rows · r to rank", visible.len())
        } else {
            format!("{} rows", visible.len())
        }
    );
    let mut rows = Vec::new();
    for (idx, row) in visible.iter().enumerate() {
        rows.push(Row::new(vec![
            Cell::from((idx + 1).to_string()),
            Cell::from(row.system.clone()),
            Cell::from(row.planet_count.to_string()),
            Cell::from(format!("{:.1}", row.score)),
            Cell::from(format!("{:.1}", score_per_planet(row))),
            Cell::from(format!("{:.0}", row.peak_income)),
            Cell::from(format!("{:.1}ms", 1000.0 * row.seconds)),
        ]));
    }
    let mut state = TableState::default().with_selected(Some(
        app.rank_selection.min(visible.len().saturating_sub(1)),
    ));
    let table = Table::new(
        rows,
        [
            Constraint::Length(5),
            Constraint::Percentage(45),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Length(12),
            Constraint::Length(14),
            Constraint::Length(9),
        ],
    )
    .header(Row::new([
        "#",
        "system",
        "planets",
        "score",
        "score/pl",
        "peak income",
        "time",
    ]))
    .block(Block::default().title(header).borders(Borders::ALL))
    .row_highlight_style(selected_style())
    .highlight_symbol("> ");
    frame.render_stateful_widget(table, area, &mut state);
    if !app.rank_filter.is_empty() || app.editing_filter {
        let filter = format!("/{}", app.rank_filter);
        let block = Paragraph::new(filter)
            .style(Style::default().fg(Color::Cyan))
            .block(Block::default().borders(Borders::ALL).title("Filter"));
        let popup = Rect::new(area.x + 2, area.y + area.height.saturating_sub(3), 40, 3);
        frame.render_widget(block, popup);
    }
}

pub fn draw_sort(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let text = [
        (
            RankSortMode::ScorePerPlanet,
            "score/planet",
            "favor concentrated high-value systems",
        ),
        (
            RankSortMode::TotalScore,
            "score",
            "favor highest total system potential",
        ),
    ]
    .into_iter()
    .map(|(mode, name, desc)| {
        let marker = if app.rank_sort_mode() == mode {
            "> "
        } else {
            "  "
        };
        format!("{marker}{name:<14} {desc}")
    })
    .collect::<Vec<_>>()
    .join("\n");
    frame.render_widget(
        Paragraph::new(text).block(Block::default().title("Sort").borders(Borders::ALL)),
        area,
    );
}

pub fn handle_key(app: &mut App, code: KeyCode) {
    if app.editing_filter {
        match code {
            KeyCode::Esc | KeyCode::Enter => app.editing_filter = false,
            KeyCode::Backspace => {
                app.rank_filter.pop();
            }
            KeyCode::Char(c) => app.rank_filter.push(c),
            _ => {}
        }
        return;
    }
    match code {
        KeyCode::Char('j') | KeyCode::Down => {
            app.rank_selection =
                (app.rank_selection + 1).min(app.visible_rank_rows().len().saturating_sub(1));
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.rank_selection = app.rank_selection.saturating_sub(1)
        }
        KeyCode::Char('/') => {
            app.rank_selection = 0;
            app.editing_filter = true;
            app.rank_filter.clear();
        }
        KeyCode::Char('r') => app.start_rank(),
        KeyCode::Char('o') => app.open_rank_sort_picker(),
        KeyCode::Char('u') => cycle_scope(app),
        KeyCode::Char('x') => app.export_rank_csv(),
        KeyCode::Enter => app.open_selected_system(),
        _ => {}
    }
}

pub fn handle_sort_key(app: &mut App, code: KeyCode) {
    match code {
        KeyCode::Char('j') | KeyCode::Down => app.move_rank_sort_picker(1),
        KeyCode::Char('k') | KeyCode::Up => app.move_rank_sort_picker(-1),
        KeyCode::Enter => app.close_rank_sort_picker(),
        KeyCode::Esc => app.cancel_rank_sort_picker(),
        _ => {}
    }
}

fn cycle_scope(app: &mut App) {
    app.rank_selection = 0;
    match app.scope_mode {
        ScopeMode::Discovered => {
            if app.spoiler_confirmed {
                app.scope_mode = ScopeMode::All;
            } else {
                app.modal = Some(Modal::SpoilerConfirm);
            }
        }
        ScopeMode::All => app.scope_mode = ScopeMode::Discovered,
    }
}
