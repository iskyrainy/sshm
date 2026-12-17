//! Dual-pane browser state and its background session worker.
//!
//! The local pane is read synchronously on the UI thread (directory listing is
//! a fast local operation). Remote directory requests run in a dedicated
//! [`BrowserSession`] worker thread with its own current-thread Tokio runtime
//! and come back as [`SessionEvent`] values drained by `App::tick`.
//!
//! Transfers intentionally do **not** share this connection: each transfer job
//! opens its own connection in `transfer.rs` so browsing remains possible while
//! a large upload or download is in progress.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

use ratatui::widgets::TableState;

use crate::{
    config::Connection,
    remote::{RemoteClient, RemoteEntry, RemoteKind, RemoteListing, parent_remote, sort_entries},
};

pub use crate::remote::{RemoteEntry as PaneEntry, RemoteKind as EntryKind};

/// Result type used at the UI boundary: errors are already user-facing strings.
pub type UiResult<T> = std::result::Result<T, String>;

/// Render an error chain as one readable line for dialogs and notices.
pub fn report_text(error: &color_eyre::eyre::Report) -> String {
    format!("{error:#}")
}

/// A command sent from the UI to the browser worker.
#[derive(Debug)]
pub enum SessionCommand {
    /// List `path` and tag the response with `request`.
    List { request: u64, path: String },
    /// Run a remote file operation and tag the response with `request`.
    Op { request: u64, op: RemoteOperation },
}

/// A remote file-management operation requested from the browser UI.
#[derive(Debug, Clone)]
pub enum RemoteOperation {
    /// Create one directory.
    Mkdir { path: String },
    /// Delete files/directories (directories recursively).
    Delete { paths: Vec<String> },
    /// Rename a single path.
    Rename { from: String, to: String },
    /// Copy paths into a destination directory.
    Copy {
        sources: Vec<String>,
        dest_dir: String,
    },
    /// Move paths into a destination directory.
    Move {
        sources: Vec<String>,
        dest_dir: String,
    },
}

/// An event sent from the browser worker back to the UI.
#[derive(Debug)]
pub enum SessionEvent {
    /// Result of the initial connect + `list_dir(".")`.
    Ready(UiResult<RemoteListing>),
    /// Result of a later directory request.
    Listed {
        request: u64,
        result: UiResult<RemoteListing>,
    },
    /// Result of a remote file operation.
    OpDone { request: u64, result: UiResult<()> },
}

/// Chat channel pair for one remote browsing connection.
pub struct BrowserSession {
    commands: mpsc::Sender<SessionCommand>,
    events: mpsc::Receiver<SessionEvent>,
}

impl BrowserSession {
    /// Start the browser worker. It connects immediately and emits
    /// [`SessionEvent::Ready`] once the initial listing succeeds or fails.
    ///
    /// If the thread cannot be spawned, a `Ready(Err(..))` event is queued so
    /// the UI still observes a normal failure path.
    pub fn spawn(connection: Connection, known_hosts: PathBuf) -> Self {
        let (commands, command_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let worker_events = event_tx.clone();
        let spawn_result = thread::Builder::new()
            .name("sshm-browser".to_owned())
            .spawn(move || browser_worker(connection, known_hosts, command_rx, worker_events));
        if let Err(error) = spawn_result {
            let _ = event_tx.send(SessionEvent::Ready(Err(format!(
                "启动浏览线程失败：{error}"
            ))));
        }
        Self { commands, events }
    }

    /// Queue a remote listing request. Returns false if the worker is gone.
    pub fn request_list(&self, request: u64, path: String) -> bool {
        self.commands
            .send(SessionCommand::List { request, path })
            .is_ok()
    }

    /// Queue a remote file operation. Returns false if the worker is gone.
    pub fn request_op(&self, request: u64, op: RemoteOperation) -> bool {
        self.commands
            .send(SessionCommand::Op { request, op })
            .is_ok()
    }

    /// Non-blocking drain of pending worker events.
    pub fn poll_events(&self) -> Vec<SessionEvent> {
        self.events.try_iter().collect()
    }

    /// A session with no worker behind it, for render-only tests.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        let (commands, _command_rx) = mpsc::channel();
        let (_event_tx, events) = mpsc::channel();
        Self { commands, events }
    }
}

fn browser_worker(
    connection: Connection,
    known_hosts: PathBuf,
    commands: mpsc::Receiver<SessionCommand>,
    events: mpsc::Sender<SessionEvent>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = events.send(SessionEvent::Ready(Err(format!(
                "创建浏览线程运行时失败：{error}"
            ))));
            return;
        }
    };

    let mut client = match runtime.block_on(RemoteClient::connect(&connection, &known_hosts)) {
        Ok(client) => client,
        Err(error) => {
            let _ = events.send(SessionEvent::Ready(Err(report_text(&error))));
            return;
        }
    };

    match runtime.block_on(client.list_dir(".")) {
        Ok(listing) => {
            if events.send(SessionEvent::Ready(Ok(listing))).is_err() {
                return;
            }
        }
        Err(error) => {
            let _ = events.send(SessionEvent::Ready(Err(report_text(&error))));
            return;
        }
    }

    while let Ok(command) = commands.recv() {
        let event = match command {
            SessionCommand::List { request, path } => {
                let result =
                    list_with_reconnect(&runtime, &mut client, &connection, &known_hosts, &path);
                SessionEvent::Listed { request, result }
            }
            SessionCommand::Op { request, op } => {
                let result =
                    operation_with_reconnect(&runtime, &mut client, &connection, &known_hosts, &op);
                SessionEvent::OpDone { request, result }
            }
        };
        if events.send(event).is_err() {
            break;
        }
    }
}

