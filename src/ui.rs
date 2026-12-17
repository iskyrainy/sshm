//! All widget rendering for the TUI.
//!
//! Rendering is deliberately side-effect free apart from ratatui's stateful
//! table scroll offsets: it reads `App` state and draws the current screen,
//! then an optional transfer overlay, then the modal dialog on top.

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    symbols,
    text::{Line, Span, Text},
    widgets::{
        Block, BorderType, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Tabs, Wrap,
    },
};

use crate::{
    app::{
        App, ConfirmDialog, ConnectionForm, Dialog, FORM_FIELD_LABELS, HelpContext, InputDialog,
        MessageDialog, Notice, NoticeKind, Screen, TransferPanelState,
    },
    browser::{ActivePane, Pane},
    config::ConnType,
    remote::RemoteKind,
    transfer::{TransferJobView, TransferManager, TransferOptions, TransferStatus},
};

const ACCENT: Color = Color::Cyan;
const DIM: Color = Color::DarkGray;

fn accent_style() -> Style {
    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
}

fn dim_style() -> Style {
    Style::default().fg(DIM)
}

fn white_style() -> Style {
    Style::default().fg(Color::White)
}

fn error_style() -> Style {
    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
}

fn success_style() -> Style {
    Style::default().fg(Color::Green)
}

fn warning_style() -> Style {
    Style::default().fg(Color::Yellow)
}

fn pane_border_style(active: bool) -> Style {
    if active {
        Style::default().fg(ACCENT)
    } else {
        Style::default().fg(DIM)
    }
}

fn table_highlight_style(active: bool) -> Style {
    if active {
        Style::default()
            .fg(Color::Black)
            .bg(ACCENT)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::REVERSED)
    }
}

fn status_style(status: TransferStatus) -> Style {
    match status {
        TransferStatus::Completed => success_style(),
        TransferStatus::Failed => error_style(),
        TransferStatus::Cancelled => dim_style(),
        TransferStatus::Cancelling => warning_style(),
        TransferStatus::Running | TransferStatus::Preparing => accent_style(),
        TransferStatus::Queued | TransferStatus::Connecting => white_style(),
    }
}

/// Render the whole application.
pub fn render(app: &mut App, frame: &mut Frame) {
    match app.screen {
        Screen::Connections => render_connections(app, frame),
        Screen::Browser => render_browser(app, frame),
    }

    if app.screen == Screen::Browser {
        let App {
            transfer_panel,
            transfers,
            ..
        } = app;
        if let (Some(panel), Some(manager)) = (transfer_panel.as_mut(), transfers.as_ref()) {
            render_transfer_overlay(panel, manager, frame);
        }
    }

    if let Some(dialog) = app.dialog.as_ref() {
        render_dialog(dialog, frame);
    }
}

// ----------------------------------------------------------------------
// Connection manager
// ----------------------------------------------------------------------

fn render_connections(app: &mut App, frame: &mut Frame) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(frame.area());

    render_header(frame, chunks[0], "连接管理");
    render_tabs(app, frame, chunks[1]);
    render_connection_table(app, frame, chunks[2]);

    if let Some(notice) = app.notice.as_ref() {
        render_notice(frame, chunks[3], notice);
    } else {
        let path = single_line(&app.store.path.display().to_string());
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("配置：", dim_style()),
                Span::styled(path, dim_style()),
            ])),
            chunks[3],
        );
    }

    render_hints(
        frame,
        chunks[4],
        &["↑↓ 移动  ←/→/Tab 标签  Enter 连接  a 新增  e 编辑  d 删除  ? 帮助  q 退出"],
    );
}

