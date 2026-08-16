use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    symbols,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, Paragraph, Tabs},
};

use crate::app::App;

/// Render the APP UI.
pub fn render(app: &mut App, frame: &mut Frame) {
    let [top, tab, main] = get_layout_rects(frame);

    render_top(frame, top);
    render_tabs(app, frame, tab);
    render_list(app, frame, main);

    if app.show_panel {
        render_panel(app, frame);
    }
}

/// APP layout: [top, tab, main].
fn get_layout_rects(frame: &mut Frame) -> [Rect; 3] {
    let layout = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .spacing(1);
    frame.area().layout(&layout)
}

/// Render top layout.
fn render_top(frame: &mut Frame, area: Rect) {
    let title = Line::from_iter([
        Span::from("Connection Manager").bold(),
        Span::from(" (Press '?' to get help)"),
    ]);
    frame.render_widget(title.centered(), area);
}

/// Render the tabs.
fn render_tabs(app: &App, frame: &mut Frame, area: Rect) {
    let tabs = Tabs::new(vec!["SSH", "FTP", "SFTP"])
        .style(Color::White)
        .highlight_style(Style::default().magenta().on_black().bold())
        .select(app.tab_idx)
        .divider(symbols::DOT)
        .padding(" ", " ");
    frame.render_widget(tabs, area);
}

/// Render connection list.
fn render_list(app: &mut App, frame: &mut Frame, area: Rect) {
    let items = match app.tab_idx {
        0 => &app.conns.config.ssh,
        1 => &app.conns.config.ftp,
        2 => &app.conns.config.sftp,
        _ => unreachable!(),
    };
    let list = List::new(items)
        .style(Color::White)
        .highlight_style(Modifier::REVERSED)
        .highlight_symbol("> ");

    frame.render_stateful_widget(list, area, &mut app.list_state);
}

/// Render connection add panel.
fn render_panel(app: &mut App, frame: &mut Frame) {
    let panel_area = centered_rect(60, 40, frame.area());
    frame.render_widget(Clear, panel_area);
    let panel = Paragraph::new("这是你的悬浮面板\n按 'a' 再次关闭")
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Add Connection")
                .title_alignment(Alignment::Center),
        )
        .style(Style::default().bg(Color::Black).fg(Color::White));
    frame.render_widget(panel, panel_area);
    todo!()
}

/// Get panel Rect.
fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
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
        .split(popup_layout[1])[1]
}
