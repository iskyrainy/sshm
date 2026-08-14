use std::{
    env,
    fmt::Display,
    fs,
    path::PathBuf,
    sync::{LazyLock, Mutex},
};

use color_eyre::eyre::Result;
use crossterm::event::{self, KeyCode};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span, Text},
    widgets::{List, ListState},
};
use serde::{Deserialize, Serialize};
use toml_edit::DocumentMut;

fn main() -> Result<()> {
    color_eyre::install()?;

    load_config()?;

    let mut list_state = ListState::default().with_selected(Some(0));
    ratatui::run(|terminal| -> Result<()> {
        loop {
            let _ = terminal.draw(|frame| {
                render(frame, &mut list_state);
            });
            if let Some(key) = event::read()?.as_key_press_event() {
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down => list_state.select_next(),
                    KeyCode::Char('k') | KeyCode::Up => list_state.select_previous(),
                    KeyCode::Char('q') | KeyCode::Esc => break Ok(()),
                    _ => {}
                }
            }
        }
    })
}

/// Render the UI with various lists.
fn render(frame: &mut Frame, list_state: &mut ListState) {
    let constraints = [
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Fill(1),
    ];
    let layout = Layout::vertical(constraints).spacing(1);
    let [top, first, _] = frame.area().layout(&layout);

    let title = Line::from_iter([
        Span::from("List Widget").bold(),
        Span::from(" (Press 'q' to quit and arrow keys to navigate)"),
    ]);
    frame.render_widget(title.centered(), top);

    render_list(frame, first, list_state);
}

/// Render a list.
pub fn render_list(frame: &mut Frame, area: Rect, list_state: &mut ListState) {
    let items = {
        if let Ok(d) = DATA.lock() {
            d.ssh.clone()
        } else {
            vec![]
        }
    };
    let list = List::new(items)
        .style(Color::White)
        .highlight_style(Modifier::REVERSED)
        .highlight_symbol("> ");

    frame.render_stateful_widget(list, area, list_state);
}

#[derive(Default, Deserialize, Serialize)]
struct Config {
    ssh: Vec<Connection>,
    ftp: Vec<Connection>,
    sftp: Vec<Connection>,
}

impl Config {
    fn new(ssh: Vec<Connection>, ftp: Vec<Connection>, sftp: Vec<Connection>) -> Self {
        Self { ssh, ftp, sftp }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Connection {
    conn_type: ConnType,
    name: String,
    host: String,
    user: String,
    pwd: String,
}

impl Display for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(format!("{} | {} | {}", self.name, self.host, self.user).as_str())?;
        Ok(())
    }
}

impl<'a> From<Connection> for Text<'a> {
    fn from(value: Connection) -> Self {
        let style = Style::new().bold().on_blue().slow_blink();
        let content = format!("{}", value);
        Self::styled(content, style)
    }
}

#[derive(Clone, Deserialize, Serialize)]
enum ConnType {
    Ssh,
    Ftp,
    Sftp,
}

static DATA: LazyLock<Mutex<Config>> = LazyLock::new(|| Mutex::new(Config::default()));

fn get_or_create_config() -> PathBuf {
    let env_path = {
        let mut p = env::home_dir().unwrap();
        p.push(".ssh");
        p.push("config.toml");
        p
    };
    if env_path.exists() {
        return env_path;
    }

    let mut cur_path = env::current_dir().unwrap();
    cur_path.push("config.toml");
    if cur_path.exists() {
        return cur_path;
    }

    fs::File::create_new(&env_path).unwrap();
    env_path
}

fn load_config() -> Result<DocumentMut> {
    let file_path = get_or_create_config();
    let file = fs::read_to_string(file_path)?;
    let config = toml::from_str::<Config>(&file)?;
    if let Ok(mut data) = DATA.lock() {
        data.ssh = config.ssh;
        data.ftp = config.ftp;
        data.sftp = config.sftp;
    }
    Ok(file.parse::<DocumentMut>()?)
}
