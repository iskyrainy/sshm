//! Command-line parsing.
//!
//! Kept free of process-global state so the precedence rules can be tested
//! without touching the environment.

use std::{ffi::OsString, path::PathBuf};

/// What `main` should do after parsing arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    /// Start the TUI with an optional explicit configuration file.
    Run { config: Option<PathBuf> },
    /// Print usage and exit successfully.
    Help,
    /// Print the package version and exit successfully.
    Version,
}

/// Parse arguments without the program name.
pub fn parse_args<I>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut iter = args.into_iter();
    let mut config: Option<PathBuf> = None;

    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            return Err(format!(
                "无法识别的非 UTF-8 参数：{}",
                arg.to_string_lossy()
            ));
        };
        match text {
            "-h" | "--help" => return Ok(CliAction::Help),
            "-V" | "--version" => return Ok(CliAction::Version),
            "-c" | "--config" => {
                let value = iter
                    .next()
                    .ok_or_else(|| format!("参数 {text} 需要一个配置文件路径"))?;
                if value.is_empty() {
                    return Err("配置文件路径不能为空".to_owned());
                }
                if config.replace(PathBuf::from(value)).is_some() {
                    return Err("只能指定一次 --config".to_owned());
                }
            }
            _ => {
                if let Some(value) = text.strip_prefix("--config=") {
                    if value.is_empty() {
                        return Err("配置文件路径不能为空".to_owned());
                    }
                    if config.replace(PathBuf::from(value)).is_some() {
                        return Err("只能指定一次 --config".to_owned());
                    }
                } else if let Some(value) = text.strip_prefix("-c")
                    && !value.is_empty()
                {
                    if config.replace(PathBuf::from(value)).is_some() {
                        return Err("只能指定一次 --config".to_owned());
                    }
                } else if text.starts_with('-') {
                    return Err(format!("未知参数：{text}（使用 --help 查看用法）"));
                } else {
                    return Err(format!("意外的位置参数：{text}（使用 --help 查看用法）"));
                }
            }
        }
    }

    Ok(CliAction::Run { config })
}

/// Usage text printed by `--help` and CLI errors.
pub fn help_text() -> String {
    format!(
        "sshm {} — SSH/SFTP/FTP 终端连接与传输管理器\n\n\
         用法:\n  \
           sshm [--config <PATH>]\n  \
           sshm --help\n  \
           sshm --version\n\n\
         选项:\n  \
           -c, --config <PATH>   指定配置文件（等价于环境变量 SSHM_CONFIG）\n  \
           -h, --help            显示本帮助\n  \
           -V, --version         显示版本\n\n\
         配置发现顺序:\n  \
           --config > SSHM_CONFIG > ~/.ssh/config.toml（存在时）\n  \
           > ./config.toml（存在时） > ~/.ssh/config.toml（首次保存时创建）\n\n\
         提示:\n  \
           SSH 连接会先确认，再退出 TUI 并启动系统 ssh；\n  \
           SFTP/FTP 在 TUI 内提供双栏浏览与文件/目录传输。\n",
        env!("CARGO_PKG_VERSION")
    )
}

/// Version line printed by `--version`.
pub fn version_text() -> String {
    format!("sshm {}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliAction, String> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn no_arguments_runs_with_discovered_config() {
        assert_eq!(parse(&[]), Ok(CliAction::Run { config: None }));
    }

    #[test]
    fn accepts_all_config_forms() {
        let expected = Ok(CliAction::Run {
            config: Some(PathBuf::from("/tmp/sshm.toml")),
        });
        assert_eq!(parse(&["--config", "/tmp/sshm.toml"]), expected);
        assert_eq!(parse(&["--config=/tmp/sshm.toml"]), expected);
        assert_eq!(parse(&["-c", "/tmp/sshm.toml"]), expected);
        assert_eq!(parse(&["-c/tmp/sshm.toml"]), expected);
    }

    #[test]
    fn help_and_version_do_not_require_a_config() {
        assert_eq!(parse(&["--help"]), Ok(CliAction::Help));
        assert_eq!(parse(&["-h"]), Ok(CliAction::Help));
        assert_eq!(parse(&["--version"]), Ok(CliAction::Version));
        assert_eq!(parse(&["-V"]), Ok(CliAction::Version));
    }

    #[test]
    fn rejects_bad_arguments() {
        assert!(parse(&["--config"]).is_err());
        assert!(parse(&["--config="]).is_err());
        assert!(parse(&["--config", ""]).is_err());
        assert!(parse(&["--config", "a", "--config", "b"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["positional"]).is_err());
    }

    #[test]
    fn help_mentions_the_supported_forms() {
        let text = help_text();
        assert!(text.contains("--config"));
        assert!(text.contains("SSHM_CONFIG"));
        assert!(version_text().starts_with("sshm "));
    }
}
