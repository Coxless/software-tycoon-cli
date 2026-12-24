use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Axis, Block, Borders, Cell, Chart, Dataset, Gauge, GraphType, List, ListItem, Paragraph, Row,
    Sparkline, Table, Wrap,
};

use crate::domain::state::ComponentRole;
use crate::tui::app::{App, FocusPanel};

fn focus_border_style(active: bool) -> Style {
    if active {
        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn role_label(role: ComponentRole) -> &'static str {
    match role {
        ComponentRole::Quality => "QUAL",
        ComponentRole::Capacity => "CAP",
        ComponentRole::Stability => "STAB",
        ComponentRole::Generation => "GEN",
        ComponentRole::AutoRecovery => "AUTO",
    }
}

pub fn render(frame: &mut Frame<'_>, app: &App) {
    let area = frame.area();
    let bg_block = Block::default().style(Style::default().bg(Color::Black).fg(Color::White));
    frame.render_widget(bg_block, area);

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Header / KPIs
            Constraint::Length(8), // Pipeline Gauge + Cumulative Ships Chart + SpS Sparkline
            Constraint::Min(10),   // Main workspace: Components/Upgrades | Incidents
            Constraint::Length(7), // Event/Build log
            Constraint::Length(2), // Footer / keybindings & status
        ])
        .split(area);

    render_header(frame, root[0], app);
    render_telemetry(frame, root[1], app);
    render_workspace(frame, root[2], app);
    render_logs(frame, root[3], app);
    render_footer(frame, root[4], app);
}

fn render_header(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let conn_span = if app.daemon_online {
        Span::styled(
            " ONLINE ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            " OFFLINE ",
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        )
    };

    let content = match &app.snapshot {
        Some(snap) => Line::from(vec![
            Span::styled(
                " SOFTWARE TYCOON ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            conn_span,
            Span::raw("  "),
            Span::styled("Ships: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.2}", snap.ships),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" (total {:.2})", snap.total_ships),
                Style::default().fg(Color::DarkGray),
            ),
            Span::raw("  |  "),
            Span::styled("SpS: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.2}", snap.effective_sps),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  |  "),
            Span::styled("Commit: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("+{:.2}", snap.commit_power),
                Style::default().fg(Color::White),
            ),
            Span::raw("  |  "),
            Span::styled("RL: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!(
                    "{}/{} (+{}/s)",
                    snap.rate_limit.tokens,
                    snap.rate_limit.max_tokens,
                    snap.rate_limit.refill_per_sec
                ),
                Style::default().fg(if snap.rate_limit.tokens == 0 {
                    Color::Red
                } else {
                    Color::Cyan
                }),
            ),
            Span::raw("  |  "),
            Span::styled("IncMult: ", Style::default().fg(Color::Gray)),
            Span::styled(
                format!("{:.2}x", snap.incident_multiplier),
                Style::default().fg(if snap.incident_multiplier < 0.99 {
                    Color::Red
                } else {
                    Color::Green
                }),
            ),
        ]),
        None => Line::from(vec![
            Span::styled(
                " SOFTWARE TYCOON ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            conn_span,
            Span::raw("  Waiting for daemon state..."),
        ]),
    };

    let header = Paragraph::new(content).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(" CI/CD Factory Monitor "),
    );
    frame.render_widget(header, area);
}

fn render_telemetry(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(34),
            Constraint::Percentage(40),
            Constraint::Percentage(26),
        ])
        .split(area);

    // Left: Pipeline utilization gauge + queue info
    let pipeline_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if app.is_bottlenecked() {
            Color::Yellow
        } else {
            Color::DarkGray
        }))
        .title(" Pipeline Capacity & Queue ");
    let inner = pipeline_block.inner(cols[0]);
    frame.render_widget(pipeline_block, cols[0]);

    let pipe_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(1)])
        .split(inner);

    let ratio = app.utilization_ratio();
    let gauge_color = if app.is_bottlenecked() {
        Color::Red
    } else if ratio > 0.8 {
        Color::Yellow
    } else {
        Color::Green
    };
    let gauge_label = match &app.snapshot {
        Some(snap) => format!(
            "gen {:.2} / cap {:.2} SpS ({:.0}%)",
            snap.raw_generation_sps,
            snap.pipeline_capacity_sps,
            ratio * 100.0
        ),
        None => "no data".to_owned(),
    };
    let gauge = Gauge::default()
        .gauge_style(Style::default().fg(gauge_color).bg(Color::DarkGray))
        .ratio(ratio)
        .label(gauge_label);
    frame.render_widget(gauge, pipe_rows[0]);

    let queue_line = match &app.snapshot {
        Some(snap) => {
            if app.is_bottlenecked() {
                Line::from(vec![
                    Span::styled(
                        "BOTTLENECK ",
                        Style::default()
                            .fg(Color::Red)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!(
                        "build_queue={:.2} (add CI/CD Runner)",
                        snap.build_queue
                    )),
                ])
            } else {
                Line::from(vec![
                    Span::styled("FLOWING    ", Style::default().fg(Color::Green)),
                    Span::raw(format!("build_queue={:.2}", snap.build_queue)),
                ])
            }
        }
        None => Line::from("build_queue=--"),
    };
    frame.render_widget(Paragraph::new(queue_line), pipe_rows[1]);

    // Middle: Cumulative Ships vs Time chart
    render_ship_chart(frame, cols[1], app);

    // Right: SpS sparkline
    let spark_data = app.sps_sparkline_data();
    let max_sps = app
        .sps_history
        .iter()
        .copied()
        .fold(0.0_f64, f64::max);
    let spark = Sparkline::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(format!(" Throughput (peak {max_sps:.1} SpS) ")),
        )
        .data(&spark_data)
        .style(Style::default().fg(Color::Cyan));
    frame.render_widget(spark, cols[2]);
}

