use std::io;

use color_eyre::eyre::Result;
use ratatui::{Terminal, prelude::CrosstermBackend};

use crate::{app::App, event::EventHandler, ui};

pub type TuiTerminal = Terminal<CrosstermBackend<io::Stdout>>;

pub struct Tui<'a> {
    terminal: &'a mut TuiTerminal,
    pub events: EventHandler,
}

impl<'a> Tui<'a> {
    pub fn new(terminal: &'a mut TuiTerminal, events: EventHandler) -> Self {
        Self { terminal, events }
    }

    pub fn draw(&mut self, app: &mut App) -> Result<()> {
        self.terminal.draw(|frame| ui::render(app, frame))?;
        Ok(())
    }
}
