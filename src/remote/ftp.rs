//! FTP backend (suppaftp, plain FTP).
//!
//! suppaftp's synchronous API is used directly from the `async` methods: see
//! `remote/mod.rs`, callers always drive one [`FtpClient`] on the dedicated
//! current-thread Tokio runtime of a browser or transfer worker.
//!
//! FTP is a stateful session protocol: navigation commands (`CWD`, `PWD`) and
//! data commands share one control connection. Every operation here therefore
//! positions the session explicitly (`CWD` to the requested path or to the
//! parent directory of a file) and never relies on the directory left behind by
//! a previous call.
//!
//! Plain FTP sends credentials and data unencrypted; see the security section of
//! `docs/system-design.md`. Errors never include the password.

use std::{
    borrow::Cow,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    net::{TcpStream, ToSocketAddrs},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use color_eyre::eyre::{Result, WrapErr, bail};
use sha2::{Digest, Sha256};
use suppaftp::{
    FtpError, FtpStream, Status,
    list::{File as ListFile, ListParser},
    types::FileType,
};

use crate::{
    config::Connection,
    remote::{
        CANCELLED_MESSAGE, CHUNK_SIZE, CONNECT_TIMEOUT, REQUEST_TIMEOUT, RemoteEntry, RemoteKind,
        RemoteListing, join_remote, normalize_remote,
    },
};

/// Maximum number of characters of a raw listing line kept in parse errors.
const RAW_LINE_LIMIT: usize = 200;

/// FTP control session plus the endpoint label used in error messages.
pub struct FtpClient {
    stream: FtpStream,
    endpoint: String,
}

impl FtpClient {
    /// Resolve the target, try every resolved address with [`CONNECT_TIMEOUT`],
    /// log in, and switch the session to binary transfer mode.
    ///
    /// Addresses are tried in resolver order so an unreachable IPv6 address does
    /// not prevent falling back to IPv4. The control connection gets
    /// [`REQUEST_TIMEOUT`] read/write timeouts; they are also applied to the raw
    /// socket before the greeting is read so a silent server cannot block
    /// [`FtpStream::connect_with_stream`] forever.
    pub async fn connect(connection: &Connection) -> Result<Self> {
        let endpoint = connection.endpoint();
        let addresses = (connection.host.as_str(), connection.port)
            .to_socket_addrs()
            .wrap_err_with(|| format!("解析 FTP 主机地址失败：{endpoint}"))?;

        let mut failures: Vec<String> = Vec::new();
        let mut connected: Option<TcpStream> = None;
        for address in addresses {
            match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
                Ok(stream) => {
                    connected = Some(stream);
                    break;
                }
                Err(error) => failures.push(format!("{address}: {error}")),
            }
        }
        let Some(stream) = connected else {
            if failures.is_empty() {
                bail!("连接 FTP 服务器失败：{endpoint}（主机未解析出可用地址）");
            }
            bail!("连接 FTP 服务器失败：{endpoint}（{}）", failures.join("；"));
        };

        stream
            .set_read_timeout(Some(REQUEST_TIMEOUT))
            .wrap_err_with(|| format!("设置 FTP 控制连接读超时失败：{endpoint}"))?;
        stream
            .set_write_timeout(Some(REQUEST_TIMEOUT))
            .wrap_err_with(|| format!("设置 FTP 控制连接写超时失败：{endpoint}"))?;

        let mut stream = FtpStream::connect_with_stream(stream)
            .wrap_err_with(|| format!("FTP 握手失败：{endpoint}"))?;
        {
            // Re-apply through suppaftp's view of the control socket so the
            // timeouts survive any socket replacement done during setup.
            let control = stream.get_ref();
            control
                .set_read_timeout(Some(REQUEST_TIMEOUT))
                .wrap_err_with(|| format!("设置 FTP 控制连接读超时失败：{endpoint}"))?;
            control
                .set_write_timeout(Some(REQUEST_TIMEOUT))
                .wrap_err_with(|| format!("设置 FTP 控制连接写超时失败：{endpoint}"))?;
        }

        stream
            .login(connection.user.as_str(), connection.pwd.as_str())
            .wrap_err_with(|| format!("FTP 登录失败：{}@{}", connection.user, endpoint))?;
        stream
            .transfer_type(FileType::Binary)
            .wrap_err_with(|| format!("FTP 设置二进制传输类型失败：{endpoint}"))?;

        Ok(Self { stream, endpoint })
    }

    /// Enter `path`, resolve the server-side absolute directory with `PWD`, and
    /// list its contents.
    ///
    /// `MLSD` is preferred. If the command fails (typically because the server
    /// does not support it) `LIST` is requested instead and each line is parsed
    /// as POSIX, then DOS. Entries named `.` and `..` are dropped. A line that
    /// cannot be parsed is an error containing the raw line; it is never
    /// silently skipped.
    pub async fn list_dir(&mut self, path: &str) -> Result<RemoteListing> {
        let endpoint = self.endpoint.clone();
        let target = normalize_command_path(path)
            .wrap_err_with(|| format!("FTP 列目录路径无效：{path:?}（{endpoint}）"))?;

        self.stream
            .cwd(&target)
            .wrap_err_with(|| format!("FTP 切换目录失败：{target}（{endpoint}）"))?;
        let resolved = self
            .stream
            .pwd()
            .wrap_err_with(|| format!("FTP 获取当前目录失败：{target}（{endpoint}）"))?;

        let entries = match self.stream.mlsd(None) {
            Ok(lines) => parse_mlsd_entries(&lines).wrap_err_with(|| {
                format!("解析 FTP MLSD 目录列表失败：{resolved}（{endpoint}）")
            })?,
            Err(mlsd_error) => {
                let lines = self.stream.list(None).wrap_err_with(|| {
                    format!(
                        "FTP 列目录失败：{resolved}（{endpoint}）；回退 LIST 前 MLSD 已失败：{mlsd_error}"
                    )
                })?;
                parse_list_entries(&lines).wrap_err_with(|| {
                    format!("解析 FTP LIST 目录列表失败：{resolved}（{endpoint}）")
                })?
            }
        };

        Ok(RemoteListing::new(resolved, entries))
    }

    /// Ensure the last component of `path` exists as a directory.
    ///
    /// `/` and `.` (the current directory) are already satisfied. Otherwise the
    /// parent directory must exist and `MKD` is attempted. When `MKD` fails the
    /// path is entered with `CWD` to verify that it already is a directory; if
    /// that also fails (missing path, or an existing non-directory such as a
    /// file), the original `MKD` error is returned with path context. A
    /// successful verification leaves the session's current directory at
    /// `path`, which callers tolerate because every operation positions the
    /// session itself.
    pub async fn ensure_dir(&mut self, path: &str) -> Result<()> {
        let endpoint = self.endpoint.clone();
        let Some(target) = ensure_dir_target(path)
            .wrap_err_with(|| format!("FTP 创建目录路径无效：{path:?}（{endpoint}）"))?
        else {
            return Ok(());
        };

        let mkdir_error = match self.stream.mkdir(&target) {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        match self.stream.cwd(&target) {
            Ok(()) => Ok(()),
            Err(cwd_error) => {
                let detail = format!(
                    "FTP 创建目录失败：{path:?}（{endpoint}）：MKD 失败：{mkdir_error}；CWD 验证也失败：{cwd_error}"
                );
                Err(mkdir_error).wrap_err(detail)
            }
        }
    }

    /// Upload `local` to `remote`, overwriting the remote file.
    ///
    /// The parent of `remote` must already exist; the session is moved there
    /// with `CWD` and only the base name is passed to `STOR`. The local file is
    /// sent in [`CHUNK_SIZE`] chunks; `cancel` is checked before the transfer
    /// starts and before every chunk, and `on_bytes` is invoked after each chunk
    /// has been written to the data connection. The transfer is only considered
    /// successful after [`suppaftp::TransferStream::finish`] reads the server's
    /// completion reply. On cancellation or error the stream is dropped without
    /// issuing further commands on this connection, which the transfer engine
    /// discards.
    pub async fn upload_file(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        check_cancelled(cancel)?;
        let endpoint = self.endpoint.clone();
        let (parent, name) = split_remote_file_path(remote)
            .wrap_err_with(|| format!("FTP 上传远程路径无效：{remote:?}（{endpoint}）"))?;

        let mut file = File::open(local).wrap_err_with(|| {
            format!(
                "打开本地文件失败：{}（FTP 上传到 {remote}，{endpoint}）",
                local.display()
            )
        })?;
        self.stream.cwd(&parent).wrap_err_with(|| {
            format!(
                "FTP 切换上传父目录失败：{parent}（上传 {} 到 {remote}，{endpoint}）",
                local.display()
            )
        })?;
        let mut transfer = self.stream.put_with_stream(&name).wrap_err_with(|| {
            format!(
                "FTP 开始上传失败：{name}（{} -> {remote}，{endpoint}）",
                local.display()
            )
        })?;

        let mut buffer = vec![0u8; CHUNK_SIZE];
        loop {
            check_cancelled(cancel)?;
            let read = file.read(&mut buffer).wrap_err_with(|| {
                format!(
                    "读取本地文件失败：{}（FTP 上传到 {remote}，{endpoint}）",
                    local.display()
                )
            })?;
            if read == 0 {
                break;
            }
            transfer.write_all(&buffer[..read]).wrap_err_with(|| {
                format!(
                    "FTP 写入上传数据失败：{} -> {remote}（{endpoint}）",
                    local.display()
                )
            })?;
            on_bytes(read as u64);
        }

        transfer.finish().wrap_err_with(|| {
            format!(
                "FTP 上传完成应答失败：{} -> {remote}（{endpoint}）",
                local.display()
            )
        })?;
        Ok(())
    }

    /// Download `remote` to `local`, overwriting the local file.
    ///
    /// The parent of `remote` must exist; the session is moved there with `CWD`
    /// and only the base name is passed to `RETR`. Data is copied in
    /// [`CHUNK_SIZE`] chunks; `cancel` is checked before the transfer starts and
    /// before every chunk, and `on_bytes` is invoked after each chunk has been
    /// written to the local file. Success requires
    /// [`suppaftp::TransferStream::finish`] to read the server's completion
    /// reply. A cancelled or failed transfer leaves whatever was already written
    /// in `local` and does not reuse the connection.
    pub async fn download_file(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        check_cancelled(cancel)?;
        let endpoint = self.endpoint.clone();
        let (parent, name) = split_remote_file_path(remote)
            .wrap_err_with(|| format!("FTP 下载远程路径无效：{remote:?}（{endpoint}）"))?;

        self.stream.cwd(&parent).wrap_err_with(|| {
            format!(
                "FTP 切换下载父目录失败：{parent}（下载 {remote} 到 {}，{endpoint}）",
                local.display()
            )
        })?;
        let mut transfer = self.stream.retr_as_stream(&name).wrap_err_with(|| {
            format!(
                "FTP 开始下载失败：{remote} -> {}（{endpoint}）",
                local.display()
            )
        })?;
        let mut file = File::create(local).wrap_err_with(|| {
            format!(
                "创建本地文件失败：{}（FTP 下载 {remote}，{endpoint}）",
                local.display()
            )
        })?;

        let mut buffer = vec![0u8; CHUNK_SIZE];
        loop {
            check_cancelled(cancel)?;
            let read = transfer.read(&mut buffer).wrap_err_with(|| {
                format!(
                    "FTP 读取下载数据失败：{remote} -> {}（{endpoint}）",
                    local.display()
                )
            })?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read]).wrap_err_with(|| {
                format!(
                    "写入本地文件失败：{}（FTP 下载 {remote}，{endpoint}）",
                    local.display()
                )
            })?;
            on_bytes(read as u64);
        }

        transfer.finish().wrap_err_with(|| {
            format!(
                "FTP 下载完成应答失败：{remote} -> {}（{endpoint}）",
                local.display()
            )
        })?;
        Ok(())
    }

    /// Return the size of the remote file in bytes, or `None` when it does not
    /// exist.
    ///
    /// The session is moved to the parent directory with `CWD` and `SIZE` is
    /// sent for the base name. A `550 FileUnavailable` reply — what common
    /// servers answer for a missing path — is reported as `Ok(None)`. Every
    /// other failure (an unsupported or refused `SIZE`, a transient server
    /// error, or a broken control connection) is an error, so a missing file is
    /// never confused with an unreachable or misconfigured server.
    pub async fn file_size(&mut self, remote: &str) -> Result<Option<u64>> {
        let endpoint = self.endpoint.clone();
        let (parent, name) = split_remote_file_path(remote).wrap_err_with(|| {
            format!("FTP 查询文件大小失败：远程路径无效：{remote:?}（{endpoint}）")
        })?;

        self.stream.cwd(&parent).wrap_err_with(|| {
            format!("FTP 切换查询父目录失败：{parent}（查询 {remote} 的大小，{endpoint}）")
        })?;
        match self.stream.size(&name) {
            Ok(size) => Ok(Some(size as u64)),
            Err(error) if is_missing_file_response(&error) => Ok(None),
            Err(error) => {
                Err(error).wrap_err_with(|| format!("FTP 查询文件大小失败：{remote}（{endpoint}）"))
            }
        }
    }

    /// Upload `local` to `remote`, continuing after the `offset` bytes the
    /// remote file already contains.
    ///
    /// The session is moved to the parent of `remote` with `CWD` and only the
    /// base name is passed to `STOR`. With `offset > 0`, `REST offset` is
    /// requested through [`suppaftp::FtpStream::resume_transfer`] (suppaftp
    /// defers the actual `REST` until immediately before `STOR`, as RFC 3659
    /// requires) and the local file is seeked to the same position, so only the
    /// missing tail is sent. With `offset == 0` the remote file is overwritten
    /// and no `REST` is sent.
    ///
    /// `on_bytes` reports only the bytes written by this call, never the
    /// skipped prefix. `cancel` is checked before the transfer starts and before
    /// every chunk; success requires
    /// [`suppaftp::TransferStream::finish`] to read the server's completion
    /// reply. On cancellation or error the data stream is dropped without
    /// issuing further commands on this connection, which the transfer engine
    /// discards.
    pub async fn upload_file_from(
        &mut self,
        local: &Path,
        remote: &str,
        offset: u64,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        check_cancelled(cancel)?;
        let endpoint = self.endpoint.clone();
        let (parent, name) = split_remote_file_path(remote)
            .wrap_err_with(|| format!("FTP 续传上传远程路径无效：{remote:?}（{endpoint}）"))?;

        let mut file = File::open(local).wrap_err_with(|| {
            format!(
                "打开本地文件失败：{}（FTP 续传上传到 {remote}，偏移 {offset}，{endpoint}）",
                local.display()
            )
        })?;
        let local_len = file
            .metadata()
            .wrap_err_with(|| {
                format!(
                    "读取本地文件信息失败：{}（FTP 续传上传到 {remote}，{endpoint}）",
                    local.display()
                )
            })?
            .len();
        if offset > local_len {
            bail!(
                "FTP 续传上传偏移超出本地文件大小：{} 只有 {local_len} 字节，无法从偏移 {offset} 继续（上传到 {remote}，{endpoint}）",
                local.display()
            );
        }

        self.stream.cwd(&parent).wrap_err_with(|| {
            format!(
                "FTP 切换上传父目录失败：{parent}（续传上传 {} 到 {remote}，偏移 {offset}，{endpoint}）",
                local.display()
            )
        })?;
        if offset > 0 {
            let rest_offset = usize::try_from(offset).wrap_err_with(|| {
                format!(
                    "FTP 续传上传偏移超出平台范围：{offset}（上传 {} 到 {remote}，{endpoint}）",
                    local.display()
                )
            })?;
            file.seek(SeekFrom::Start(offset)).wrap_err_with(|| {
                format!(
                    "本地文件定位到续传偏移失败：{} 偏移 {offset}（FTP 上传到 {remote}，{endpoint}）",
                    local.display()
                )
            })?;
            self.stream.resume_transfer(rest_offset).wrap_err_with(|| {
                format!(
                    "FTP 设置续传偏移失败：{offset}（上传 {} 到 {remote}，{endpoint}）",
                    local.display()
                )
            })?;
        }
        let mut transfer = self.stream.put_with_stream(&name).wrap_err_with(|| {
            format!(
                "FTP 开始续传上传失败：{name}（{} -> {remote}，偏移 {offset}，{endpoint}）",
                local.display()
            )
        })?;

        let mut buffer = vec![0u8; CHUNK_SIZE];
        loop {
            check_cancelled(cancel)?;
            let read = file.read(&mut buffer).wrap_err_with(|| {
                format!(
                    "读取本地文件失败：{}（FTP 续传上传到 {remote}，{endpoint}）",
                    local.display()
                )
            })?;
            if read == 0 {
                break;
            }
            transfer.write_all(&buffer[..read]).wrap_err_with(|| {
                format!(
                    "FTP 写入续传上传数据失败：{} -> {remote}（偏移 {offset}，{endpoint}）",
                    local.display()
                )
            })?;
            on_bytes(read as u64);
        }

        transfer.finish().wrap_err_with(|| {
            format!(
                "FTP 续传上传完成应答失败：{} -> {remote}（偏移 {offset}，{endpoint}）",
                local.display()
            )
        })?;
        Ok(())
    }

    /// Download `remote` to `local`, continuing after the `offset` bytes the
    /// local file already contains.
    ///
    /// The session is moved to the parent of `remote` with `CWD` and only the
    /// base name is passed to `RETR`. With `offset > 0` the local file must
    /// already be exactly `offset` bytes long; it is opened without truncation
    /// and seeked to the end of the existing prefix, and `REST offset` is
    /// requested through [`suppaftp::FtpStream::resume_transfer`] before the
    /// data connection is opened. With `offset == 0` the local file is
    /// created/truncated and no `REST` is sent.
    ///
    /// `on_bytes` reports only the bytes written by this call, never the
    /// skipped prefix. `cancel` is checked before the transfer starts and before
    /// every chunk; success requires
    /// [`suppaftp::TransferStream::finish`] to read the server's completion
    /// reply. A cancelled or failed transfer leaves whatever was already written
    /// in `local` and does not reuse the connection.
    pub async fn download_file_from(
        &mut self,
        remote: &str,
        local: &Path,
        offset: u64,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()> {
        check_cancelled(cancel)?;
        let endpoint = self.endpoint.clone();
        let (parent, name) = split_remote_file_path(remote)
            .wrap_err_with(|| format!("FTP 续传下载远程路径无效：{remote:?}（{endpoint}）"))?;

        // Prepare the local file before opening a data connection: a rejected
        // prefix must not leave a transfer dangling on the control connection.
        let mut file = if offset == 0 {
            File::create(local).wrap_err_with(|| {
                format!(
                    "创建本地文件失败：{}（FTP 下载 {remote}，{endpoint}）",
                    local.display()
                )
            })?
        } else {
            let mut file = OpenOptions::new()
                .write(true)
                .open(local)
                .wrap_err_with(|| {
                    format!(
                        "打开本地续传文件失败：{}（FTP 下载 {remote}，偏移 {offset}，{endpoint}）",
                        local.display()
                    )
                })?;
            let local_len = file
                .metadata()
                .wrap_err_with(|| {
                    format!(
                        "读取本地文件信息失败：{}（FTP 下载 {remote}，{endpoint}）",
                        local.display()
                    )
                })?
                .len();
            if local_len != offset {
                bail!(
                    "FTP 续传下载的本地前缀大小不符：{} 为 {local_len} 字节，期望 {offset} 字节（下载 {remote} 到 {}，{endpoint}）",
                    local.display(),
                    local.display()
                );
            }
            file.seek(SeekFrom::Start(offset)).wrap_err_with(|| {
                format!(
                    "本地文件定位到续传偏移失败：{} 偏移 {offset}（FTP 下载 {remote}，{endpoint}）",
                    local.display()
                )
            })?;
            file
        };

        self.stream.cwd(&parent).wrap_err_with(|| {
            format!(
                "FTP 切换下载父目录失败：{parent}（续传下载 {remote} 到 {}，偏移 {offset}，{endpoint}）",
                local.display()
            )
        })?;
        if offset > 0 {
            let rest_offset = usize::try_from(offset).wrap_err_with(|| {
                format!(
                    "FTP 续传下载偏移超出平台范围：{offset}（下载 {remote} 到 {}，{endpoint}）",
                    local.display()
                )
            })?;
            self.stream.resume_transfer(rest_offset).wrap_err_with(|| {
                format!(
                    "FTP 设置续传偏移失败：{offset}（下载 {remote} 到 {}，{endpoint}）",
                    local.display()
                )
            })?;
        }
        let mut transfer = self.stream.retr_as_stream(&name).wrap_err_with(|| {
            format!(
                "FTP 开始续传下载失败：{remote} -> {}（偏移 {offset}，{endpoint}）",
                local.display()
            )
        })?;

        let mut buffer = vec![0u8; CHUNK_SIZE];
        loop {
            check_cancelled(cancel)?;
            let read = transfer.read(&mut buffer).wrap_err_with(|| {
                format!(
                    "FTP 读取续传下载数据失败：{remote} -> {}（{endpoint}）",
                    local.display()
                )
            })?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read]).wrap_err_with(|| {
                format!(
                    "写入本地文件失败：{}（FTP 下载 {remote}，{endpoint}）",
                    local.display()
                )
            })?;
            on_bytes(read as u64);
        }

        transfer.finish().wrap_err_with(|| {
            format!(
                "FTP 续传下载完成应答失败：{remote} -> {}（偏移 {offset}，{endpoint}）",
                local.display()
            )
        })?;
        Ok(())
    }

    /// Compute the SHA-256 of the remote file as a lowercase hex string.
    ///
    /// The session is moved to the parent of `remote` with `CWD` and the file is
    /// streamed with `RETR`; the digest is updated in [`CHUNK_SIZE`] blocks and
    /// the result is only returned after
    /// [`suppaftp::TransferStream::finish`] read the server's completion reply,
    /// so a truncated transfer never produces a plausible-looking hash. `cancel`
    /// is checked before every block.
    pub async fn sha256_file(&mut self, remote: &str, cancel: &AtomicBool) -> Result<String> {
        check_cancelled(cancel)?;
        let endpoint = self.endpoint.clone();
        let (parent, name) = split_remote_file_path(remote).wrap_err_with(|| {
            format!("FTP 计算文件校验和失败：远程路径无效：{remote:?}（{endpoint}）")
        })?;

        self.stream.cwd(&parent).wrap_err_with(|| {
            format!("FTP 切换校验父目录失败：{parent}（计算 {remote} 的 SHA-256，{endpoint}）")
        })?;
        let mut transfer = self
            .stream
            .retr_as_stream(&name)
            .wrap_err_with(|| format!("FTP 开始读取校验数据失败：{remote}（{endpoint}）"))?;

        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; CHUNK_SIZE];
        loop {
            check_cancelled(cancel)?;
            let read = transfer
                .read(&mut buffer)
                .wrap_err_with(|| format!("FTP 读取校验数据失败：{remote}（{endpoint}）"))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }

        transfer
            .finish()
            .wrap_err_with(|| format!("FTP 校验读取完成应答失败：{remote}（{endpoint}）"))?;
        Ok(hex::encode(hasher.finalize()))
    }

    /// Whether a remote path exists, looked up in its parent listing.
    pub async fn path_exists(&mut self, remote: &str) -> Result<bool> {
        let endpoint = self.endpoint.clone();
        let (parent, name) = split_remote_file_path(remote)
            .wrap_err_with(|| format!("FTP 查询路径失败：{remote:?}（{endpoint}）"))?;
        let listing = self.list_dir(&parent).await?;
        Ok(listing.entries.iter().any(|entry| entry.name == name))
    }

    /// Create an empty directory under an existing parent.
    pub async fn create_dir(&mut self, remote: &str) -> Result<()> {
        let endpoint = self.endpoint.clone();
        let (parent, name) = split_remote_file_path(remote)
            .wrap_err_with(|| format!("FTP 创建目录路径无效：{remote:?}（{endpoint}）"))?;
        self.stream
            .cwd(&parent)
            .wrap_err_with(|| format!("FTP 切换创建目录父目录失败：{parent}（{endpoint}）"))?;
        self.stream
            .mkdir(&name)
            .wrap_err_with(|| format!("FTP 创建目录失败：{remote}（{endpoint}）"))
    }

    /// Delete a file, symlink, or directory tree.
    ///
    /// A path's type is read from its parent listing; symlinks are removed with
    /// `DELE` and never followed. There is no rollback on partial failure.
    pub async fn delete_path(&mut self, remote: &str) -> Result<()> {
        let endpoint = self.endpoint.clone();
        let (parent, name) = split_remote_file_path(remote)
            .wrap_err_with(|| format!("FTP 删除路径无效：{remote:?}（{endpoint}）"))?;
        let kind = self
            .entry_kind(&parent, &name)
            .await?
            .ok_or_else(|| color_eyre::eyre::eyre!("FTP 路径不存在：{remote}（{endpoint}）"))?;

        if kind == RemoteKind::Directory {
            let listing = self.list_dir(remote).await?;
            for entry in listing.entries {
                let child = join_remote(&listing.path, &entry.name);
                Box::pin(self.delete_path(&child)).await?;
            }
            self.stream
                .cwd(&parent)
                .wrap_err_with(|| format!("FTP 切换删除父目录失败：{parent}（{endpoint}）"))?;
            self.stream
                .rmdir(&name)
                .wrap_err_with(|| format!("FTP 删除目录失败：{remote}（{endpoint}）"))
        } else {
            self.stream
                .cwd(&parent)
                .wrap_err_with(|| format!("FTP 切换删除父目录失败：{parent}（{endpoint}）"))?;
            self.stream
                .rm(&name)
                .wrap_err_with(|| format!("FTP 删除文件失败：{remote}（{endpoint}）"))
        }
    }

    /// Rename or move a path within the same FTP server.
    pub async fn rename_path(&mut self, from: &str, to: &str) -> Result<()> {
        let endpoint = self.endpoint.clone();
        self.stream
            .rename(from, to)
            .wrap_err_with(|| format!("FTP 重命名失败：{endpoint} 从 {from} 到 {to}"))
    }

    /// Copy a file or directory tree within the same FTP server, via a local
    /// temporary file. Symlinks and special files are rejected; an existing
    /// destination is an error. There is no rollback on partial failure.
    pub async fn copy_path(&mut self, from: &str, to: &str) -> Result<()> {
        let endpoint = self.endpoint.clone();
        if self.path_exists(to).await? {
            bail!("FTP 目标已存在：{endpoint} 路径 {to}");
        }
        let (parent, name) = split_remote_file_path(from)
            .wrap_err_with(|| format!("FTP 复制路径无效：{from:?}（{endpoint}）"))?;
        let kind = self
            .entry_kind(&parent, &name)
            .await?
            .ok_or_else(|| color_eyre::eyre::eyre!("FTP 路径不存在：{from}（{endpoint}）"))?;

        match kind {
            RemoteKind::Directory => {
                let listing = self.list_dir(from).await?;
                self.ensure_dir(to).await?;
                for entry in listing.entries {
                    let child_from = join_remote(&listing.path, &entry.name);
                    let child_to = join_remote(to, &entry.name);
                    Box::pin(self.copy_path(&child_from, &child_to)).await?;
                }
                Ok(())
            }
            RemoteKind::File => {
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
            RemoteKind::Symlink | RemoteKind::Other => bail!(
                "FTP 不支持复制该类型：{endpoint} 路径 {from}（{}）",
                kind.label()
            ),
        }
    }

    /// Look up one entry's kind in a parent directory listing.
    async fn entry_kind(&mut self, parent: &str, name: &str) -> Result<Option<RemoteKind>> {
        let listing = self.list_dir(parent).await?;
        Ok(listing
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.kind))
    }
}