/// Run one remote file operation, reconnecting once if it fails.
///
/// Operations are not transactional: if a multi-entry operation partially
/// succeeds before a failure, earlier changes remain. A failed reconnection
/// reports both the operation error and the reconnect error.
fn operation_with_reconnect(
    runtime: &tokio::runtime::Runtime,
    client: &mut RemoteClient,
    connection: &Connection,
    known_hosts: &Path,
    op: &RemoteOperation,
) -> UiResult<()> {
    let first = runtime.block_on(execute_remote_operation(client, op));
    if first.is_ok() {
        return Ok(());
    }
    let first_error = first.expect_err("checked above");
    match runtime.block_on(RemoteClient::connect(connection, known_hosts)) {
        Ok(mut fresh) => {
            let retry = runtime.block_on(execute_remote_operation(&mut fresh, op));
            *client = fresh;
            retry.map_err(|retry_error| format!("{first_error}（重连后重试仍失败：{retry_error}）"))
        }
        Err(reconnect_error) => Err(format!(
            "{first_error}（尝试重新连接失败：{}）",
            report_text(&reconnect_error)
        )),
    }
}

async fn execute_remote_operation(client: &mut RemoteClient, op: &RemoteOperation) -> UiResult<()> {
    fn inside(source: &str, destination: &str) -> bool {
        let from = crate::remote::normalize_remote(source);
        let to = crate::remote::normalize_remote(destination);
        if from == "/" {
            return true;
        }
        to == from || to.starts_with(&format!("{from}/"))
    }

    let outcome = match op {
        RemoteOperation::Mkdir { path } => client.create_dir(path).await,
        RemoteOperation::Delete { paths } => {
            let mut result = Ok(());
            for path in paths {
                if let Err(error) = client.delete_path(path).await {
                    result = Err(error);
                    break;
                }
            }
            result
        }
        RemoteOperation::Rename { from, to } => {
            if inside(from, to) {
                return Err("目标不能位于源目录内部".to_owned());
            }
            if client
                .path_exists(to)
                .await
                .map_err(|error| report_text(&error))?
            {
                return Err(format!("目标已存在，不覆盖：{to}"));
            }
            client.rename_path(from, to).await
        }
        RemoteOperation::Copy { sources, dest_dir } => {
            let mut result = Ok(());
            for source in sources {
                let name = source.rsplit('/').next().unwrap_or(source);
                let target = crate::remote::join_remote(dest_dir, name);
                if inside(source, &target) {
                    result = Err(color_eyre::eyre::eyre!("目标不能位于源目录内部"));
                    break;
                }
                if client
                    .path_exists(&target)
                    .await
                    .map_err(|error| report_text(&error))?
                {
                    result = Err(color_eyre::eyre::eyre!("目标已存在，不覆盖：{target}"));
                    break;
                }
                if let Err(error) = client.copy_path(source, &target).await {
                    result = Err(error);
                    break;
                }
            }
            result
        }
        RemoteOperation::Move { sources, dest_dir } => {
            let mut result = Ok(());
            for source in sources {
                let name = source.rsplit('/').next().unwrap_or(source);
                let target = crate::remote::join_remote(dest_dir, name);
                if inside(source, &target) {
                    result = Err(color_eyre::eyre::eyre!("目标不能位于源目录内部"));
                    break;
                }
                if client
                    .path_exists(&target)
                    .await
                    .map_err(|error| report_text(&error))?
                {
                    result = Err(color_eyre::eyre::eyre!("目标已存在，不覆盖：{target}"));
                    break;
                }
                if let Err(error) = client.rename_path(source, &target).await {
                    result = Err(error);
                    break;
                }
            }
            result
        }
    };
    outcome.map_err(|error| report_text(&error))
}

/// List `path`, reconnecting once if the existing session fails.
///
/// Servers commonly close idle control connections (FTP) or drop SSH sessions
/// after long transfers. Retrying with a fresh connection keeps the browser
/// working after such an idle period. Genuine path errors simply fail again;
/// only one reconnect is attempted so an unreachable server cannot cause an
/// endless loop. The original client is kept if reconnecting fails.
fn list_with_reconnect(
    runtime: &tokio::runtime::Runtime,
    client: &mut RemoteClient,
    connection: &Connection,
    known_hosts: &Path,
    path: &str,
) -> UiResult<RemoteListing> {
    match runtime.block_on(client.list_dir(path)) {
        Ok(listing) => Ok(listing),
        Err(first_error) => {
            match runtime.block_on(RemoteClient::connect(connection, known_hosts)) {
                Ok(mut fresh) => match runtime.block_on(fresh.list_dir(path)) {
                    Ok(listing) => {
                        *client = fresh;
                        Ok(listing)
                    }
                    Err(retry_error) => {
                        *client = fresh;
                        Err(report_text(&retry_error))
                    }
                },
                Err(reconnect_error) => Err(format!(
                    "{}（尝试重新连接失败：{}）",
                    report_text(&first_error),
                    report_text(&reconnect_error)
                )),
            }
        }
    }
}

