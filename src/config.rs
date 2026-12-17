//! Persistent connection configuration.
//!
//! The TOML schema is intentionally compatible with the original `sshm` layout:
//! three arrays of tables (`ssh`, `sftp`, `ftp`) whose entries use the `pwd`
//! field for the password. Loading normalises `conn_type` from the section
//! name, validates every entry, and never writes a partially valid file:
//! saving goes through a temporary file in the same directory followed by a
//! rename.

use std::{
    collections::HashSet,
    env, fmt,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use serde::{Deserialize, Serialize};

/// Default number of transfers that may run at once.
pub const DEFAULT_PARALLEL_TRANSFERS: usize = 4;
/// Upper bound accepted for `[transfer].parallel`.
pub const MAX_PARALLEL_TRANSFERS: usize = 16;

/// Protocol family of a connection profile.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConnType {
    /// Interactive SSH, handed off to the system OpenSSH client.
    #[default]
    Ssh,
    /// SFTP subsystem over SSH.
    Sftp,
    /// Plain FTP.
    Ftp,
}

impl ConnType {
    /// Tab order used by the connection manager and all user-facing lists.
    pub const ALL: [ConnType; 3] = [ConnType::Ssh, ConnType::Sftp, ConnType::Ftp];

    /// Short label shown in tabs and dialogs.
    pub const fn label(self) -> &'static str {
        match self {
            ConnType::Ssh => "SSH",
            ConnType::Sftp => "SFTP",
            ConnType::Ftp => "FTP",
        }
    }

    /// TOML section name for this protocol.
    pub const fn section(self) -> &'static str {
        match self {
            ConnType::Ssh => "ssh",
            ConnType::Sftp => "sftp",
            ConnType::Ftp => "ftp",
        }
    }

    /// Tab index for this protocol.
    pub const fn index(self) -> usize {
        match self {
            ConnType::Ssh => 0,
            ConnType::Sftp => 1,
            ConnType::Ftp => 2,
        }
    }

    /// Protocol for a tab index.
    pub const fn from_index(index: usize) -> Option<ConnType> {
        match index {
            0 => Some(ConnType::Ssh),
            1 => Some(ConnType::Sftp),
            2 => Some(ConnType::Ftp),
            _ => None,
        }
    }

    /// Default port offered when creating a new profile.
    pub const fn default_port(self) -> u16 {
        match self {
            ConnType::Ssh | ConnType::Sftp => 22,
            ConnType::Ftp => 21,
        }
    }
}

impl fmt::Display for ConnType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// One saved connection profile.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    /// Kept for backwards compatibility; normalised from the section on load.
    #[serde(default)]
    pub conn_type: ConnType,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Legacy password read from old configs; never serialized. New passwords
    /// live in the operating system credential store.
    #[serde(default, skip_serializing)]
    pub pwd: String,
}

impl Connection {
    /// Build a profile; mostly useful for tests and worker descriptors.
    pub fn new(
        conn_type: ConnType,
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        user: impl Into<String>,
        pwd: impl Into<String>,
    ) -> Self {
        Self {
            conn_type,
            name: name.into(),
            host: host.into(),
            port,
            user: user.into(),
            pwd: pwd.into(),
        }
    }

    /// `user@host` as displayed in confirmations and passed to OpenSSH.
    pub fn target(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }

    /// `host:port` for messages that describe the endpoint.
    pub fn endpoint(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Defaults and limits for the transfer queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferConfig {
    /// Maximum number of jobs that may execute concurrently.
    pub parallel: usize,
    /// Verify each completed file with SHA-256.
    pub verify: bool,
    /// Resume from an existing target prefix instead of starting from zero.
    pub resume: bool,
}

impl Default for TransferConfig {
    fn default() -> Self {
        Self {
            parallel: DEFAULT_PARALLEL_TRANSFERS,
            verify: true,
            resume: true,
        }
    }
}

impl TransferConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn validate(&self) -> Result<()> {
        if !(1..=MAX_PARALLEL_TRANSFERS).contains(&self.parallel) {
            bail!(
                "[transfer] parallel 必须在 1–{} 之间",
                MAX_PARALLEL_TRANSFERS
            );
        }
        Ok(())
    }
}

/// All saved profiles grouped by protocol, plus transfer settings.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ssh: Vec<Connection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sftp: Vec<Connection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ftp: Vec<Connection>,
    /// Optional queue/verification settings; defaults are omitted on save.
    #[serde(default, skip_serializing_if = "TransferConfig::is_default")]
    pub transfer: TransferConfig,
}

impl Config {
    /// True when there is no connection in any section.
    pub fn is_empty(&self) -> bool {
        self.ssh.is_empty() && self.sftp.is_empty() && self.ftp.is_empty()
    }

    /// Read-only view of the profiles for a protocol.
    pub fn section(&self, conn_type: ConnType) -> &[Connection] {
        match conn_type {
            ConnType::Ssh => &self.ssh,
            ConnType::Sftp => &self.sftp,
            ConnType::Ftp => &self.ftp,
        }
    }

    /// Mutable view of the profiles for a protocol.
    pub fn section_mut(&mut self, conn_type: ConnType) -> &mut Vec<Connection> {
        match conn_type {
            ConnType::Ssh => &mut self.ssh,
            ConnType::Sftp => &mut self.sftp,
            ConnType::Ftp => &mut self.ftp,
        }
    }

    /// Trim user-controlled text fields and force `conn_type` to match the
    /// section that stores each profile.
    pub fn normalize(&mut self) {
        for conn_type in ConnType::ALL {
            for connection in self.section_mut(conn_type) {
                connection.conn_type = conn_type;
                connection.name = connection.name.trim().to_owned();
                connection.host = connection.host.trim().to_owned();
                connection.user = connection.user.trim().to_owned();
            }
        }
    }

    /// Validate every profile, including duplicate names inside a section.
    pub fn validate(&self) -> Result<()> {
        self.transfer.validate().wrap_err("传输配置无效")?;
        for conn_type in ConnType::ALL {
            let mut seen = HashSet::new();
            for connection in self.section(conn_type) {
                if connection.conn_type != conn_type {
                    bail!(
                        "{} 连接「{}」的类型与所在配置段落不一致",
                        conn_type.label(),
                        connection.name
                    );
                }
                validate_connection(connection).wrap_err_with(|| {
                    format!("{} 连接「{}」配置无效", conn_type.label(), connection.name)
                })?;
                if !seen.insert(connection.name.as_str()) {
                    bail!("{} 连接名称重复：{}", conn_type.label(), connection.name);
                }
            }
        }
        Ok(())
    }

    /// Parse, normalise and validate TOML text.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let mut config: Config = toml::from_str(input).wrap_err("解析 TOML 配置失败")?;
        config.normalize();
        config.validate().wrap_err("配置校验失败")?;
        Ok(config)
    }
}

/// Validate one already-normalised profile.
///
/// The form and the loader share this function so both accept and reject the
/// same values. Error messages are user-facing (Chinese) and never contain the
/// password.
pub fn validate_connection(connection: &Connection) -> Result<()> {
    if connection.name.is_empty() {
        bail!("名称不能为空");
    }
    if connection.name.chars().any(char::is_control) {
        bail!("名称不能包含控制字符");
    }
    if connection.host.is_empty() {
        bail!("主机不能为空");
    }
    validate_host_or_user("主机", &connection.host)?;
    if connection.user.is_empty() {
        bail!("用户不能为空");
    }
    validate_host_or_user("用户", &connection.user)?;
    if connection.port == 0 {
        bail!("端口必须在 1–65535 之间");
    }
    Ok(())
}

