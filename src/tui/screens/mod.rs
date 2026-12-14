pub mod plan;
pub mod rank;
pub mod saves;
pub mod settings;
pub mod solve;
pub mod system;

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Tabs, Wrap};
use ratatui::Frame;

use super::app::{App, Modal, Screen};
use crate::solver::SolverPhase;

pub fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);

    draw_header(frame, app, chunks[0]);
    draw_tabs(frame, app, chunks[1]);
    match app.active_screen {
        Screen::Saves => saves::draw(frame, app, chunks[2]),
        Screen::Rank => rank::draw(frame, app, chunks[2]),
        Screen::System => system::draw(frame, app, chunks[2]),
        Screen::Solve => solve::draw(frame, app, chunks[2]),
        Screen::Plan => plan::draw(frame, app, chunks[2]),
    }
    draw_status(frame, app, chunks[3]);
    draw_footer(frame, app, chunks[4]);

    if let Some(modal) = app.modal.clone() {
        draw_modal(frame, app, modal);
    }
}

fn draw_header(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let upgrades = if app.config.include_industry_upgrades {
        "on"
    } else {
        "off"
    };
    let builds = if app.config.allow_parallel_builds {
        "parallel"
    } else {
        "queued"
    };
    let text = format!(
        "System Solver · save: {} · credits {:.1}M · SP {} · alpha {}",
        app.active_save_label(),
        app.config.credits / 1_000_000.0,
        app.config.story_points,
        app.config.alpha_cores
    );
    frame.render_widget(
        Paragraph::new(format!("{text} | upgrades {upgrades} | builds {builds}"))
            .style(Style::default().fg(Color::Cyan)),
        area,
    );
}

fn draw_tabs(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let titles = vec![
        Line::from("[1] Saves"),
        Line::from("[2] Rank"),
        if app.selected_system_name.is_some() {
            Line::from("[3] System")
        } else {
            Line::from(muted("[3] System"))
        },
        if app.selected_system_name.is_none() {
            Line::from(muted("[4] Solve"))
        } else {
            Line::from("[4] Solve")
        },
        if app.plan.is_some() {
            Line::from("[5] Plan")
        } else {
            Line::from(muted("[5] Plan"))
        },
        Line::from(if app.active_screen == Screen::System {
            "[S] Setup"
        } else {
            "[s] Setup"
        }),
    ];
    let selected = match app.active_screen {
        Screen::Saves => 0,
        Screen::Rank => 1,
        Screen::System => 2,
        Screen::Solve => 3,
        Screen::Plan => 4,
    };
    let tabs = Tabs::new(titles)
        .select(selected)
        .style(Style::default().fg(Color::Gray))
        .highlight_style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_widget(tabs, area);
}

fn draw_status(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let text = if let Some(label) = app.job.label() {
        let (spinner, label) = if let Some(phase) = app.job_phase {
            phase_status(phase, app.spinner)
        } else {
            (classic_spinner(app.spinner), label)
        };
        let elapsed = app
            .elapsed_job()
            .map(super::app::format_duration)
            .unwrap_or_else(|| "0s".to_string());
        format!(
            "{spinner} {label} · {elapsed} · {} · [x] cancel",
            app.status
        )
    } else if let Some(error) = &app.error {
        format!("error: {error}")
    } else {
        app.status.clone()
    };
    frame.render_widget(
        Paragraph::new(text).style(Style::default().fg(Color::Yellow)),
        area,
    );
}

fn classic_spinner(tick: usize) -> &'static str {
    ["-", "\\", "|", "/"][tick % 4]
}

fn phase_status(phase: SolverPhase, tick: usize) -> (&'static str, &'static str) {
    let (frames, label) = match phase {
        SolverPhase::Seeding => (["⠁  ", "⠂⠁ ", "⠄⠂⠁", " ⠄⠂"], "seeding plans"),
        SolverPhase::ScoringSeeds => (["░░░", "▒░░", "▓▒░", "█▓▒"], "ranking seeds"),
        SolverPhase::Evolving => ([" ● ", "● ●", "●●●", "x●x"], "evolving"),
        SolverPhase::Polishing => (["◇  ", "◆◇ ", "◆◆◇", "◆◆◆"], "polishing"),
        SolverPhase::Climbing => (["▁  ", "▃▁ ", "▅▃▁", "▇▅▃"], "climbing"),
        SolverPhase::Confirming => (["◌  ", "◉◌ ", "◉◉◌", "◉◉◉"], "confirming"),
        SolverPhase::Replaying => (["◁  ", "◁◁ ", "◀◁◁", " ◀◁"], "replaying"),
    };
    (frames[tick % frames.len()], label)
}