/// How a pane's entries were replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneUpdate {
    /// User navigated to another directory: reset selection and marks.
    Navigate,
    /// Background/manual refresh: keep the selected name and surviving marks.
    Refresh,
}

/// State of one file pane (local or remote).
#[derive(Debug)]
pub struct Pane<P> {
    pub cwd: P,
    pub entries: Vec<PaneEntry>,
    pub marks: BTreeSet<String>,
    pub selected: Option<usize>,
    pub table_state: TableState,
}

impl<P> Pane<P> {
    /// Create a pane showing `entries` with the first row selected.
    pub fn new(cwd: P, entries: Vec<PaneEntry>) -> Self {
        let selected = (!entries.is_empty()).then_some(0);
        Self {
            cwd,
            entries,
            marks: BTreeSet::new(),
            selected,
            table_state: TableState::default().with_selected(selected),
        }
    }

    /// Currently highlighted entry.
    pub fn selected_entry(&self) -> Option<&PaneEntry> {
        self.selected.and_then(|index| self.entries.get(index))
    }

    /// Name of the highlighted entry.
    pub fn selected_name(&self) -> Option<&str> {
        self.selected_entry().map(|entry| entry.name.as_str())
    }

    fn set_selected(&mut self, selected: Option<usize>) {
        let selected = selected.filter(|index| *index < self.entries.len());
        self.selected = selected;
        self.table_state.select(selected);
    }

    /// Select an index, clamping to the valid range instead of wrapping.
    pub fn select_index(&mut self, index: usize) {
        if self.entries.is_empty() {
            self.set_selected(None);
        } else {
            self.set_selected(Some(index.min(self.entries.len() - 1)));
        }
    }

    /// Move the highlight by `delta`, clamping at the first/last entry.
    pub fn move_by(&mut self, delta: isize) {
        let Some(first) = self.selected else {
            if !self.entries.is_empty() {
                self.set_selected(Some(0));
            }
            return;
        };
        let last = self.entries.len().saturating_sub(1) as isize;
        let next = (first as isize + delta).clamp(0, last) as usize;
        self.set_selected(Some(next));
    }

    /// Move the highlight by `delta`, wrapping at either end.
    pub fn move_wrap(&mut self, delta: isize) {
        if self.entries.is_empty() {
            self.set_selected(None);
            return;
        }
        let length = self.entries.len() as isize;
        let next = match self.selected {
            Some(current) => (current as isize + delta).rem_euclid(length),
            None if delta < 0 => length - 1,
            None => 0,
        };
        self.set_selected(Some(next as usize));
    }

    /// Move to the first entry.
    pub fn select_first(&mut self) {
        if !self.entries.is_empty() {
            self.set_selected(Some(0));
        }
    }

    /// Move to the last entry.
    pub fn select_last(&mut self) {
        if !self.entries.is_empty() {
            self.set_selected(Some(self.entries.len() - 1));
        }
    }

    /// Restore a remembered selection by name, falling back to a clamped index.
    ///
    /// Used when navigating back to a parent directory through the pane's
    /// navigation stack. Missing names/indices fall back to the first entry.
    pub fn restore_selection(&mut self, name: Option<&str>, index: Option<usize>) {
        if self.entries.is_empty() {
            self.set_selected(None);
            return;
        }
        let selected = name
            .and_then(|name| self.entries.iter().position(|entry| entry.name == name))
            .or_else(|| index.map(|index| index.min(self.entries.len() - 1)))
            .unwrap_or(0);
        self.set_selected(Some(selected));
    }

    /// Replace the entry list and update selection/marks according to `update`.
    ///
    /// `Refresh` keeps the previously selected name if it still exists and
    /// drops marks whose entries disappeared; `Navigate` starts clean.
    pub fn replace_entries(&mut self, entries: Vec<PaneEntry>, update: PaneUpdate) {
        let previous_selected = if update == PaneUpdate::Refresh {
            self.selected_name().map(str::to_owned)
        } else {
            None
        };
        let previous_marks = if update == PaneUpdate::Refresh {
            std::mem::take(&mut self.marks)
        } else {
            BTreeSet::new()
        };

        self.entries = entries;
        self.marks = previous_marks
            .into_iter()
            .filter(|name| self.entries.iter().any(|entry| &entry.name == name))
            .collect();

        let index = previous_selected
            .and_then(|name| self.entries.iter().position(|entry| entry.name == name))
            .unwrap_or(0);
        let selected = if self.entries.is_empty() {
            None
        } else {
            Some(index.min(self.entries.len() - 1))
        };
        self.selected = selected;
        // Reset scroll; the table widget will bring the selected row into view.
        self.table_state = TableState::default().with_selected(selected);
    }

