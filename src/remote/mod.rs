//! Remote protocol backends shared by browsing and transfers.
//!
//! The rest of the application only talks to [`RemoteClient`]. Each backend
//! owns its protocol state and is used from a single worker thread at a time.
//! `RemoteClient` methods are `async`, but the FTP implementation may perform
//! blocking work internally; callers always execute it inside the dedicated
//! current-thread Tokio runtime of a browser or transfer worker.

pub mod ftp;
pub mod sftp;

use std::{path::Path, sync::atomic::AtomicBool, time::Duration};

use color_eyre::eyre::{Result, bail};

use crate::config::{ConnType, Connection};

/// Copy buffer size used by both protocol backends and the transfer engine.
pub const CHUNK_SIZE: usize = 64 * 1024;
/// Upper bound for establishing a connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Upper bound for a single SFTP request / FTP control reply.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Error message returned when a cancellation flag was observed. The transfer
/// engine primarily classifies cancellation via the flag itself; the message is
/// kept stable for tests and diagnostics.
pub const CANCELLED_MESSAGE: &str = "transfer cancelled";

/// Kind of a remote (or local) directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RemoteKind {
    File,
    Directory,
    Symlink,
    Other,
}

impl RemoteKind {
    /// Sort key: directories come first.
    fn sort_rank(self) -> u8 {
        match self {
            RemoteKind::Directory => 0,
            RemoteKind::File => 1,
            RemoteKind::Symlink => 2,
            RemoteKind::Other => 3,
        }
    }

    /// Whether this entry is a real directory that may be entered/recursed.
    /// Symbolic links are never treated as directories.
    pub fn is_dir(self) -> bool {
        matches!(self, RemoteKind::Directory)
    }

    /// Short label for the type column.
    pub fn label(self) -> &'static str {
        match self {
            RemoteKind::Directory => "DIR",
            RemoteKind::File => "FILE",
            RemoteKind::Symlink => "LNK",
            RemoteKind::Other => "OTH",
        }
    }
}

/// One entry returned by a directory listing (also used for local panes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub kind: RemoteKind,
    pub size: u64,
}

impl RemoteEntry {
    pub fn new(name: impl Into<String>, kind: RemoteKind, size: u64) -> Self {
        Self {
            name: name.into(),
            kind,
            size,
        }
    }
}

/// Result of listing a directory together with the server-resolved path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteListing {
    pub path: String,
    pub entries: Vec<RemoteEntry>,
}

impl RemoteListing {
    /// Build a listing, applying the shared entry ordering.
    pub fn new(path: impl Into<String>, mut entries: Vec<RemoteEntry>) -> Self {
        sort_entries(&mut entries);
        Self {
            path: path.into(),
            entries,
        }
    }
}

/// Sort entries in place: directories first, then by name.
pub fn sort_entries(entries: &mut [RemoteEntry]) {
    entries.sort_by(|left, right| {
        left.kind
            .sort_rank()
            .cmp(&right.kind.sort_rank())
            .then_with(|| left.name.cmp(&right.name))
    });
}

/// Normalise a POSIX remote path: collapse empty components and `.`, resolve
/// `..` against previous components, preserve an absolute leading slash.
pub fn normalize_remote(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

/// Join a base remote path with another path fragment and normalise the result.
///
/// Callers append a single validated component for user-selected entries.
/// An absolute `child` replaces `base`, mirroring POSIX path joining.
pub fn join_remote(base: &str, child: &str) -> String {
    if child.starts_with('/') {
        return normalize_remote(child);
    }
    if base.is_empty() {
        return normalize_remote(child);
    }
    normalize_remote(&format!("{base}/{child}"))
}

/// Parent directory of a remote POSIX path, clamped at the root.
pub fn parent_remote(path: &str) -> String {
    let normalized = normalize_remote(path);
    if normalized == "/" || normalized == "." {
        return normalized;
    }
    join_remote(&normalized, "..")
}

/// Whether a directory entry name can be used as one safe path component.
///
/// Rejects empty names, `.`/`..`, both path separators, and NUL. Rejecting
/// backslashes keeps downloads safe on platforms where `\` separates paths.
pub fn is_safe_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && !name.chars().any(char::is_control)
}