fn draw_footer(frame: &mut Frame<'_>, app: &App, area: Rect) {
    if matches!(app.modal, Some(Modal::Settings)) {
        let text = if app.settings_editing {
            "Type value - Enter commit - Esc cancel edit - Backspace delete"
        } else {
            "Enter edit/toggle - +/- item count - j/k move - Esc save+close"
        };
        frame.render_widget(
            Paragraph::new(text).style(Style::default().fg(Color::Gray)),
            area,
        );
        return;
    }

    let text = if app.editing_filter {
        "Type to search · Enter/Esc done · Backspace delete"
    } else if app.editing_solve_param {
        "Type value · Enter commit · Esc cancel edit · Backspace delete"
    } else {
        match app.active_screen {
            Screen::Saves => "Enter activate/extract · e extract · j/k move · ? help · q quit",
            Screen::Rank => "Enter inspect · o toggle sort · u scope · r rank · / filter · x CSV",
            Screen::System => "b/Esc back · / search active scope · j/k planet · s solve · S setup",
            Screen::Solve if app.solve_focus == super::app::SolveFocus::Results => {
                "Enter open plan · Tab parameters · j/k move · R run · b back"
            }
            Screen::Solve if solve::result_count(app) == 0 => {
                "Enter select · R run · m mode · j/k move · b back"
            }
            Screen::Solve => "Enter select · R run · m mode · Tab results · p plan · b back",
            Screen::Plan => "Space toggle · n next unchecked · x export text · b/Esc back to solve",
        }
    };
    frame.render_widget(
        Paragraph::new(text).style(Style::default().fg(Color::Gray)),
        area,
    );
}

fn draw_modal(frame: &mut Frame<'_>, app: &mut App, modal: Modal) {
    let area = centered_rect(70, 60, frame.area());
    frame.render_widget(Clear, area);
    match modal {
        Modal::Help => {
            let text = "Global: 1 Saves · 2 Rank · 3 System · 4 Solve · 5 Plan · s Setup · ? Help · q Quit\n\
                        Move: j/k or arrows · Enter drill in · Esc back/close\n\
                        Rank: r rank · o toggle sort · u scope · / filter · x export CSV\n\
                        System: / jump to system · s solve this system · S setup\n\
                        Solve: Enter select · R run · m mode · Tab results · p plan\n\
                        Jobs: x cancels rank/solve (extract/load detach)";
            frame.render_widget(
                Paragraph::new(text)
                    .block(Block::default().title("Keymap").borders(Borders::ALL))
                    .wrap(Wrap { trim: true }),
                area,
            );
        }
        Modal::Settings => settings::draw(frame, app, area),
        Modal::SpoilerConfirm => {
            frame.render_widget(
                Paragraph::new("Show all systems? This can reveal undiscovered save content. y/n")
                    .block(
                        Block::default()
                            .title("Spoiler Guard")
                            .borders(Borders::ALL),
                    ),
                area,
            );
        }
        Modal::QuitConfirm => {
            frame.render_widget(
                Paragraph::new("A job is running. Cancel it and quit? y/n")
                    .block(Block::default().title("Quit").borders(Borders::ALL)),
                area,
            );
        }
    }
}

pub fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

pub fn selected_style() -> Style {
    Style::default().fg(Color::Black).bg(Color::Yellow)
}

// Reverse the existing colors so selecting a score or action keeps its meaning.
fn colored_selection() -> Style {
    Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
}

struct Scale {
    low: f64,
    high: f64,
}

impl Scale {
    fn new(values: impl Iterator<Item = f64>) -> Self {
        let mut scale = Self {
            low: f64::INFINITY,
            high: f64::NEG_INFINITY,
        };
        for value in values.filter(|v| v.is_finite()) {
            scale.low = scale.low.min(value);
            scale.high = scale.high.max(value);
        }
        scale
    }

    fn cell(&self, value: f64, decimals: usize) -> Cell<'static> {
        let cell = Cell::from(Line::from(format!("{value:.decimals$}")).right_aligned());
        if self.low < self.high && value.is_finite() {
            cell.style(gradient((value - self.low) / (self.high - self.low)))
        } else {
            cell
        }
    }
}

fn gradient(t: f64) -> Color {
    let low = [255., 123., 114.];
    let mid = [246., 201., 94.];
    let high = [74., 222., 176.];
    let (a, b, t) = if t <= 0.5 {
        (low, mid, t * 2.)
    } else {
        (mid, high, t * 2. - 1.)
    };
    let channel = |i: usize| (a[i] + t * (b[i] - a[i])).round() as u8;
    Color::Rgb(channel(0), channel(1), channel(2))
}

fn scale_legend() -> Line<'static> {
    Line::from(vec![
        Span::styled(" low ", gradient(0.)),
        Span::styled("──", gradient(0.25)),
        Span::styled("──", gradient(0.5)),
        Span::styled("──", gradient(0.75)),
        Span::styled(" high ", gradient(1.)),
    ])
    .right_aligned()
}

pub fn muted<'a>(text: &'a str) -> Span<'a> {
    Span::styled(text, Style::default().fg(Color::DarkGray))
}
