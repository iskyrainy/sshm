//! sshm entry point: CLI, TUI lifecycle and SSH hand-off.

use std::{
    env,
    io::{self, Write},
    path::PathBuf,
    process::{Command, ExitCode},
};

use color_eyre::eyre::{Result, WrapErr};
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::execute;

use sshm::{
    app::App,
    cli::{CliAction, help_text, parse_args, version_text},
    config::{ConfigStore, Connection, resolve_config_path},
    event::Event,
    tui::Tui,
};

/// Tick interval: background events become visible within at most 100 ms.
const TICK_RATE_MS: u64 = 100;

fn main() -> Result<ExitCode> {
    color_eyre::install()?;

    let action = match parse_args(env::args_os().skip(1)) {
        Ok(action) => action,
        Err(message) => {
            eprintln!("错误：{message}");
            eprintln!();
            eprintln!("{}", help_text());
            return Ok(ExitCode::from(2));
        }
    };

    match action {
        CliAction::Help => {
            print!("{}", help_text());
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Version => {
            println!("{}", version_text());
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Run { config } => run(config),
    }
}

fn run(explicit_config: Option<PathBuf>) -> Result<ExitCode> {
    let config_path = resolve_config_path(explicit_config)?;
    let store = ConfigStore::load(&config_path)?;
    let app = App::new(store);

    match run_tui(app)? {
        Some(connection) => Ok(ExitCode::from(launch_ssh(&connection)?)),
        None => Ok(ExitCode::SUCCESS),
    }
}

/// Run the TUI until the user quits or confirms an SSH hand-off.
///
/// Returns the SSH profile to launch (if any). The terminal is restored before
/// this function returns; bracketed paste is disabled on both normal returns
/// and panics via the panic hook installed below.
fn run_tui(mut app: App) -> Result<Option<Connection>> {
    install_bracketed_paste_panic_hook();
    let _ = execute!(io::stdout(), EnableBracketedPaste);

    let result = ratatui::run(|terminal| -> Result<()> {
        let mut tui = Tui::new(terminal, TICK_RATE_MS);
        while !app.should_quit {
            tui.draw(&mut app)?;
            match tui.events.next_event()? {
                Event::Tick => app.tick(),
                Event::Key(key) => app.handle_key(key),
                Event::Paste(text) => app.handle_paste(text),
                Event::Resize(_, _) => {}
            }
        }
        Ok(())
    });

    let _ = execute!(io::stdout(), DisableBracketedPaste);
    result?;
    Ok(app.ssh_to_launch.take())
}

/// Ensure bracketed paste mode is turned off even if the TUI panics.
///
/// This hook is installed before `ratatui::run`, whose init routine wraps the
/// current hook with a terminal-restore hook. On panic the order is therefore:
/// ratatui restores raw mode/alternate screen, this hook disables bracketed
/// paste, then the previous (e.g. color-eyre) hook runs.
fn install_bracketed_paste_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = io::stdout().write_all(b"\x1b[?2004l");
        let _ = io::stdout().flush();
        previous(info);
    }));
}

/// Build the OpenSSH command for a profile.
///
/// Arguments are passed directly (never through a shell). The destination is
/// preceded by `--`; host/user validation rejects leading `-` and whitespace.
/// A non-empty password is passed through `SSHPASS` to `sshpass -e` on Unix,
/// keeping it out of the process argument list.
fn build_ssh_command(connection: &Connection) -> Command {
    let destination = connection.target();
    let ssh_args = [
        "-p".to_owned(),
        connection.port.to_string(),
        "-o".to_owned(),
        "StrictHostKeyChecking=accept-new".to_owned(),
        "--".to_owned(),
        destination,
    ];

    if connection.pwd.is_empty() {
        let mut command = Command::new("ssh");
        command.args(&ssh_args);
        command
    } else if cfg!(windows) {
        let mut command = Command::new("win-sshpass");
        command
            .arg("-p")
            .arg(&connection.pwd)
            .arg("ssh")
            .args(&ssh_args);
        command
    } else {
        let mut command = Command::new("sshpass");
        command
            .arg("-e")
            .arg("ssh")
            .args(&ssh_args)
            .env("SSHPASS", &connection.pwd);
        command
    }
}

fn launch_ssh(connection: &Connection) -> Result<u8> {
    let mut command = build_ssh_command(connection);
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command.status().wrap_err_with(|| {
        if connection.pwd.is_empty() {
            format!("启动 {program} 失败，请确认系统已安装 OpenSSH 客户端（ssh）")
        } else {
            format!("启动 {program} 失败，请确认已安装 sshpass/win-sshpass 以及 OpenSSH 客户端")
        }
    })?;
    Ok(exit_code(status.code()))
}

fn exit_code(code: Option<i32>) -> u8 {
    match code {
        Some(code) if (0..=255).contains(&code) => code as u8,
        Some(_) | None => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sshm::config::ConnType;
    use std::ffi::OsStr;

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn ssh_without_password_uses_openssh_with_accept_new() {
        let connection = Connection::new(ConnType::Ssh, "prod", "example.com", 2222, "deploy", "");
        let command = build_ssh_command(&connection);
        assert_eq!(command.get_program(), OsStr::new("ssh"));
        assert_eq!(
            args(&command),
            vec![
                "-p",
                "2222",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "--",
                "deploy@example.com"
            ]
        );
        assert_eq!(command.get_envs().count(), 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn ssh_with_password_uses_sshpass_env_not_argv() {
        let connection = Connection::new(
            ConnType::Ssh,
            "prod",
            "example.com",
            22,
            "deploy",
            "top-secret",
        );
        let command = build_ssh_command(&connection);
        assert_eq!(command.get_program(), OsStr::new("sshpass"));
        let args = args(&command);
        assert_eq!(args[0], "-e");
        assert_eq!(args[1], "ssh");
        assert_eq!(
            &args[2..],
            &[
                "-p",
                "22",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "--",
                "deploy@example.com"
            ]
        );
        assert!(
            args.iter().all(|arg| !arg.contains("top-secret")),
            "password must not appear in process arguments"
        );
        let envs: Vec<_> = command.get_envs().collect();
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].0, OsStr::new("SSHPASS"));
        assert_eq!(envs[0].1, Some(OsStr::new("top-secret")));
    }

    #[test]
    fn exit_codes_are_truncated_safely() {
        assert_eq!(exit_code(Some(0)), 0);
        assert_eq!(exit_code(Some(255)), 255);
        assert_eq!(exit_code(Some(256)), 1);
        assert_eq!(exit_code(Some(-1)), 1);
        assert_eq!(exit_code(None), 1);
    }
}