/// Protocol-agnostic remote client.
pub enum RemoteClient {
    Sftp(sftp::SftpClient),
    Ftp(ftp::FtpClient),
}

impl RemoteClient {
    /// Connect using the protocol recorded on the profile.
    ///
    /// `known_hosts` is used by SFTP for host-key verification and learning;
    /// FTP ignores it.
    pub async fn connect(connection: &Connection, known_hosts: &Path) -> Result<Self> {
        match connection.conn_type {
            ConnType::Sftp => Ok(Self::Sftp(
                sftp::SftpClient::connect(connection, known_hosts).await?,
            )),
            ConnType::Ftp => Ok(Self::Ftp(ftp::FtpClient::connect(connection).await?)),
            ConnType::Ssh => bail!("SSH 连接不通过远程文件客户端建立"),
        }
    }

    /// List a remote directory. The returned path is resolved by the server
    /// (SFTP canonicalize, FTP `PWD`) and is the base for further navigation.
    pub async fn list_dir(&mut self, path: &str) -> Result<RemoteListing> {
        match self {
            RemoteClient::Sftp(client) => client.list_dir(path).await,
            RemoteClient::Ftp(client) => client.list_dir(path).await,
        }
    }

    /// Ensure the last component of `path` exists as a directory.
    ///
    /// Parent directories must already exist; the transfer engine creates
    /// directories from parent to child. An existing directory is success, an
    /// existing non-directory or a missing parent is an error.
    pub async fn ensure_dir(&mut self, path: &str) -> Result<()> {
        match self {
            RemoteClient::Sftp(client) => client.ensure_dir(path).await,
            RemoteClient::Ftp(client) => client.ensure_dir(path).await,
        }
    }

    /// Upload one local file, overwriting `remote`.
    ///
    /// `on_bytes` is called after each chunk has been written remotely. Before
    /// each chunk, `cancel` is checked; when set, the method stops and returns
    /// an error whose text is [`CANCELLED_MESSAGE`].
    pub async fn upload_file(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        match self {
            RemoteClient::Sftp(client) => client.upload_file(local, remote, cancel, on_bytes).await,
            RemoteClient::Ftp(client) => client.upload_file(local, remote, cancel, on_bytes).await,
        }
    }

    /// Download one remote file, overwriting `local`.
    pub async fn download_file(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        match self {
            RemoteClient::Sftp(client) => {
                client.download_file(remote, local, cancel, on_bytes).await
            }
            RemoteClient::Ftp(client) => {
                client.download_file(remote, local, cancel, on_bytes).await
            }
        }
    }

    /// Return the size of a remote regular file, or `None` if it does not exist.
    ///
    /// Directories, symlinks and other non-file entries are errors. Resume
    /// decisions use this; FTP requires server support for `SIZE`.
    pub async fn file_size(&mut self, remote: &str) -> Result<Option<u64>> {
        match self {
            RemoteClient::Sftp(client) => client.file_size(remote).await,
            RemoteClient::Ftp(client) => client.file_size(remote).await,
        }
    }

    /// Upload a file starting at `offset` (resume) instead of overwriting from 0.
    ///
    /// `offset == 0` creates or truncates the remote file. A positive offset
    /// requires the remote file to already exist with exactly that length and
    /// never truncates it. `on_bytes` only counts bytes written by this call.
    pub async fn upload_file_from(
        &mut self,
        local: &Path,
        remote: &str,
        offset: u64,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        match self {
            RemoteClient::Sftp(client) => {
                client
                    .upload_file_from(local, remote, offset, cancel, on_bytes)
                    .await
            }
            RemoteClient::Ftp(client) => {
                client
                    .upload_file_from(local, remote, offset, cancel, on_bytes)
                    .await
            }
        }
    }

    /// Download a file starting at `offset`, preserving an existing local prefix.
    ///
    /// `offset == 0` creates or truncates the local file. A positive offset
    /// requires the local file to have exactly that length and never truncates
    /// it. `on_bytes` only counts bytes written by this call.
    pub async fn download_file_from(
        &mut self,
        remote: &str,
        local: &Path,
        offset: u64,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        match self {
            RemoteClient::Sftp(client) => {
                client
                    .download_file_from(remote, local, offset, cancel, on_bytes)
                    .await
            }
            RemoteClient::Ftp(client) => {
                client
                    .download_file_from(remote, local, offset, cancel, on_bytes)
                    .await
            }
        }
    }

