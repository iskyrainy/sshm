#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::indexing_slicing)]
#![deny(clippy::panic)]

use std::{
    collections::HashMap,
    env::{self, current_dir},
    fs,
    sync::LazyLock,
};

use color_eyre::eyre::Result;
use crossterm::event::{self, KeyCode};
use ratatui::widgets::{Block, Paragraph};
use toml_edit::DocumentMut;

fn main() -> Result<()> {
    color_eyre::install()?;

    ratatui::run(|terminal| -> Result<()> {
        loop {
            let _ = terminal.draw(|frame| {
                frame.render_widget(
                    Paragraph::new("keep learning").block(Block::default()),
                    frame.area(),
                );
            });
            if let Some(key) = event::read()?.as_key_press_event() {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    _ => {}
                }
            }
        }
    })
}

#[derive(PartialEq, Eq, Hash)]
enum ConnType {
    Ssh,
    Ftp,
    Sftp,
}

struct Connection {
    name: String,
    host: String,
    user: String,
    pwd: String,
}

static DATA: LazyLock<HashMap<ConnType, Vec<Connection>>> = LazyLock::new(|| {
    let mut map = HashMap::with_capacity(3);
    map.insert(ConnType::Ssh, vec![]);
    map.insert(ConnType::Ftp, vec![]);
    map.insert(ConnType::Sftp, vec![]);
    map
});

fn load_config() -> Result<DocumentMut> {
    let mut file_path = env::home_dir().unwrap_or(current_dir()?);
    file_path.push(".ssh");
    file_path.push("config.toml");
    let file = fs::read_to_string(file_path)?;
    Ok(file.parse::<DocumentMut>()?)
}
