use crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, Cell, Row, Table, TableState};
use ratatui::Frame;

use crate::solver::Action;
use crate::tui::app::{App, Screen};

use super::colored_selection;

pub fn draw(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let Some(plan) = app.plan.as_ref() else {
        frame.render_widget(
            ratatui::widgets::Paragraph::new("Open a frontier/result from Solve first.")
                .block(Block::default().title("Plan").borders(Borders::ALL)),
            area,
        );
        return;
    };
    let mut last_month = None;
    let mut rows = Vec::new();
    for (index, row) in plan.rows.iter().enumerate() {
        let month = if last_month == Some(row.month) {
            String::new()
        } else {
            last_month = Some(row.month);
            format!("month {}", row.month)
        };
        let checked = plan.checked[index];
        let mut style = Style::default().fg(action_color(&row.action));
        if checked {
            style = style.add_modifier(Modifier::DIM);
        }
        rows.push(Row::new([
            Cell::from(month),
            Cell::from(if checked { "[x]" } else { "[ ]" }),
            Cell::from(row.text.as_str()).style(style),
        ]));
    }
    let mut state = TableState::default().with_selected(Some(plan.selection));
    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Length(5),
            Constraint::Min(30),
        ],
    )
    .block(
        Block::default()
            .title(plan.header.as_str())
            .title_bottom(plan.summary.as_str())
            .borders(Borders::ALL),
    )
    .row_highlight_style(colored_selection())
    .highlight_symbol("> ");
    frame.render_stateful_widget(table, area, &mut state);
}

pub fn handle_key(app: &mut App, code: KeyCode) {
    let Some(plan) = app.plan.as_mut() else {
        return;
    };
    match code {
        KeyCode::Char('j') | KeyCode::Down => {
            plan.selection = (plan.selection + 1).min(plan.rows.len().saturating_sub(1));
        }
        KeyCode::Char('k') | KeyCode::Up => {
            plan.selection = plan.selection.saturating_sub(1);
        }
        KeyCode::Char(' ') => {
            if let Some(checked) = plan.checked.get_mut(plan.selection) {
                *checked = !*checked;
            }
        }
        KeyCode::Char('n') => {
            if let Some(index) = plan
                .checked
                .iter()
                .enumerate()
                .skip(plan.selection + 1)
                .find_map(|(index, checked)| (!*checked).then_some(index))
            {
                plan.selection = index;
            }
        }
        KeyCode::Char('x') => export_plan(app),
        KeyCode::Char('b') => app.active_screen = Screen::Solve,
        _ => {}
    }
}

fn action_color(action: &Action) -> Color {
    match action {
        Action::Colonize(_) => Color::Rgb(74, 222, 176),
        Action::AddFacility(..) | Action::BuildMakeshiftCommRelay => Color::Rgb(120, 179, 255),
        Action::AddImprovement(..) => Color::Rgb(246, 201, 94),
        Action::AddAlphaCore(..) | Action::UpgradeAdmin(_) => Color::Rgb(193, 155, 255),
        Action::InstallItem(..) => Color::Rgb(249, 150, 204),
        Action::SetFreePort(_, true) | Action::SetHazardPay(_, true) => Color::Rgb(99, 213, 231),
        Action::SetFreePort(_, false) | Action::SetHazardPay(_, false) => Color::Rgb(255, 123, 114),
        Action::Wait(_) => Color::DarkGray,
    }
}

fn export_plan(app: &mut App) {
    let Some(plan) = app.plan.as_ref() else {
        return;
    };
    let mut out = format!("{} -> {}\n", plan.header, plan.summary);
    let mut last_month = None;
    for (index, row) in plan.rows.iter().enumerate() {
        if last_month != Some(row.month) {
            out.push_str(&format!("\nmonth {}\n", row.month));
            last_month = Some(row.month);
        }
        out.push_str(&format!(
            "{} {}\n",
            if plan.checked[index] { "[x]" } else { "[ ]" },
            row.text
        ));
    }
    match std::fs::write("plan_tui.txt", out) {
        Ok(()) => app.status = "exported plan_tui.txt".to_string(),
        Err(err) => app.status = format!("plan export failed: {err}"),
    }
}
