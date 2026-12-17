//! Application state machine and key dispatch.
//!
//! `App` owns all long-lived UI state. Network work is delegated to a browser
//! worker (`BrowserSession`) and a transfer worker pool (`TransferManager`);
//! their events are drained by `tick()` at most every 100 ms. The SSH hand-off is
//! represented as a decision (`ssh_to_launch` + `should_quit`) and executed by
//! `main` only after the terminal has been restored.

use std::{collections::VecDeque, path::PathBuf, sync::Arc};

use color_eyre::eyre::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::TableState;

use crate::{
    browser::{
        ActivePane, BrowserSession, BrowserState, Pane, PaneEntry, PaneUpdate, RemoteOperation,
        RemoteRequestKind, SessionEvent, UiResult, read_local_entries,
    },
    config::{
        Config, ConfigStore, ConnType, Connection, known_hosts_path, save_config,
        validate_connection,
    },
    input::InputField,
    password_store::{PasswordStore, default_password_store},
    remote::{RemoteKind, is_safe_component, join_remote},
    transfer::{TransferDirection, TransferManager, TransferOptions, TransferRequest},
};

/// Tone of the one-line status message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Success,
    Error,
}

/// A transient status message shown in the footer until the next key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: String,
}

impl Notice {
    /// Informational notice.
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::Info,
            text: text.into(),
        }
    }

    /// Confirmation of a completed action.
    pub fn success(text: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::Success,
            text: text.into(),
        }
    }

    /// Error text for non-modal problems.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::Error,
            text: text.into(),
        }
    }
}

/// Which top-level screen is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Connections,
    Browser,
}

/// Which help page to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpContext {
    Connections,
    Browser,
}

/// A modal confirmation dialog with a captured action.
pub struct ConfirmDialog {
    pub title: String,
    pub message: String,
    pub confirm_label: String,
    pub action: ConfirmAction,
}

/// Action executed when a confirmation is accepted.
pub enum ConfirmAction {
    Quit,
    SshHandoff(Connection),
    Delete {
        conn_type: ConnType,
        name: String,
    },
    LeaveBrowser,
    Transfer {
        direction: TransferDirection,
        requests: Vec<TransferRequest>,
    },
    /// Delete remote paths after explicit confirmation.
    RemoteDelete {
        paths: Vec<String>,
    },
    /// Paste copied/cut remote paths into a destination directory.
    RemotePaste {
        kind: ClipKind,
        sources: Vec<String>,
        dest: String,
    },
}

/// Whether remote clipboard entries will be copied or moved on paste.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipKind {
    Copy,
    Cut,
}

/// Action carried by a single-line input dialog.
#[derive(Debug, Clone)]
pub enum InputAction {
    RemoteMkdir,
    RemoteRename { from: String },
}

/// Single-line text input used for remote file operations.
pub struct InputDialog {
    pub title: String,
    pub label: String,
    pub value: InputField,
    pub error: Option<String>,
    pub action: InputAction,
}

/// A modal message (errors and informational notices).
pub struct MessageDialog {
    pub title: String,
    pub message: String,
}

/// Modal dialog currently owning keyboard input.
pub enum Dialog {
    Confirm(ConfirmDialog),
    Form(ConnectionForm),
    Input(InputDialog),
    Message(MessageDialog),
    Help(HelpContext),
}

/// Whether the form is creating a profile or editing an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormMode {
    Add,
    Edit { index: usize },
}

/// Names and order of the editable connection fields.
pub const FORM_FIELD_LABELS: [&str; 5] = ["名称", "主机", "端口", "用户", "密码"];

/// Editable state of the add/edit connection form.
#[derive(Debug)]
pub struct ConnectionForm {
    pub mode: FormMode,
    pub protocol: ConnType,
    pub fields: [InputField; 5],
    pub focus: usize,
    pub error: Option<String>,
}

impl ConnectionForm {
    /// Empty form for a new profile with the protocol's default port.
    pub fn new(protocol: ConnType) -> Self {
        let fields = std::array::from_fn(|_| InputField::default());
        let mut form = Self {
            mode: FormMode::Add,
            protocol,
            fields,
            focus: 0,
            error: None,
        };
        form.fields[2] = InputField::new(&protocol.default_port().to_string());
        form
    }

    /// Form prefilled from an existing profile. The protocol cannot change.
    pub fn edit(protocol: ConnType, index: usize, connection: &Connection) -> Self {
        let mut fields = std::array::from_fn(|_| InputField::default());
        fields[0] = InputField::new(&connection.name);
        fields[1] = InputField::new(&connection.host);
        fields[2] = InputField::new(&connection.port.to_string());
        fields[3] = InputField::new(&connection.user);
        fields[4] = InputField::new(&connection.pwd);
        Self {
            mode: FormMode::Edit { index },
            protocol,
            fields,
            focus: 0,
            error: None,
        }
    }

    /// Dialog title for the form's mode and protocol.
    pub fn title(&self) -> String {
        let verb = match self.mode {
            FormMode::Add => "新增",
            FormMode::Edit { .. } => "编辑",
        };
        format!("{verb} {} 连接", self.protocol.label())
    }

    /// Focused field as a read-only reference.
    pub fn focused(&self) -> &InputField {
        &self.fields[self.focus]
    }

    /// Focused field as a mutable reference.
    pub fn focused_mut(&mut self) -> &mut InputField {
        &mut self.fields[self.focus]
    }

    /// Move focus to the next field, wrapping around.
    pub fn focus_next(&mut self) {
        self.focus = (self.focus + 1) % FORM_FIELD_LABELS.len();
    }

    /// Move focus to the previous field, wrapping around.
    pub fn focus_previous(&mut self) {
        self.focus = (self.focus + FORM_FIELD_LABELS.len() - 1) % FORM_FIELD_LABELS.len();
    }

    /// Validate and convert the fields into a normalised connection.
    pub fn to_connection(&self) -> UiResult<Connection> {
        let name = self.fields[0].value().trim().to_owned();
        let host = self.fields[1].value().trim().to_owned();
        let port_text = self.fields[2].value();
        let port: u16 = port_text
            .trim()
            .parse()
            .map_err(|_| "端口必须为 1–65535 的整数".to_owned())?;
        let user = self.fields[3].value().trim().to_owned();
        let connection = Connection {
            conn_type: self.protocol,
            name,
            host,
            port,
            user,
            pwd: self.fields[4].value(),
        };
        validate_connection(&connection).map_err(|error| error.to_string())?;
        Ok(connection)
    }
}

/// Selection state of the transfer overlay table.
#[derive(Debug)]
pub struct TransferPanelState {
    pub table_state: TableState,
}

impl TransferPanelState {
    /// Empty selection; call [`Self::ensure`] with the job count before use.
    pub fn new() -> Self {
        Self {
            table_state: TableState::default(),
        }
    }

    /// Current row index (0 when nothing is selected).
    pub fn selected(&self) -> usize {
        self.table_state.selected().unwrap_or(0)
    }

    /// Clamp the selection to a job list of `count` rows.
    pub fn ensure(&mut self, count: usize) {
        if count == 0 {
            self.table_state.select(None);
        } else {
            let selected = self.selected().min(count - 1);
            self.table_state.select(Some(selected));
        }
    }

    /// Move the selection by `delta`, clamping to the list.
    pub fn move_by(&mut self, delta: isize, count: usize) {
        if count == 0 {
            self.table_state.select(None);
            return;
        }
        let current = self.selected() as isize;
        let next = (current + delta).clamp(0, count as isize - 1) as usize;
        self.table_state.select(Some(next));
    }

    /// Move the selection by `delta`, wrapping at either end.
    pub fn move_wrap(&mut self, delta: isize, count: usize) {
        if count == 0 {
            self.table_state.select(None);
            return;
        }
        let next = match self.table_state.selected() {
            Some(current) => (current as isize + delta).rem_euclid(count as isize) as usize,
            None if delta < 0 => count - 1,
            None => 0,
        };
        self.table_state.select(Some(next));
    }

    /// Select the first row.
    pub fn select_first(&mut self, count: usize) {
        self.table_state.select((count > 0).then_some(0));
    }

    /// Select the last row.
    pub fn select_last(&mut self, count: usize) {
        self.table_state.select((count > 0).then_some(count - 1));
    }
}

impl Default for TransferPanelState {
    fn default() -> Self {
        Self::new()
    }
}

/// Main application state.
pub struct App {
    pub store: ConfigStore,
    pub known_hosts: Option<PathBuf>,
    pub tab: ConnType,
    pub list_states: [TableState; 3],
    pub screen: Screen,
    pub dialog: Option<Dialog>,
    /// Errors that arrived while another modal was open.
    pub deferred_messages: VecDeque<MessageDialog>,
    pub browser: Option<BrowserState>,
    pub transfers: Option<TransferManager>,
    pub transfer_panel: Option<TransferPanelState>,
    pub notice: Option<Notice>,
    /// Remote paths staged by `c`/`x` for `v` paste.
    pub remote_clipboard: Option<(ClipKind, Vec<String>)>,
    /// Secure password store for all connection profiles.
    pub password_store: Arc<dyn PasswordStore>,
    pub ssh_to_launch: Option<Connection>,
    pub should_quit: bool,
}