fn render_header(frame: &mut Frame, area: Rect, title: &str) {
    let line = Line::from(vec![
        Span::styled(
            " sshm ",
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(single_line(title), accent_style()),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_tabs(app: &App, frame: &mut Frame, area: Rect) {
    let labels: Vec<String> = ConnType::ALL
        .iter()
        .map(|conn_type| format!(" {} ", conn_type.label()))
        .collect();
    let tabs = Tabs::new(labels)
        .select(app.tab.index())
        .highlight_style(accent_style())
        .style(Style::default().fg(Color::Gray))
        .divider(symbols::DOT)
        .padding("", "");
    frame.render_widget(tabs, area);
}

fn render_connection_table(app: &mut App, frame: &mut Frame, area: Rect) {
    let conn_type = app.tab;
    let connections = app.store.config.section(conn_type);
    let count = connections.len();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(DIM))
        .title(format!(" {} 连接 · {} 条 ", conn_type.label(), count));

    if count == 0 {
        let text = Text::from(vec![
            Line::from(""),
            Line::from(format!("暂无 {} 连接", conn_type.label()))
                .style(white_style())
                .centered(),
            Line::from("按 a 新增连接").style(dim_style()).centered(),
        ]);
        frame.render_widget(
            Paragraph::new(text).block(block).wrap(Wrap { trim: false }),
            area,
        );
        return;
    }

    let rows: Vec<Row> = connections
        .iter()
        .map(|connection| {
            Row::new(vec![
                Cell::from(single_line(&connection.name)),
                Cell::from(single_line(&connection.host)),
                Cell::from(connection.port.to_string()),
                Cell::from(single_line(&connection.user)),
            ])
        })
        .collect();

    let header = Row::new(vec![
        Cell::from("名称"),
        Cell::from("主机"),
        Cell::from("端口"),
        Cell::from("用户"),
    ])
    .style(dim_style().add_modifier(Modifier::BOLD));

    let table = Table::new(
        rows,
        [
            Constraint::Length(22),
            Constraint::Fill(1),
            Constraint::Length(6),
            Constraint::Length(12),
        ],
    )
    .header(header)
    .block(block)
    .column_spacing(1)
    .highlight_symbol("▸ ")
    .row_highlight_style(table_highlight_style(true));

    let state: &mut TableState = &mut app.list_states[conn_type.index()];
    if state.selected().is_none() {
        state.select(Some(0));
    } else if let Some(selected) = state.selected()
        && selected >= count
    {
        state.select(Some(count - 1));
    }
    frame.render_stateful_widget(table, area, state);
}

// ----------------------------------------------------------------------
// Dual-pane browser
// ----------------------------------------------------------------------

fn render_browser(app: &mut App, frame: &mut Frame) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(2),
    ])
    .split(frame.area());

    let Some(browser) = app.browser.as_mut() else {
        render_header(frame, chunks[0], "浏览");
        frame.render_widget(
            Paragraph::new("浏览会话不可用，请按 Esc 返回连接管理")
                .style(error_style())
                .centered(),
            chunks[1],
        );
        render_transfer_status(frame, chunks[2], app.transfers.as_ref());
        render_notice_optional(frame, chunks[3], app.notice.as_ref());
        render_browser_hints(frame, chunks[4]);
        return;
    };

    let header = format!(
        "{} · {} · {}",
        browser.connection.conn_type.label(),
        single_line(&browser.connection.name),
        browser.connection.target()
    );
    render_header(frame, chunks[0], &header);

    let panes = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
        .spacing(1)
        .split(chunks[1]);

    let active = browser.active;
    let local_title = format!(
        " 本地 {} ",
        single_line(&browser.local.cwd.display().to_string())
    );
    let (remote_title, remote_empty_text) = if browser.remote.cwd.is_empty() {
        if browser.remote_loading {
            (
                " 远程 · 连接中… ".to_owned(),
                "正在连接并读取远程目录…".to_owned(),
            )
        } else {
            (" 远程 ".to_owned(), "远程目录不可用".to_owned())
        }
    } else if browser.remote_loading {
        (
            format!(" 远程 {} · 加载中… ", single_line(&browser.remote.cwd)),
            "加载中…".to_owned(),
        )
    } else {
        (
            format!(" 远程 {} ", single_line(&browser.remote.cwd)),
            "空目录".to_owned(),
        )
    };

    render_pane(
        frame,
        panes[0],
        &local_title,
        active == ActivePane::Local,
        &mut browser.local,
        "空目录",
    );
    render_pane(
        frame,
        panes[1],
        &remote_title,
        active == ActivePane::Remote,
        &mut browser.remote,
        &remote_empty_text,
    );

    render_transfer_status(frame, chunks[2], app.transfers.as_ref());
    render_notice_optional(frame, chunks[3], app.notice.as_ref());
    render_browser_hints(frame, chunks[4]);
}

fn render_browser_hints(frame: &mut Frame, area: Rect) {
    let lines = vec![
        Line::from("Tab 切换面板  Enter/→ 进入  Backspace/← 上级  Space 标记  r 刷新"),
        Line::from("u 上传  d 下载  h 隐藏  n建 D删 e改 c/x/v 剪贴  t 面板  ? 帮助"),
    ];
    frame.render_widget(Paragraph::new(Text::from(lines)).style(dim_style()), area);
}

