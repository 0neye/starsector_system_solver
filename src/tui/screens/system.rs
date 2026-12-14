use std::hash::BuildHasher;

use crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;
use rustc_hash::FxBuildHasher;

use crate::extract::db::PlanetRowDb;

use super::super::app::{App, Modal, Screen};
use super::{accent, colored_selection, gradient};

const MUTED: Color = Color::Rgb(157, 168, 186);

// Use the same hazard scale in every system, even for a single planet.
fn hazard(row: &PlanetRowDb) -> Span<'static> {
    let percent = row.hazard_percent;
    if row.hazard_incomplete {
        return Span::raw(format!("{percent:.0}%?"));
    }
    Span::styled(
        format!("{percent:.0}%"),
        gradient(((300. - percent) / 200.).clamp(0., 1.)),
    )
}

fn survey(level: Option<&str>) -> Span<'_> {
    let style = match level {
        Some("FULL") => gradient(1.),
        Some("PRELIMINARY") => gradient(0.5),
        Some("SEEN") => accent(Color::Rgb(120, 179, 255)),
        _ => accent(MUTED),
    };
    Span::styled(level.unwrap_or("-"), style)
}

// Modded IDs keep a stable, readable tint independent of row order and save.
fn id_color(id: &str) -> Color {
    let [r, g, b, ..] = FxBuildHasher.hash_one(id).to_le_bytes();
    Color::Rgb(128 + r / 2, 128 + g / 2, 128 + b / 2)
}

fn owner(faction: Option<&str>) -> Span<'_> {
    let id = faction.unwrap_or("-");
    let color = match id {
        "neutral" | "-" => MUTED,
        "independent" => Color::Rgb(213, 218, 225),
        "player" => Color::Rgb(99, 235, 224),
        "hegemony" => Color::Rgb(255, 162, 78),
        "persean" => Color::Rgb(246, 211, 94),
        "tritachyon" => Color::Rgb(135, 196, 255),
        "luddic_church" => Color::Rgb(100, 211, 132),
        "luddic_path" => Color::Rgb(180, 255, 95),
        "sindrian_diktat" => Color::Rgb(249, 140, 204),
        "pirates" => Color::Rgb(255, 123, 114),
        _ => id_color(id),
    };
    Span::styled(id, accent(color))
}

fn planet_type(id: &str) -> Span<'_> {
    let kind = id.to_ascii_lowercase();
    let color = if kind.contains("water") {
        Color::Rgb(115, 172, 255)
    } else if kind.contains("ice") || kind.contains("frozen") || kind.contains("cryo") {
        Color::Rgb(150, 227, 255)
    } else if kind.contains("lava") || kind.contains("volcanic") {
        Color::Rgb(255, 137, 91)
    } else if kind.contains("gas_giant") {
        Color::Rgb(224, 172, 255)
    } else if kind.contains("toxic") || kind.contains("acid") {
        Color::Rgb(206, 234, 104)
    } else if kind.contains("desert") || kind.contains("arid") {
        Color::Rgb(247, 199, 128)
    } else if kind.contains("barren") || kind.contains("rocky") {
        Color::Rgb(183, 188, 202)
    } else if kind.contains("terran") || kind.contains("jungle") {
        Color::Rgb(108, 222, 156)
    } else {
        match kind.rsplit('_').next() {
            Some("red" | "redwind" | "crimson" | "crimsonb") => Color::Rgb(255, 123, 114),
            Some("azure" | "blue") => Color::Rgb(117, 188, 255),
            Some("green") => Color::Rgb(120, 222, 131),
            Some("purple") => Color::Rgb(193, 155, 255),
            _ => id_color(id),
        }
    };
    Span::styled(id, accent(color))
}

// The suffix often distinguishes siblings such as "Alpha IV" and "Alpha IV-A".
fn planet_name(name: &str, width: u16) -> Cell<'_> {
    let width = usize::from(width);
    if Span::raw(name).width() <= width {
        return Cell::from(name);
    }
    let mut start = name.len();
    for (i, _) in name.char_indices().rev() {
        if Span::raw(&name[i..]).width() >= width {
            break;
        }
        start = i;
    }
    Cell::from(format!("…{}", &name[start..]))
}