fn render_ship_chart(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(" Cumulative Ships Over Time ");

    if app.ship_history.len() < 2 {
        let placeholder = Paragraph::new("Collecting history points (every 5s)...").block(block);
        frame.render_widget(placeholder, area);
        return;
    }

    let x_min = app
        .ship_history
        .first()
        .map_or(0.0, |(t, _)| *t);
    let x_max = app
        .ship_history
        .last()
        .map_or(1.0, |(t, _)| (*t).max(x_min + 1.0));
    let y_min = app
        .ship_history
        .iter()
        .map(|(_, s)| *s)
        .fold(f64::INFINITY, f64::min);
    let y_min = if y_min.is_finite() { y_min } else { 0.0 };
    let y_max = app
        .ship_history
        .iter()
        .map(|(_, s)| *s)
        .fold(0.0_f64, f64::max)
        .max(y_min + 1.0);

    let dataset = Dataset::default()
        .name("total_ships")
        .marker(symbols::Marker::Braille)
        .graph_type(GraphType::Line)
        .style(Style::default().fg(Color::Yellow))
        .data(&app.ship_history);

    let chart = Chart::new(vec![dataset])
        .block(block)
        .x_axis(
            Axis::default()
                .style(Style::default().fg(Color::DarkGray))
                .bounds([x_min, x_max])
                .labels(vec![
                    Span::raw(format!("{x_min:.0}s")),
                    Span::raw(format!("{x_max:.0}s")),
                ]),
        )
        .y_axis(
            Axis::default()
                .style(Style::default().fg(Color::DarkGray))
                .bounds([y_min, y_max])
                .labels(vec![
                    Span::raw(format!("{y_min:.0}")),
                    Span::raw(format!("{y_max:.0}")),
                ]),
        );

    frame.render_widget(chart, area);
}

fn render_workspace(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(area);

    let left_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(cols[0]);

    render_components(frame, left_rows[0], app);
    render_upgrades(frame, left_rows[1], app);
    render_incidents(frame, cols[1], app);
}

fn render_components(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let focused = app.focus == FocusPanel::Components;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(focus_border_style(focused))
        .title(" [1] Components (b/Enter: buy 1) ");

    let Some(snap) = &app.snapshot else {
        frame.render_widget(Paragraph::new("Loading...").block(block), area);
        return;
    };

    let header = Row::new(vec!["ID", "Name", "Role", "Owned", "Cost", "SpS"]).style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row<'_>> = snap
        .components
        .iter()
        .enumerate()
        .map(|(idx, comp)| {
            let selected = idx == app.selected_component;
            let affordable = snap.ships >= (comp.next_cost as f64);
            let style = if selected && focused {
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else if selected {
                Style::default().bg(Color::DarkGray).fg(Color::White)
            } else if affordable {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::Gray)
            };
            Row::new(vec![
                Cell::from(comp.id.as_str()),
                Cell::from(comp.name.as_str()),
                Cell::from(role_label(comp.role)),
                Cell::from(comp.owned.to_string()),
                Cell::from(comp.next_cost.to_string()),
                Cell::from(format!("{:.1}", comp.base_sps)),
            ])
            .style(style)
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(17),
            Constraint::Min(14),
            Constraint::Length(5),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Length(6),
        ],
    )
    .header(header)
    .block(block);

    frame.render_widget(table, area);
}

fn render_upgrades(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let focused = app.focus == FocusPanel::Upgrades;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(focus_border_style(focused))
        .title(" [2] Upgrades (b/Enter: buy) ");

    let Some(snap) = &app.snapshot else {
        frame.render_widget(Paragraph::new("Loading...").block(block), area);
        return;
    };

    let items: Vec<ListItem<'_>> = snap
        .upgrades
        .iter()
        .enumerate()
        .map(|(idx, upg)| {
            let selected = idx == app.selected_upgrade;
            let tag = if upg.purchased {
                "[OWNED]"
            } else if snap.ships >= (upg.cost as f64) {
                "[READY]"
            } else {
                "[LOCK ]"
            };
            let style = if selected && focused {
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else if selected {
                Style::default().bg(Color::DarkGray).fg(Color::White)
            } else if upg.purchased {
                Style::default().fg(Color::DarkGray)
            } else if snap.ships >= (upg.cost as f64) {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::Gray)
            };
            ListItem::new(format!(
                "{tag} {:<16} {:>6} | {}",
                upg.id, upg.cost, upg.description
            ))
            .style(style)
        })
        .collect();

    frame.render_widget(List::new(items).block(block), area);
}