/// Check the cancellation flag, returning the stable cancellation message.
fn check_cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("{}", CANCELLED_MESSAGE);
    }
    Ok(())
}

/// Whether a `SIZE` failure means the remote file does not exist.
///
/// Common servers (ProFTPD, vsftpd, FileZilla Server, IIS) answer `550
/// FileUnavailable` for a missing path, which is the only reply treated as
/// "absent". A refused or unsupported `SIZE` (`500`/`502`/`504`), a transient
/// failure (`4xx`), and a broken control connection stay errors: reporting them
/// as `Ok(None)` would make the transfer engine restart a resumable transfer
/// from zero because the server was briefly unreachable or misconfigured.
fn is_missing_file_response(error: &FtpError) -> bool {
    matches!(
        error,
        FtpError::UnexpectedResponse(response) if response.status == Status::FileUnavailable
    )
}

/// Normalise a remote path for use as an FTP command argument.
///
/// Control characters are rejected: a CR/LF in a path would terminate the
/// command line and inject another FTP command. v0.1 does not support such
/// names (see the design document).
fn normalize_command_path(path: &str) -> Result<String> {
    if path.chars().any(char::is_control) {
        bail!("远程路径包含控制字符（v0.1 不支持）：{path:?}");
    }
    Ok(normalize_remote(path))
}