impl App {
    /// Build the app from a loaded store. The known_hosts path is resolved best
    /// effort; SFTP/FTP entry reports a readable error if it is unavailable.
    pub fn new(store: ConfigStore) -> Self {
        let known_hosts = known_hosts_path().ok();
        Self::with_known_hosts(store, known_hosts, default_password_store())
    }

    fn with_known_hosts(
        store: ConfigStore,
        known_hosts: Option<PathBuf>,
        password_store: Arc<dyn PasswordStore>,
    ) -> Self {
        let mut app = Self {
            store,
            known_hosts,
            tab: ConnType::Ssh,
            list_states: std::array::from_fn(|_| TableState::default()),
            screen: Screen::Connections,
            dialog: None,
            deferred_messages: VecDeque::new(),
            browser: None,
            transfers: None,
            transfer_panel: None,
            notice: None,
            remote_clipboard: None,
            password_store,
            ssh_to_launch: None,
            should_quit: false,
        };
        app.migrate_legacy_passwords();
        for conn_type in ConnType::ALL {
            app.ensure_selection(conn_type);
        }
        app
    }

    /// Move passwords from legacy config entries into the secure store.
    ///
    /// They are cleared from in-memory config immediately; the config file is
    /// rewritten without them on the next save.
    fn migrate_legacy_passwords(&mut self) {
        for conn_type in ConnType::ALL {
            let connections = self.store.config.section_mut(conn_type);
            for connection in connections.iter_mut() {
                if connection.pwd.is_empty() {
                    continue;
                }
                let legacy = std::mem::take(&mut connection.pwd);
                let _ = self.password_store.set(connection, &legacy);
            }
        }
    }

    /// Connection profile with its password resolved for immediate use.
    fn connection_for_use(&self, connection: &Connection) -> Connection {
        let mut resolved = connection.clone();
        resolved.pwd = self.password_store.get(connection).unwrap_or_default();
        resolved
    }

    /// Load the store at `path` and construct the app.
    pub fn from_path(path: impl Into<PathBuf>) -> Result<Self> {
        let store = ConfigStore::load(path)?;
        Ok(Self::new(store))
    }

    // ------------------------------------------------------------------
    // Tick and background events
    // ------------------------------------------------------------------

    /// Drain worker events and run deferred refreshes. Called on every tick.
    pub fn tick(&mut self) {
        self.poll_browser_events();
        self.poll_transfer_events();
        self.process_refreshes();
    }

    fn poll_browser_events(&mut self) {
        let events = match self.browser.as_ref() {
            Some(browser) => browser.poll_events(),
            None => return,
        };
        for event in events {
            match event {
                SessionEvent::Ready(result) => self.handle_ready(result),
                SessionEvent::Listed { request, result } => {
                    self.handle_listed(request, result);
                }
                SessionEvent::OpDone { request, result } => {
                    self.handle_operation_done(request, result);
                }
            }
        }
    }

    fn handle_operation_done(&mut self, request: u64, result: UiResult<()>) {
        let matches = self
            .browser
            .as_ref()
            .is_some_and(|browser| browser.operation == Some(request));
        if !matches {
            return;
        }
        if let Some(browser) = self.browser.as_mut() {
            browser.operation = None;
            browser.remote.clear_marks();
        }
        match result {
            Ok(()) => {
                self.notice = Some(Notice::success("远程操作完成"));
                if self
                    .remote_clipboard
                    .as_ref()
                    .is_some_and(|(kind, _)| *kind == ClipKind::Cut)
                {
                    self.remote_clipboard = None;
                }
                if let Some(browser) = self.browser.as_mut()
                    && !browser.remote_loading
                    && let Err(message) = browser.request_remote_refresh()
                {
                    self.show_message("刷新远程目录失败", message);
                }
            }
            Err(message) => self.show_message("远程操作失败", message),
        }
    }