    /// Toggle the mark on the highlighted entry. Returns true if it is marked.
    pub fn toggle_mark_selected(&mut self) -> bool {
        let Some(name) = self.selected_name().map(str::to_owned) else {
            return false;
        };
        if self.marks.remove(&name) {
            false
        } else {
            self.marks.insert(name);
            true
        }
    }

    /// Whether `name` is currently marked.
    pub fn is_marked(&self, name: &str) -> bool {
        self.marks.contains(name)
    }

    /// Clear every mark in this pane.
    pub fn clear_marks(&mut self) {
        self.marks.clear();
    }

    /// Top-level entries selected for transfer: all marked entries, or the
    /// highlighted entry when nothing is marked. Order follows the pane list.
    pub fn transfer_entries(&self) -> Vec<PaneEntry> {
        if self.marks.is_empty() {
            self.selected_entry().cloned().into_iter().collect()
        } else {
            self.entries
                .iter()
                .filter(|entry| self.marks.contains(&entry.name))
                .cloned()
                .collect()
        }
    }
}

/// A remembered directory position (used by the navigation stack).
#[derive(Debug, Clone, PartialEq, Eq)]
struct PanePosition<P> {
    cwd: P,
    selected_name: Option<String>,
    selected_index: Option<usize>,
}

impl<P: Clone> PanePosition<P> {
    fn capture(pane: &Pane<P>) -> Self {
        Self {
            cwd: pane.cwd.clone(),
            selected_name: pane.selected_name().map(str::to_owned),
            selected_index: pane.selected,
        }
    }
}

/// Which pane currently receives navigation keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActivePane {
    #[default]
    Local,
    Remote,
}

impl ActivePane {
    /// Switch between local and remote.
    pub fn toggle(&mut self) {
        *self = match self {
            ActivePane::Local => ActivePane::Remote,
            ActivePane::Remote => ActivePane::Local,
        };
    }
}

/// Why a remote listing was requested; controls how results update the pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteRequestKind {
    Navigate,
    Refresh,
}

impl RemoteRequestKind {
    fn pane_update(self) -> PaneUpdate {
        match self {
            RemoteRequestKind::Navigate => PaneUpdate::Navigate,
            RemoteRequestKind::Refresh => PaneUpdate::Refresh,
        }
    }
}

/// Request currently awaiting a matching `Listed` event.
#[derive(Debug, Clone)]
pub struct PendingRemote {
    pub request: u64,
    pub kind: RemoteRequestKind,
    pub path: String,
    history: RemoteHistoryAction,
}

/// Navigation-stack operation attached to an in-flight remote listing request.
#[derive(Debug, Clone)]
enum RemoteHistoryAction {
    None,
    /// The request enters a child; save the parent position on success.
    Push(PanePosition<String>),
    /// The request returns to the parent; restore the saved position on success.
    Restore(PanePosition<String>),
}

/// All state for one connected SFTP/FTP browsing session.
pub struct BrowserState {
    pub connection: Connection,
    pub local: Pane<PathBuf>,
    pub remote: Pane<String>,
    pub active: ActivePane,
    pub session: BrowserSession,
    /// True while connecting or waiting for a remote listing response.
    pub remote_loading: bool,
    /// The remote request in flight, if any.
    pub pending: Option<PendingRemote>,
    /// The remote file operation in flight, if any.
    pub operation: Option<u64>,
    /// A transfer reached a terminal state; refresh when possible.
    pub refresh_local: bool,
    pub refresh_remote: bool,
    /// Whether entries whose names start with `.` are shown in both panes.
    pub show_hidden: bool,
    local_history: Vec<PanePosition<PathBuf>>,
    remote_history: Vec<PanePosition<String>>,
    next_request: u64,
}

impl BrowserState {
    /// Build the browser state while the worker is still connecting.
    pub fn new(
        connection: Connection,
        local_cwd: PathBuf,
        local_entries: Vec<PaneEntry>,
        session: BrowserSession,
    ) -> Self {
        let mut local_entries = local_entries;
        filter_hidden_entries(&mut local_entries, false);
        Self {
            connection,
            local: Pane::new(local_cwd, local_entries),
            remote: Pane::new(String::new(), Vec::new()),
            active: ActivePane::Local,
            session,
            remote_loading: true,
            pending: None,
            operation: None,
            refresh_local: false,
            refresh_remote: false,
            show_hidden: false,
            local_history: Vec::new(),
            remote_history: Vec::new(),
            next_request: 0,
        }
    }

    /// Send a remote listing request. Fails while another request is in flight
    /// or when the worker channel is closed.
    pub fn request_remote(&mut self, kind: RemoteRequestKind, path: String) -> UiResult<()> {
        self.request_remote_with_history(kind, path, RemoteHistoryAction::None)
    }

    fn request_remote_with_history(
        &mut self,
        kind: RemoteRequestKind,
        path: String,
        history: RemoteHistoryAction,
    ) -> UiResult<()> {
        if self.remote_loading {
            return Err("远程目录正在加载，请稍候".to_owned());
        }
        let request = self.next_request;
        self.next_request = self.next_request.wrapping_add(1);
        self.pending = Some(PendingRemote {
            request,
            kind,
            path: path.clone(),
            history,
        });
        self.remote_loading = true;
        if !self.session.request_list(request, path) {
            self.pending = None;
            self.remote_loading = false;
            return Err("浏览线程已退出，请返回后重新连接".to_owned());
        }
        Ok(())
    }