/// Target path for `ensure_dir`: `None` when the path is already satisfied
/// (`/` or the current directory).
fn ensure_dir_target(path: &str) -> Result<Option<String>> {
    let normalized = normalize_command_path(path)?;
    if normalized == "/" || normalized == "." {
        return Ok(None);
    }
    Ok(Some(normalized))
}

/// Split a remote file path into its parent directory and base name.
///
/// The parent is `"."` for a bare relative name and `"/"` for a name directly
/// under the root. Paths that normalise to `/` or `.` have no file name and are
/// rejected.
fn split_remote_file_path(path: &str) -> Result<(String, String)> {
    let normalized = normalize_command_path(path)?;
    if normalized == "/" || normalized == "." {
        bail!("远程文件路径缺少文件名：{path:?}");
    }

    let (parent, name) = match normalized.rsplit_once('/') {
        Some(("", name)) => ("/".to_owned(), name.to_owned()),
        Some((parent, name)) => (parent.to_owned(), name.to_owned()),
        None => (".".to_owned(), normalized.clone()),
    };
    if name.is_empty() {
        bail!("远程文件路径缺少文件名：{path:?}");
    }
    Ok((parent, name))
}

/// Convert a suppaftp listing entry to the protocol-agnostic entry.
fn entry_from_parsed(file: &ListFile) -> RemoteEntry {
    let kind = if file.is_directory() {
        RemoteKind::Directory
    } else if file.is_symlink() {
        RemoteKind::Symlink
    } else if file.is_file() {
        RemoteKind::File
    } else {
        RemoteKind::Other
    };
    let size = if kind == RemoteKind::Directory {
        0
    } else {
        file.size() as u64
    };
    RemoteEntry::new(file.name(), kind, size)
}