fn render_pane<P>(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    active: bool,
    pane: &mut Pane<P>,
    empty_text: &str,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(pane_border_style(active))
        .title(Line::from(title.to_owned()).style(if active {
            accent_style()
        } else {
            Style::default().fg(Color::Gray)
        }));

    if pane.entries.is_empty() {
        let text = Text::from(vec![
            Line::from(""),
            Line::from(empty_text.to_owned())
                .style(dim_style())
                .centered(),
        ]);
        frame.render_widget(
            Paragraph::new(text).block(block).wrap(Wrap { trim: false }),
            area,
        );
        return;
    }

    let rows: Vec<Row> = pane
        .entries
        .iter()
        .map(|entry| {
            let marked = pane.marks.contains(&entry.name);
            let mark_style = if marked {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                dim_style()
            };
            let mut name = single_line(&entry.name);
            match entry.kind {
                RemoteKind::Directory => name.push('/'),
                RemoteKind::Symlink => name.push('@'),
                RemoteKind::File | RemoteKind::Other => {}
            }
            let name_cell = Cell::from(Line::from(vec![
                Span::styled(if marked { "● " } else { "  " }, mark_style),
                Span::raw(name),
            ]));
            let size_cell = Cell::from(if entry.kind == RemoteKind::File {
                format_bytes(entry.size)
            } else {
                "-".to_owned()
            });
            let type_cell = Cell::from(entry.kind.label());
            Row::new(vec![name_cell, size_cell, type_cell])
        })
        .collect();

    let header = Row::new(vec![
        Cell::from("名称"),
        Cell::from("大小"),
        Cell::from("类型"),
    ])
    .style(dim_style().add_modifier(Modifier::BOLD));

    let table = Table::new(
        rows,
        [
            Constraint::Fill(1),
            Constraint::Length(8),
            Constraint::Length(4),
        ],
    )
    .header(header)
    .block(block)
    .column_spacing(1)
    .highlight_symbol("▸ ")
    .row_highlight_style(table_highlight_style(active));

    if pane.table_state.selected().is_none() {
        pane.table_state.select(Some(0));
    } else if let Some(selected) = pane.table_state.selected()
        && selected >= pane.entries.len()
    {
        pane.table_state.select(Some(pane.entries.len() - 1));
    }
    frame.render_stateful_widget(table, area, &mut pane.table_state);
}

fn is_running_status(status: TransferStatus) -> bool {
    matches!(
        status,
        TransferStatus::Connecting
            | TransferStatus::Preparing
            | TransferStatus::Running
            | TransferStatus::Cancelling
    )
}

fn on_off(value: bool) -> &'static str {
    if value { "开" } else { "关" }
}

fn render_transfer_status(frame: &mut Frame, area: Rect, manager: Option<&TransferManager>) {
    let line = match manager {
        None => Line::from(Span::styled("传输：未启动", dim_style())),
        Some(manager) => {
            let total = manager.total_count();
            let running = manager
                .jobs()
                .iter()
                .filter(|job| is_running_status(job.status))
                .count();
            let queued = manager
                .jobs()
                .iter()
                .filter(|job| job.status == TransferStatus::Queued)
                .count();
            if let Some(job) = manager.current() {
                let mut parts = Vec::new();
                if let Some(percent) = job.percent() {
                    parts.push(format!("{percent}%"));
                }
                if job.bytes_total > 0 {
                    parts.push(format!(
                        "{}/{}",
                        format_bytes(job.bytes_done),
                        format_bytes(job.bytes_total)
                    ));
                } else if job.files_total > 0 {
                    parts.push(format!("{}/{} 文件", job.files_done, job.files_total));
                }
                parts.push(format!("并行 {running}/{}", manager.options().parallelism));
                if queued > 0 {
                    parts.push(format!("排队 {queued}"));
                }
                Line::from(vec![
                    Span::styled("传输 ", dim_style()),
                    Span::styled(format!("#{} ", job.id), accent_style()),
                    Span::styled(format!("{} ", job.direction.label()), white_style()),
                    Span::styled(single_line(&job.name), white_style()),
                    Span::styled(
                        format!(" · {} ", job.status.label()),
                        status_style(job.status),
                    ),
                    Span::styled(parts.join(" · "), dim_style()),
                ])
            } else if total == 0 {
                Line::from(Span::styled("传输：暂无任务（按 t 查看）", dim_style()))
            } else {
                Line::from(Span::styled(
                    format!("传输：无进行中任务（共 {total} 个，按 t 查看）"),
                    dim_style(),
                ))
            }
        }
    };
    frame.render_widget(Paragraph::new(line), area);
}

