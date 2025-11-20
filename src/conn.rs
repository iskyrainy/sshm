use std::path::PathBuf;
use std::{env, fs};

use anyhow::anyhow;
use anyhow::Error;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
    #[serde(rename = "record")]
    pub records: Vec<ConnRecord>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ConnRecord {
    pub host: String,
    pub port: usize,
    pub user: String,
    pub passwd: String,
    #[serde(rename = "type")]
    pub conn_type: ConnType
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ConnType {
    Ssh,
    Ftp,
    Sftp,
}

impl Default for ConnType {
    fn default() -> Self {
        Self::Ssh
    }
}

fn get_config() -> Result<PathBuf, Error> {
    let home_dir = match env::home_dir() {
        Some(pb) => pb,
        None => return Err(anyhow!("Failed to get user home dir."))
    };
    let config_path = home_dir.join(".ssh").join(".sshm.toml");
    Ok(config_path)
}

pub fn load_config() -> Result<Config, Error> {
    let config_path = get_config()?;
    let data = fs::read(config_path)?;
    let values: Config = toml::from_slice(&data)?;
    Ok(values)
}

pub fn dump_config(records: Vec<ConnRecord>) -> Result<(), Error> {
    let config = Config{ records };
    let config_path = get_config()?;
    let data = toml::to_string(&config)?;
    fs::write(config_path, data)?;
    Ok(())
}

trait Conn {
    fn create_conn() {}
    fn close_conn() {}
} 