/// Whether a listing entry is one of the synthetic `.` / `..` entries.
fn is_dot_entry(name: &str) -> bool {
    name == "." || name == ".."
}

/// Truncate a raw listing line for inclusion in an error message, on a
/// character boundary.
fn summarize_raw_line(line: &str) -> String {
    let mut preview: String = line.chars().take(RAW_LINE_LIMIT).collect();
    if line.chars().count() > RAW_LINE_LIMIT {
        preview.push('…');
    }
    preview
}

/// `MLSD` type values used by common UNIX servers for symbolic links.
fn is_mlsd_symlink_type(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("os.unix=slink") || lower.starts_with("os.unix=symlink")
}

/// Rewrite the `type=OS.unix=slink:*` fact into `type=link` so suppaftp's
/// [`ListParser::parse_mlsd`] accepts it (it recognises only `dir`, `cdir`,
/// `pdir`, `file`, and `link`). Everything else, including the pathname, is kept
/// verbatim. Lines that need no rewrite are returned unchanged.
fn sanitize_mlsd_line(line: &str) -> Cow<'_, str> {
    // A leading space means the line has no facts (RFC 3659); leave it alone.
    if line.starts_with(' ') {
        return Cow::Borrowed(line);
    }
    let Some(separator) = line.find("; ") else {
        return Cow::Borrowed(line);
    };
    let facts = &line[..=separator];
    let name = &line[separator + 2..];

    let mut rewritten = String::with_capacity(line.len());
    let mut changed = false;
    for fact in facts.split(';') {
        if fact.is_empty() {
            continue;
        }
        let (key, value) = fact.split_once('=').unwrap_or((fact, ""));
        if key.eq_ignore_ascii_case("type") && is_mlsd_symlink_type(value) {
            rewritten.push_str("type=link;");
            changed = true;
        } else {
            rewritten.push_str(fact);
            rewritten.push(';');
        }
    }
    if !changed {
        return Cow::Borrowed(line);
    }
    rewritten.push(' ');
    rewritten.push_str(name);
    Cow::Owned(rewritten)
}