fn render_notice(frame: &mut Frame, area: Rect, notice: &Notice) {
    let (prefix, style) = match notice.kind {
        NoticeKind::Info => ("› ", accent_style()),
        NoticeKind::Success => ("✓ ", success_style()),
        NoticeKind::Error => ("! ", error_style()),
    };
    let line = Line::from(vec![
        Span::styled(prefix, style.add_modifier(Modifier::BOLD)),
        Span::styled(single_line(&notice.text), style),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_notice_optional(frame: &mut Frame, area: Rect, notice: Option<&Notice>) {
    if let Some(notice) = notice {
        render_notice(frame, area, notice);
    } else {
        frame.render_widget(Paragraph::new(""), area);
    }
}

fn render_hints(frame: &mut Frame, area: Rect, lines: &[&str]) {
    let lines: Vec<Line> = lines
        .iter()
        .map(|line| Line::from((*line).to_owned()))
        .collect();
    frame.render_widget(Paragraph::new(Text::from(lines)).style(dim_style()), area);
}

// ----------------------------------------------------------------------
// Transfer overlay
// ----------------------------------------------------------------------

fn render_transfer_overlay(
    panel: &mut TransferPanelState,
    manager: &TransferManager,
    frame: &mut Frame,
) {
    let area = centered_rect(90, 80, frame.area());
    frame.render_widget(Clear, area);

    let options = manager.options();
    let running = manager
        .jobs()
        .iter()
        .filter(|job| is_running_status(job.status))
        .count();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(accent_style())
        .title(format!(
            " 传输任务 · 并行 {running}/{} ",
            options.parallelism
        ))
        .title_alignment(Alignment::Center);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(6),
        Constraint::Length(1),
    ])
    .split(inner);

    let jobs = manager.jobs();
    panel.ensure(jobs.len());

    let rows: Vec<Row> = jobs
        .iter()
        .map(|job| {
            let progress = job
                .percent()
                .map(|percent| format!("{percent}%"))
                .unwrap_or_else(|| "—".to_owned());
            Row::new(vec![
                Cell::from(job.id.to_string()),
                Cell::from(job.direction.label()),
                Cell::from(single_line(&job.name)),
                Cell::from(Line::from(Span::styled(
                    job.status.label(),
                    status_style(job.status),
                ))),
                Cell::from(progress),
            ])
        })
        .collect();
    let header = Row::new(vec![
        Cell::from("#"),
        Cell::from("方向"),
        Cell::from("名称"),
        Cell::from("状态"),
        Cell::from("进度"),
    ])
    .style(dim_style().add_modifier(Modifier::BOLD));
    let table = Table::new(
        rows,
        [
            Constraint::Length(3),
            Constraint::Length(4),
            Constraint::Fill(1),
            Constraint::Length(6),
            Constraint::Length(6),
        ],
    )
    .header(header)
    .column_spacing(1)
    .highlight_symbol("▸ ")
    .row_highlight_style(table_highlight_style(true));
    frame.render_stateful_widget(table, chunks[0], &mut panel.table_state);

    let selected = panel.selected();
    if let Some(job) = jobs.get(selected) {
        frame.render_widget(
            Paragraph::new(job_detail_lines(job, options)).wrap(Wrap { trim: false }),
            chunks[1],
        );
    } else {
        frame.render_widget(
            Paragraph::new(Line::from("暂无传输任务").style(dim_style()).centered()),
            chunks[1],
        );
    }

    frame.render_widget(
        Paragraph::new(
            Line::from("↑↓ 选择  x 取消任务  Esc/t 关闭  ? 帮助  q 退出").style(dim_style()),
        ),
        chunks[2],
    );
}

fn job_detail_lines(job: &TransferJobView, options: TransferOptions) -> Text<'static> {
    let mut lines = vec![
        Line::from(vec![
            Span::styled(format!("#{} ", job.id), accent_style()),
            Span::styled(format!("{} ", job.direction.label()), white_style()),
            Span::styled(single_line(&job.name), white_style()),
            Span::styled(
                format!(" · {}", job.status.label()),
                status_style(job.status),
            ),
        ]),
        Line::from(vec![
            Span::styled("目标：", dim_style()),
            Span::styled(single_line(&job.target), white_style()),
        ]),
    ];

    lines.push(Line::from(vec![
        Span::styled("设置：", dim_style()),
        Span::styled(
            format!(
                "并行 {} · 续传 {} · SHA-256 校验 {}",
                options.parallelism,
                on_off(options.resume),
                on_off(options.verify)
            ),
            white_style(),
        ),
    ]));

    let progress_text = match (job.bytes_total, job.files_total) {
        (total, _) if total > 0 => format!(
            "{}/{} · {}",
            format_bytes(job.bytes_done),
            format_bytes(job.bytes_total),
            job.percent()
                .map(|percent| format!("{percent}%"))
                .unwrap_or_else(|| "—".to_owned())
        ),
        (_, files) if files > 0 => format!(
            "{}/{} 文件 · {}",
            job.files_done,
            job.files_total,
            job.percent()
                .map(|percent| format!("{percent}%"))
                .unwrap_or_else(|| "—".to_owned())
        ),
        _ => job
            .percent()
            .map(|percent| format!("{percent}%"))
            .unwrap_or_else(|| "—".to_owned()),
    };
    lines.push(Line::from(vec![
        Span::styled("进度：", dim_style()),
        Span::styled(progress_text, white_style()),
    ]));

    if let Some(current) = &job.current_file {
        lines.push(Line::from(vec![
            Span::styled("当前：", dim_style()),
            Span::styled(single_line(current), white_style()),
        ]));
    }
    if let Some(error) = &job.error {
        lines.push(Line::from(vec![
            Span::styled("错误：", error_style()),
            Span::styled(single_line(error), error_style()),
        ]));
    }
    Text::from(lines)
}

