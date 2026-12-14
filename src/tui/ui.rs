//! Rendering of the interactive dashboard.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Cell, Clear, Gauge, Paragraph, Row, Table, TableState, Wrap,
};

use crate::anonymity::AnonymityLevel;
use crate::report::CheckResult;

use super::model::{Dashboard, Geometry};
use super::settings::{FIELDS, Panel};

/// Information shown around the live results.
pub struct View {
    pub judge: String,
    pub workers: usize,
    pub show_credentials: bool,
    pub export_path: String,
}

const KEYS: &[(&str, &str)] = &[
    ("q", "quit"),
    ("jk ↑↓", "move"),
    ("f", "filter"),
    ("s", "sort"),
    ("e", "export"),
    ("r", "recheck"),
    ("S", "settings"),
    ("?", "help"),
];
const HELP: &[(&str, &str)] = &[
    ("q / Esc", "quit the dashboard"),
    ("?", "toggle this help"),
    ("↑ / k", "select previous proxy"),
    ("↓ / j", "select next proxy"),
    ("PgUp/PgDn", "move one page"),
    ("g / G", "first / last proxy"),
    ("f", "cycle filter: all → alive → dead"),
    ("s", "cycle sort: latency → proxy → status"),
    ("r", "re-check the selected proxy"),
    ("R", "re-check all dead proxies"),
    ("S", "open settings panel"),
    ("wheel", "scroll the results"),
    ("click", "select a row"),
];

