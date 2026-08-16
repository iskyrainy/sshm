use crossterm::event::{KeyCode, KeyEvent};

use crate::app::App;

pub fn update(app: &mut App, key_event: KeyEvent) {
    match key_event.code {
        KeyCode::Char('j') | KeyCode::Down => app.list_state.select_next(),
        KeyCode::Char('k') | KeyCode::Up => app.list_state.select_previous(),
        KeyCode::Right | KeyCode::Tab => app.tab_idx = (app.tab_idx + 1) % 3,
        KeyCode::Left => app.tab_idx = (app.tab_idx + 2) % 3,
        KeyCode::Enter => match app.tab_idx {
            // ssh
            0 => {
                if let Some(selected_idx) = app.list_state.selected()
                    && let Some(conn) = app.conns.config.ssh.get(selected_idx)
                {
                    app.selected_conn = Some(conn.clone());
                    app.should_quit = true;
                }
            }
            // ftp
            1 => {}
            // sftp
            2 => {}
            _ => {}
        },
        KeyCode::Char('a') => app.show_panel = !app.show_panel,
        KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
        _ => {}
    };
}