// ----------------------------------------------------------------------
// Dialogs
// ----------------------------------------------------------------------

fn render_dialog(dialog: &Dialog, frame: &mut Frame) {
    match dialog {
        Dialog::Confirm(confirm) => render_confirm(confirm, frame),
        Dialog::Message(message) => render_message(message, frame),
        Dialog::Help(context) => render_help(*context, frame),
        Dialog::Form(form) => render_form(form, frame),
        Dialog::Input(input) => render_input(input, frame),
    }
}

fn render_input(input: &InputDialog, frame: &mut Frame) {
    let area = centered_rect(70, 30, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(accent_style())
        .title(format!(" {} ", single_line(&input.title)))
        .title_alignment(Alignment::Center);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .split(inner);

    let available = chunks[0].width.saturating_sub(8) as usize;
    let visible = input.value.visible(available, false);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("▸ ", accent_style()),
            Span::styled(format!("{}  ", input.label), accent_style()),
            Span::styled(
                visible.text,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::UNDERLINED),
            ),
        ])),
        chunks[0],
    );
    let cursor_x = chunks[0]
        .x
        .saturating_add(6)
        .saturating_add(visible.cursor_col);
    if cursor_x < chunks[0].x.saturating_add(chunks[0].width) {
        frame.set_cursor_position((cursor_x, chunks[0].y));
    }

    if let Some(error) = &input.error {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(error.clone(), error_style()))),
            chunks[1],
        );
    }
    frame.render_widget(
        Paragraph::new(Line::from("Enter 确认  Esc 取消").style(dim_style())),
        chunks[3],
    );
}

fn render_confirm(confirm: &ConfirmDialog, frame: &mut Frame) {
    let area = centered_rect(80, 70, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Yellow))
        .title(format!(" {} ", single_line(&confirm.title)))
        .title_alignment(Alignment::Center);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    frame.render_widget(
        Paragraph::new(confirm.message.as_str()).wrap(Wrap { trim: false }),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new(
            Line::from(format!(
                "Enter/y {}  ·  Esc/n 取消",
                single_line(&confirm.confirm_label)
            ))
            .style(dim_style())
            .centered(),
        ),
        chunks[1],
    );
}

fn render_message(message: &MessageDialog, frame: &mut Frame) {
    let area = centered_rect(80, 60, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Red))
        .title(format!(" {} ", single_line(&message.title)))
        .title_alignment(Alignment::Center);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    frame.render_widget(
        Paragraph::new(message.message.as_str()).wrap(Wrap { trim: false }),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from("Enter / Esc 关闭").style(dim_style()).centered()),
        chunks[1],
    );
}

