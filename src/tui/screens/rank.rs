use crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Row, Table, TableState};
use ratatui::Frame;

use crate::rank::{score_per_planet, RankSortMode};

use super::super::app::{App, Modal, ScopeMode};
use super::{colored_selection, scale_legend, Scale};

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
        app.config.rank_sort.label(),
        if scope_count == 0 && !app.job.is_running() {
            "u to change scope".to_string()
        } else if visible.len() < scope_count && !app.job.is_running() && app.rank_filter.is_empty()
        {
            format!("{} rows · r to rank", visible.len())
        } else {
            format!("{} rows", visible.len())
        }
    );
    let total_scores = Scale::new(visible.iter().map(|row| row.score));
    let per_planet = Scale::new(visible.iter().map(score_per_planet));
    let per_year = Scale::new(visible.iter().map(|row| row.score_per_year));
    let income = Scale::new(visible.iter().map(|row| row.peak_income));
    let (planets, total, planet, year) = if area.width < 92 {
        ("pl.", "score", "/planet", "/year")
    } else {
        ("planets", "total score", "per planet", "score/year")
    };
    // Reserve the arrow in every score heading so cycling never moves a column.
    let mut widths = [
        4,
        0,
        planets.len(),
        total.len() + 2,
        planet.len() + 2,
        year.len() + 2,
        11,
    ];
    // Two borders, the cursor and six gaps.
    widths[1] = usize::from(area.width).saturating_sub(10 + widths.iter().sum::<usize>());
    let rows = visible.iter().enumerate().map(|(idx, row)| {
        Row::new(vec![
            Cell::from((idx + 1).to_string()),
            Cell::from(row.system.as_str()),
            Cell::from(Line::from(row.planet_count.to_string()).right_aligned()),
            total_scores.cell(row.score, 1),
            per_planet.cell(score_per_planet(row), 1),
            per_year.cell(row.score_per_year, 1),
            income.cell(row.peak_income, 0),
        ])
    });
    let mut footer = Line::default();
    if !app.rank_filter.is_empty() || app.editing_filter {
        let caret = if app.editing_filter { "_" } else { "" };
        footer.push_span(Span::styled(
            format!(" Filter: {}{caret} ", app.rank_filter),
            Color::Cyan,
        ));
    }
    app.rank_selection = app.rank_selection.min(visible.len().saturating_sub(1));
    if let Some(row) = visible.get(app.rank_selection) {
        if !app.editing_filter && Span::raw(&row.system).width() > widths[1] {
            footer.push_span(format!(" {} ", row.system));
        }
    }
    let legend = scale_legend();
    let mut block = Block::default().title(header).borders(Borders::ALL);
    if footer.width() + legend.width() + 2 <= usize::from(area.width) {
        block = block.title_bottom(legend);
    }
    block = block.title_bottom(footer);
    let mut state = TableState::default().with_selected(Some(app.rank_selection));
    let heading = |name: &'static str, mode| {
        let label = if app.config.rank_sort == mode {
            Line::styled(
                format!("{name} ↓"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Line::from(name)
        };
        label.right_aligned()
    };
    let table = Table::new(rows, widths.map(|w| Constraint::Length(w as u16)))
        .header(Row::new([
            Line::from("#"),
            Line::from("system"),
            Line::from(planets).right_aligned(),
            heading(total, RankSortMode::TotalScore),
            heading(planet, RankSortMode::ScorePerPlanet),
            heading(year, RankSortMode::ScorePerYear),
            Line::from("peak income").right_aligned(),
        ]))
        .block(block)
        .row_highlight_style(colored_selection())
        .highlight_symbol("> ");
    frame.render_stateful_widget(table, area, &mut state);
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
        KeyCode::Char('o') => {
            app.config.rank_sort = app.config.rank_sort.next();
            if let Err(err) = app.config.save(app.config_path()) {
                app.status = err;
            }
        }
        KeyCode::Char('u') => cycle_scope(app),
        KeyCode::Char('x') => app.export_rank_csv(),
        KeyCode::Enter => app.open_selected_system(),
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