fn render_incidents(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let focused = app.focus == FocusPanel::Incidents;
    let count = app
        .snapshot
        .as_ref()
        .map_or(0, |s| s.active_incidents.len());
    let title = format!(" [3] Incidents ({count}) (←/→: action, Enter: hotfix) ");
    let border_style = if count > 0 && !focused {
        Style::default().fg(Color::Red)
    } else {
        focus_border_style(focused)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(title);

    let Some(snap) = &app.snapshot else {
        frame.render_widget(Paragraph::new("Loading...").block(block), area);
        return;
    };

    if snap.active_incidents.is_empty() {
        let ok = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "ALL SYSTEMS NOMINAL",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "No active incidents detected.",
                Style::default().fg(Color::DarkGray),
            )),
        ])
        .block(block);
        frame.render_widget(ok, area);
        return;
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4), Constraint::Min(3)])
        .split(inner);

    let list_items: Vec<ListItem<'_>> = snap
        .active_incidents
        .iter()
        .enumerate()
        .map(|(idx, inc)| {
            let selected = idx == app.selected_incident;
            let sev_color = match inc.severity.as_str() {
                "critical" => Color::Red,
                "warn" => Color::Yellow,
                _ => Color::Cyan,
            };
            let style = if selected && focused {
                Style::default()
                    .bg(Color::Blue)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else if selected {
                Style::default().bg(Color::DarkGray).fg(Color::White)
            } else {
                Style::default().fg(sev_color)
            };
            ListItem::new(format!(
                "[{}] {} {}",
                inc.severity.to_uppercase(),
                inc.id,
                inc.summary
            ))
            .style(style)
        })
        .collect();
    frame.render_widget(List::new(list_items), rows[0]);

    if let Some(inc) = snap.active_incidents.get(app.selected_incident) {
        let mut action_spans = vec![Span::styled("Actions: ", Style::default().fg(Color::Gray))];
        for (idx, action) in inc.actions.iter().enumerate() {
            if idx == app.selected_action {
                action_spans.push(Span::styled(
                    format!(" [{action}] "),
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                action_spans.push(Span::styled(
                    format!("  {action}  "),
                    Style::default().fg(Color::Cyan),
                ));
            }
        }

        let mut detail_lines = vec![
            Line::from(action_spans),
            Line::from(Span::styled(
                "--------------------------------",
                Style::default().fg(Color::DarkGray),
            )),
        ];
        for line in inc.log_detail.lines() {
            detail_lines.push(Line::from(Span::styled(
                line,
                Style::default().fg(Color::White),
            )));
        }

        let detail = Paragraph::new(detail_lines).wrap(Wrap { trim: false });
        frame.render_widget(detail, rows[1]);
    }
}

fn render_logs(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(format!(" Build & Event Log ({}) ", app.logs.len()));
    let inner_height = block.inner(area).height as usize;

    let start = app.logs.len().saturating_sub(inner_height);
    let lines: Vec<Line<'_>> = app
        .logs
        .iter()
        .skip(start)
        .map(|entry| {
            let level_color = match entry.level.as_str() {
                "error" => Color::Red,
                "warn" => Color::Yellow,
                _ => Color::Green,
            };
            Line::from(vec![
                Span::styled(
                    format!("[{}/{}] ", entry.source, entry.level),
                    Style::default().fg(level_color),
                ),
                Span::raw(&entry.message),
            ])
        })
        .collect();

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let keys = Line::from(vec![
        Span::styled(" [Space/c] ", Style::default().fg(Color::Cyan)),
        Span::raw("Commit  "),
        Span::styled("[b/Enter] ", Style::default().fg(Color::Cyan)),
        Span::raw("Buy/Hotfix  "),
        Span::styled("[Tab/1-3] ", Style::default().fg(Color::Cyan)),
        Span::raw("Panel  "),
        Span::styled("[j/k/↑↓] ", Style::default().fg(Color::Cyan)),
        Span::raw("Select  "),
        Span::styled("[h/l/←→] ", Style::default().fg(Color::Cyan)),
        Span::raw("Action  "),
        Span::styled("[r] ", Style::default().fg(Color::Cyan)),
        Span::raw("Refresh  "),
        Span::styled("[q] ", Style::default().fg(Color::Cyan)),
        Span::raw("Quit"),
    ]);

    let status = match &app.status_message {
        Some(msg) => Line::from(Span::styled(
            format!(" {msg}"),
            Style::default().fg(Color::Yellow),
        )),
        None => Line::from(""),
    };

    frame.render_widget(Paragraph::new(vec![keys, status]), area);
}