fn validate_host_or_user(label: &str, value: &str) -> Result<()> {
    if value.chars().any(char::is_control) || value.chars().any(char::is_whitespace) {
        bail!("{label}不能包含空白或控制字符");
    }
    if value.starts_with('-') {
        bail!("{label}不能以 '-' 开头");
    }
    Ok(())
}

/// Loaded configuration plus the path it came from.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    pub path: PathBuf,
    pub config: Config,
}

impl ConfigStore {
    /// Load the file at `path`; a missing file is treated as an empty config.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let config = match fs::read_to_string(&path) {
            Ok(text) => Config::from_toml_str(&text)
                .wrap_err_with(|| format!("加载配置文件 {} 失败", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(error) => {
                return Err(error)
                    .wrap_err_with(|| format!("读取配置文件 {} 失败", path.display()));
            }
        };
        Ok(Self { path, config })
    }

    /// Persist the current configuration atomically.
    pub fn save(&self) -> Result<()> {
        save_config(&self.path, &self.config)
    }
}

/// Serialize and atomically replace `path` with `config`.
pub fn save_config(path: &Path, config: &Config) -> Result<()> {
    config.validate().wrap_err("配置校验失败，未写入文件")?;
    let serialized = toml::to_string_pretty(config).wrap_err("序列化配置失败")?;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .wrap_err_with(|| format!("创建配置目录 {} 失败", parent.display()))?;

    let file_name = path
        .file_name()
        .ok_or_else(|| eyre!("配置文件路径无效：{}", path.display()))?
        .to_string_lossy();
    let temporary = parent.join(format!(".{file_name}.tmp-{}", std::process::id()));

    if let Err(error) = write_temporary(&temporary, &serialized) {
        let _ = fs::remove_file(&temporary);
        return Err(error)
            .wrap_err_with(|| format!("写入临时配置文件 {} 失败", temporary.display()));
    }

    if let Err(error) = replace_file(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error).wrap_err_with(|| format!("替换配置文件 {} 失败", path.display()));
    }
    Ok(())
}

fn write_temporary(path: &Path, contents: &str) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn replace_file(temporary: &Path, target: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    if target.exists() {
        // Windows cannot atomically rename over an existing file with std.
        fs::remove_file(target)?;
    }
    fs::rename(temporary, target)
}

/// Resolve the configuration file using CLI, environment and discovery rules.
///
/// Priority: `--config` > `SSHM_CONFIG` > existing `~/.ssh/config.toml` >
/// existing `./config.toml` > default `~/.ssh/config.toml`. The returned path
/// may not exist yet; it will be created on the first save.
pub fn resolve_config_path(explicit: Option<PathBuf>) -> Result<PathBuf> {
    let env_value = env::var_os("SSHM_CONFIG").filter(|value| !value.is_empty());
    let home = env::home_dir();
    let cwd = env::current_dir().ok();
    choose_config_path(explicit, env_value, home.as_deref(), cwd.as_deref())
}

fn choose_config_path(
    explicit: Option<PathBuf>,
    env_value: Option<std::ffi::OsString>,
    home: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(path) = env_value {
        return Ok(PathBuf::from(path));
    }

    let home_config = home.map(|home| home.join(".ssh").join("config.toml"));
    if let Some(path) = &home_config
        && path.exists()
    {
        return Ok(path.clone());
    }
    if let Some(cwd) = cwd {
        let local = cwd.join("config.toml");
        if local.exists() {
            return Ok(local);
        }
    }
    home_config
        .ok_or_else(|| eyre!("无法确定用户主目录，请通过 --config 或 SSHM_CONFIG 指定配置文件"))
}

