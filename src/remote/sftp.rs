//! SFTP backend (russh + russh-sftp).
//!
//! [`SftpClient`] owns one SSH connection, its SFTP subsystem session and the
//! russh [`Handle`] that keeps the connection alive. It is driven from a single
//! worker thread (inside that worker's current-thread Tokio runtime), never
//! writes to stdout/stderr, and never includes credentials in error text.
//!
//! Host keys are verified against the `known_hosts` file supplied by the
//! caller: a matching key is accepted, an unknown host is recorded on first use
//! (TOFU) and then accepted, while a changed key or any read/parse error rejects
//! the connection.

use std::{
    fmt,
    fs::File,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use color_eyre::eyre::{Result, WrapErr, bail};
use russh::{
    client::{self, Config as SshConfig, Handle, Handler},
    keys::{PublicKey, check_known_hosts_path, known_hosts::learn_known_hosts_path},
};
use russh_sftp::{
    client::{Config as SftpConfig, SftpSession, error::Error as SftpError},
    protocol::{FileType, OpenFlags, StatusCode},
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};

use crate::config::Connection;
use crate::remote::{
    CANCELLED_MESSAGE, CHUNK_SIZE, CONNECT_TIMEOUT, REQUEST_TIMEOUT, RemoteEntry, RemoteKind,
    RemoteListing, join_remote,
};

/// Connected SFTP client: an SSH connection plus an SFTP subsystem session.
pub struct SftpClient {
    session: SftpSession,
    /// Kept alive for as long as the SFTP session is in use; dropping it would
    /// tear down the SSH connection underneath the session.
    _handle: Handle<SftpHandler>,
    /// `host:port` (bracketed for IPv6) used in error messages.
    endpoint: String,
}

impl SftpClient {
    /// Connect with password authentication and verify/learn the host key.
    pub async fn connect(connection: &Connection, known_hosts: &Path) -> Result<Self> {
        let endpoint = connection.endpoint();
        if connection.pwd.is_empty() {
            bail!("SFTP 连接需要密码：{endpoint}");
        }

        let handler = SftpHandler {
            host: connection.host.clone(),
            port: connection.port,
            known_hosts: known_hosts.to_path_buf(),
        };
        let connect_result = tokio::time::timeout(
            CONNECT_TIMEOUT,
            client::connect(
                Arc::new(SshConfig::default()),
                (connection.host.as_str(), connection.port),
                handler,
            ),
        )
        .await;

        let mut handle = match connect_result {
            Ok(Ok(handle)) => handle,
            Ok(Err(error)) => {
                // Host-key failures already carry the endpoint and reason in
                // their own message; keep that detail in the top-level text so
                // it is visible without formatting the whole chain.
                let detail = error.to_string();
                Err(error).wrap_err_with(|| format!("SFTP 连接 {endpoint} 失败：{detail}"))?
            }
            Err(_) => bail!(
                "SFTP 连接 {endpoint} 超时（{} 秒）",
                CONNECT_TIMEOUT.as_secs()
            ),
        };

        let auth = handle
            .authenticate_password(connection.user.clone(), connection.pwd.clone())
            .await
            .wrap_err_with(|| format!("SFTP 认证失败：{endpoint}"))?;
        if !auth.success() {
            bail!("SFTP 认证失败：{endpoint}（用户名或密码错误）");
        }

        let channel = handle
            .channel_open_session()
            .await
            .wrap_err_with(|| format!("SFTP 打开会话通道失败：{endpoint}"))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .wrap_err_with(|| format!("SFTP 请求 sftp 子系统失败：{endpoint}"))?;

        let session = SftpSession::new_with_config(
            channel.into_stream(),
            SftpConfig {
                request_timeout_secs: REQUEST_TIMEOUT.as_secs(),
                ..SftpConfig::default()
            },
        )
        .await
        .wrap_err_with(|| format!("SFTP 启动 sftp 子系统失败：{endpoint}"))?;

        Ok(Self {
            session,
            _handle: handle,
            endpoint,
        })
    }

    /// List a remote directory, returning the server-resolved path and sorted
    /// entries. Symbolic links are reported as [`RemoteKind::Symlink`] and are
    /// never followed.
    pub async fn list_dir(&mut self, path: &str) -> Result<RemoteListing> {
        let endpoint = self.endpoint.as_str();
        // The canonical path is what the UI records as the current directory;
        // if the server cannot canonicalize it, fall back to the caller's path
        // and let `read_dir` report any real listing error below.
        let resolved = match self.session.canonicalize(path).await {
            Ok(resolved) => resolved,
            Err(_) => path.to_owned(),
        };

        let read_dir = self
            .session
            .read_dir(resolved.as_str())
            .await
            .wrap_err_with(|| format!("SFTP 列出目录失败：{endpoint} 路径 {resolved}"))?;

        let entries = read_dir
            .filter_map(|entry| {
                let metadata = entry.metadata();
                remote_entry(entry.file_name(), entry.file_type(), metadata.len())
            })
            .collect();

        Ok(RemoteListing::new(resolved, entries))
    }

    /// Ensure the last component of `path` exists as a directory.
    ///
    /// The parent must already exist; an existing non-directory is an error.
    pub async fn ensure_dir(&mut self, path: &str) -> Result<()> {
        let endpoint = self.endpoint.as_str();
        match self.session.metadata(path).await {
            Ok(metadata) => {
                if metadata.is_dir() {
                    Ok(())
                } else {
                    bail!("SFTP 路径已存在但不是目录：{endpoint} 路径 {path}")
                }
            }
            Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => self
                .session
                .create_dir(path)
                .await
                .wrap_err_with(|| format!("SFTP 创建目录失败：{endpoint} 路径 {path}")),
            Err(error) => Err(error)
                .wrap_err_with(|| format!("SFTP 读取路径信息失败：{endpoint} 路径 {path}")),
        }
    }

    /// Upload one local file, overwriting `remote`.
    ///
    /// `on_bytes` is invoked after each chunk has been handed to the SFTP
    /// session; `cancel` is checked before the transfer and before each chunk.
    pub async fn upload_file(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let endpoint = self.endpoint.as_str();
        if cancel.load(Ordering::Relaxed) {
            bail!(CANCELLED_MESSAGE);
        }

        let mut local_file =
            File::open(local).wrap_err_with(|| format!("无法打开本地文件：{}", local.display()))?;
        let mut remote_file = self
            .session
            .open_with_flags(
                remote,
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
            )
            .await
            .wrap_err_with(|| format!("SFTP 打开远程文件失败：{endpoint} 路径 {remote}"))?;

        let mut buffer = vec![0_u8; CHUNK_SIZE];
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!(CANCELLED_MESSAGE);
            }
            let read = local_file
                .read(&mut buffer)
                .wrap_err_with(|| format!("读取本地文件失败：{}", local.display()))?;
            if read == 0 {
                break;
            }
            remote_file
                .write_all(&buffer[..read])
                .await
                .wrap_err_with(|| format!("SFTP 写入远程文件失败：{endpoint} 路径 {remote}"))?;
            on_bytes(read as u64);
        }

        remote_file
            .flush()
            .await
            .wrap_err_with(|| format!("SFTP 刷新远程文件失败：{endpoint} 路径 {remote}"))?;
        remote_file
            .shutdown()
            .await
            .wrap_err_with(|| format!("SFTP 关闭远程文件失败：{endpoint} 路径 {remote}"))?;
        Ok(())
    }

    /// Download one remote file, overwriting `local`.
    ///
    /// `on_bytes` is invoked after each chunk has been written to the local
    /// file; `cancel` is checked before the transfer and before each chunk.
    pub async fn download_file(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let endpoint = self.endpoint.as_str();
        if cancel.load(Ordering::Relaxed) {
            bail!(CANCELLED_MESSAGE);
        }

        // Open the remote file before touching the local one so an unreachable
        // remote path does not truncate an existing local file.
        let mut remote_file = self
            .session
            .open(remote)
            .await
            .wrap_err_with(|| format!("SFTP 打开远程文件失败：{endpoint} 路径 {remote}"))?;
        let mut local_file = File::create(local)
            .wrap_err_with(|| format!("无法创建本地文件：{}", local.display()))?;

        let mut buffer = vec![0_u8; CHUNK_SIZE];
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!(CANCELLED_MESSAGE);
            }
            let read = remote_file
                .read(&mut buffer)
                .await
                .wrap_err_with(|| format!("SFTP 读取远程文件失败：{endpoint} 路径 {remote}"))?;
            if read == 0 {
                break;
            }
            local_file
                .write_all(&buffer[..read])
                .wrap_err_with(|| format!("写入本地文件失败：{}", local.display()))?;
            on_bytes(read as u64);
        }

        local_file
            .flush()
            .wrap_err_with(|| format!("刷新本地文件失败：{}", local.display()))?;
        Ok(())
    }

    /// Return the size of a remote regular file, or `None` when it does not
    /// exist.
    ///
    /// Directories, symbolic links, other non-regular entries and protocol
    /// errors are reported as errors carrying the endpoint and remote path.
    pub async fn file_size(&mut self, remote: &str) -> Result<Option<u64>> {
        let endpoint = self.endpoint.as_str();
        match self.session.symlink_metadata(remote).await {
            Ok(metadata) => {
                if metadata.file_type() == FileType::File {
                    Ok(Some(metadata.len()))
                } else {
                    bail!("SFTP 路径不是普通文件：{endpoint} 路径 {remote}")
                }
            }
            Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                Ok(None)
            }
            Err(error) => Err(error)
                .wrap_err_with(|| format!("SFTP 读取路径信息失败：{endpoint} 路径 {remote}")),
        }
    }

    /// Upload one local file starting at `offset`, where the remote file
    /// already contains a prefix of `offset` bytes.
    ///
    /// With `offset == 0` the remote file is created or truncated and written
    /// from the beginning. With `offset > 0` the existing remote file is
    /// opened without truncation after verifying its length equals `offset`,
    /// the local file is seeked to `offset`, and writing resumes there.
    /// `on_bytes` counts only the bytes written by this call; `cancel` is
    /// checked before each chunk.
    pub async fn upload_file_from(
        &mut self,
        local: &Path,
        remote: &str,
        offset: u64,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let endpoint = self.endpoint.as_str();
        if cancel.load(Ordering::Relaxed) {
            bail!(CANCELLED_MESSAGE);
        }

        let mut local_file =
            File::open(local).wrap_err_with(|| format!("无法打开本地文件：{}", local.display()))?;

        if offset > 0 {
            // Verify the existing remote prefix before opening it for writing,
            // so a missing or mismatched file is not created or touched.
            let metadata = self
                .session
                .symlink_metadata(remote)
                .await
                .wrap_err_with(|| format!("SFTP 读取路径信息失败：{endpoint} 路径 {remote}"))?;
            if metadata.file_type() != FileType::File {
                bail!("SFTP 路径不是普通文件：{endpoint} 路径 {remote}");
            }
            let remote_len = metadata.len();
            if remote_len != offset {
                bail!(
                    "SFTP 续传偏移不一致：{endpoint} 路径 {remote}（远端 {remote_len} 字节，期望 {offset} 字节）"
                );
            }
            let local_len = local_file
                .metadata()
                .wrap_err_with(|| format!("无法读取本地文件信息：{}", local.display()))?
                .len();
            if local_len < offset {
                bail!(
                    "本地文件小于续传偏移：{}（本地 {local_len} 字节，偏移 {offset} 字节）",
                    local.display()
                );
            }
        }

        let flags = if offset == 0 {
            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE
        } else {
            OpenFlags::CREATE | OpenFlags::WRITE
        };
        let mut remote_file = self
            .session
            .open_with_flags(remote, flags)
            .await
            .wrap_err_with(|| format!("SFTP 打开远程文件失败：{endpoint} 路径 {remote}"))?;

        if offset > 0 {
            remote_file
                .seek(SeekFrom::Start(offset))
                .await
                .wrap_err_with(|| format!("SFTP 定位远程文件失败：{endpoint} 路径 {remote}"))?;
            local_file
                .seek(SeekFrom::Start(offset))
                .wrap_err_with(|| format!("无法定位本地文件：{}", local.display()))?;
        }

        let mut buffer = vec![0_u8; CHUNK_SIZE];
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!(CANCELLED_MESSAGE);
            }
            let read = local_file
                .read(&mut buffer)
                .wrap_err_with(|| format!("读取本地文件失败：{}", local.display()))?;
            if read == 0 {
                break;
            }
            remote_file
                .write_all(&buffer[..read])
                .await
                .wrap_err_with(|| format!("SFTP 写入远程文件失败：{endpoint} 路径 {remote}"))?;
            on_bytes(read as u64);
        }

        remote_file
            .flush()
            .await
            .wrap_err_with(|| format!("SFTP 刷新远程文件失败：{endpoint} 路径 {remote}"))?;
        remote_file
            .shutdown()
            .await
            .wrap_err_with(|| format!("SFTP 关闭远程文件失败：{endpoint} 路径 {remote}"))?;
        Ok(())
    }

    /// Download one remote file starting at `offset`, where the local file
    /// already contains a prefix of `offset` bytes.
    ///
    /// With `offset == 0` the local file is created or truncated. With
    /// `offset > 0` the existing local file must have length `offset`; it is
    /// opened without truncation and seeked to `offset`, while the remote file
    /// is read from `offset`. The remote file is always opened before the
    /// local file is touched, so a remote error cannot destroy an existing
    /// local file. `on_bytes` counts only the bytes written by this call;
    /// `cancel` is checked before each chunk.
    pub async fn download_file_from(
        &mut self,
        remote: &str,
        local: &Path,
        offset: u64,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let endpoint = self.endpoint.as_str();
        if cancel.load(Ordering::Relaxed) {
            bail!(CANCELLED_MESSAGE);
        }

        // Open the remote file before touching the local one so an unreachable
        // remote path does not truncate or corrupt an existing local file.
        let mut remote_file = self
            .session
            .open(remote)
            .await
            .wrap_err_with(|| format!("SFTP 打开远程文件失败：{endpoint} 路径 {remote}"))?;

        if offset > 0 {
            let remote_len = remote_file
                .metadata()
                .await
                .wrap_err_with(|| format!("SFTP 读取远程文件信息失败：{endpoint} 路径 {remote}"))?
                .len();
            if remote_len < offset {
                bail!(
                    "SFTP 远端文件小于续传偏移：{endpoint} 路径 {remote}（远端 {remote_len} 字节，偏移 {offset} 字节）"
                );
            }
            remote_file
                .seek(SeekFrom::Start(offset))
                .await
                .wrap_err_with(|| format!("SFTP 定位远程文件失败：{endpoint} 路径 {remote}"))?;
        }

        let mut local_file = if offset == 0 {
            File::create(local)
                .wrap_err_with(|| format!("无法创建本地文件：{}", local.display()))?
        } else {
            let mut file = File::options()
                .write(true)
                .open(local)
                .wrap_err_with(|| format!("无法打开本地文件：{}", local.display()))?;
            let metadata = file
                .metadata()
                .wrap_err_with(|| format!("无法读取本地文件信息：{}", local.display()))?;
            if !metadata.is_file() {
                bail!("本地路径不是普通文件：{}", local.display());
            }
            let local_len = metadata.len();
            if local_len != offset {
                bail!(
                    "续传偏移与本地文件大小不一致：{}（本地 {local_len} 字节，期望 {offset} 字节）",
                    local.display()
                );
            }
            file.seek(SeekFrom::Start(offset))
                .wrap_err_with(|| format!("无法定位本地文件：{}", local.display()))?;
            file
        };

        let mut buffer = vec![0_u8; CHUNK_SIZE];
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!(CANCELLED_MESSAGE);
            }
            let read = remote_file
                .read(&mut buffer)
                .await
                .wrap_err_with(|| format!("SFTP 读取远程文件失败：{endpoint} 路径 {remote}"))?;
            if read == 0 {
                break;
            }
            local_file
                .write_all(&buffer[..read])
                .wrap_err_with(|| format!("写入本地文件失败：{}", local.display()))?;
            on_bytes(read as u64);
        }

        local_file
            .flush()
            .wrap_err_with(|| format!("刷新本地文件失败：{}", local.display()))?;
        Ok(())
    }

    /// Read a remote regular file in 64 KiB chunks and return its SHA-256
    /// digest as 64 lowercase hexadecimal characters.
    ///
    /// `cancel` is checked before each chunk; errors carry the endpoint and
    /// remote path.
    pub async fn sha256_file(&mut self, remote: &str, cancel: &AtomicBool) -> Result<String> {
        let endpoint = self.endpoint.as_str();
        if cancel.load(Ordering::Relaxed) {
            bail!(CANCELLED_MESSAGE);
        }

        let metadata = self
            .session
            .symlink_metadata(remote)
            .await
            .wrap_err_with(|| format!("SFTP 读取路径信息失败：{endpoint} 路径 {remote}"))?;
        if metadata.file_type() != FileType::File {
            bail!("SFTP 路径不是普通文件：{endpoint} 路径 {remote}");
        }

        let mut remote_file = self
            .session
            .open(remote)
            .await
            .wrap_err_with(|| format!("SFTP 打开远程文件失败：{endpoint} 路径 {remote}"))?;

        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; CHUNK_SIZE];
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!(CANCELLED_MESSAGE);
            }
            let read = remote_file
                .read(&mut buffer)
                .await
                .wrap_err_with(|| format!("SFTP 读取远程文件失败：{endpoint} 路径 {remote}"))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }

        Ok(hex::encode(hasher.finalize()))
    }

    /// Whether a remote path (file, directory or link) exists.
    pub async fn path_exists(&mut self, remote: &str) -> Result<bool> {
        match self.session.symlink_metadata(remote).await {
            Ok(_) => Ok(true),
            Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                Ok(false)
            }
            Err(error) => Err(error)
                .wrap_err_with(|| format!("SFTP 查询路径失败：{} 路径 {remote}", self.endpoint)),
        }
    }

    /// Create an empty directory. The parent must already exist.
    pub async fn create_dir(&mut self, remote: &str) -> Result<()> {
        self.session
            .create_dir(remote)
            .await
            .wrap_err_with(|| format!("SFTP 创建目录失败：{} 路径 {remote}", self.endpoint))
    }

    /// Delete a file, symlink, or a directory tree (bottom-up).
    ///
    /// Symbolic links are removed as links, never followed. This operation has
    /// no rollback: a partial failure leaves already-deleted entries gone.
    pub async fn delete_path(&mut self, remote: &str) -> Result<()> {
        let endpoint = self.endpoint.clone();
        let metadata = self
            .session
            .symlink_metadata(remote)
            .await
            .wrap_err_with(|| format!("SFTP 读取路径信息失败：{endpoint} 路径 {remote}"))?;
        if metadata.file_type() == FileType::Dir {
            let listing = self.list_dir(remote).await?;
            for entry in listing.entries {
                let child = join_remote(&listing.path, &entry.name);
                Box::pin(self.delete_path(&child)).await?;
            }
            self.session
                .remove_dir(remote)
                .await
                .wrap_err_with(|| format!("SFTP 删除目录失败：{endpoint} 路径 {remote}"))
        } else {
            self.session
                .remove_file(remote)
                .await
                .wrap_err_with(|| format!("SFTP 删除文件失败：{endpoint} 路径 {remote}"))
        }
    }

    /// Rename or move a file/directory within the same remote server.
    pub async fn rename_path(&mut self, from: &str, to: &str) -> Result<()> {
        self.session
            .rename(from, to)
            .await
            .wrap_err_with(|| format!("SFTP 重命名失败：{} 从 {from} 到 {to}", self.endpoint))
    }

    /// Copy a file or a directory tree within the same remote server.
    ///
    /// Data passes through a local temporary file. Symbolic links and special
    /// files are rejected rather than followed, and an existing destination is
    /// an error. There is no rollback on partial failure.
    pub async fn copy_path(&mut self, from: &str, to: &str) -> Result<()> {
        let endpoint = self.endpoint.clone();
        if self.path_exists(to).await? {
            bail!("SFTP 目标已存在：{endpoint} 路径 {to}");
        }
        let metadata = self
            .session
            .symlink_metadata(from)
            .await
            .wrap_err_with(|| format!("SFTP 读取路径信息失败：{endpoint} 路径 {from}"))?;
        match metadata.file_type() {
            FileType::Dir => {
                let listing = self.list_dir(from).await?;
                self.ensure_dir(to).await?;
                for entry in listing.entries {
                    let child_from = join_remote(&listing.path, &entry.name);
                    let child_to = join_remote(to, &entry.name);
                    Box::pin(self.copy_path(&child_from, &child_to)).await?;
                }
                Ok(())
            }
            FileType::File => {
                let temporary = tempfile::NamedTempFile::new()
                    .wrap_err_with(|| "创建本地临时文件失败（远程复制）".to_owned())?;
                let cancel = AtomicBool::new(false);
                let mut progress = |_bytes: u64| {};
                self.download_file(from, temporary.path(), &cancel, &mut progress)
                    .await?;
                self.upload_file(temporary.path(), to, &cancel, &mut progress)
                    .await?;
                Ok(())
            }
            other => bail!("SFTP 不支持复制该类型：{endpoint} 路径 {from}（{other:?}）"),
        }
    }
}

