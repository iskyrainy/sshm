use std::io;

use color_eyre::eyre::Result;
use ratatui::{Terminal, prelude::CrosstermBackend};

use crate::event::EventHandler;

pub type TuiTerminal = Terminal<CrosstermBackend<io::Stderr>>;

pub struct Tui {
    terminal: TuiTerminal,
    pub events: EventHandler,
}

impl Tui {
    pub fn new() -> Self {
        todo!();
    }

    pub fn enter(&mut self) -> Result<()> {
        todo!()
    }

    pub fn draw(&mut self) -> Result<()> {
        todo!()
    }

    pub fn reset() -> Result<()> {
        todo!()
    }

    pub fn quit(&mut self) -> Result<()> {
        todo!()
    }
}

impl Default for Tui {
    fn default() -> Self {
        todo!()
    }
}