fn render_help(context: HelpContext, frame: &mut Frame) {
    let area = centered_rect(90, 92, frame.area());
    frame.render_widget(Clear, area);
    let title = match context {
        HelpContext::Connections => " 帮助 · 连接管理 ",
        HelpContext::Browser => " 帮助 · 双栏浏览 ",
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(accent_style())
        .title(title)
        .title_alignment(Alignment::Center);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    let lines: Vec<Line> = help_lines(context)
        .iter()
        .map(|line| {
            if line.is_empty() {
                Line::from("")
            } else {
                Line::from(line.to_owned()).style(Style::default().fg(Color::Gray))
            }
        })
        .collect();
    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from("Esc / ? 关闭").style(dim_style()).centered()),
        chunks[1],
    );
}

fn help_lines(context: HelpContext) -> &'static [&'static str] {
    match context {
        HelpContext::Connections => &[
            "连接管理",
            "",
            "↑/↓ 或 k/j 循环移动；←/→、Tab、Shift+Tab 切换标签",
            "Enter 连接（SSH 确认后退出 TUI）",
            "a / e / d 新增 / 编辑 / 删除（删除需确认）",
            "? 帮助；q / Esc / Ctrl+C 退出（需确认）",
            "",
            "连接表单",
            "Tab / ↑↓ 切换字段；←/→ / Home / End 移动光标",
            "Backspace / Delete 删除字符；Enter 保存；Esc 取消",
            "支持粘贴；密码以 • 掩码显示。",
            "",
            "确认框：Enter/y 确认，Esc/n 取消",
            "消息框：Enter/Esc 关闭",
        ],
        HelpContext::Browser => &[
            "双栏浏览",
            "",
            "Tab 切换本地 / 远程；↑/↓ 或 k/j 循环移动",
            "PgUp/PgDn/Home/End 快速移动",
            "Enter/→ 进入目录；Backspace/← 返回上级",
            "Space 标记/取消；r 刷新；h 隐藏文件",
            "远程：n 建目录  D 删除  e 重命名  c/x/v 复制/剪切/粘贴",
            "u 上传本地选中项；d 下载远程选中项",
            "t 传输面板；? 帮助",
            "Esc 返回连接管理（活动任务需确认）",
            "q/Ctrl+C 退出（需确认）",
            "",
            "传输面板",
            "↑/↓ 循环；PgUp/PgDn/Home/End 选择；x 取消",
            "Esc/t 关闭（任务继续）；? 帮助",
            "每次上传/下载前会确认；同名文件覆盖、已有目录合并。",
        ],
    }
}

fn render_form(form: &ConnectionForm, frame: &mut Frame) {
    let area = centered_rect(82, 72, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(accent_style())
        .title(format!(" {} ", single_line(&form.title())))
        .title_alignment(Alignment::Center);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::vertical([
        Constraint::Length(1), // protocol
        Constraint::Length(1), // spacer
        Constraint::Length(5), // fields
        Constraint::Length(2), // error
        Constraint::Fill(1),
        Constraint::Length(1), // hints
    ])
    .split(inner);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("协议  ", dim_style()),
            Span::styled(form.protocol.label(), accent_style()),
            Span::styled("  （不可修改）", dim_style()),
        ])),
        chunks[0],
    );

    let fields_area = chunks[2];
    let available = fields_area.width.saturating_sub(9) as usize;
    let mut lines = Vec::with_capacity(FORM_FIELD_LABELS.len());
    let mut cursor_position = None;

    for (index, label) in FORM_FIELD_LABELS.iter().enumerate() {
        let focused = index == form.focus;
        let mask = index == 4;
        let field = &form.fields[index];
        let visible = field.visible(available, mask);
        let marker = if focused { "▸ " } else { "  " };
        let marker_style = if focused { accent_style() } else { dim_style() };
        let label_style = if focused { accent_style() } else { dim_style() };
        let value_style = if focused {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::UNDERLINED)
        } else {
            white_style()
        };
        lines.push(Line::from(vec![
            Span::styled(marker, marker_style),
            Span::styled(format!("{label}  "), label_style),
            Span::styled(visible.text, value_style),
        ]));

        if focused && (index as u16) < fields_area.height {
            let x = fields_area
                .x
                .saturating_add(8)
                .saturating_add(visible.cursor_col);
            let y = fields_area.y.saturating_add(index as u16);
            if x < fields_area.x.saturating_add(fields_area.width)
                && y < fields_area.y.saturating_add(fields_area.height)
            {
                cursor_position = Some((x, y));
            }
        }
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), fields_area);

    if let Some((x, y)) = cursor_position {
        frame.set_cursor_position((x, y));
    }

    if let Some(error) = form.error.as_deref() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(single_line(error), error_style())))
                .wrap(Wrap { trim: false }),
            chunks[3],
        );
    }

    frame.render_widget(
        Paragraph::new(
            Line::from("Tab/↑↓ 切换字段  Enter 保存  Esc 取消")
                .style(dim_style())
                .centered(),
        ),
        chunks[5],
    );
}