    fn handle_ready(&mut self, result: UiResult<crate::remote::RemoteListing>) {
        match result {
            Ok(listing) => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.apply_ready(listing);
                }
            }
            Err(error) => {
                let Some(browser) = self.browser.as_ref() else {
                    return;
                };
                let connection = browser.connection.clone();
                let message = format!(
                    "无法连接 {} 连接「{}」（{}）：\n{}",
                    connection.conn_type.label(),
                    connection.name,
                    connection.endpoint(),
                    error
                );
                self.leave_browser();
                self.show_message("连接失败", message);
            }
        }
    }

    fn handle_listed(&mut self, request: u64, result: UiResult<crate::remote::RemoteListing>) {
        let Some(browser) = self.browser.as_ref() else {
            return;
        };
        let Some(pending) = browser.pending.clone() else {
            return;
        };
        if pending.request != request {
            return;
        }

        match result {
            Ok(listing) => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.apply_listed(listing, pending.kind);
                }
            }
            Err(error) => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.fail_pending();
                }
                let action = match pending.kind {
                    RemoteRequestKind::Navigate => "进入远程目录",
                    RemoteRequestKind::Refresh => "刷新远程目录",
                };
                self.show_message(
                    "远程目录操作失败",
                    format!("{action} {} 失败：\n{}", pending.path, error),
                );
            }
        }
    }

    fn poll_transfer_events(&mut self) {
        let Some(manager) = self.transfers.as_mut() else {
            return;
        };
        let events = manager.poll();
        let terminal = events.iter().any(|event| event.is_terminal());
        if terminal && let Some(browser) = self.browser.as_mut() {
            browser.refresh_local = true;
            browser.refresh_remote = true;
        }
    }

    fn process_refreshes(&mut self) {
        let mut error = None;
        if let Some(browser) = self.browser.as_mut() {
            if browser.refresh_local {
                browser.refresh_local = false;
                if let Err(message) = browser.reload_local(PaneUpdate::Refresh) {
                    error = Some(message);
                }
            }
            if browser.refresh_remote && !browser.remote_loading {
                browser.refresh_remote = false;
                if let Err(message) = browser.request_remote_refresh() {
                    error = Some(message);
                }
            }
        }
        if let Some(message) = error {
            self.show_message("刷新目录失败", message);
        }
    }

    // ------------------------------------------------------------------
    // Key dispatch
    // ------------------------------------------------------------------

    /// Handle one key event. Dialogs have priority over screens/overlays.
    pub fn handle_key(&mut self, key: KeyEvent) {
        self.notice = None;
        self.dispatch_key(key);
        self.reveal_deferred_message();
    }

    /// Handle bracketed paste. Only the connection form accepts text.
    pub fn handle_paste(&mut self, text: String) {
        self.notice = None;
        if let Some(Dialog::Form(form)) = self.dialog.as_mut() {
            form.focused_mut().insert_text(&text);
            form.error = None;
        }
    }

    fn dispatch_key(&mut self, key: KeyEvent) {
        if let Some(dialog) = self.dialog.take() {
            self.handle_dialog_key(dialog, key);
            return;
        }
        if self.screen == Screen::Browser && self.transfer_panel.is_some() {
            self.handle_transfer_panel_key(key);
            return;
        }
        match self.screen {
            Screen::Connections => self.handle_connections_key(key),
            Screen::Browser => self.handle_browser_key(key),
        }
    }

    fn reveal_deferred_message(&mut self) {
        if self.should_quit {
            return;
        }
        if self.dialog.is_none()
            && let Some(message) = self.deferred_messages.pop_front()
        {
            self.dialog = Some(Dialog::Message(message));
        }
    }

    fn show_message(&mut self, title: impl Into<String>, message: impl Into<String>) {
        let message = MessageDialog {
            title: title.into(),
            message: message.into(),
        };
        if self.dialog.is_none() && self.deferred_messages.is_empty() {
            self.dialog = Some(Dialog::Message(message));
        } else {
            self.deferred_messages.push_back(message);
        }
    }

    fn handle_dialog_key(&mut self, dialog: Dialog, key: KeyEvent) {
        match dialog {
            Dialog::Confirm(confirm) => {
                let confirm_key = matches!(key.code, KeyCode::Enter)
                    || matches!(plain_char(&key), Some('y' | 'Y'));
                let cancel_key =
                    matches!(key.code, KeyCode::Esc) || matches!(plain_char(&key), Some('n' | 'N'));
                if confirm_key {
                    self.execute_confirm(confirm.action);
                } else if !cancel_key {
                    self.dialog = Some(Dialog::Confirm(confirm));
                }
            }
            Dialog::Message(message) => {
                if !matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
                    self.dialog = Some(Dialog::Message(message));
                }
            }
            Dialog::Help(context) => {
                let close = matches!(key.code, KeyCode::Esc) || plain_char(&key) == Some('?');
                if !close {
                    self.dialog = Some(Dialog::Help(context));
                }
            }
            Dialog::Form(form) => self.handle_form_key(form, key),
            Dialog::Input(input) => self.handle_input_key(input, key),
        }
    }

    fn handle_input_key(&mut self, mut input: InputDialog, key: KeyEvent) {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            self.dialog = Some(Dialog::Input(input));
            return;
        }
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                self.submit_input(input);
                return;
            }
            KeyCode::Left => input.value.move_left(),
            KeyCode::Right => input.value.move_right(),
            KeyCode::Home => input.value.move_home(),
            KeyCode::End => input.value.move_end(),
            KeyCode::Backspace => {
                input.value.backspace();
                input.error = None;
            }
            KeyCode::Delete => {
                input.value.delete();
                input.error = None;
            }
            KeyCode::Char(character) if !character.is_control() => {
                input.value.insert_char(character);
                input.error = None;
            }
            _ => {}
        }
        self.dialog = Some(Dialog::Input(input));
    }

    fn submit_input(&mut self, mut input: InputDialog) {
        let name = input.value.value().trim().to_owned();
        if !is_safe_component(&name) {
            input.error = Some("名称无效：不能为空、包含路径分隔符或控制字符".to_owned());
            self.dialog = Some(Dialog::Input(input));
            return;
        }
        let Some(browser) = self.browser.as_ref() else {
            return;
        };
        let cwd = browser.remote.cwd.clone();
        let target = join_remote(&cwd, &name);
        let op = match input.action {
            InputAction::RemoteMkdir => RemoteOperation::Mkdir { path: target },
            InputAction::RemoteRename { from } => RemoteOperation::Rename { from, to: target },
        };
        self.request_remote_op(op);
    }

    fn handle_form_key(&mut self, mut form: ConnectionForm, key: KeyEvent) {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            self.dialog = Some(Dialog::Form(form));
            return;
        }

        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                self.submit_form(form);
                return;
            }
            KeyCode::Tab | KeyCode::Down => form.focus_next(),
            KeyCode::BackTab | KeyCode::Up => form.focus_previous(),
            KeyCode::Left => form.focused_mut().move_left(),
            KeyCode::Right => form.focused_mut().move_right(),
            KeyCode::Home => form.focused_mut().move_home(),
            KeyCode::End => form.focused_mut().move_end(),
            KeyCode::Backspace => {
                form.focused_mut().backspace();
                form.error = None;
            }
            KeyCode::Delete => {
                form.focused_mut().delete();
                form.error = None;
            }
            KeyCode::Char(character) if !character.is_control() => {
                form.focused_mut().insert_char(character);
                form.error = None;
            }
            _ => {}
        }
        self.dialog = Some(Dialog::Form(form));
    }

    // ------------------------------------------------------------------
    // Confirm actions and config mutations
    // ------------------------------------------------------------------

    fn execute_confirm(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::Quit => self.should_quit = true,
            ConfirmAction::SshHandoff(connection) => {
                self.ssh_to_launch = Some(connection);
                self.should_quit = true;
            }
            ConfirmAction::Delete { conn_type, name } => {
                self.delete_connection(conn_type, &name);
            }
            ConfirmAction::LeaveBrowser => {
                self.leave_browser();
                self.notice = Some(Notice::info("已断开连接并返回连接管理"));
            }
            ConfirmAction::Transfer {
                direction,
                requests,
            } => self.enqueue_transfers(direction, requests),
            ConfirmAction::RemoteDelete { paths } => {
                self.request_remote_op(RemoteOperation::Delete { paths });
            }
            ConfirmAction::RemotePaste {
                kind,
                sources,
                dest,
            } => {
                let op = match kind {
                    ClipKind::Copy => RemoteOperation::Copy {
                        sources,
                        dest_dir: dest,
                    },
                    ClipKind::Cut => RemoteOperation::Move {
                        sources,
                        dest_dir: dest,
                    },
                };
                self.request_remote_op(op);
            }
        }
    }

    fn request_remote_op(&mut self, op: RemoteOperation) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        if browser.remote.cwd.is_empty() || browser.remote_loading || browser.operation.is_some() {
            self.notice = Some(Notice::info("远程目录或操作正在处理，请稍候"));
            return;
        }
        match browser.request_operation(op) {
            Ok(true) => self.notice = Some(Notice::info("远程操作已提交")),
            Ok(false) => {}
            Err(message) => self.show_message("无法执行远程操作", message),
        }
    }

    fn remote_sources(&self) -> UiResult<Vec<String>> {
        let Some(browser) = self.browser.as_ref() else {
            return Err("未建立远程连接".to_owned());
        };
        let entries = browser.remote.transfer_entries();
        if entries.is_empty() {
            return Err("没有选中的远程条目".to_owned());
        }
        if let Some(entry) = entries.iter().find(|entry| !is_safe_component(&entry.name)) {
            return Err(format!("文件名不安全，拒绝操作：{}", entry.name));
        }
        Ok(entries
            .iter()
            .map(|entry| join_remote(&browser.remote.cwd, &entry.name))
            .collect())
    }

    fn remote_ready(&self) -> bool {
        self.browser.as_ref().is_some_and(|browser| {
            !browser.remote.cwd.is_empty() && !browser.remote_loading && browser.operation.is_none()
        })
    }

    fn request_remote_mkdir(&mut self) {
        if !self.remote_ready() {
            return;
        }
        self.dialog = Some(Dialog::Input(InputDialog {
            title: "新建远程目录".to_owned(),
            label: "目录名称".to_owned(),
            value: InputField::default(),
            error: None,
            action: InputAction::RemoteMkdir,
        }));
    }

    fn request_remote_rename(&mut self) {
        if !self.remote_ready() {
            return;
        }
        let from = {
            let Some(browser) = self.browser.as_ref() else {
                return;
            };
            let Some(entry) = browser.remote.selected_entry() else {
                self.notice = Some(Notice::info("没有选中的远程条目"));
                return;
            };
            if !is_safe_component(&entry.name) {
                self.notice = Some(Notice::error("选中的文件名不安全，拒绝重命名"));
                return;
            }
            join_remote(&browser.remote.cwd, &entry.name)
        };
        self.dialog = Some(Dialog::Input(InputDialog {
            title: "重命名远程条目".to_owned(),
            label: "新名称".to_owned(),
            value: InputField::default(),
            error: None,
            action: InputAction::RemoteRename { from },
        }));
    }

    fn request_remote_delete(&mut self) {
        if !self.remote_ready() {
            return;
        }
        let paths = match self.remote_sources() {
            Ok(paths) => paths,
            Err(message) => {
                self.notice = Some(Notice::error(message));
                return;
            }
        };
        let count = paths.len();
        let preview = paths
            .iter()
            .take(5)
            .map(|path| format!("  {path}"))
            .collect::<Vec<_>>()
            .join("\n");
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "确认删除远程条目".to_owned(),
            message: format!(
                "确定删除以下 {count} 个远程条目吗？目录会递归删除。\n{preview}\n\n此操作不可撤销。"
            ),
            confirm_label: "删除".to_owned(),
            action: ConfirmAction::RemoteDelete { paths },
        }));
    }

    fn stage_remote_clipboard(&mut self, kind: ClipKind) {
        if !self.remote_ready() {
            return;
        }
        match self.remote_sources() {
            Ok(paths) => {
                let count = paths.len();
                self.remote_clipboard = Some((kind, paths));
                self.notice = Some(Notice::info(format!(
                    "已{} {count} 个远程条目",
                    if kind == ClipKind::Copy {
                        "复制"
                    } else {
                        "剪切"
                    }
                )));
            }
            Err(message) => self.notice = Some(Notice::error(message)),
        }
    }

    fn paste_remote_clipboard(&mut self) {
        if !self.remote_ready() {
            return;
        }
        let Some((kind, sources)) = self.remote_clipboard.clone() else {
            self.notice = Some(Notice::info("剪贴板为空，请先按 c 或 x"));
            return;
        };
        let dest = self
            .browser
            .as_ref()
            .map(|browser| browser.remote.cwd.clone())
            .unwrap_or_default();
        if kind == ClipKind::Copy {
            self.request_remote_op(RemoteOperation::Copy {
                sources,
                dest_dir: dest,
            });
            return;
        }
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "确认移动远程条目".to_owned(),
            message: format!(
                "确定将 {} 个远程条目移动到 {} 吗？\n目标已存在时操作会失败，不会覆盖。",
                sources.len(),
                dest
            ),
            confirm_label: "移动".to_owned(),
            action: ConfirmAction::RemotePaste {
                kind,
                sources,
                dest,
            },
        }));
    }

    fn commit_config(&mut self, candidate: Config) -> UiResult<()> {
        candidate.validate().map_err(|error| format!("{error:#}"))?;
        save_config(&self.store.path, &candidate).map_err(|error| format!("{error:#}"))?;
        self.store.config = candidate;
        Ok(())
    }

    fn submit_form(&mut self, mut form: ConnectionForm) {
        let protocol = form.protocol;
        let mode = form.mode;
        let mut connection = match form.to_connection() {
            Ok(connection) => connection,
            Err(message) => {
                form.error = Some(message);
                self.dialog = Some(Dialog::Form(form));
                return;
            }
        };

        let password = std::mem::take(&mut connection.pwd);
        if let Err(error) = self.password_store.set(&connection, &password) {
            form.error = Some(error);
            self.dialog = Some(Dialog::Form(form));
            return;
        }

        let mut candidate = self.store.config.clone();
        let new_index = match mode {
            FormMode::Add => {
                let index = candidate.section(protocol).len();
                candidate.section_mut(protocol).push(connection);
                index
            }
            FormMode::Edit { index } => {
                let section = candidate.section_mut(protocol);
                if index >= section.len() {
                    form.error = Some("目标连接已不存在，请取消后重试".to_owned());
                    self.dialog = Some(Dialog::Form(form));
                    return;
                }
                section[index] = connection;
                index
            }
        };

        if let Err(error) = self.commit_config(candidate) {
            form.error = Some(error);
            self.dialog = Some(Dialog::Form(form));
            return;
        }

        self.tab = protocol;
        self.ensure_selection(protocol);
        self.list_states[protocol.index()].select(Some(new_index));
        let name = self
            .store
            .config
            .section(protocol)
            .get(new_index)
            .map(|connection| connection.name.clone())
            .unwrap_or_default();
        let verb = match mode {
            FormMode::Add => "已新增",
            FormMode::Edit { .. } => "已保存",
        };
        self.notice = Some(Notice::success(format!(
            "{verb} {} 连接「{}」",
            protocol.label(),
            name
        )));
    }

    fn delete_connection(&mut self, conn_type: ConnType, name: &str) {
        let mut candidate = self.store.config.clone();
        let section = candidate.section_mut(conn_type);
        let Some(index) = section
            .iter()
            .position(|connection| connection.name == name)
        else {
            self.show_message("删除失败", format!("找不到连接「{name}」"));
            return;
        };
        let removed = section[index].clone();
        section.remove(index);
        if let Err(error) = self.commit_config(candidate) {
            self.show_message("保存配置失败", error);
            return;
        }
        self.password_store.delete(&removed);
        let remaining = self.store.config.section(conn_type).len();
        let state = &mut self.list_states[conn_type.index()];
        if remaining == 0 {
            state.select(None);
        } else {
            state.select(Some(index.min(remaining - 1)));
        }
        self.notice = Some(Notice::success(format!(
            "已删除 {} 连接「{}」",
            conn_type.label(),
            name
        )));
    }

    fn request_delete(&mut self) {
        let Some((_index, connection)) = self.selected_connection() else {
            self.notice = Some(Notice::info("没有选中的连接"));
            return;
        };
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: "确认删除连接".to_owned(),
            message: format!(
                "确定删除 {} 连接「{}」吗？\n\n目标：{}\n此操作会立即写回配置文件且不可撤销。",
                self.tab.label(),
                connection.name,
                connection.target()
            ),
            confirm_label: "删除".to_owned(),
            action: ConfirmAction::Delete {
                conn_type: self.tab,
                name: connection.name,
            },
        }));
    }

    fn request_quit(&mut self) {
        let active = self
            .transfers
            .as_ref()
            .map_or(0, TransferManager::active_count);
        let (title, message, label) = if active > 0 {
            (
                "确认退出（有活动传输）".to_owned(),
                format!(
                    "仍有 {active} 个传输任务未完成。\n现在退出会终止后台任务，已写入的目标文件可能不完整。\n\n确定退出 sshm 吗？"
                ),
                "退出".to_owned(),
            )
        } else {
            (
                "确认退出".to_owned(),
                "确定退出 sshm 吗？".to_owned(),
                "退出".to_owned(),
            )
        };
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title,
            message,
            confirm_label: label,
            action: ConfirmAction::Quit,
        }));
    }

    // ------------------------------------------------------------------
    // Connection list
    // ------------------------------------------------------------------

    fn ensure_selection(&mut self, conn_type: ConnType) {
        let length = self.store.config.section(conn_type).len();
        let state = &mut self.list_states[conn_type.index()];
        if length == 0 {
            state.select(None);
        } else {
            let index = state.selected().unwrap_or(0).min(length - 1);
            state.select(Some(index));
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let length = self.store.config.section(self.tab).len();
        if length == 0 {
            self.list_states[self.tab.index()].select(None);
            return;
        }
        let next = match self.list_states[self.tab.index()].selected() {
            Some(current) => (current as isize + delta).rem_euclid(length as isize) as usize,
            None if delta < 0 => length - 1,
            None => 0,
        };
        self.list_states[self.tab.index()].select(Some(next));
    }

    fn switch_tab(&mut self, delta: isize) {
        let count = ConnType::ALL.len() as isize;
        let current = self.tab.index() as isize;
        let next = (current + delta).rem_euclid(count) as usize;
        if let Some(conn_type) = ConnType::from_index(next) {
            self.tab = conn_type;
            self.ensure_selection(conn_type);
        }
    }

    fn selected_connection(&self) -> Option<(usize, Connection)> {
        let index = self.list_states[self.tab.index()].selected()?;
        let connection = self.store.config.section(self.tab).get(index)?.clone();
        Some((index, connection))
    }

    fn connect_selected(&mut self) {
        let Some((_index, stored)) = self.selected_connection() else {
            self.notice = Some(Notice::info("没有选中的连接"));
            return;
        };
        let connection = self.connection_for_use(&stored);
        match connection.conn_type {
            ConnType::Ssh => {
                self.dialog = Some(Dialog::Confirm(ConfirmDialog {
                    title: "确认 SSH 交接".to_owned(),
                    message: format!(
                        "连接到 {}（{}:{}）。\n\n确认后将退出 TUI 并启动系统 ssh；SSH 会话结束后 sshm 退出。\n密码留空时由 OpenSSH 使用密钥/agent 或交互输入。",
                        connection.target(),
                        connection.host,
                        connection.port
                    ),
                    confirm_label: "连接".to_owned(),
                    action: ConfirmAction::SshHandoff(connection),
                }));
            }
            ConnType::Sftp | ConnType::Ftp => self.start_browser(connection),
        }
    }

    fn start_browser(&mut self, connection: Connection) {
        let local_cwd = match std::env::current_dir() {
            Ok(path) => path,
            Err(error) => {
                self.show_message("无法读取当前目录", format!("获取本地当前目录失败：{error}"));
                return;
            }
        };
        let local_entries = match read_local_entries(&local_cwd) {
            Ok(entries) => entries,
            Err(message) => {
                self.show_message("无法读取本地目录", message);
                return;
            }
        };
        let known_hosts = match (&self.known_hosts, connection.conn_type) {
            (Some(path), _) => path.clone(),
            (None, ConnType::Ftp) => PathBuf::new(),
            (None, ConnType::Ssh | ConnType::Sftp) => {
                self.show_message(
                    "无法建立当前连接",
                    "无法确定用户主目录，无法定位 ~/.ssh/known_hosts。\n请设置 HOME 或使用 --config 指定配置后重试。",
                );
                return;
            }
        };

        let manager = match TransferManager::new_with_options(self.transfer_options()) {
            Ok(manager) => manager,
            Err(error) => {
                self.show_message(
                    "无法启动传输工作线程",
                    format!("创建传输 worker 失败：{error:#}"),
                );
                return;
            }
        };
        let session = BrowserSession::spawn(connection.clone(), known_hosts);
        let browser = BrowserState::new(connection, local_cwd, local_entries, session);
        self.browser = Some(browser);
        self.transfers = Some(manager);
        self.transfer_panel = None;
        self.screen = Screen::Browser;
        self.dialog = None;
    }

    fn transfer_options(&self) -> TransferOptions {
        let transfer = &self.store.config.transfer;
        TransferOptions {
            parallelism: transfer.parallel,
            verify: transfer.verify,
            resume: transfer.resume,
        }
    }

    fn handle_connections_key(&mut self, key: KeyEvent) {
        if is_ctrl_c(&key) {
            self.request_quit();
            return;
        }
        if has_command_modifier(&key) {
            return;
        }
        match key.code {
            KeyCode::Esc => self.request_quit(),
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Tab | KeyCode::Right => self.switch_tab(1),
            KeyCode::BackTab | KeyCode::Left => self.switch_tab(-1),
            KeyCode::Enter => self.connect_selected(),
            KeyCode::Char(character) => match character {
                'q' => self.request_quit(),
                'k' => self.move_selection(-1),
                'j' => self.move_selection(1),
                'a' => {
                    self.dialog = Some(Dialog::Form(ConnectionForm::new(self.tab)));
                }
                'e' => match self.selected_connection() {
                    Some((index, connection)) => {
                        let pwd = self.password_store.get(&connection).unwrap_or_default();
                        let mut connection = connection;
                        connection.pwd = pwd;
                        self.dialog = Some(Dialog::Form(ConnectionForm::edit(
                            self.tab,
                            index,
                            &connection,
                        )));
                    }
                    None => self.notice = Some(Notice::info("没有选中的连接")),
                },
                'd' => self.request_delete(),
                '?' => self.dialog = Some(Dialog::Help(HelpContext::Connections)),
                _ => {}
            },
            _ => {}
        }
    }

    // ------------------------------------------------------------------
    // Browser
    // ------------------------------------------------------------------

    fn leave_browser(&mut self) {
        self.browser = None;
        self.transfers = None;
        self.transfer_panel = None;
        self.screen = Screen::Connections;
    }

    fn handle_browser_key(&mut self, key: KeyEvent) {
        if is_ctrl_c(&key) {
            self.request_quit();
            return;
        }
        if has_command_modifier(&key) {
            return;
        }
        match key.code {
            KeyCode::Esc => self.request_leave_browser(),
            KeyCode::Tab => {
                if let Some(browser) = self.browser.as_mut() {
                    browser.active.toggle();
                }
            }
            KeyCode::Up => self.move_browser(BrowserMove::Up),
            KeyCode::Down => self.move_browser(BrowserMove::Down),
            KeyCode::PageUp => self.move_browser(BrowserMove::PageUp),
            KeyCode::PageDown => self.move_browser(BrowserMove::PageDown),
            KeyCode::Home => self.move_browser(BrowserMove::Home),
            KeyCode::End => self.move_browser(BrowserMove::End),
            KeyCode::Enter | KeyCode::Right => self.enter_browser_selected(),
            KeyCode::Backspace | KeyCode::Left => self.browser_parent(),
            KeyCode::Char(' ') => self.toggle_browser_mark(),
            KeyCode::Char(character) => match character {
                'q' => self.request_quit(),
                'k' => self.move_browser(BrowserMove::Up),
                'j' => self.move_browser(BrowserMove::Down),
                '?' => self.dialog = Some(Dialog::Help(HelpContext::Browser)),
                'r' => self.manual_refresh(),
                'h' => self.toggle_hidden_files(),
                'u' => self.prepare_transfers(TransferDirection::Upload),
                'd' => self.prepare_transfers(TransferDirection::Download),
                't' => self.toggle_transfer_panel(),
                'n' => self.request_remote_mkdir(),
                'D' => self.request_remote_delete(),
                'e' => self.request_remote_rename(),
                'c' => self.stage_remote_clipboard(ClipKind::Copy),
                'x' => self.stage_remote_clipboard(ClipKind::Cut),
                'v' => self.paste_remote_clipboard(),
                _ => {}
            },
            _ => {}
        }
    }

    fn request_leave_browser(&mut self) {
        let active = self
            .transfers
            .as_ref()
            .map_or(0, TransferManager::active_count);
        if active > 0 {
            self.dialog = Some(Dialog::Confirm(ConfirmDialog {
                title: "确认离开浏览界面".to_owned(),
                message: format!(
                    "仍有 {active} 个传输任务未完成。\n离开将取消这些任务，已写入的目标文件可能不完整。\n\n确定断开连接并返回连接管理吗？"
                ),
                confirm_label: "断开并返回".to_owned(),
                action: ConfirmAction::LeaveBrowser,
            }));
        } else {
            self.leave_browser();
            self.notice = Some(Notice::info("已断开连接并返回连接管理"));
        }
    }

    fn move_browser(&mut self, movement: BrowserMove) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        if browser.active == ActivePane::Remote && browser.remote_loading {
            return;
        }
        match browser.active {
            ActivePane::Local => apply_move(&mut browser.local, movement),
            ActivePane::Remote => apply_move(&mut browser.remote, movement),
        }
    }

    fn toggle_browser_mark(&mut self) {
        let mut loading_notice = false;
        if let Some(browser) = self.browser.as_mut() {
            match browser.active {
                ActivePane::Local => {
                    browser.local.toggle_mark_selected();
                }
                ActivePane::Remote => {
                    if browser.remote_loading {
                        loading_notice = true;
                    } else {
                        browser.remote.toggle_mark_selected();
                    }
                }
            }
        }
        if loading_notice {
            self.notice = Some(Notice::info("远程目录正在加载，请稍候"));
        }
    }

    fn toggle_hidden_files(&mut self) {
        let outcome = self.browser.as_mut().map(|browser| {
            let result = browser.toggle_show_hidden();
            (browser.show_hidden, result)
        });
        match outcome {
            Some((show_hidden, Ok(()))) => {
                self.notice = Some(Notice::info(if show_hidden {
                    "已开启隐藏文件显示"
                } else {
                    "已关闭隐藏文件显示"
                }));
            }
            Some((_, Err(message))) => self.show_message("切换隐藏文件失败", message),
            None => {}
        }
    }

    fn enter_browser_selected(&mut self) {
        let (active, local_target, remote_target) = {
            let Some(browser) = self.browser.as_ref() else {
                return;
            };
            let local_target = if browser.active == ActivePane::Local {
                browser
                    .local
                    .selected_entry()
                    .filter(|entry| entry.kind == RemoteKind::Directory)
                    .map(|entry| browser.local.cwd.join(&entry.name))
            } else {
                None
            };
            let remote_target = if browser.active == ActivePane::Remote && !browser.remote_loading {
                browser
                    .remote
                    .selected_entry()
                    .filter(|entry| entry.kind == RemoteKind::Directory)
                    .map(|entry| join_remote(&browser.remote.cwd, &entry.name))
            } else {
                None
            };
            (browser.active, local_target, remote_target)
        };

        match active {
            ActivePane::Local => {
                if let Some(target) = local_target {
                    let label = target.display().to_string();
                    let result = match self.browser.as_mut() {
                        Some(browser) => browser.local_enter(target),
                        None => return,
                    };
                    if let Err(message) = result {
                        self.show_message(
                            "无法进入本地目录",
                            format!("进入 {label} 失败：\n{message}"),
                        );
                    }
                }
            }
            ActivePane::Remote => {
                if let Some(target) = remote_target {
                    let label = target.clone();
                    let result = match self.browser.as_mut() {
                        Some(browser) => browser.request_remote_enter(target),
                        None => return,
                    };
                    if let Err(message) = result {
                        self.show_message(
                            "无法打开远程目录",
                            format!("请求进入 {label} 失败：\n{message}"),
                        );
                    }
                }
            }
        }
    }

    fn browser_parent(&mut self) {
        let Some((active, loading)) = self
            .browser
            .as_ref()
            .map(|browser| (browser.active, browser.remote_loading))
        else {
            return;
        };
        match active {
            ActivePane::Local => {
                let result = match self.browser.as_mut() {
                    Some(browser) => browser.local_parent(),
                    None => return,
                };
                if let Err(message) = result {
                    self.show_message("无法返回本地目录", format!("返回上级失败：\n{message}"));
                }
            }
            ActivePane::Remote => {
                if loading {
                    return;
                }
                let result = match self.browser.as_mut() {
                    Some(browser) => browser.request_remote_parent(),
                    None => return,
                };
                if let Err(message) = result {
                    self.show_message("无法返回远程目录", format!("请求返回上级失败：\n{message}"));
                }
            }
        }
    }

    fn manual_refresh(&mut self) {
        let loading = self
            .browser
            .as_ref()
            .is_some_and(|browser| browser.remote_loading);
        if loading {
            self.notice = Some(Notice::info("远程目录正在加载，请稍候"));
            return;
        }
        let mut errors = Vec::new();
        if let Some(browser) = self.browser.as_mut() {
            if let Err(message) = browser.reload_local(PaneUpdate::Refresh) {
                errors.push(message);
            }
            if let Err(message) = browser.request_remote_refresh() {
                errors.push(message);
            }
        }
        if !errors.is_empty() {
            self.show_message("刷新目录失败", errors.join("\n"));
        }
    }

    fn prepare_transfers(&mut self, direction: TransferDirection) {
        let Some(browser) = self.browser.as_ref() else {
            return;
        };
        if browser.remote_loading {
            self.notice = Some(Notice::info("远程目录正在加载，请稍候"));
            return;
        }

        let prepared: UiResult<(Vec<PaneEntry>, Vec<TransferRequest>, String, String)> =
            match direction {
                TransferDirection::Upload => {
                    let entries = browser.local.transfer_entries();
                    if entries.is_empty() {
                        Err("没有可上传的本地条目".to_owned())
                    } else if let Some(entry) = entries.iter().find(|entry| {
                        !matches!(entry.kind, RemoteKind::Directory | RemoteKind::File)
                    }) {
                        Err(format!(
                            "不支持传输符号链接或特殊文件：{}。请取消对应标记后重试。",
                            display_text(&entry.name)
                        ))
                    } else {
                        let source = browser.local.cwd.display().to_string();
                        let target = browser.remote.cwd.clone();
                        let requests = entries
                            .iter()
                            .map(|entry| TransferRequest::Upload {
                                connection: browser.connection.clone(),
                                local: browser.local.cwd.join(&entry.name),
                                name: entry.name.clone(),
                                is_dir: entry.kind.is_dir(),
                                target_dir: target.clone(),
                            })
                            .collect();
                        Ok((entries, requests, source, target))
                    }
                }
                TransferDirection::Download => {
                    let entries = browser.remote.transfer_entries();
                    if entries.is_empty() {
                        Err("没有可下载的远程条目".to_owned())
                    } else if let Some(entry) = entries.iter().find(|entry| {
                        !matches!(entry.kind, RemoteKind::Directory | RemoteKind::File)
                    }) {
                        Err(format!(
                            "不支持传输符号链接或特殊文件：{}。请取消对应标记后重试。",
                            display_text(&entry.name)
                        ))
                    } else {
                        let source = browser.remote.cwd.clone();
                        let target = browser.local.cwd.display().to_string();
                        let requests = entries
                            .iter()
                            .map(|entry| TransferRequest::Download {
                                connection: browser.connection.clone(),
                                remote: join_remote(&browser.remote.cwd, &entry.name),
                                name: entry.name.clone(),
                                is_dir: entry.kind.is_dir(),
                                size: entry.size,
                                target_dir: browser.local.cwd.clone(),
                            })
                            .collect();
                        Ok((entries, requests, source, target))
                    }
                }
            };

        match prepared {
            Ok((entries, requests, source, target)) => {
                self.open_transfer_confirm(direction, &entries, requests, source, target);
            }
            Err(message) => {
                self.notice = Some(Notice::error(message));
            }
        }
    }

    fn open_transfer_confirm(
        &mut self,
        direction: TransferDirection,
        entries: &[PaneEntry],
        requests: Vec<TransferRequest>,
        source: String,
        target: String,
    ) {
        let label = direction.label();
        let (source_side, target_side) = match direction {
            TransferDirection::Upload => ("本地", "远程"),
            TransferDirection::Download => ("远程", "本地"),
        };
        let mut preview_names: Vec<String> = entries
            .iter()
            .take(4)
            .map(|entry| {
                let mut name = display_text(&entry.name);
                if entry.kind.is_dir() {
                    name.push('/');
                }
                name
            })
            .collect();
        if entries.len() > 4 {
            preview_names.push("…".to_owned());
        }
        let preview = preview_names.join("、");
        let transfer = &self.store.config.transfer;
        let resume_state = if transfer.resume { "开" } else { "关" };
        let verify_state = if transfer.verify { "开" } else { "关" };
        let message = format!(
            "将 {} 个条目{label}到{target_side}：\n{preview}\n\n来源目录（{source_side}）：{source}\n目标目录（{target_side}）：{target}\n\n同名文件覆盖、已有目录合并；并行 {}，续传{resume_state}，校验{verify_state}。\n确认开始{label}吗？",
            entries.len(),
            transfer.parallel
        );
        self.dialog = Some(Dialog::Confirm(ConfirmDialog {
            title: format!("确认{label}"),
            message,
            confirm_label: label.to_owned(),
            action: ConfirmAction::Transfer {
                direction,
                requests,
            },
        }));
    }

    fn enqueue_transfers(&mut self, direction: TransferDirection, requests: Vec<TransferRequest>) {
        let count = requests.len();
        let Some(manager) = self.transfers.as_mut() else {
            self.show_message(
                "传输不可用",
                "传输 worker 未运行，请断开后重新连接。".to_owned(),
            );
            return;
        };
        for request in requests {
            manager.enqueue(request);
        }
        if let Some(browser) = self.browser.as_mut() {
            match direction {
                TransferDirection::Upload => browser.local.clear_marks(),
                TransferDirection::Download => browser.remote.clear_marks(),
            }
        }
        self.notice = Some(Notice::info(format!(
            "已加入 {count} 个{}任务",
            direction.label()
        )));
    }

    fn toggle_transfer_panel(&mut self) {
        if self.transfer_panel.is_some() {
            self.transfer_panel = None;
            return;
        }
        let Some(manager) = self.transfers.as_ref() else {
            return;
        };
        let jobs = manager.jobs().len();
        if jobs == 0 {
            self.notice = Some(Notice::info("暂无传输任务"));
            return;
        }
        let mut panel = TransferPanelState::new();
        panel.ensure(jobs);
        self.transfer_panel = Some(panel);
    }

    fn handle_transfer_panel_key(&mut self, key: KeyEvent) {
        if is_ctrl_c(&key) {
            self.request_quit();
            return;
        }
        if has_command_modifier(&key) {
            return;
        }
        let job_count = self
            .transfers
            .as_ref()
            .map_or(0, |manager| manager.jobs().len());
        if job_count == 0 {
            self.transfer_panel = None;
            return;
        }
        if let Some(panel) = self.transfer_panel.as_mut() {
            panel.ensure(job_count);
        }

        match key.code {
            KeyCode::Esc => self.transfer_panel = None,
            KeyCode::Up => self.move_transfer_panel(-1, job_count, true),
            KeyCode::Down => self.move_transfer_panel(1, job_count, true),
            KeyCode::PageUp => self.move_transfer_panel(-10, job_count, false),
            KeyCode::PageDown => self.move_transfer_panel(10, job_count, false),
            KeyCode::Home => {
                if let Some(panel) = self.transfer_panel.as_mut() {
                    panel.select_first(job_count);
                }
            }
            KeyCode::End => {
                if let Some(panel) = self.transfer_panel.as_mut() {
                    panel.select_last(job_count);
                }
            }
            KeyCode::Char(character) => match character {
                'q' => self.request_quit(),
                't' => self.transfer_panel = None,
                '?' => self.dialog = Some(Dialog::Help(HelpContext::Browser)),
                'k' => self.move_transfer_panel(-1, job_count, true),
                'j' => self.move_transfer_panel(1, job_count, true),
                'x' => self.cancel_selected_transfer(),
                _ => {}
            },
            _ => {}
        }
    }

    fn move_transfer_panel(&mut self, delta: isize, job_count: usize, wrap: bool) {
        if let Some(panel) = self.transfer_panel.as_mut() {
            if wrap {
                panel.move_wrap(delta, job_count);
            } else {
                panel.move_by(delta, job_count);
            }
        }
    }

    fn cancel_selected_transfer(&mut self) {
        let Some(panel) = self.transfer_panel.as_ref() else {
            return;
        };
        let selected = panel.selected();
        let Some(manager) = self.transfers.as_mut() else {
            return;
        };
        let Some(job) = manager.jobs().get(selected) else {
            self.notice = Some(Notice::info("没有选中的传输任务"));
            return;
        };
        let id = job.id;
        if manager.cancel(id) {
            self.notice = Some(Notice::info(format!("已请求取消任务 #{id}")));
        } else {
            self.notice = Some(Notice::info("该任务已结束，无法取消"));
        }
    }
}