pub fn draw(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(area);
    let selected_name = app
        .selected_system_name
        .as_ref()
        .or_else(|| app.visible_scope_names().into_iter().next());
    let Some(selected_name) = selected_name else {
        frame.render_widget(
            Paragraph::new("No system loaded yet. Rank a save and press Enter on a row.")
                .block(Block::default().title("System").borders(Borders::ALL)),
            area,
        );
        return;
    };
    let Some(detail) = app.system_details.get(selected_name) else {
        frame.render_widget(
            Paragraph::new("Planet detail for this system is not loaded.")
                .block(Block::default().title("System").borders(Borders::ALL)),
            area,
        );
        return;
    };
    let width = |field: fn(&PlanetRowDb) -> &str, min, max| {
        detail
            .planets
            .iter()
            .map(|p| Span::raw(field(&p.row)).width())
            .max()
            .unwrap_or(0)
            .clamp(min, max) as u16
    };
    let types = width(|p| &p.planet_type, 8, 16);
    let surveys = width(|p| p.survey_level.as_deref().unwrap_or("-"), 6, 11);
    let owners = width(|p| p.owner_faction.as_deref().unwrap_or("-"), 7, 22);
    let names = width(|p| &p.name, 14, 30);
    // Two borders, the cursor, five gaps and the hazard column. Leave conditions
    // to the detail pane when the remaining space won't fit their heading.
    let available = area
        .width
        .saturating_sub(2 + 2 + 5 + 6 + types + surveys + owners);
    let names = if available < names + 10 {
        available
    } else {
        names
    };
    let rows = detail.planets.iter().map(|planet| {
        let row = &planet.row;
        Row::new([
            planet_name(&row.name, names),
            Cell::from(planet_type(&row.planet_type)),
            Cell::from(hazard(row)),
            Cell::from(survey(row.survey_level.as_deref())),
            Cell::from(owner(row.owner_faction.as_deref())),
            Cell::from(planet.conditions.join(", ")),
        ])
    });
    let mut state = TableState::default().with_selected(Some(app.system_planet_selection));
    let table = Table::new(
        rows,
        [
            Constraint::Length(names),
            Constraint::Length(types),
            Constraint::Length(6),
            Constraint::Length(surveys),
            Constraint::Length(owners),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new([
        "planet",
        "type",
        "hazard",
        "survey",
        "owner",
        "conditions",
    ]))
    .block(
        Block::default()
            .title(format!(
                "System · {selected_name} · {} planets",
                detail.planets.len()
            ))
            .borders(Borders::ALL),
    )
    .row_highlight_style(colored_selection())
    .highlight_symbol("> ");
    frame.render_stateful_widget(table, chunks[0], &mut state);

    let body = detail
        .planets
        .get(app.system_planet_selection)
        .map(|planet| {
            let row = &planet.row;
            let access = row.accessibility_percent
                .map(|v| Span::styled(format!("{v:.0}%"), gradient((v / 100. + 0.5).clamp(0., 1.))))
                .unwrap_or_else(|| Span::raw("-"));
            let infrastructure = detail.infrastructure.iter()
                .map(|r| r.infrastructure_type.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            vec![
                Line::from(vec![
                    Span::raw(format!("{} · ", row.name)),
                    planet_type(&row.planet_type),
                    Span::raw(" · hazard "),
                    hazard(row),
                    Span::raw(" · accessibility "),
                    access,
                ]),
                Line::from(format!("conditions: {}", planet.conditions.join(", "))),
                Line::from(format!("resources: farmland {:?}, ores {:?}, rare ores {:?}, volatiles {:?}, organics {:?}, ruins {:?}",
                    row.farmland, row.ores, row.rare_ores, row.volatiles, row.organics, row.ruins)),
                Line::from(format!("infrastructure: {infrastructure}")),
            ]
        })
        .unwrap_or_else(|| vec![Line::from("No planets in system.")]);
    frame.render_widget(
        Paragraph::new(body).wrap(Wrap { trim: true }).block(
            Block::default()
                .title("Planet detail")
                .borders(Borders::ALL),
        ),
        chunks[1],
    );
}

pub fn handle_key(app: &mut App, code: KeyCode) {
    if app.editing_filter {
        match code {
            KeyCode::Esc | KeyCode::Enter => {
                // System search is jump-to-system, not a persistent filter:
                // clear it so it doesn't silently filter the Rank screen.
                app.editing_filter = false;
                app.rank_filter.clear();
            }
            KeyCode::Backspace => {
                app.rank_filter.pop();
            }
            KeyCode::Char(c) => {
                app.rank_filter.push(c);
                let needle = app.rank_filter.to_lowercase();
                if let Some(name) = app
                    .visible_scope_names()
                    .into_iter()
                    .find(|name| name.to_lowercase().contains(&needle))
                {
                    app.select_system(name.clone());
                }
            }
            _ => {}
        }
        return;
    }
    let max = app
        .selected_system_name
        .as_ref()
        .and_then(|name| app.system_details.get(name))
        .map(|detail| detail.planets.len().saturating_sub(1))
        .unwrap_or(0);
    match code {
        KeyCode::Char('j') | KeyCode::Down => {
            app.system_planet_selection = (app.system_planet_selection + 1).min(max)
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.system_planet_selection = app.system_planet_selection.saturating_sub(1)
        }
        KeyCode::Char('b') => app.active_screen = Screen::Rank,
        KeyCode::Char('s') => super::solve::open(app),
        KeyCode::Char('S') => app.modal = Some(Modal::Settings),
        KeyCode::Char('/') => {
            app.editing_filter = true;
            app.rank_filter.clear();
            app.status = "type to search systems in active scope".to_string();
        }
        _ => {}
    }
}
