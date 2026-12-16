//! Thin wrapper around the ratatui terminal used by the render loop.

use std::io;

use color_eyre::eyre::Result;
use ratatui::{Terminal, prelude::CrosstermBackend};

use crate::{app::App, event::EventHandler, ui};

/// Concrete terminal type used by `ratatui::run`.
pub type TuiTerminal = Terminal<CrosstermBackend<io::Stdout>>;

/// Terminal handle plus its event poller.
pub struct Tui<'a> {
    terminal: &'a mut TuiTerminal,
    pub events: EventHandler,
}

impl<'a> Tui<'a> {
    /// Pair a terminal with a fresh event handler.
    pub fn new(terminal: &'a mut TuiTerminal, tick_rate_ms: u64) -> Self {
        Self {
            terminal,
            events: EventHandler::new(tick_rate_ms),
        }
    }

    /// Draw the current application state.
    pub fn draw(&mut self, app: &mut App) -> Result<()> {
        self.terminal.draw(|frame| ui::render(app, frame))?;
        Ok(())
    }
}
