use std::fmt::Display;

use ratatui::{style::Style, text::Text, widgets::ListState};
use serde::{Deserialize, Serialize};
use toml_edit::DocumentMut;

pub struct App {
    pub conns: AppConnection,
    pub selected_conn: Option<Connection>,
    pub list_state: ListState,
    pub tab_idx: usize,
    pub show_panel: bool,
    pub should_quit: bool,
}

impl App {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_conns(self, conns: AppConnection) -> Self {
        Self { conns, ..self }
    }
}

impl Default for App {
    fn default() -> Self {
        Self {
            conns: AppConnection::default(),
            selected_conn: None,
            list_state: ListState::default().with_selected(Some(0)),
            tab_idx: 0,
            show_panel: false,
            should_quit: false,
        }
    }
}

#[derive(Default)]
pub struct AppConnection {
    pub config: Config,
    pub doc: DocumentMut,
}

impl AppConnection {
    pub fn new(config: Config, doc: DocumentMut) -> Self {
        Self { config, doc }
    }
}

#[derive(Default, Deserialize, Serialize)]
pub struct Config {
    pub ssh: Vec<Connection>,
    pub ftp: Vec<Connection>,
    pub sftp: Vec<Connection>,
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct Connection {
    pub conn_type: ConnType,
    pub name: String,
    pub host: String,
    pub port: u32,
    pub user: String,
    pub pwd: String,
}

impl Display for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            format!(
                "name: {:<20} | host: {:<20} | port: {:<10} | user: {:<10}",
                self.name, self.host, self.port, self.user
            )
            .as_str(),
        )?;
        Ok(())
    }
}

impl<'a> From<&Connection> for Text<'a> {
    fn from(value: &Connection) -> Self {
        let style = Style::new().bold().on_blue().slow_blink();
        let content = format!("{}", value);
        Self::styled(content, style)
    }
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub enum ConnType {
    #[default]
    Ssh,
    Ftp,
    Sftp,
}
