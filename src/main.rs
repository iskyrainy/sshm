use std::{env, fs, os::unix::process::CommandExt, path::PathBuf, process::Command};

use color_eyre::eyre::Result;
use sshm::{
    app::{App, AppConnection, Config, Connection},
    event::{Event, EventHandler},
    tui::Tui,
    update::update,
};
use toml_edit::DocumentMut;

fn main() -> Result<()> {
    color_eyre::install()?;

    let mut app = load_config()?;

    ratatui::run(|t| -> Result<()> {
        let events = EventHandler::new(250);
        let mut tui = Tui::new(t, events);
        while !app.should_quit {
            // Render the user interface.
            tui.draw(&mut app)?;
            // Handle events.
            match tui.events.next()? {
                Event::Tick => {}
                Event::Key(key_event) => update(&mut app, key_event),
                Event::Mouse(_) => {}
                Event::Resize(_, _) => {}
            };
        }
        Ok(())
    })?;

    if let Some(conn) = app.selected_conn {
        establish_ssh_connection(&conn)?;
    }

    Ok(())
}

fn establish_ssh_connection(conn: &Connection) -> Result<()> {
    let mut cmd;
    if cfg!(windows) {
        cmd = Command::new("win-sshpass");
    } else {
        cmd = Command::new("sshpass");
    }

    cmd.arg("-p")
        .arg(&conn.pwd)
        .arg("ssh")
        .arg(format!("{}@{}", conn.user, conn.host))
        .arg("-p")
        .arg(conn.port.to_string())
        .arg("-o")
        .arg("StrictHostKeyChecking=no");
    let _ = cmd.exec();
    Ok(())
}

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

fn load_config() -> Result<App> {
    let file_path = get_or_create_config();
    let file = fs::read_to_string(file_path)?;
    Ok(App::new().set_conns(AppConnection::new(
        toml::from_str::<Config>(&file)?,
        file.parse::<DocumentMut>()?,
    )))
}