    /// Request entry into a remote child, remembering the parent position.
    pub fn request_remote_enter(&mut self, path: String) -> UiResult<()> {
        let parent = PanePosition::capture(&self.remote);
        self.request_remote_with_history(
            RemoteRequestKind::Navigate,
            path,
            RemoteHistoryAction::Push(parent),
        )
    }

    /// Request the remote parent directory and restore the remembered selection.
    ///
    /// Returns `Ok(false)` at the root (nothing to do).
    pub fn request_remote_parent(&mut self) -> UiResult<bool> {
        if self.remote_loading {
            return Err("远程目录正在加载，请稍候".to_owned());
        }
        if self.remote.cwd.is_empty() {
            return Ok(false);
        }
        let parent = parent_remote(&self.remote.cwd);
        if parent == self.remote.cwd || parent.is_empty() {
            return Ok(false);
        }
        let history = self
            .remote_history
            .last()
            .filter(|position| position.cwd == parent)
            .cloned()
            .map(RemoteHistoryAction::Restore)
            .unwrap_or(RemoteHistoryAction::None);
        self.request_remote_with_history(RemoteRequestKind::Navigate, parent, history)?;
        Ok(true)
    }

    /// Request a refresh of the current remote directory.
    pub fn request_remote_refresh(&mut self) -> UiResult<()> {
        if self.remote.cwd.is_empty() {
            return Err("远程目录尚未加载完成".to_owned());
        }
        let path = self.remote.cwd.clone();
        self.request_remote(RemoteRequestKind::Refresh, path)
    }

    /// Queue a remote file operation. Returns `Ok(false)` when another
    /// operation or listing is already in flight.
    pub fn request_operation(&mut self, op: RemoteOperation) -> UiResult<bool> {
        if self.remote_loading || self.operation.is_some() {
            return Err("远程目录或操作正在处理，请稍候".to_owned());
        }
        let request = self.next_request;
        self.next_request = self.next_request.wrapping_add(1);
        if !self.session.request_op(request, op) {
            return Err("浏览线程已退出，请返回后重新连接".to_owned());
        }
        self.operation = Some(request);
        Ok(true)
    }

    /// Re-read the local current directory.
    pub fn reload_local(&mut self, update: PaneUpdate) -> UiResult<()> {
        let entries = read_local_entries_filtered(&self.local.cwd, self.show_hidden)?;
        self.local.replace_entries(entries, update);
        Ok(())
    }

    /// Enter a local child directory, remembering the current selection.
    pub fn local_enter(&mut self, target: PathBuf) -> UiResult<()> {
        let entries = read_local_entries_filtered(&target, self.show_hidden)?;
        let position = PanePosition::capture(&self.local);
        self.local_history.push(position);
        self.local.cwd = target;
        self.local.replace_entries(entries, PaneUpdate::Navigate);
        Ok(())
    }

    /// Return to the local parent directory if there is one.
    ///
    /// Returns `Ok(false)` at a root; restoring a saved selection is best-effort
    /// (a vanished child falls back to its old index or the first entry).
    pub fn local_parent(&mut self) -> UiResult<bool> {
        let Some(parent) = self
            .local
            .cwd
            .parent()
            .filter(|parent| *parent != self.local.cwd.as_path())
            .map(PathBuf::from)
        else {
            return Ok(false);
        };
        let entries = read_local_entries_filtered(&parent, self.show_hidden)?;
        let position = self
            .local_history
            .last()
            .filter(|position| position.cwd == parent)
            .cloned();
        self.local.cwd = parent;
        self.local.replace_entries(entries, PaneUpdate::Navigate);
        if let Some(position) = position {
            if self
                .local_history
                .last()
                .is_some_and(|last| last.cwd == position.cwd)
            {
                self.local_history.pop();
            }
            self.local
                .restore_selection(position.selected_name.as_deref(), position.selected_index);
        }
        Ok(true)
    }

    /// Toggle whether hidden entries (dotfiles) are shown in both panes.
    pub fn toggle_show_hidden(&mut self) -> UiResult<()> {
        self.show_hidden = !self.show_hidden;
        if !self.show_hidden {
            let local = self
                .local
                .entries
                .iter()
                .filter(|entry| !is_hidden_name(&entry.name))
                .cloned()
                .collect();
            self.local.replace_entries(local, PaneUpdate::Refresh);
            let remote = self
                .remote
                .entries
                .iter()
                .filter(|entry| !is_hidden_name(&entry.name))
                .cloned()
                .collect();
            self.remote.replace_entries(remote, PaneUpdate::Refresh);
        }
        self.reload_local(PaneUpdate::Refresh)?;
        if !self.remote_loading && !self.remote.cwd.is_empty() {
            self.request_remote_refresh()?;
        }
        Ok(())
    }