// ----------------------------------------------------------------------
// Helpers
// ----------------------------------------------------------------------

/// Format a byte count into a compact binary unit string.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

/// Replace control characters so user-controlled text cannot break layout.
fn single_line(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                '?'
            } else {
                character
            }
        })
        .collect()
}

/// Centered rectangle occupying the given percentages of the frame.
fn centered_rect(percent_x: u16, percent_y: u16, frame: Rect) -> Rect {
    let vertical = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .split(frame);
    Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(vertical[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        ConfirmAction, ConnectionForm, Dialog, HelpContext, MessageDialog, Notice,
        TransferPanelState,
    };
    use crate::browser::{BrowserSession, BrowserState, PaneEntry};
    use crate::config::{Config, ConfigStore, Connection};
    use crate::transfer::TransferManager;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn draw(app: &mut App) -> String {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(app, frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    }

    /// Terminal buffers contain a filler cell for the second column of a wide
    /// glyph. Drop whitespace so assertions can match CJK UI strings directly.
    fn compact(screen: &str) -> String {
        screen
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect()
    }

    fn test_app(config: Config) -> (App, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore {
            path: dir.path().join("config.toml"),
            config,
        };
        let app = App::new(store);
        (app, dir)
    }

    #[test]
    fn formats_sizes_and_sanitises_text() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.00 KiB");
        assert_eq!(format_bytes(1536), "1.50 KiB");
        assert_eq!(format_bytes(10 * 1024 * 1024), "10.0 MiB");
        assert_eq!(format_bytes(200 * 1024 * 1024), "200 MiB");
        assert_eq!(single_line("a\nb\tc"), "a?b?c");
    }

    #[test]
    fn renders_connection_manager_and_empty_state() {
        let (mut app, _dir) = test_app(Config::default());
        let screen = compact(&draw(&mut app));
        assert!(screen.contains("sshm"));
        assert!(screen.contains("连接管理"));
        assert!(screen.contains("SSH"));
        assert!(screen.contains("SFTP"));
        assert!(screen.contains("FTP"));
        assert!(screen.contains("暂无SSH连接"));
        assert!(screen.contains("按a新增连接"));

        // Small terminal must not panic.
        let backend = TestBackend::new(40, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
    }

    #[test]
    fn renders_populated_table_and_notice_and_dialogs() {
        let config = Config {
            ssh: vec![Connection::new(
                ConnType::Ssh,
                "prod-web",
                "10.0.0.10",
                22,
                "deploy",
                "secret",
            )],
            sftp: vec![],
            ftp: vec![],
            ..Config::default()
        };
        let (mut app, _dir) = test_app(config);
        app.notice = Some(Notice::success("已新增 SSH 连接「prod-web」"));
        let screen = compact(&draw(&mut app));
        assert!(screen.contains("prod-web"));
        assert!(screen.contains("10.0.0.10"));
        assert!(screen.contains("deploy"));
        assert!(
            !screen.contains("secret"),
            "password must never be rendered"
        );
        assert!(screen.contains("已新增SSH连接"));

        // Help dialog
        app.notice = None;
        app.dialog = Some(Dialog::Help(HelpContext::Connections));
        let screen = compact(&draw(&mut app));
        assert!(screen.contains("帮助"));
        assert!(screen.contains("切换标签"));
        assert!(screen.contains("循环移动"));
        assert!(screen.contains("消息框：Enter/Esc关闭"));

        // Confirm dialog
        app.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "确认退出".into(),
            message: "确定退出 sshm 吗？".into(),
            confirm_label: "退出".into(),
            action: ConfirmAction::Quit,
        }));
        let screen = compact(&draw(&mut app));
        assert!(screen.contains("确认退出"));
        assert!(screen.contains("确定退出sshm吗？"));

        // Message dialog
        app.dialog = Some(Dialog::Message(MessageDialog {
            title: "连接失败".into(),
            message: "无法连接 SFTP 连接「x」".into(),
        }));
        let screen = compact(&draw(&mut app));
        assert!(screen.contains("连接失败"));

        // Form dialog
        app.dialog = Some(Dialog::Form(ConnectionForm::new(ConnType::Sftp)));
        let screen = compact(&draw(&mut app));
        assert!(screen.contains("新增SFTP连接"));
        assert!(screen.contains("协议"));
        assert!(screen.contains("密码"));
        // Password is never shown from an existing value.
        let mut form = ConnectionForm::new(ConnType::Sftp);
        form.fields[4] = crate::input::InputField::new("topsecret");
        app.dialog = Some(Dialog::Form(form));
        let screen = compact(&draw(&mut app));
        assert!(!screen.contains("topsecret"));
    }

    fn fake_browser(connection: Connection) -> BrowserState {
        let dir = tempfile::tempdir().unwrap();
        let local_entries = vec![
            PaneEntry::new("src", RemoteKind::Directory, 0),
            PaneEntry::new("Cargo.toml", RemoteKind::File, 2048),
        ];
        // A channel-backed session with no worker thread; rendering never polls it.
        let session = BrowserSession::for_test();
        let mut browser =
            BrowserState::new(connection, dir.path().to_path_buf(), local_entries, session);
        browser.remote.cwd = "/srv/app".to_owned();
        browser.remote.replace_entries(
            vec![
                PaneEntry::new("releases", RemoteKind::Directory, 0),
                PaneEntry::new("README.md", RemoteKind::File, 1024),
            ],
            crate::browser::PaneUpdate::Refresh,
        );
        browser.remote_loading = false;
        browser.pending = None;
        browser
    }

    #[test]
    fn renders_dual_pane_browser_and_transfer_overlay() {
        let (mut app, _dir) = test_app(Config::default());
        let connection = Connection::new(
            ConnType::Sftp,
            "asset-sftp",
            "sftp.example.com",
            22,
            "uploader",
            "x",
        );
        app.browser = Some(fake_browser(connection.clone()));
        app.transfers = Some(TransferManager::new().unwrap());
        app.screen = Screen::Browser;
        let screen = compact(&draw(&mut app));
        assert!(screen.contains("SFTP"));
        assert!(screen.contains("asset-sftp"));
        assert!(screen.contains("本地"));
        assert!(screen.contains("远程"));
        assert!(screen.contains("Cargo.toml"));
        assert!(screen.contains("README.md"));
        assert!(screen.contains("传输：暂无任务"));

        // Open the transfer overlay with no jobs; it must still render cleanly.
        app.transfer_panel = Some(TransferPanelState::new());
        let screen = compact(&draw(&mut app));
        assert!(screen.contains("传输任务"));
        assert!(screen.contains("并行0/4"));
        assert!(screen.contains("暂无传输任务"));

        // A help dialog on top of the browser renders cleanly.
        app.dialog = Some(Dialog::Help(HelpContext::Browser));
        let screen = compact(&draw(&mut app));
        assert!(screen.contains("帮助"));
        assert!(screen.contains("上传本地选中项"));
        assert!(screen.contains("h隐藏文件"));
        assert!(screen.contains("循环移动"));
        assert!(screen.contains("关闭（任务继续）"));
        assert!(screen.contains("每次上传/下载前会确认；同名文件覆盖、已有目录合并。"));

        // Transfer overlay and browser at a small terminal size do not panic.
        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
    }

    #[test]
    fn renders_remote_operation_input_dialog() {
        use crate::app::{InputAction, InputDialog};
        use crate::input::InputField;

        let (mut app, _dir) = test_app(Config::default());
        app.dialog = Some(Dialog::Input(InputDialog {
            title: "新建远程目录".to_owned(),
            label: "目录名称".to_owned(),
            value: InputField::new("assets"),
            error: Some("名称无效".to_owned()),
            action: InputAction::RemoteMkdir,
        }));
        let screen = compact(&draw(&mut app));
        assert!(screen.contains("新建远程目录"));
        assert!(screen.contains("目录名称"));
        assert!(screen.contains("assets"));
        assert!(screen.contains("名称无效"));
        assert!(screen.contains("Enter确认"));
    }
}
