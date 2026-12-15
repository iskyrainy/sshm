//! Terminal event polling with a tick for draining background events.
//!
//! There is deliberately no background terminal-reader thread: before the SSH
//! hand-off starts a child process that inherits stdin, no other thread may be
//! polling or consuming terminal input. `next()` blocks up to the tick interval
//! and returns [`Event::Tick`] when no input arrived, which lets the main loop
//! drain browser and transfer channels every 100 ms.

use std::time::{Duration, Instant};

use color_eyre::eyre::Result;
use crossterm::event::{self, Event as CrosstermEvent, KeyEvent, KeyEventKind};

/// Terminal-level event delivered to the application loop.
#[derive(Debug, Clone)]
pub enum Event {
    /// Periodic tick; background channels are drained on this event.
    Tick,
    /// Key press or key repeat (release events are ignored).
    Key(KeyEvent),
    /// Bracketed paste contents.
    Paste(String),
    /// Terminal resized; rendering adapts on the next frame.
    Resize(u16, u16),
}

/// Polls crossterm events and synthesises ticks.
#[derive(Debug)]
pub struct EventHandler {
    tick_rate: Duration,
    last_tick: Instant,
}

impl EventHandler {
    /// Create a polling event handler with a tick interval in milliseconds.
    pub fn new(tick_rate_ms: u64) -> Self {
        Self {
            tick_rate: Duration::from_millis(tick_rate_ms.max(1)),
            last_tick: Instant::now(),
        }
    }

    /// Wait for the next terminal event or tick.
    ///
    /// Ignored crossterm events (focus changes, mouse, key releases) do not
    /// produce an [`Event`]; polling continues until a useful event or tick.
    pub fn next_event(&mut self) -> Result<Event> {
        loop {
            let timeout = self.tick_rate.saturating_sub(self.last_tick.elapsed());
            if event::poll(timeout)? {
                match event::read()? {
                    CrosstermEvent::Key(key) => {
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                            return Ok(Event::Key(key));
                        }
                    }
                    CrosstermEvent::Paste(text) => return Ok(Event::Paste(text)),
                    CrosstermEvent::Resize(width, height) => {
                        return Ok(Event::Resize(width, height));
                    }
                    _ => {}
                }
            }

            if self.last_tick.elapsed() >= self.tick_rate {
                self.last_tick = Instant::now();
                return Ok(Event::Tick);
            }
        }
    }
}