/// SSH client handler that performs host-key verification and TOFU learning.
struct SftpHandler {
    host: String,
    port: u16,
    known_hosts: PathBuf,
}

impl Handler for SftpHandler {
    type Error = SshHandlerError;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKey,
    ) -> std::result::Result<bool, Self::Error> {
        verify_host_key(&self.host, self.port, server_public_key, &self.known_hosts)?;
        // Reaching this point means the key either matched a known_hosts entry
        // or was just learned; in both cases the connection may proceed.
        Ok(true)
    }
}

/// Why the SSH handler rejected the connection.
///
/// The messages never contain credentials or key material; host-key errors
/// carry the endpoint and, for a changed key, the known_hosts line number.
#[derive(Debug)]
enum SshHandlerError {
    HostKeyChanged { endpoint: String, line: usize },
    HostKeyCheckFailed { endpoint: String, reason: String },
    HostKeyLearnFailed { endpoint: String, reason: String },
    Protocol { detail: String },
}

impl fmt::Display for SshHandlerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HostKeyChanged { endpoint, line } => {
                write!(
                    f,
                    "主机密钥已变化，拒绝连接：{endpoint}（known_hosts 第 {line} 行）"
                )
            }
            Self::HostKeyCheckFailed { endpoint, reason } => {
                write!(f, "检查主机密钥失败，拒绝连接：{endpoint}（{reason}）")
            }
            Self::HostKeyLearnFailed { endpoint, reason } => {
                write!(f, "记录主机密钥失败，拒绝连接：{endpoint}（{reason}）")
            }
            Self::Protocol { detail } => write!(f, "SSH 协议错误：{detail}"),
        }
    }
}