    /// Compute the SHA-256 of a complete remote file as lowercase hex.
    ///
    /// The helper is used for end-to-end transfer verification; every chunk
    /// checks `cancel`.
    pub async fn sha256_file(&mut self, remote: &str, cancel: &AtomicBool) -> Result<String> {
        match self {
            RemoteClient::Sftp(client) => client.sha256_file(remote, cancel).await,
            RemoteClient::Ftp(client) => client.sha256_file(remote, cancel).await,
        }
    }

    /// Whether a remote path already exists.
    pub async fn path_exists(&mut self, remote: &str) -> Result<bool> {
        match self {
            RemoteClient::Sftp(client) => client.path_exists(remote).await,
            RemoteClient::Ftp(client) => client.path_exists(remote).await,
        }
    }

    /// Create an empty directory (its parent must exist).
    pub async fn create_dir(&mut self, remote: &str) -> Result<()> {
        match self {
            RemoteClient::Sftp(client) => client.create_dir(remote).await,
            RemoteClient::Ftp(client) => client.create_dir(remote).await,
        }
    }

    /// Delete a file, symlink, or directory tree.
    pub async fn delete_path(&mut self, remote: &str) -> Result<()> {
        match self {
            RemoteClient::Sftp(client) => client.delete_path(remote).await,
            RemoteClient::Ftp(client) => client.delete_path(remote).await,
        }
    }

    /// Rename/move a path; both paths are absolute or relative to the session.
    pub async fn rename_path(&mut self, from: &str, to: &str) -> Result<()> {
        match self {
            RemoteClient::Sftp(client) => client.rename_path(from, to).await,
            RemoteClient::Ftp(client) => client.rename_path(from, to).await,
        }
    }

    /// Copy a file or directory tree within the remote server.
    pub async fn copy_path(&mut self, from: &str, to: &str) -> Result<()> {
        match self {
            RemoteClient::Sftp(client) => client.copy_path(from, to).await,
            RemoteClient::Ftp(client) => client.copy_path(from, to).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalises_remote_paths() {
        assert_eq!(normalize_remote("/"), "/");
        assert_eq!(normalize_remote(""), ".");
        assert_eq!(normalize_remote("."), ".");
        assert_eq!(normalize_remote("/a//b/"), "/a/b");
        assert_eq!(normalize_remote("/a/./b/../c"), "/a/c");
        assert_eq!(normalize_remote("/../../"), "/");
        assert_eq!(normalize_remote("a/../../b"), "b");
    }

    #[test]
    fn joins_and_walks_parents() {
        assert_eq!(join_remote("/", "srv"), "/srv");
        assert_eq!(join_remote("/srv/", "app"), "/srv/app");
        assert_eq!(join_remote("/srv/app", ".."), "/srv");
        assert_eq!(join_remote("/srv", "/other"), "/other");
        assert_eq!(parent_remote("/srv/app"), "/srv");
        assert_eq!(parent_remote("/"), "/");
        assert_eq!(parent_remote("."), ".");
    }

    #[test]
    fn rejects_unsafe_entry_names() {
        for good in ["file.txt", "目录", "a b", ".hidden", "a;b"] {
            assert!(is_safe_component(good), "{good:?} should be accepted");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "/etc/passwd",
            "a\\b",
            "nul\0byte",
            "line\nbreak",
            "carriage\rreturn",
        ] {
            assert!(!is_safe_component(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn listing_sorts_directories_before_files() {
        let listing = RemoteListing::new(
            "/x",
            vec![
                RemoteEntry::new("z.txt", RemoteKind::File, 1),
                RemoteEntry::new("b", RemoteKind::Directory, 0),
                RemoteEntry::new("a.txt", RemoteKind::File, 2),
                RemoteEntry::new("a", RemoteKind::Directory, 0),
                RemoteEntry::new("link", RemoteKind::Symlink, 0),
            ],
        );
        let names: Vec<_> = listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, vec!["a", "b", "a.txt", "z.txt", "link"]);
        assert_eq!(listing.path, "/x");
    }
}