    /// Apply the initial connection listing.
    pub fn apply_ready(&mut self, listing: RemoteListing) {
        let mut entries = listing.entries;
        filter_hidden_entries(&mut entries, self.show_hidden);
        self.remote.cwd = listing.path;
        self.remote.replace_entries(entries, PaneUpdate::Navigate);
        self.remote_loading = false;
        self.pending = None;
    }

    /// Apply a successful listing response.
    pub fn apply_listed(&mut self, listing: RemoteListing, kind: RemoteRequestKind) {
        let history = self
            .pending
            .take()
            .map(|pending| pending.history)
            .unwrap_or(RemoteHistoryAction::None);
        let mut entries = listing.entries;
        filter_hidden_entries(&mut entries, self.show_hidden);
        self.remote.cwd = listing.path;
        self.remote.replace_entries(entries, kind.pane_update());
        match history {
            RemoteHistoryAction::Push(position) => self.remote_history.push(position),
            RemoteHistoryAction::Restore(position) => {
                if self
                    .remote_history
                    .last()
                    .is_some_and(|last| last.cwd == position.cwd)
                {
                    self.remote_history.pop();
                }
                self.remote
                    .restore_selection(position.selected_name.as_deref(), position.selected_index);
            }
            RemoteHistoryAction::None => {}
        }
        self.remote_loading = false;
    }

    /// Clear in-flight request state after an error, preserving the old view.
    pub fn fail_pending(&mut self) {
        self.remote_loading = false;
        self.pending = None;
    }

    /// Poll browser worker events without blocking.
    pub fn poll_events(&self) -> Vec<SessionEvent> {
        self.session.poll_events()
    }
}

