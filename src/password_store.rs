//! Secure storage for connection passwords.
//!
//! Passwords are never serialized into the TOML configuration. They are kept
//! in the operating system credential store (macOS Keychain, Windows Credential
//! Manager, or the Secret Service on Linux). A process-local store is available
//! for tests and for `SSHM_PASSWORD_STORE=memory`, where persistence is not
//! wanted; in that mode legacy passwords are kept only for the current run.

use std::{
    collections::HashMap,
    env, fmt,
    sync::{Arc, Mutex},
};

use crate::config::{ConnType, Connection};

/// Stable credential identifier: protocol, user and endpoint, but not the
/// display name, so renaming a profile does not lose its password.
pub fn credential_username(connection: &Connection) -> String {
    format!(
        "{}|{}@{}:{}",
        connection.conn_type.section(),
        connection.user,
        connection.host,
        connection.port
    )
}

/// Storage abstraction used by the app and by tests.
pub trait PasswordStore: fmt::Debug + Send + Sync {
    /// Read a stored password, if any.
    fn get(&self, connection: &Connection) -> Option<String>;

    /// Store or clear a password. An empty password removes the credential.
    fn set(&self, connection: &Connection, password: &str) -> std::result::Result<(), String>;

    /// Remove a credential when a connection is deleted.
    fn delete(&self, connection: &Connection);
}

/// Process-local store used by unit/render tests and the explicit memory mode.
#[derive(Debug, Default)]
pub struct MemoryPasswordStore {
    passwords: Mutex<HashMap<String, String>>,
}

impl MemoryPasswordStore {
    /// Build an empty in-memory store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl PasswordStore for MemoryPasswordStore {
    fn get(&self, connection: &Connection) -> Option<String> {
        self.passwords
            .lock()
            .ok()
            .and_then(|map| map.get(&credential_username(connection)).cloned())
    }

    fn set(&self, connection: &Connection, password: &str) -> std::result::Result<(), String> {
        let key = credential_username(connection);
        let mut map = self
            .passwords
            .lock()
            .map_err(|_| "密码存储已锁定".to_owned())?;
        if password.is_empty() {
            map.remove(&key);
        } else {
            map.insert(key, password.to_owned());
        }
        Ok(())
    }

    fn delete(&self, connection: &Connection) {
        if let Ok(mut map) = self.passwords.lock() {
            map.remove(&credential_username(connection));
        }
    }
}

/// OS credential store via the `keyring` crate.
#[derive(Debug, Default)]
pub struct KeyringPasswordStore;

impl KeyringPasswordStore {
    fn entry(connection: &Connection) -> std::result::Result<keyring::Entry, String> {
        keyring::Entry::new("sshm", &credential_username(connection))
            .map_err(|error| format!("无法打开系统凭据存储：{error}"))
    }
}

impl PasswordStore for KeyringPasswordStore {
    fn get(&self, connection: &Connection) -> Option<String> {
        if connection.conn_type == ConnType::Ssh && connection.user.is_empty() {
            return None;
        }
        Self::entry(connection)
            .ok()?
            .get_password()
            .ok()
            .filter(|password| !password.is_empty())
    }

    fn set(&self, connection: &Connection, password: &str) -> std::result::Result<(), String> {
        let entry = Self::entry(connection)?;
        if password.is_empty() {
            // A missing credential is not an error; deleting twice is fine.
            let _ = entry.delete_credential();
            Ok(())
        } else {
            entry
                .set_password(password)
                .map_err(|error| format!("无法保存密码到系统凭据存储：{error}"))
        }
    }

    fn delete(&self, connection: &Connection) {
        if let Ok(entry) = Self::entry(connection) {
            let _ = entry.delete_credential();
        }
    }
}

/// Choose the store for this process.
///
/// `SSHM_PASSWORD_STORE=memory` is intended for tests and temporary sessions;
/// it does not persist passwords after the process exits.
pub fn default_password_store() -> Arc<dyn PasswordStore> {
    if env::var("SSHM_PASSWORD_STORE").as_deref() == Ok("memory") {
        Arc::new(MemoryPasswordStore::new())
    } else {
        Arc::new(KeyringPasswordStore)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection() -> Connection {
        Connection::new(ConnType::Sftp, "files", "example.com", 22, "u", "")
    }

    #[test]
    fn memory_store_round_trip_and_clear() {
        let store = MemoryPasswordStore::new();
        let conn = connection();
        assert_eq!(store.get(&conn), None);
        store.set(&conn, "secret").unwrap();
        assert_eq!(store.get(&conn).as_deref(), Some("secret"));
        // Renaming the profile does not change the credential key.
        let mut renamed = conn.clone();
        renamed.name = "other".to_owned();
        assert_eq!(store.get(&renamed).as_deref(), Some("secret"));
        store.set(&conn, "").unwrap();
        assert_eq!(store.get(&conn), None);
    }

    #[test]
    fn endpoint_changes_do_not_read_the_old_credential() {
        let store = MemoryPasswordStore::new();
        let conn = connection();
        store.set(&conn, "secret").unwrap();
        let mut moved = conn.clone();
        moved.host = "other.example.com".to_owned();
        assert_eq!(store.get(&moved), None);
        store.delete(&conn);
        assert_eq!(store.get(&conn), None);
    }
}