/// Parse `MLSD` output lines. Every line must parse; on failure the error
/// includes the (possibly truncated) raw line.
fn parse_mlsd_entries<S: AsRef<str>>(lines: &[S]) -> Result<Vec<RemoteEntry>> {
    let mut entries = Vec::with_capacity(lines.len());
    for raw in lines {
        let line = raw.as_ref();
        let sanitized = sanitize_mlsd_line(line);
        match ListParser::parse_mlsd(sanitized.as_ref()) {
            Ok(file) => {
                if !is_dot_entry(file.name()) {
                    entries.push(entry_from_parsed(&file));
                }
            }
            Err(error) => {
                bail!(
                    "无法解析 FTP MLSD 行（{error}）：{:?}",
                    summarize_raw_line(line)
                );
            }
        }
    }
    Ok(entries)
}

/// Parse `LIST` output lines, trying POSIX then DOS format for each line. Every
/// line must parse; on failure the error includes the (possibly truncated) raw
/// line.
fn parse_list_entries<S: AsRef<str>>(lines: &[S]) -> Result<Vec<RemoteEntry>> {
    let mut entries = Vec::with_capacity(lines.len());
    for raw in lines {
        let line = raw.as_ref();
        match ListParser::parse_posix(line).or_else(|_| ListParser::parse_dos(line)) {
            Ok(file) => {
                if !is_dot_entry(file.name()) {
                    entries.push(entry_from_parsed(&file));
                }
            }
            Err(error) => {
                bail!(
                    "无法解析 FTP LIST 行（{error}）：{:?}",
                    summarize_raw_line(line)
                );
            }
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mlsd_entries_and_filters_dot_entries() {
        let lines = [
            "type=dir;modify=20201019151930;UNIX.mode=0755;UNIX.uid=1000;UNIX.gid=1000; pub",
            "type=file;size=1234;modify=20240102030405; readme.txt",
            "type=cdir;modify=20240102030405; .",
            "type=pdir;modify=20240102030405; ..",
        ];
        let entries = parse_mlsd_entries(&lines).unwrap();
        assert_eq!(
            entries,
            vec![
                RemoteEntry::new("pub", RemoteKind::Directory, 0),
                RemoteEntry::new("readme.txt", RemoteKind::File, 1234),
            ]
        );
    }

    #[test]
    fn parses_unix_symlink_mlsd_entries() {
        let lines = [
            "type=OS.unix=slink:/srv/app/current;size=12;modify=20240102030405; current",
            "type=OS.unix=slink:target;size=4;modify=20240102030405; other link",
            "type=OS.unix=symlink:target;size=4; link2",
        ];
        let entries = parse_mlsd_entries(&lines).unwrap();
        assert_eq!(
            entries,
            vec![
                RemoteEntry::new("current", RemoteKind::Symlink, 12),
                RemoteEntry::new("other link", RemoteKind::Symlink, 4),
                RemoteEntry::new("link2", RemoteKind::Symlink, 4),
            ]
        );
    }

    #[test]
    fn mlsd_sanitizer_only_rewrites_symlink_facts() {
        let line = "type=OS.unix=slink:target;size=4;modify=20240102030405; link";
        let sanitized = sanitize_mlsd_line(line);
        assert_eq!(
            sanitized.as_ref(),
            "type=link;size=4;modify=20240102030405; link"
        );
        let plain = "type=file;size=1; x";
        assert!(matches!(sanitize_mlsd_line(plain), Cow::Borrowed(_)));
        // A symlink target that happens to contain the marker is not in the facts.
        let name_only = "type=file;size=1; type=OS.unix=slink:x";
        assert!(matches!(sanitize_mlsd_line(name_only), Cow::Borrowed(_)));
    }

    #[test]
    fn mlsd_keeps_spaces_and_semicolons_in_names() {
        let entries = parse_mlsd_entries(&["type=file;size=5; a; b.txt"]).unwrap();
        assert_eq!(
            entries,
            vec![RemoteEntry::new("a; b.txt", RemoteKind::File, 5)]
        );
    }

    #[test]
    fn mlsd_parse_failure_reports_raw_line() {
        let bad_type = "type=bogus;size=1; mystery";
        let error = parse_mlsd_entries(&[bad_type]).unwrap_err().to_string();
        assert!(
            error.contains(bad_type),
            "error should include raw line: {error}"
        );

        let bad_size = "type=file;size=abc; big";
        let error = parse_mlsd_entries(&[bad_size]).unwrap_err().to_string();
        assert!(
            error.contains(bad_size),
            "error should include raw line: {error}"
        );
    }

    #[test]
    fn parses_posix_list_entries_and_filters_dot_entries() {
        let lines = [
            "-rw-r--r-- 1 user group 1234 Nov 5 13:46 example.txt",
            "drwxr-xr-x 2 user group 4096 Nov 5 13:46 docs",
            "lrwxrwxrwx 1 user group 9 Nov 5 13:46 link -> docs",
            "drwxr-xr-x 5 user group 4096 Nov 5 13:46 name with spaces",
            "drwxr-xr-x 2 user group 4096 Nov 5 13:46 .",
            "drwxr-xr-x 2 user group 4096 Nov 5 13:46 ..",
        ];
        let entries = parse_list_entries(&lines).unwrap();
        assert_eq!(
            entries,
            vec![
                RemoteEntry::new("example.txt", RemoteKind::File, 1234),
                RemoteEntry::new("docs", RemoteKind::Directory, 0),
                RemoteEntry::new("link", RemoteKind::Symlink, 9),
                RemoteEntry::new("name with spaces", RemoteKind::Directory, 0),
            ]
        );
    }

    #[test]
    fn parses_posix_list_entries_with_year_dates() {
        let entries =
            parse_list_entries(&["-rw-r--r-- 1 user group 42 Jan 10 2020 old.txt"]).unwrap();
        assert_eq!(
            entries,
            vec![RemoteEntry::new("old.txt", RemoteKind::File, 42)]
        );
    }

    #[test]
    fn parses_dos_list_entries_and_filters_dot_entries() {
        let lines = [
            "10-19-20  03:19PM       <DIR>          pub",
            "04-08-14  03:09PM               403   readme.txt",
            "10-19-20  03:19PM       <DIR>          .",
            "10-19-20  03:19PM       <DIR>          ..",
            "04-08-14  03:09PM             1,024   big file.bin",
        ];
        let entries = parse_list_entries(&lines).unwrap();
        assert_eq!(
            entries,
            vec![
                RemoteEntry::new("pub", RemoteKind::Directory, 0),
                RemoteEntry::new("readme.txt", RemoteKind::File, 403),
                RemoteEntry::new("big file.bin", RemoteKind::File, 1024),
            ]
        );
    }

    #[test]
    fn list_parser_tries_posix_then_dos_per_line() {
        let lines = [
            "-rw-r--r-- 1 user group 7 Nov 5 13:46 posix.txt",
            "04-08-14  03:09PM               9   dos.txt",
        ];
        let entries = parse_list_entries(&lines).unwrap();
        assert_eq!(
            entries,
            vec![
                RemoteEntry::new("posix.txt", RemoteKind::File, 7),
                RemoteEntry::new("dos.txt", RemoteKind::File, 9),
            ]
        );
    }

    #[test]
    fn list_parse_failure_reports_raw_line() {
        let bad = "garbage that is not a listing line";
        let error = parse_list_entries(&[bad]).unwrap_err().to_string();
        assert!(
            error.contains(bad),
            "error should include raw line: {error}"
        );
    }

    #[test]
    fn long_raw_lines_are_truncated_in_errors() {
        let long = format!("garbage {}", "x".repeat(400));
        let preview = summarize_raw_line(&long);
        assert!(preview.ends_with('…'));
        assert!(preview.chars().count() <= RAW_LINE_LIMIT + 1);

        let error = parse_list_entries(&[long.as_str()])
            .unwrap_err()
            .to_string();
        assert!(error.contains("garbage xxx"));
        assert!(error.contains('…'));
        assert!(!error.contains(&"x".repeat(RAW_LINE_LIMIT + 10)));

        let short = "-rw-r--r-- 1 user group 1 Nov 5 13:46 a.txt";
        assert_eq!(summarize_raw_line(short), short);
    }

    #[test]
    fn splits_remote_file_paths_into_parent_and_basename() {
        assert_eq!(
            split_remote_file_path("/srv/app/file.txt").unwrap(),
            ("/srv/app".to_owned(), "file.txt".to_owned())
        );
        assert_eq!(
            split_remote_file_path("/file.txt").unwrap(),
            ("/".to_owned(), "file.txt".to_owned())
        );
        assert_eq!(
            split_remote_file_path("file.txt").unwrap(),
            (".".to_owned(), "file.txt".to_owned())
        );
        assert_eq!(
            split_remote_file_path("dir/file.txt").unwrap(),
            ("dir".to_owned(), "file.txt".to_owned())
        );
        assert_eq!(
            split_remote_file_path("/srv/app//nested/../file name.txt").unwrap(),
            ("/srv/app".to_owned(), "file name.txt".to_owned())
        );
        assert_eq!(
            split_remote_file_path("/srv/目录/文件.txt").unwrap(),
            ("/srv/目录".to_owned(), "文件.txt".to_owned())
        );
        assert_eq!(
            split_remote_file_path("/srv/app/").unwrap(),
            ("/srv".to_owned(), "app".to_owned())
        );
    }

    #[test]
    fn rejects_remote_file_paths_without_a_file_name() {
        for bad in ["", "/", ".", "..", "/..", "/a/..", "/a/../", "a/.."] {
            assert!(
                split_remote_file_path(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
        for bad in ["/a/b\nc", "/a/b\0c", "/a/b\rc", "/a/b\x01c"] {
            assert!(
                split_remote_file_path(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn ensure_dir_skips_root_and_current_directory() {
        assert_eq!(ensure_dir_target("/").unwrap(), None);
        assert_eq!(ensure_dir_target(".").unwrap(), None);
        assert_eq!(ensure_dir_target("").unwrap(), None);
        assert_eq!(ensure_dir_target("//").unwrap(), None);
        assert_eq!(
            ensure_dir_target("newdir/").unwrap(),
            Some("newdir".to_owned())
        );
        assert_eq!(
            ensure_dir_target("/srv/app/../newdir").unwrap(),
            Some("/srv/newdir".to_owned())
        );
        assert!(ensure_dir_target("bad\nname").is_err());
        assert!(ensure_dir_target("bad\x7fname").is_err());
    }

    #[test]
    fn command_paths_reject_control_characters() {
        assert!(normalize_command_path("/srv/app").is_ok());
        assert!(normalize_command_path("/srv/目录").is_ok());
        for bad in ["/a\rb", "/a\nb", "/a\0b", "/a\tb"] {
            assert!(
                normalize_command_path(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn cancellation_returns_stable_message() {
        let cancel = AtomicBool::new(false);
        assert!(check_cancelled(&cancel).is_ok());
        cancel.store(true, Ordering::Relaxed);
        let error = check_cancelled(&cancel).unwrap_err();
        assert_eq!(error.to_string(), CANCELLED_MESSAGE);
    }

    #[test]
    fn size_file_unavailable_is_a_missing_file() {
        let missing = FtpError::UnexpectedResponse(suppaftp::types::Response {
            status: Status::FileUnavailable,
            body: b"550 No such file or directory".to_vec(),
        });
        assert!(is_missing_file_response(&missing));
    }

    #[test]
    fn size_failures_other_than_file_unavailable_stay_errors() {
        // A refused/unsupported SIZE, a transient failure, or a broken control
        // connection must never be reported as "the file does not exist".
        for status in [
            Status::RequestFileActionIgnored,
            Status::ActionAborted,
            Status::BadCommand,
            Status::NotImplemented,
            Status::NotImplementedParameter,
            Status::TransferAborted,
            Status::NotLoggedIn,
            Status::BadFilename,
            Status::Unknown,
        ] {
            let refused = FtpError::UnexpectedResponse(suppaftp::types::Response {
                status,
                body: format!("{} refused", status.code()).into_bytes(),
            });
            assert!(
                !is_missing_file_response(&refused),
                "{status:?} must stay an error"
            );
        }

        let connection = FtpError::ConnectionError(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "read timed out",
        ));
        assert!(!is_missing_file_response(&connection));
        assert!(!is_missing_file_response(&FtpError::BadResponse));
    }
}