/// Path of the OpenSSH `known_hosts` file shared with SFTP host-key checks.
pub fn known_hosts_path() -> Result<PathBuf> {
    env::home_dir()
        .map(|home| home.join(".ssh").join("known_hosts"))
        .ok_or_else(|| eyre!("无法确定用户主目录，无法定位 ~/.ssh/known_hosts"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[[ssh]]
conn_type = "Sftp"
name = " web "
host = " 10.0.0.1 "
port = 22
user = " deploy "
pwd = ""

[[sftp]]
name = "files"
host = "sftp.example.com"
port = 2222
user = "uploader"
pwd = "secret"
"#;

    #[test]
    fn parses_and_normalises_connection_types() {
        let config = Config::from_toml_str(SAMPLE).expect("sample should parse");
        assert_eq!(config.ssh.len(), 1);
        assert_eq!(config.sftp.len(), 1);
        assert!(config.ftp.is_empty());
        assert_eq!(config.ssh[0].conn_type, ConnType::Ssh);
        assert_eq!(config.ssh[0].name, "web");
        assert_eq!(config.ssh[0].host, "10.0.0.1");
        assert_eq!(config.ssh[0].user, "deploy");
        // `conn_type` may be omitted from a section and is filled in from it.
        assert_eq!(config.sftp[0].conn_type, ConnType::Sftp);
        assert_eq!(config.sftp[0].pwd, "secret");
    }

    #[test]
    fn empty_sections_round_trip_without_empty_arrays() {
        let config = Config::from_toml_str(SAMPLE).unwrap();
        let text = toml::to_string_pretty(&config).unwrap();
        assert!(!text.contains("ftp ="));
        assert!(text.contains("[[ssh]]"));
        assert!(!text.contains("pwd"), "password must not be serialized");
        assert!(!text.contains("secret"), "password must not be serialized");
        let mut expected = config.clone();
        for connection in [&mut expected.ssh[0], &mut expected.sftp[0]] {
            connection.pwd.clear();
        }
        let again = Config::from_toml_str(&text).unwrap();
        assert_eq!(expected, again);
    }

    #[test]
    fn empty_document_is_valid() {
        let config = Config::from_toml_str("").unwrap();
        assert_eq!(config, Config::default());
    }

    #[test]
    fn transfer_settings_default_parse_and_validate() {
        let config = Config::from_toml_str("").unwrap();
        assert_eq!(config.transfer, TransferConfig::default());
        assert_eq!(config.transfer.parallel, DEFAULT_PARALLEL_TRANSFERS);
        assert!(config.transfer.verify);
        assert!(config.transfer.resume);

        let custom =
            Config::from_toml_str("[transfer]\nparallel = 2\nverify = false\nresume = false\n")
                .unwrap();
        assert_eq!(custom.transfer.parallel, 2);
        assert!(!custom.transfer.verify);
        assert!(!custom.transfer.resume);

        let defaults_text = toml::to_string_pretty(&config).unwrap();
        assert!(!defaults_text.contains("[transfer]"));
        let custom_text = toml::to_string_pretty(&custom).unwrap();
        assert!(custom_text.contains("[transfer]"));
        assert_eq!(
            Config::from_toml_str(&custom_text).unwrap().transfer,
            custom.transfer
        );

        for parallel in [0, MAX_PARALLEL_TRANSFERS + 1] {
            let text = format!("[transfer]\nparallel = {parallel}\n");
            assert!(
                Config::from_toml_str(&text).is_err(),
                "parallel={parallel} must be rejected"
            );
        }
    }

    #[test]
    fn rejects_invalid_connections() {
        let base = Connection::new(ConnType::Ssh, "prod", "host", 22, "user", "");
        assert!(validate_connection(&base).is_ok());

        let mut invalid = base.clone();
        invalid.name = "   ".into();
        // Config::normalize trims before validation, so whitespace-only names
        // are caught after trimming in the loader; validate_connection expects
        // normalised input, while the direct check still sees non-empty text.
        invalid.name = String::new();
        assert!(
            validate_connection(&invalid)
                .unwrap_err()
                .to_string()
                .contains("名称")
        );

        for host in ["bad host", "bad\thost", "-oProxyCommand=x"] {
            let mut conn = base.clone();
            conn.host = host.into();
            assert!(
                validate_connection(&conn).is_err(),
                "host {host:?} should fail"
            );
        }
        let mut conn = base.clone();
        conn.user = "-root".into();
        assert!(validate_connection(&conn).is_err());
        let mut conn = base.clone();
        conn.port = 0;
        assert!(validate_connection(&conn).is_err());
    }

    #[test]
    fn rejects_duplicate_names_in_same_section_only() {
        let a = Connection::new(ConnType::Ssh, "same", "a", 22, "u", "");
        let b = Connection::new(ConnType::Ssh, "same", "b", 22, "u", "");
        let c = Connection::new(ConnType::Sftp, "same", "c", 22, "u", "");
        let config = Config {
            ssh: vec![a, b],
            sftp: vec![c],
            ftp: vec![],
            transfer: TransferConfig::default(),
        };
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("名称重复"));
    }

    #[test]
    fn rejects_out_of_range_port_during_parse() {
        let text = r#"
[[ssh]]
name = "big"
host = "example.com"
port = 70000
user = "u"
"#;
        assert!(Config::from_toml_str(text).is_err());
    }

    #[test]
    fn config_path_resolution_priority() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("project");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let home_config = home.join(".ssh").join("config.toml");
        let local_config = cwd.join("config.toml");

        // Default location when nothing exists.
        assert_eq!(
            choose_config_path(None, None, Some(&home), Some(&cwd)).unwrap(),
            home_config
        );

        fs::write(&local_config, "").unwrap();
        assert_eq!(
            choose_config_path(None, None, Some(&home), Some(&cwd)).unwrap(),
            local_config
        );

        fs::write(&home_config, "").unwrap();
        assert_eq!(
            choose_config_path(None, None, Some(&home), Some(&cwd)).unwrap(),
            home_config
        );

        let env_path = dir.path().join("env.toml");
        assert_eq!(
            choose_config_path(None, Some(env_path.clone().into()), Some(&home), Some(&cwd))
                .unwrap(),
            env_path
        );

        let explicit = dir.path().join("explicit.toml");
        assert_eq!(
            choose_config_path(
                Some(explicit.clone()),
                Some(env_path.clone().into()),
                Some(&home),
                Some(&cwd)
            )
            .unwrap(),
            explicit
        );
    }

    #[test]
    fn config_path_resolution_requires_a_home_without_explicit_path() {
        assert!(choose_config_path(None, None, None, None).is_err());
    }

    #[test]
    fn store_loads_missing_file_as_empty_and_saves_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let mut store = ConfigStore::load(&path).unwrap();
        assert_eq!(store.config, Config::default());
        assert!(!path.exists(), "loading must not create the file");

        store.config.ssh.push(Connection::new(
            ConnType::Ssh,
            "prod",
            "example.com",
            2222,
            "deploy",
            "pw",
        ));
        store.save().unwrap();
        assert!(path.exists());

        let loaded = ConfigStore::load(&path).unwrap();
        assert!(loaded.config.ssh[0].pwd.is_empty());
        let mut expected = store.config.clone();
        expected.ssh[0].pwd.clear();
        assert_eq!(loaded.config, expected);
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("pwd"));
        assert!(!text.contains("pw"));

        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "temporary file should be cleaned up");
    }

    #[cfg(unix)]
    #[test]
    fn saved_config_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.ssh.push(Connection::new(
            ConnType::Ssh,
            "prod",
            "example.com",
            22,
            "deploy",
            "pw",
        ));
        save_config(&path, &config).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config must not be readable by other users");
    }

    #[test]
    fn failed_save_keeps_the_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "not touched").unwrap();

        let mut invalid = Config::default();
        invalid.ssh.push(Connection::new(
            ConnType::Ssh,
            "prod",
            "bad host",
            22,
            "u",
            "",
        ));
        assert!(save_config(&path, &invalid).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "not touched");
    }
}