/// Browser pane movement command.
#[derive(Debug, Clone, Copy)]
enum BrowserMove {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

fn apply_move<P>(pane: &mut Pane<P>, movement: BrowserMove) {
    match movement {
        BrowserMove::Up => pane.move_wrap(-1),
        BrowserMove::Down => pane.move_wrap(1),
        BrowserMove::PageUp => pane.move_by(-10),
        BrowserMove::PageDown => pane.move_by(10),
        BrowserMove::Home => pane.select_first(),
        BrowserMove::End => pane.select_last(),
    }
}

fn plain_char(key: &KeyEvent) -> Option<char> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    match key.code {
        KeyCode::Char(character) => Some(character),
        _ => None,
    }
}

fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
}

fn has_command_modifier(key: &KeyEvent) -> bool {
    key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

fn display_text(text: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Connection, TransferConfig};
    use crate::password_store::MemoryPasswordStore;
    use crossterm::event::KeyEventKind;
    use tempfile::TempDir;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ch(character: char) -> KeyEvent {
        key(KeyCode::Char(character))
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(key(code));
    }

    fn type_text(app: &mut App, text: &str) {
        for character in text.chars() {
            app.handle_key(ch(character));
        }
    }

    fn sample_connection(conn_type: ConnType, name: &str, host: &str) -> Connection {
        Connection::new(conn_type, name, host, 22, "user", "")
    }

    fn test_app(config: Config) -> (App, TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ConfigStore {
            path: dir.path().join("config.toml"),
            config,
        };
        let app = App::with_known_hosts(
            store,
            Some(dir.path().join("known_hosts")),
            Arc::new(MemoryPasswordStore::new()),
        );
        (app, dir)
    }

    #[test]
    fn tab_order_is_ssh_sftp_ftp_and_selection_is_independent() {
        let config = Config {
            ssh: vec![
                sample_connection(ConnType::Ssh, "ssh-a", "a.example.com"),
                sample_connection(ConnType::Ssh, "ssh-b", "b.example.com"),
            ],
            sftp: vec![
                sample_connection(ConnType::Sftp, "sftp-a", "c.example.com"),
                sample_connection(ConnType::Sftp, "sftp-b", "d.example.com"),
            ],
            ftp: vec![],
            ..Config::default()
        };
        let (mut app, _dir) = test_app(config);
        assert_eq!(app.tab, ConnType::Ssh);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.list_states[ConnType::Ssh.index()].selected(), Some(1));

        press(&mut app, KeyCode::Tab);
        assert_eq!(app.tab, ConnType::Sftp);
        assert_eq!(app.list_states[ConnType::Sftp.index()].selected(), Some(0));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.list_states[ConnType::Sftp.index()].selected(), Some(1));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.tab, ConnType::Ftp);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.tab, ConnType::Sftp);
        assert_eq!(app.list_states[ConnType::Sftp.index()].selected(), Some(1));
        // SSH selection was preserved too.
        assert_eq!(app.list_states[ConnType::Ssh.index()].selected(), Some(1));
    }

    #[test]
    fn add_sftp_connection_through_the_form_and_persist() {
        let (mut app, _dir) = test_app(Config::default());
        press(&mut app, KeyCode::Tab); // SFTP tab
        assert_eq!(app.tab, ConnType::Sftp);

        press(&mut app, KeyCode::Char('a'));
        assert!(matches!(app.dialog, Some(Dialog::Form(_))));
        type_text(&mut app, "asset-sftp");
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "sftp.example.com");
        press(&mut app, KeyCode::Tab);
        // Default port is 22; replace it with 2222.
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Backspace);
        type_text(&mut app, "2222");
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "uploader");
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "secret");
        press(&mut app, KeyCode::Enter);

        assert!(app.dialog.is_none(), "form should close after save");
        assert_eq!(app.store.config.sftp.len(), 1);
        let saved = &app.store.config.sftp[0];
        assert_eq!(saved.name, "asset-sftp");
        assert_eq!(saved.host, "sftp.example.com");
        assert_eq!(saved.port, 2222);
        assert_eq!(saved.user, "uploader");
        assert!(saved.pwd.is_empty(), "password must not live in config");
        assert_eq!(saved.conn_type, ConnType::Sftp);
        assert_eq!(app.list_states[ConnType::Sftp.index()].selected(), Some(0));
        assert_eq!(
            app.password_store.get(saved).as_deref(),
            Some("secret"),
            "password should be in the secure store"
        );
        let written = std::fs::read_to_string(&app.store.path).unwrap();
        assert!(
            !written.contains("secret"),
            "config must not contain plaintext"
        );
        assert!(
            !written.contains("pwd"),
            "config must not contain a pwd field"
        );
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|n| n.kind == NoticeKind::Success)
        );

        let reloaded = ConfigStore::load(&app.store.path).expect("saved config");
        assert_eq!(reloaded.config, app.store.config);
    }

    #[test]
    fn invalid_form_stays_open_with_an_error_and_does_not_write() {
        let (mut app, _dir) = test_app(Config::default());
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Enter);
        match &app.dialog {
            Some(Dialog::Form(form)) => {
                assert!(form.error.as_deref().is_some_and(|e| e.contains("名称")));
            }
            other => panic!("form should remain open, got {}", other.is_some()),
        }
        assert!(!app.store.path.exists());
        assert!(app.store.config.ssh.is_empty());
    }

    #[test]
    fn duplicate_name_is_rejected_and_form_input_is_preserved() {
        let config = Config {
            ssh: vec![sample_connection(ConnType::Ssh, "prod", "a.example.com")],
            sftp: vec![],
            ftp: vec![],
            ..Config::default()
        };
        let (mut app, _dir) = test_app(config);
        press(&mut app, KeyCode::Char('a'));
        type_text(&mut app, "prod");
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "b.example.com");
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "root");
        press(&mut app, KeyCode::Enter);

        match &app.dialog {
            Some(Dialog::Form(form)) => {
                assert!(form.error.as_deref().is_some_and(|e| e.contains("重复")));
                assert_eq!(form.fields[0].value(), "prod");
                assert_eq!(form.fields[1].value(), "b.example.com");
            }
            other => panic!("form should remain open, got {}", other.is_some()),
        }
        assert_eq!(app.store.config.ssh.len(), 1);
        assert!(!app.store.path.exists());
    }

    #[test]
    fn edit_and_delete_connection_persist_after_confirmation() {
        let config = Config {
            ssh: vec![sample_connection(ConnType::Ssh, "prod", "a.example.com")],
            sftp: vec![],
            ftp: vec![],
            ..Config::default()
        };
        let (mut app, _dir) = test_app(config);

        press(&mut app, KeyCode::Char('e'));
        match &app.dialog {
            Some(Dialog::Form(form)) => {
                assert_eq!(form.fields[0].value(), "prod");
                assert_eq!(form.mode, FormMode::Edit { index: 0 });
            }
            _ => panic!("edit should open a form"),
        }
        press(&mut app, KeyCode::End);
        type_text(&mut app, "-2");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.store.config.ssh[0].name, "prod-2");

        press(&mut app, KeyCode::Char('d'));
        assert!(matches!(app.dialog, Some(Dialog::Confirm(_))));
        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
        assert_eq!(app.store.config.ssh.len(), 1);

        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Char('n'));
        assert!(app.dialog.is_none());
        assert_eq!(app.store.config.ssh.len(), 1);

        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Enter);
        assert!(app.store.config.ssh.is_empty());
        assert!(app.list_states[ConnType::Ssh.index()].selected().is_none());
        let reloaded = ConfigStore::load(&app.store.path).expect("saved config");
        assert!(reloaded.config.ssh.is_empty());

        // Deleting from an empty list is safe and produces an informational notice.
        press(&mut app, KeyCode::Char('d'));
        assert!(app.dialog.is_none());
        assert!(app.notice.is_some());
    }

    #[test]
    fn ssh_handoff_requires_confirmation_and_cancel_does_nothing() {
        let config = Config {
            ssh: vec![sample_connection(ConnType::Ssh, "prod", "a.example.com")],
            sftp: vec![],
            ftp: vec![],
            ..Config::default()
        };
        let (mut app, _dir) = test_app(config);

        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.dialog, Some(Dialog::Confirm(_))));
        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
        assert!(!app.should_quit);
        assert!(app.ssh_to_launch.is_none());

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('y'));
        assert!(app.should_quit);
        let connection = app.ssh_to_launch.expect("handoff target");
        assert_eq!(connection.name, "prod");
        assert_eq!(connection.target(), "user@a.example.com");
    }

    #[test]
    fn quit_requires_confirmation_and_can_be_cancelled() {
        let (mut app, _dir) = test_app(Config::default());
        press(&mut app, KeyCode::Char('q'));
        assert!(matches!(app.dialog, Some(Dialog::Confirm(_))));
        press(&mut app, KeyCode::Esc);
        assert!(!app.should_quit);
        press(&mut app, KeyCode::Char('q'));
        press(&mut app, KeyCode::Enter);
        assert!(app.should_quit);
    }

    #[test]
    fn empty_tab_operations_are_safe() {
        let (mut app, _dir) = test_app(Config::default());
        for code in [
            KeyCode::Enter,
            KeyCode::Char('e'),
            KeyCode::Char('d'),
            KeyCode::Down,
            KeyCode::Up,
            KeyCode::PageDown,
        ] {
            press(&mut app, code);
            assert!(!app.should_quit);
            assert!(app.ssh_to_launch.is_none());
        }
    }

    #[test]
    fn help_opens_and_closes_with_question_mark_or_escape() {
        let (mut app, _dir) = test_app(Config::default());
        press(&mut app, KeyCode::Char('?'));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Help(HelpContext::Connections))
        ));
        press(&mut app, KeyCode::Char('?'));
        assert!(app.dialog.is_none());

        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
        assert!(!app.should_quit);
    }

    #[test]
    fn form_accepts_paste_and_filters_controls() {
        let (mut app, _dir) = test_app(Config::default());
        press(&mut app, KeyCode::Char('a'));
        app.handle_paste("  host\tname \n".to_owned());
        match &app.dialog {
            Some(Dialog::Form(form)) => {
                assert_eq!(form.fields[0].value(), "  hostname ");
            }
            _ => panic!("form should be open"),
        }
        // A paste outside a form is ignored.
        app.dialog = None;
        app.handle_paste("ignored".to_owned());
        assert!(app.dialog.is_none());
    }

    #[test]
    fn key_event_kinds_are_not_part_of_dispatch() {
        // App only receives events already filtered by EventHandler, but a
        // synthetic repeat event should still behave like a normal key.
        let (mut app, _dir) = test_app(Config::default());
        let repeat =
            KeyEvent::new_with_kind(KeyCode::Char('?'), KeyModifiers::NONE, KeyEventKind::Repeat);
        app.handle_key(repeat);
        assert!(matches!(app.dialog, Some(Dialog::Help(_))));
    }

    #[test]
    fn transfer_options_mirror_config() {
        let config = Config {
            transfer: TransferConfig {
                parallel: 7,
                verify: false,
                resume: false,
            },
            ..Config::default()
        };
        let (app, _dir) = test_app(config);
        assert_eq!(
            app.transfer_options(),
            TransferOptions {
                parallelism: 7,
                verify: false,
                resume: false,
            }
        );
    }

    #[test]
    fn transfer_confirmation_includes_configured_options() {
        let config = Config {
            transfer: TransferConfig {
                parallel: 2,
                verify: false,
                resume: true,
            },
            ..Config::default()
        };
        let (mut app, _dir) = test_app(config);
        app.open_transfer_confirm(
            TransferDirection::Upload,
            &[],
            Vec::new(),
            "/local".to_owned(),
            "/remote".to_owned(),
        );
        let Some(Dialog::Confirm(confirm)) = &app.dialog else {
            panic!("transfer confirmation should be open");
        };
        assert!(confirm.message.contains("同名文件覆盖"));
        assert!(confirm.message.contains("并行 2"));
        assert!(confirm.message.contains("续传开"));
        assert!(confirm.message.contains("校验关"));
    }

    #[test]
    fn h_toggles_hidden_files_in_browser() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(".hidden"), b"x").unwrap();
        std::fs::write(dir.path().join("visible.txt"), b"y").unwrap();
        let local_entries = read_local_entries(dir.path()).unwrap();
        let (mut app, _app_dir) = test_app(Config::default());
        let browser = BrowserState::new(
            sample_connection(ConnType::Sftp, "sftp", "sftp.example.com"),
            dir.path().to_path_buf(),
            local_entries,
            BrowserSession::for_test(),
        );
        assert!(!browser.show_hidden);
        assert!(!browser.local.entries.iter().any(|e| e.name == ".hidden"));
        app.browser = Some(browser);
        app.screen = Screen::Browser;

        press(&mut app, KeyCode::Char('h'));
        let browser = app.browser.as_ref().expect("browser");
        assert!(browser.show_hidden);
        assert!(browser.local.entries.iter().any(|e| e.name == ".hidden"));
        assert_eq!(
            app.notice.as_ref().map(|notice| notice.text.as_str()),
            Some("已开启隐藏文件显示")
        );

        press(&mut app, KeyCode::Char('h'));
        let browser = app.browser.as_ref().expect("browser");
        assert!(!browser.show_hidden);
        assert!(!browser.local.entries.iter().any(|e| e.name == ".hidden"));
        assert_eq!(
            app.notice.as_ref().map(|notice| notice.text.as_str()),
            Some("已关闭隐藏文件显示")
        );
    }

    #[test]
    fn connection_selection_wraps_at_the_ends() {
        let config = Config {
            ssh: vec![
                sample_connection(ConnType::Ssh, "a", "a.example.com"),
                sample_connection(ConnType::Ssh, "b", "b.example.com"),
            ],
            ..Config::default()
        };
        let (mut app, _dir) = test_app(config);
        assert_eq!(app.list_states[0].selected(), Some(0));
        press(&mut app, KeyCode::Up);
        assert_eq!(app.list_states[0].selected(), Some(1));
        press(&mut app, KeyCode::Up);
        assert_eq!(app.list_states[0].selected(), Some(0));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.list_states[0].selected(), Some(1));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.list_states[0].selected(), Some(0));
    }

    #[test]
    fn browser_selection_wraps_at_the_ends() {
        let (mut app, _dir) = test_app(Config::default());
        let entries = vec![
            PaneEntry::new("a.txt", RemoteKind::File, 1),
            PaneEntry::new("b.txt", RemoteKind::File, 2),
            PaneEntry::new("c.txt", RemoteKind::File, 3),
        ];
        let browser = BrowserState::new(
            sample_connection(ConnType::Sftp, "sftp", "sftp.example.com"),
            PathBuf::from("/tmp"),
            entries,
            BrowserSession::for_test(),
        );
        app.browser = Some(browser);
        app.screen = Screen::Browser;
        let browser = app.browser.as_ref().expect("browser");
        assert_eq!(browser.local.selected, Some(0));
        press(&mut app, KeyCode::Up);
        assert_eq!(
            app.browser.as_ref().unwrap().local.selected_name(),
            Some("c.txt")
        );
        press(&mut app, KeyCode::Down);
        assert_eq!(
            app.browser.as_ref().unwrap().local.selected_name(),
            Some("a.txt")
        );
        press(&mut app, KeyCode::Down);
        assert_eq!(
            app.browser.as_ref().unwrap().local.selected_name(),
            Some("b.txt")
        );
        press(&mut app, KeyCode::Up);
        assert_eq!(
            app.browser.as_ref().unwrap().local.selected_name(),
            Some("a.txt")
        );
    }

    #[test]
    fn transfer_panel_selection_wraps_at_the_ends() {
        let mut panel = TransferPanelState::new();
        panel.ensure(3);
        assert_eq!(panel.selected(), 0);
        panel.move_wrap(-1, 3);
        assert_eq!(panel.selected(), 2);
        panel.move_wrap(1, 3);
        assert_eq!(panel.selected(), 0);
        panel.move_wrap(1, 3);
        assert_eq!(panel.selected(), 1);
        let mut empty = TransferPanelState::new();
        empty.move_wrap(1, 0);
        assert_eq!(empty.selected(), 0);
    }

    fn app_with_remote_browser(entries: Vec<PaneEntry>) -> App {
        let (mut app, _dir) = test_app(Config::default());
        let browser = BrowserState::new(
            sample_connection(ConnType::Sftp, "sftp", "sftp.example.com"),
            PathBuf::from("/tmp"),
            Vec::new(),
            BrowserSession::for_test(),
        );
        let mut browser = browser;
        browser.remote.cwd = "/srv".to_owned();
        browser
            .remote
            .replace_entries(entries, PaneUpdate::Navigate);
        browser.remote_loading = false;
        browser.active = ActivePane::Remote;
        app.browser = Some(browser);
        app.screen = Screen::Browser;
        app
    }

    #[test]
    fn remote_operation_keys_open_dialogs_and_stage_clipboard() {
        let mut app = app_with_remote_browser(vec![
            PaneEntry::new("alpha", RemoteKind::Directory, 0),
            PaneEntry::new("note.txt", RemoteKind::File, 3),
        ]);

        press(&mut app, KeyCode::Char('n'));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Input(ref input)) if input.title == "新建远程目录"
        ));
        press(&mut app, KeyCode::Esc);

        press(&mut app, KeyCode::Char('e'));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Input(ref input)) if input.title == "重命名远程条目"
        ));
        press(&mut app, KeyCode::Esc);

        press(&mut app, KeyCode::Char('c'));
        assert_eq!(
            app.remote_clipboard
                .as_ref()
                .map(|(kind, paths)| (*kind, paths.clone())),
            Some((ClipKind::Copy, vec!["/srv/alpha".to_owned()]))
        );

        app.browser.as_mut().unwrap().remote.select_index(1);
        press(&mut app, KeyCode::Char('x'));
        assert_eq!(
            app.remote_clipboard
                .as_ref()
                .map(|(kind, paths)| (*kind, paths.clone())),
            Some((ClipKind::Cut, vec!["/srv/note.txt".to_owned()]))
        );

        press(&mut app, KeyCode::Char('v'));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Confirm(ref confirm)) if confirm.title == "确认移动远程条目"
        ));
        press(&mut app, KeyCode::Esc);

        press(&mut app, KeyCode::Char('D'));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Confirm(ref confirm)) if confirm.title == "确认删除远程条目"
        ));
    }

    #[test]
    fn remote_name_input_rejects_unsafe_names() {
        let mut app = app_with_remote_browser(vec![PaneEntry::new("a.txt", RemoteKind::File, 1)]);
        press(&mut app, KeyCode::Char('n'));
        type_text(&mut app, "bad/name");
        press(&mut app, KeyCode::Enter);
        match &app.dialog {
            Some(Dialog::Input(input)) => assert!(input.error.is_some()),
            _ => panic!("input dialog should remain open"),
        }
        press(&mut app, KeyCode::Esc);
    }
}