/// Read and sort a local directory for display.
///
/// Symbolic links are reported as [`RemoteKind::Symlink`] and are never
/// followed; special files are reported as [`RemoteKind::Other`]. The list
/// includes hidden entries and uses the same ordering as remote listings.
pub fn read_local_entries(path: &Path) -> UiResult<Vec<PaneEntry>> {
    let read_dir = fs::read_dir(path)
        .map_err(|error| format!("读取本地目录 {} 失败：{error}", path.display()))?;
    let mut entries = Vec::new();
    for entry in read_dir {
        let entry =
            entry.map_err(|error| format!("读取本地目录 {} 失败：{error}", path.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("读取本地条目 {} 失败：{error}", path.display()))?;
        let kind = if file_type.is_dir() {
            RemoteKind::Directory
        } else if file_type.is_symlink() {
            RemoteKind::Symlink
        } else if file_type.is_file() {
            RemoteKind::File
        } else {
            RemoteKind::Other
        };
        let size = if kind == RemoteKind::File {
            entry.metadata().map(|meta| meta.len()).unwrap_or(0)
        } else {
            0
        };
        entries.push(RemoteEntry::new(name, kind, size));
    }
    sort_entries(&mut entries);
    Ok(entries)
}

/// Hidden entries are dotfiles on both local Unix-like listings and POSIX
/// SFTP/FTP listings.
fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

fn filter_hidden_entries(entries: &mut Vec<PaneEntry>, show_hidden: bool) {
    if !show_hidden {
        entries.retain(|entry| !is_hidden_name(&entry.name));
    }
}

fn read_local_entries_filtered(path: &Path, show_hidden: bool) -> UiResult<Vec<PaneEntry>> {
    let mut entries = read_local_entries(path)?;
    filter_hidden_entries(&mut entries, show_hidden);
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConnType;
    use std::fs::File;
    use std::io::Write;

    fn entry(name: &str, kind: RemoteKind, size: u64) -> PaneEntry {
        PaneEntry::new(name, kind, size)
    }

    fn test_entries() -> Vec<PaneEntry> {
        vec![
            entry("dir", RemoteKind::Directory, 0),
            entry("a.txt", RemoteKind::File, 1),
            entry("b.txt", RemoteKind::File, 2),
        ]
    }

    fn test_browser(
        local_cwd: PathBuf,
        local_entries: Vec<PaneEntry>,
        remote_path: &str,
        remote_entries: Vec<PaneEntry>,
    ) -> (BrowserState, mpsc::Receiver<SessionCommand>) {
        let (commands, command_rx) = mpsc::channel();
        let (_event_tx, event_rx) = mpsc::channel();
        let session = BrowserSession {
            commands,
            events: event_rx,
        };
        let connection = Connection::new(ConnType::Sftp, "test", "localhost", 22, "user", "");
        let mut browser = BrowserState::new(connection, local_cwd, local_entries, session);
        browser.apply_ready(RemoteListing::new(remote_path, remote_entries));
        (browser, command_rx)
    }

    #[test]
    fn selection_clamps_and_moves() {
        let mut pane = Pane::new(String::from("/"), test_entries());
        assert_eq!(pane.selected, Some(0));
        pane.move_by(-1);
        assert_eq!(pane.selected, Some(0));
        pane.move_by(10);
        assert_eq!(pane.selected, Some(2));
        pane.select_last();
        assert_eq!(pane.selected_name(), Some("b.txt"));
        pane.select_first();
        assert_eq!(pane.selected_name(), Some("dir"));
        pane.select_index(99);
        assert_eq!(pane.selected, Some(2));

        let mut empty: Pane<String> = Pane::new(String::from("/"), Vec::new());
        assert_eq!(empty.selected, None);
        empty.move_by(1);
        assert_eq!(empty.selected, None);
        assert_eq!(empty.transfer_entries(), Vec::new());
        assert!(!empty.toggle_mark_selected());
    }

    #[test]
    fn move_wrap_cycles_at_both_ends() {
        let mut pane = Pane::new(String::from("/"), test_entries());
        assert_eq!(pane.selected, Some(0));
        pane.move_wrap(-1);
        assert_eq!(pane.selected, Some(2));
        pane.move_wrap(1);
        assert_eq!(pane.selected, Some(0));
        pane.move_wrap(1);
        assert_eq!(pane.selected, Some(1));
        pane.move_wrap(-1);
        assert_eq!(pane.selected, Some(0));

        let mut empty: Pane<String> = Pane::new(String::from("/"), Vec::new());
        empty.move_wrap(-1);
        assert_eq!(empty.selected, None);
    }

    #[test]
    fn restore_selection_prefers_name_then_index() {
        let mut pane = Pane::new(String::from("/"), test_entries());
        pane.restore_selection(Some("b.txt"), Some(0));
        assert_eq!(pane.selected_name(), Some("b.txt"));
        pane.restore_selection(Some("missing"), Some(1));
        assert_eq!(pane.selected_name(), Some("a.txt"));
        pane.restore_selection(None, Some(99));
        assert_eq!(pane.selected_name(), Some("b.txt"));
        pane.restore_selection(None, None);
        assert_eq!(pane.selected_name(), Some("dir"));
    }

    #[test]
    fn remote_operations_are_queued_and_tracked() {
        let dir = tempfile::tempdir().unwrap();
        let (mut browser, commands) = test_browser(
            dir.path().to_path_buf(),
            Vec::new(),
            "/srv",
            vec![entry("a.txt", RemoteKind::File, 1)],
        );
        let op = RemoteOperation::Mkdir {
            path: "/srv/new".to_owned(),
        };
        assert!(browser.request_operation(op).unwrap());
        assert!(browser.operation.is_some());
        match commands.recv().unwrap() {
            SessionCommand::Op { request, op } => {
                assert_eq!(Some(request), browser.operation);
                assert!(matches!(op, RemoteOperation::Mkdir { .. }));
            }
            other => panic!("expected Op command, got {other:?}"),
        }
        // A second operation cannot be started until the first completes.
        assert!(
            browser
                .request_operation(RemoteOperation::Delete { paths: vec![] })
                .is_err()
        );
    }

    #[test]
    fn hidden_entries_are_filtered_by_default_and_toggle() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".hidden"), b"x").unwrap();
        fs::write(dir.path().join("visible.txt"), b"y").unwrap();
        let local_entries = read_local_entries(dir.path()).unwrap();
        let remote_entries = vec![
            entry(".hidden-dir", RemoteKind::Directory, 0),
            entry("visible-dir", RemoteKind::Directory, 0),
            entry(".hidden.txt", RemoteKind::File, 2),
            entry("visible.txt", RemoteKind::File, 3),
        ];
        let (mut browser, _commands) = test_browser(
            dir.path().to_path_buf(),
            local_entries,
            "/",
            remote_entries.clone(),
        );
        assert!(!browser.show_hidden);
        assert!(!browser.local.entries.iter().any(|e| e.name == ".hidden"));
        assert!(
            !browser
                .remote
                .entries
                .iter()
                .any(|e| e.name.starts_with('.'))
        );

        browser.toggle_show_hidden().unwrap();
        assert!(browser.show_hidden);
        assert!(browser.local.entries.iter().any(|e| e.name == ".hidden"));
        browser.apply_listed(
            RemoteListing::new("/", remote_entries.clone()),
            RemoteRequestKind::Refresh,
        );
        assert!(
            browser
                .remote
                .entries
                .iter()
                .any(|e| e.name == ".hidden-dir")
        );

        browser.toggle_show_hidden().unwrap();
        assert!(!browser.show_hidden);
        assert!(!browser.local.entries.iter().any(|e| e.name == ".hidden"));
        assert!(
            !browser
                .remote
                .entries
                .iter()
                .any(|e| e.name.starts_with('.'))
        );
        browser.apply_listed(
            RemoteListing::new("/", remote_entries),
            RemoteRequestKind::Refresh,
        );
        assert!(
            !browser
                .remote
                .entries
                .iter()
                .any(|e| e.name.starts_with('.'))
        );
    }

    #[test]
    fn local_navigation_stack_restores_parent_selection() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::create_dir(dir.path().join("z")).unwrap();
        let entries = read_local_entries(dir.path()).unwrap();
        let (mut browser, _commands) =
            test_browser(dir.path().to_path_buf(), entries, "/", Vec::new());
        browser.local.select_index(1);
        assert_eq!(browser.local.selected_name(), Some("z"));

        browser.local_enter(dir.path().join("z")).unwrap();
        assert!(browser.local.entries.is_empty());
        assert_eq!(browser.local_history.len(), 1);
        browser.local_parent().unwrap();
        assert_eq!(browser.local.cwd, dir.path());
        assert_eq!(browser.local.selected_name(), Some("z"));
        assert!(browser.local_history.is_empty());
    }

    #[test]
    fn remote_navigation_stack_restores_parent_selection() {
        let dir = tempfile::tempdir().unwrap();
        let root_entries = vec![
            entry("a", RemoteKind::Directory, 0),
            entry("b", RemoteKind::Directory, 0),
            entry("file.txt", RemoteKind::File, 1),
        ];
        let (mut browser, _commands) = test_browser(
            dir.path().to_path_buf(),
            Vec::new(),
            "/",
            root_entries.clone(),
        );
        browser.remote.select_index(1);
        assert_eq!(browser.remote.selected_name(), Some("b"));

        browser.request_remote_enter("/b".to_owned()).unwrap();
        assert!(browser.remote_loading);
        browser.apply_listed(
            RemoteListing::new("/b", vec![entry("child", RemoteKind::File, 1)]),
            RemoteRequestKind::Navigate,
        );
        assert_eq!(browser.remote.cwd, "/b");
        assert_eq!(browser.remote_history.len(), 1);
        assert_eq!(browser.remote_history[0].cwd, "/");

        assert!(browser.request_remote_parent().unwrap());
        assert!(browser.remote_loading);
        browser.apply_listed(
            RemoteListing::new("/", root_entries),
            RemoteRequestKind::Navigate,
        );
        assert_eq!(browser.remote.cwd, "/");
        assert_eq!(browser.remote.selected_name(), Some("b"));
        assert!(browser.remote_history.is_empty());
    }

    #[test]
    fn marks_drive_transfer_selection_in_entry_order() {
        let mut pane = Pane::new(String::from("/"), test_entries());
        assert_eq!(
            pane.transfer_entries()
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["dir"]
        );

        // Mark b.txt then a.txt; the result follows pane order, not mark order.
        pane.select_index(2);
        assert!(pane.toggle_mark_selected());
        pane.select_index(1);
        assert!(pane.toggle_mark_selected());
        assert_eq!(
            pane.transfer_entries()
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a.txt", "b.txt"]
        );
        // Toggling a marked entry again removes it.
        assert!(!pane.toggle_mark_selected());
        assert_eq!(
            pane.transfer_entries()
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["b.txt"]
        );
    }

    #[test]
    fn navigate_resets_while_refresh_preserves() {
        let mut pane = Pane::new(String::from("/"), test_entries());
        pane.select_index(2);
        assert!(pane.toggle_mark_selected());

        pane.replace_entries(
            vec![
                entry("dir", RemoteKind::Directory, 0),
                entry("new.txt", RemoteKind::File, 9),
                entry("b.txt", RemoteKind::File, 20),
            ],
            PaneUpdate::Refresh,
        );
        assert_eq!(pane.selected_name(), Some("b.txt"));
        assert!(pane.is_marked("b.txt"));
        assert_eq!(pane.transfer_entries()[0].size, 20);

        pane.replace_entries(test_entries(), PaneUpdate::Navigate);
        assert_eq!(pane.selected_name(), Some("dir"));
        assert!(pane.marks.is_empty());
        assert_eq!(pane.selected, Some(0));
    }

    #[test]
    fn refresh_drops_vanished_marks_and_selection_falls_back_to_first() {
        let mut pane = Pane::new(String::from("/"), test_entries());
        pane.select_index(2);
        assert!(pane.toggle_mark_selected());
        pane.replace_entries(
            vec![entry("dir", RemoteKind::Directory, 0)],
            PaneUpdate::Refresh,
        );
        assert_eq!(pane.selected_name(), Some("dir"));
        assert!(pane.marks.is_empty());
    }

    #[test]
    fn reads_local_entries_with_directory_first_and_hidden_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        File::create(dir.path().join("z.txt")).unwrap();
        let mut hidden = File::create(dir.path().join(".hidden")).unwrap();
        hidden.write_all(b"hello").unwrap();
        let mut plain = File::create(dir.path().join("a.txt")).unwrap();
        plain.write_all(b"1234567").unwrap();

        let entries = read_local_entries(dir.path()).unwrap();
        let summary: Vec<_> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.kind, entry.size))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("sub", RemoteKind::Directory, 0),
                (".hidden", RemoteKind::File, 5),
                ("a.txt", RemoteKind::File, 7),
                ("z.txt", RemoteKind::File, 0),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_symlinks_are_reported_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("real")).unwrap();
        fs::write(dir.path().join("file.txt"), b"data").unwrap();
        std::os::unix::fs::symlink("real", dir.path().join("link")).unwrap();

        let entries = read_local_entries(dir.path()).unwrap();
        let link = entries
            .iter()
            .find(|entry| entry.name == "link")
            .expect("link entry should exist");
        assert_eq!(link.kind, RemoteKind::Symlink);
        assert_eq!(link.size, 0);
        // The target directory still appears once, as a real directory.
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.name == "real" && entry.kind == RemoteKind::Directory)
                .count(),
            1
        );
    }

    #[test]
    fn local_listing_errors_are_readable_and_keep_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let error = read_local_entries(&missing).unwrap_err();
        assert!(error.contains("nope"));
        assert!(error.contains("读取本地目录"));
    }
}