impl std::error::Error for SshHandlerError {}

impl From<russh::Error> for SshHandlerError {
    fn from(error: russh::Error) -> Self {
        Self::Protocol {
            detail: error.to_string(),
        }
    }
}

/// Check `server_key` against `known_hosts`; learn it (TOFU) when unknown.
///
/// `Ok(())` means the key is accepted. A changed key or any failure to read,
/// parse or update the known_hosts file is an error, so the connection is
/// rejected rather than silently trusted.
fn verify_host_key(
    host: &str,
    port: u16,
    server_key: &PublicKey,
    known_hosts: &Path,
) -> std::result::Result<(), SshHandlerError> {
    let endpoint = endpoint_for(host, port);
    // `check_known_hosts_path` reports an unopenable file as "no entries", which
    // would let the TOFU step below accept the host. An existing known_hosts
    // path must therefore be a readable regular file; anything else is a read
    // error and rejects the connection. A nonexistent file is fine: it is
    // created by the learning step.
    match std::fs::metadata(known_hosts) {
        Ok(metadata) if metadata.is_file() => {
            File::open(known_hosts).map(|_| ()).map_err(|error| {
                SshHandlerError::HostKeyCheckFailed {
                    endpoint: endpoint.clone(),
                    reason: error.to_string(),
                }
            })?;
        }
        Ok(_) => {
            return Err(SshHandlerError::HostKeyCheckFailed {
                endpoint,
                reason: "known_hosts 路径不是普通文件".to_owned(),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(SshHandlerError::HostKeyCheckFailed {
                endpoint,
                reason: error.to_string(),
            });
        }
    }

    match check_known_hosts_path(host, port, server_key, known_hosts) {
        Ok(true) => Ok(()),
        Ok(false) => learn_known_hosts_path(host, port, server_key, known_hosts).map_err(|error| {
            SshHandlerError::HostKeyLearnFailed {
                endpoint,
                reason: error.to_string(),
            }
        }),
        Err(russh::keys::Error::KeyChanged { line }) => {
            Err(SshHandlerError::HostKeyChanged { endpoint, line })
        }
        Err(error) => Err(SshHandlerError::HostKeyCheckFailed {
            endpoint,
            reason: error.to_string(),
        }),
    }
}

/// `host:port`, with brackets around an IPv6 literal.
fn endpoint_for(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Map an SFTP entry type onto the protocol-agnostic [`RemoteKind`].
fn map_file_type(file_type: FileType) -> RemoteKind {
    match file_type {
        FileType::Dir => RemoteKind::Directory,
        FileType::File => RemoteKind::File,
        FileType::Symlink => RemoteKind::Symlink,
        FileType::Other => RemoteKind::Other,
    }
}

/// Convert one SFTP directory entry into a [`RemoteEntry`], skipping `.`/`..`.
///
/// Directories always report size 0: their metadata size is filesystem
/// dependent and carries no transfer-progress meaning. Other entries keep
/// their metadata size.
fn remote_entry(name: String, file_type: FileType, size: u64) -> Option<RemoteEntry> {
    if name == "." || name == ".." {
        return None;
    }
    let kind = map_file_type(file_type);
    let size = if kind == RemoteKind::Directory {
        0
    } else {
        size
    };
    Some(RemoteEntry::new(name, kind, size))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    /// Ed25519 public keys used only by the known_hosts tests.
    const KEY_A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIGwm9Fnk2+xluXqmYRJHy4M3SqCmbUmRVloM9qoJnnjx";
    const KEY_B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIPDEjW/fCPqzdcpeF6F+/ywzr8MjdkwdsM1OTmMZsFKT";

    fn test_key(base64: &str) -> PublicKey {
        russh::keys::parse_public_key_base64(base64).expect("test key should parse")
    }

    #[test]
    fn maps_sftp_file_types_to_remote_kinds() {
        assert_eq!(map_file_type(FileType::Dir), RemoteKind::Directory);
        assert_eq!(map_file_type(FileType::File), RemoteKind::File);
        assert_eq!(map_file_type(FileType::Symlink), RemoteKind::Symlink);
        assert_eq!(map_file_type(FileType::Other), RemoteKind::Other);
    }

    #[test]
    fn converts_entries_and_skips_dot_entries() {
        assert_eq!(remote_entry(".".into(), FileType::Dir, 4096), None);
        assert_eq!(remote_entry("..".into(), FileType::Dir, 4096), None);
        assert_eq!(
            remote_entry("note.txt".into(), FileType::File, 12),
            Some(RemoteEntry::new("note.txt", RemoteKind::File, 12))
        );
        assert_eq!(
            remote_entry("photos".into(), FileType::Dir, 4096),
            Some(RemoteEntry::new("photos", RemoteKind::Directory, 0)),
            "directories must report zero size regardless of metadata"
        );
        assert_eq!(
            remote_entry("link".into(), FileType::Symlink, 7),
            Some(RemoteEntry::new("link", RemoteKind::Symlink, 7)),
            "symlinks are reported as links and are not followed"
        );
        assert_eq!(
            remote_entry("fifo".into(), FileType::Other, 0),
            Some(RemoteEntry::new("fifo", RemoteKind::Other, 0))
        );
    }

    #[test]
    fn builds_sorted_listing_from_converted_entries() {
        let entries = [
            ("z.txt", FileType::File, 3),
            ("b", FileType::Dir, 4096),
            ("a.txt", FileType::File, 1),
            ("a", FileType::Dir, 4096),
            (".", FileType::Dir, 0),
            ("..", FileType::Dir, 0),
        ]
        .into_iter()
        .filter_map(|(name, file_type, size)| remote_entry(name.to_owned(), file_type, size))
        .collect::<Vec<_>>();

        let listing = RemoteListing::new("/srv", entries);
        let names: Vec<_> = listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(listing.path, "/srv");
        assert_eq!(names, ["a", "b", "a.txt", "z.txt"]);
    }

    #[test]
    fn formats_endpoint_with_brackets_for_ipv6() {
        assert_eq!(endpoint_for("example.test", 22), "example.test:22");
        assert_eq!(endpoint_for("2001:db8::1", 2222), "[2001:db8::1]:2222");
    }

    #[test]
    fn unknown_host_key_is_learned_once_and_accepted() {
        let dir = tempdir().expect("temporary directory");
        // The parent directory does not exist yet: learning must create it.
        let known_hosts = dir.path().join("nested").join("known_hosts");
        let key = test_key(KEY_A);

        verify_host_key("example.test", 2222, &key, &known_hosts)
            .expect("first use should be learned and accepted");
        let contents = fs::read_to_string(&known_hosts).expect("known_hosts should be written");
        assert!(
            contents.contains("[example.test]:2222 ssh-ed25519 "),
            "{contents}"
        );
        assert!(contents.contains(KEY_A), "{contents}");

        verify_host_key("example.test", 2222, &key, &known_hosts)
            .expect("a known matching key should be accepted");
        let contents = fs::read_to_string(&known_hosts).expect("known_hosts should be readable");
        assert_eq!(
            contents.matches("[example.test]:2222").count(),
            1,
            "a known key must not be learned a second time"
        );
    }

    #[test]
    fn changed_host_key_is_rejected_and_not_learned() {
        let dir = tempdir().expect("temporary directory");
        let known_hosts = dir.path().join("known_hosts");
        let original = format!("[example.test]:2222 ssh-ed25519 {KEY_A}\n");
        fs::write(&known_hosts, &original).expect("known_hosts should be writable");

        let error = verify_host_key("example.test", 2222, &test_key(KEY_B), &known_hosts)
            .expect_err("a changed key must be rejected");
        let text = error.to_string();
        assert!(text.contains("example.test:2222"), "{text}");
        assert!(text.contains("第 1 行"), "{text}");
        assert_eq!(
            fs::read_to_string(&known_hosts).expect("known_hosts should be readable"),
            original,
            "a rejected key must never be learned"
        );
    }

    #[test]
    fn corrupt_known_hosts_entry_rejects_the_connection() {
        let dir = tempdir().expect("temporary directory");
        let known_hosts = dir.path().join("known_hosts");
        fs::write(
            &known_hosts,
            "[example.test]:2222 ssh-ed25519 !!!not-base64!!!\n",
        )
        .expect("known_hosts should be writable");

        let error = verify_host_key("example.test", 2222, &test_key(KEY_A), &known_hosts)
            .expect_err("an unparsable entry must reject the connection");
        let text = error.to_string();
        assert!(text.contains("example.test:2222"), "{text}");
    }

    #[test]
    fn unreadable_known_hosts_path_rejects_the_connection() {
        let dir = tempdir().expect("temporary directory");
        // A directory at the known_hosts path cannot be read as a file and must
        // not be replaced by the TOFU learning step.
        let known_hosts = dir.path().join("known_hosts");
        fs::create_dir(&known_hosts).expect("directory should be creatable");

        let error = verify_host_key("example.test", 2222, &test_key(KEY_A), &known_hosts)
            .expect_err("an unreadable known_hosts path must reject the connection");
        let text = error.to_string();
        assert!(text.contains("example.test:2222"), "{text}");
        assert!(
            known_hosts.is_dir(),
            "the failed learn must not replace the directory"
        );
    }
}
