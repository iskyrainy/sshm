use crossterm::event::{self, KeyCode};
use ratatui::widgets::{Block, Paragraph};

fn main() {
    ratatui::run(|terminal| {
        loop {
            let _ = terminal.draw(|frame| {
                frame.render_widget(
                    Paragraph::new("keep learning").block(Block::default()),
                    frame.area(),
                );
            });
            if let Some(key) = event::read().unwrap().as_key_press_event() {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    _ => {}
                }
            }
        }
    });
}