pub fn draw(frame: &mut Frame, app: &mut Dashboard, view: &View, panel: Option<&Panel>) {
    let area = frame.area();
    let [header, body, details, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(6),
        Constraint::Length(4),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_header(frame, app, view, header);
    draw_results(frame, app, view, body);
    draw_details(frame, app, view, details);
    draw_footer(frame, app, footer);

    if app.help {
        draw_help(frame, view, area);
    }
    if let Some(panel) = panel {
        draw_panel(frame, panel);
    }
}

fn draw_header(frame: &mut Frame, app: &Dashboard, view: &View, area: Rect) {
    let title = Line::from(vec![
        Span::styled(
            " proxyforge ",
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("· {} workers · judge {} ", view.workers, view.judge),
            Style::new().fg(Color::DarkGray),
        ),
    ]);

    let timing = if app.is_finished() {
        format!("done in {}", human_duration(app.elapsed()))
    } else {
        human_duration(app.elapsed())
    };
    let stats = format!(
        "{}/{} · {} alive · {} dead · {timing} ",
        app.checked(),
        app.total(),
        app.alive(),
        app.dead(),
    );

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(title)
        .title_top(Line::from(Span::styled(stats, Style::new().fg(Color::Gray))).right_aligned());

    let gauge = Gauge::default()
        .block(block)
        .gauge_style(Style::new().fg(Color::Cyan).bg(Color::Black))
        .ratio(app.progress().clamp(0.0, 1.0))
        .label(format!("{:.0}%", app.progress() * 100.0));

    frame.render_widget(gauge, area);
}

fn draw_results(frame: &mut Frame, app: &mut Dashboard, view: &View, area: Rect) {
    let rows = app.visible();
    let title = format!(
        " results · filter: {} · sort: {} · {} shown ",
        app.filter().label(),
        app.sort().as_str(),
        rows.len()
    );
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(title);

    if rows.is_empty() {
        let message = if app.checked() == 0 {
            "waiting for results…"
        } else {
            "no proxy matches the current filter"
        };
        let paragraph = Paragraph::new(message)
            .block(block)
            .alignment(Alignment::Center)
            .style(Style::new().fg(Color::DarkGray));
        frame.render_widget(paragraph, area);
        return;
    }

    let header = Row::new([
        "Proxy",
        "Proto",
        "Status",
        "Latency",
        "Anonymity",
        "Exit IP",
        "Geo",
        "Detail",
    ])
    .style(Style::new().fg(Color::Gray).add_modifier(Modifier::BOLD));

    let table_rows: Vec<Row> = rows
        .iter()
        .map(|result| row(result, view.show_credentials))
        .collect();

    let widths = [
        Constraint::Length(29),
        Constraint::Length(7),
        Constraint::Length(8),
        Constraint::Length(9),
        Constraint::Length(12),
        Constraint::Length(15),
        Constraint::Length(14),
        Constraint::Min(10),
    ];

    let table = Table::new(table_rows, widths)
        .header(header)
        .block(block)
        .row_highlight_style(
            Style::new()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("› ");

    let mut state = TableState::new().with_selected(Some(app.selected_index()));
    frame.render_stateful_widget(table, area, &mut state);

    // Remember where the table is and how far it scrolled, so mouse clicks
    // can be mapped back to results.
    app.set_table_geometry(
        *state.offset_mut(),
        Geometry {
            x: area.x,
            y: area.y,
            width: area.width,
            height: area.height,
        },
    );
}

fn row(result: &CheckResult, show_credentials: bool) -> Row<'static> {
    let endpoint = if show_credentials {
        result.proxy.to_url()
    } else {
        result.proxy.redacted()
    };

    let status = if result.alive {
        Cell::from("● alive").style(Style::new().fg(Color::Green))
    } else {
        Cell::from("○ dead").style(Style::new().fg(Color::Red))
    };

    let anonymity = match result.anonymity {
        Some(AnonymityLevel::Elite) => Cell::from("elite").style(Style::new().fg(Color::Green)),
        Some(AnonymityLevel::Anonymous) => {
            Cell::from("anonymous").style(Style::new().fg(Color::Yellow))
        }
        Some(AnonymityLevel::Transparent) => {
            Cell::from("transparent").style(Style::new().fg(Color::Gray))
        }
        Some(AnonymityLevel::Unknown) => {
            Cell::from("unknown").style(Style::new().fg(Color::DarkGray))
        }
        None => Cell::from("-").style(Style::new().fg(Color::DarkGray)),
    };

    let detail = match &result.error {
        Some(error) => shorten(error, 36),
        None => format!("HTTP {}", result.status_code.unwrap_or_default()),
    };

    Row::new(vec![
        Cell::from(endpoint),
        Cell::from(result.proxy.protocol.as_str()),
        status,
        latency_cell(result.latency_ms()),
        anonymity,
        Cell::from(result.exit_ip.clone().unwrap_or_else(|| "-".into())),
        geo_cell(result),
        Cell::from(detail),
    ])
}

fn draw_details(frame: &mut Frame, app: &Dashboard, view: &View, area: Rect) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(" details ");

    let lines: Vec<Line> = match app.selected() {
        Some(result) => {
            let endpoint = if view.show_credentials {
                result.proxy.to_url()
            } else {
                result.proxy.redacted()
            };
            let state = if result.alive { "alive" } else { "dead" };
            let anonymity = result
                .anonymity
                .map(|level| level.as_str())
                .unwrap_or("unknown");
            let exit = result.exit_ip.as_deref().unwrap_or("-");

            let summary = Line::from(vec![
                Span::styled(endpoint, Style::new().add_modifier(Modifier::BOLD)),
                Span::styled(
                    format!(
                        " · {state} · {} ms · {anonymity} · exit {exit}",
                        result.latency_ms()
                    ),
                    Style::new().fg(Color::Gray),
                ),
            ]);

            let detail = match (&result.error, result.leaks.is_empty()) {
                (Some(error), _) => {
                    Line::from(Span::styled(error.clone(), Style::new().fg(Color::Red)))
                }
                (None, false) => Line::from(format!("leaks: {}", result.leaks.join(" | "))),
                (None, true) => Line::from(Span::styled(
                    "no forwarding headers visible",
                    Style::new().fg(Color::DarkGray),
                )),
            };

            vec![summary, detail]
        }
        None => vec![Line::from(Span::styled(
            "nothing selected",
            Style::new().fg(Color::DarkGray),
        ))],
    };

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_footer(frame: &mut Frame, app: &Dashboard, area: Rect) {
    if let Some(notice) = &app.notice {
        frame.render_widget(
            Paragraph::new(format!(" » {notice}")).style(Style::new().fg(Color::Yellow)),
            area,
        );
        return;
    }

    let mut spans = Vec::new();
    for (index, (key, description)) in KEYS.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(
            format!("[{key}]"),
            Style::new().fg(Color::Cyan),
        ));
        spans.push(Span::styled(
            format!(" {description}"),
            Style::new().fg(Color::DarkGray),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_help(frame: &mut Frame, view: &View, area: Rect) {
    let popup = centered(area, 64, 74);
    frame.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from(Span::styled(
            format!(" proxyforge {}", env!("CARGO_PKG_VERSION")),
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for (key, description) in HELP {
        lines.push(Line::from(vec![
            Span::styled(format!("{key:<11}"), Style::new().fg(Color::Yellow)),
            Span::raw(*description),
        ]));
        if *key == "S" {
            lines.push(Line::from(vec![
                Span::styled(format!("{:<11}", "e"), Style::new().fg(Color::Yellow)),
                Span::raw(format!(
                    "export visible alive endpoints to {}",
                    view.export_path
                )),
            ]));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "checks keep running while you browse",
        Style::new().fg(Color::DarkGray),
    )));

    let paragraph = Paragraph::new(Text::from(lines))
        .block(Block::bordered().title(" help "))
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, popup);
}

/// The settings overlay opened with S.
fn draw_panel(frame: &mut Frame, panel: &Panel) {
    let height = FIELDS.len() as u16 + 4;
    let popup = centered_exact(frame.area(), 62, height);
    frame.render_widget(Clear, popup);

    let mut lines = vec![Line::from("")];
    for (index, field) in FIELDS.iter().enumerate() {
        let focused = index == panel.field;
        let value = panel.settings.value_of(index);
        let hint = match field.kind {
            super::settings::FieldKind::Text => String::new(),
            _ => "  ◀ ▶".to_string(),
        };

        let style = if focused {
            Style::new()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        lines.push(Line::from(vec![
            Span::styled(format!(" {:<18}", field.label), style),
            Span::styled(format!("{value}{hint}"), style),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Enter: apply & restart · Esc: cancel · ↑↓: field",
        Style::new().fg(Color::DarkGray),
    )));

    let paragraph =
        Paragraph::new(lines).block(Block::bordered().border_type(BorderType::Rounded).title(
            Span::styled(
                " settings ",
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
        ));
    frame.render_widget(paragraph, popup);
}

/// A centered box with exact dimensions, used by the settings overlay.
fn centered_exact(area: Rect, width: u16, height: u16) -> Rect {
    let x = area
        .x
        .saturating_add((area.width.saturating_sub(width)) / 2);
    let y = area
        .y
        .saturating_add((area.height.saturating_sub(height)) / 2);
    Rect {
        x,
        y,
        width: width.min(area.width),
        height: height.min(area.height),
    }
}

fn centered(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let vertical = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(vertical[1])[1]
}

/// Latency coloured by how slow the proxy answered.
fn latency_cell(latency_ms: u128) -> Cell<'static> {
    let color = if latency_ms < 300 {
        Color::Green
    } else if latency_ms < 1000 {
        Color::Yellow
    } else {
        Color::Red
    };
    Cell::from(format!("{:>6} ms", latency_ms)).style(Style::new().fg(color))
}

/// Geo column: flag emoji plus ASN when the code is known.
fn geo_cell(result: &CheckResult) -> Cell<'static> {
    let Some(geo) = &result.geo else {
        return Cell::from("-").style(Style::new().fg(Color::DarkGray));
    };

    let mut label = String::new();
    if let Some(flag) = geo.code.as_deref().and_then(flag_of) {
        label.push_str(&flag);
        label.push(' ');
    } else if let Some(code) = &geo.code {
        label.push_str(code);
        label.push(' ');
    }
    if let Some(asn) = geo.asn {
        label.push_str(&format!("AS{asn}"));
    }
    if label.is_empty() {
        label.push('-');
    }
    Cell::from(label)
}

/// Turns an ISO 3166-1 code into its regional indicator emoji.
fn flag_of(code: &str) -> Option<String> {
    let mut chars = code.chars();
    let first = chars.next()?;
    let second = chars.next()?;
    if !first.is_ascii_uppercase() || !second.is_ascii_uppercase() {
        return None;
    }
    let base = 'A' as u32;
    let first = char::from_u32(0x1F1E6 + first as u32 - base)?;
    let second = char::from_u32(0x1F1E6 + second as u32 - base)?;
    Some(format!("{first}{second}"))
}

fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut shortened: String = text.chars().take(max.saturating_sub(1)).collect();
    shortened.push('…');
    shortened
}

fn human_duration(duration: std::time::Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1000 {
        format!("{millis} ms")
    } else {
        format!("{:.1} s", duration.as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Sort;
    use crate::proxy::{Protocol, Proxy};
    use std::time::Duration;

    fn alive(port: u16, latency_ms: u64) -> CheckResult {
        CheckResult::alive(
            Proxy::new(Protocol::Http, "10.0.0.1", port),
            Duration::from_millis(latency_ms),
            Some(200),
        )
    }

    fn dead(port: u16) -> CheckResult {
        CheckResult::dead(
            Proxy::new(Protocol::Socks5, "10.0.0.2", port),
            Duration::from_millis(500),
            "cannot connect to proxy: refused",
        )
    }

    fn render(app: &mut Dashboard, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let view = View {
            judge: "httpbin.org/get".into(),
            workers: 100,
            show_credentials: false,
            export_path: "proxyforge-export.txt".into(),
        };
        let borrowed = &mut *app;
        terminal
            .draw(|frame| draw(frame, borrowed, &view, None))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..height {
            for x in 0..width {
                let index = (y * width + x) as usize;
                screen.push_str(buffer.content[index].symbol());
            }
            screen.push('\n');
        }
        screen
    }

    #[test]
    fn renders_results_header_and_details() {
        let mut app = Dashboard::new(2, Sort::Latency);
        app.push(alive(8080, 120));
        app.push(dead(1080));

        let screen = render(&mut app, 110, 24);

        assert!(screen.contains("proxyforge"));
        assert!(screen.contains("2/2 ·"));
        assert!(screen.contains("results · filter: all · sort: latency"));
        assert!(screen.contains("http://10.0.0.1:8080"));
        assert!(screen.contains("alive"));
        assert!(screen.contains("dead"));
        assert!(screen.contains("elite") || screen.contains("unknown"));
        assert!(screen.contains("[q] quit"));

        // The details pane shows the selected row; move to the dead one.
        app.select_last();
        let screen = render(&mut app, 110, 24);
        assert!(screen.contains("cannot connect to proxy"));
    }

    #[test]
    fn empty_state_waits_for_results() {
        let mut app = Dashboard::new(3, Sort::Latency);
        let screen = render(&mut app, 100, 20);
        assert!(screen.contains("waiting for results"));
        assert!(screen.contains("0/3 ·"));
    }

    #[test]
    fn filtered_empty_state_is_explained() {
        let mut app = Dashboard::new(1, Sort::Latency);
        app.push(alive(1, 10));
        app.cycle_filter(); // alive only, row stays
        app.cycle_filter(); // dead only, nothing left
        let screen = render(&mut app, 100, 20);
        assert!(screen.contains("no proxy matches the current filter"));
    }

    #[test]
    fn help_overlay_lists_keys() {
        let mut app = Dashboard::new(0, Sort::Latency);
        app.toggle_help();
        let screen = render(&mut app, 100, 30);
        assert!(screen.contains("help"));
        assert!(screen.contains("quit the dashboard"));
        assert!(screen.contains("cycle filter"));
        assert!(screen.contains("re-check all dead proxies"));
        assert!(screen.contains("open settings panel"));
        assert_eq!(screen.matches("re-check the selected proxy").count(), 1);
        assert_eq!(screen.matches("export visible alive endpoints").count(), 1);
    }

    #[test]
    fn help_overlay_uses_configured_export_path() {
        let mut app = Dashboard::new(0, Sort::Latency);
        app.toggle_help();
        let backend = ratatui::backend::TestBackend::new(100, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let view = View {
            judge: "127.0.0.1:8080".into(),
            workers: 10,
            show_credentials: false,
            export_path: "custom-alive.txt".into(),
        };
        terminal
            .draw(|frame| draw(frame, &mut app, &view, None))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..30 {
            for x in 0..100 {
                screen.push_str(buffer.content[(y * 100 + x) as usize].symbol());
            }
            screen.push('\n');
        }
        assert!(screen.contains("custom-alive.txt"), "{screen}");
        assert!(!screen.contains("proxyforge-export.txt"), "{screen}");
    }

    #[test]
    fn shorten_keeps_short_text_and_truncates_long_text() {
        assert_eq!(shorten("short", 10), "short");
        assert_eq!(shorten("abcdefghij", 5), "abcd…");
    }
}
