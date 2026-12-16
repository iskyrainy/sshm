//! Opt-in protocol smoke tests against real SFTP/FTP servers.
//!
//! These tests are ignored by default. Set the environment variables below and
//! run `make smoke` (or `cargo test --test protocol_smoke -- --ignored`):
//!
//! ```text
//! SSHM_SMOKE_SFTP_HOST=127.0.0.1
//! SSHM_SMOKE_SFTP_PORT=22222
//! SSHM_SMOKE_SFTP_USER=test
//! SSHM_SMOKE_SFTP_PASSWORD=test
//! SSHM_SMOKE_FTP_HOST=127.0.0.1
//! SSHM_SMOKE_FTP_PORT=21212
//! SSHM_SMOKE_FTP_USER=test
//! SSHM_SMOKE_FTP_PASSWORD=test
//! ```
//!
//! The tests exercise the real protocol backends (connect, TOFU known_hosts for
//! SFTP, directory creation, file size, upload, offset resume, SHA-256, listing,
//! download, cancellation) against the configured test servers. Directory
//! recursion and the TUI itself are covered by the unit tests and were verified
//! with the tmux smoke procedure in `docs/development.md`.

use std::{
    env, fs,
    path::PathBuf,
    sync::atomic::AtomicBool,
    time::{SystemTime, UNIX_EPOCH},
};

use color_eyre::eyre::{Result, eyre};
use sha2::{Digest, Sha256};
use sshm::{
    config::{ConnType, Connection},
    remote::{RemoteClient, join_remote},
};

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn required_env(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| {
        panic!("缺少环境变量 {name}；协议冒烟测试需要本地 SFTP/FTP 测试服务器，详见 docs/development.md")
    })
}

fn env_connection(prefix: &str, conn_type: ConnType) -> Connection {
    let host = required_env(&format!("{prefix}_HOST"));
    let port_text = required_env(&format!("{prefix}_PORT"));
    let port = port_text
        .parse::<u16>()
        .unwrap_or_else(|_| panic!("{prefix}_PORT 不是合法端口：{port_text}"));
    let user = required_env(&format!("{prefix}_USER"));
    let pwd = required_env(&format!("{prefix}_PASSWORD"));
    Connection::new(
        conn_type,
        format!("smoke-{}", conn_type.label()),
        host,
        port,
        user,
        pwd,
    )
}

fn unique_directory_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("sshm-smoke-{}-{nanos}", std::process::id())
}

async fn roundtrip(prefix: &str, conn_type: ConnType) -> Result<()> {
    let connection = env_connection(prefix, conn_type);
    let temp = tempfile::tempdir()?;
    // A fresh known_hosts file forces the SFTP backend through its TOFU path.
    // FTP ignores this path.
    let known_hosts: PathBuf = temp.path().join("known_hosts");

    let mut client = RemoteClient::connect(&connection, &known_hosts).await?;
    let initial = client.list_dir(".").await?;
    let base = join_remote(&initial.path, &unique_directory_name());
    client.ensure_dir(&base).await?;

    let payload: Vec<u8> = (0..200_000_u32).map(|value| (value % 251) as u8).collect();
    let local_upload = temp.path().join("upload.bin");
    fs::write(&local_upload, &payload)?;
    let remote_file = join_remote(&base, "payload.bin");
    let expected_hash = sha256_hex(&payload);

    let cancel = AtomicBool::new(false);
    let mut uploaded = 0_u64;
    client
        .upload_file(&local_upload, &remote_file, &cancel, &mut |bytes| {
            uploaded += bytes
        })
        .await?;
    assert_eq!(uploaded, payload.len() as u64);
    assert!(known_hosts.exists() || conn_type != ConnType::Sftp);
    assert_eq!(
        client.file_size(&remote_file).await?,
        Some(payload.len() as u64),
        "file_size must report the uploaded length"
    );
    assert_eq!(
        client.sha256_file(&remote_file, &cancel).await?,
        expected_hash
    );
    assert_eq!(
        client.file_size(&join_remote(&base, "missing.bin")).await?,
        None,
        "file_size must report missing files as None"
    );

    let listing = client.list_dir(&base).await?;
    let entry = listing
        .entries
        .iter()
        .find(|entry| entry.name == "payload.bin")
        .ok_or_else(|| eyre!("上传后的 payload.bin 未出现在 {base} 的列表中"))?;
    assert_eq!(entry.size, payload.len() as u64);

    let local_download = temp.path().join("download.bin");
    let mut downloaded = 0_u64;
    client
        .download_file(&remote_file, &local_download, &cancel, &mut |bytes| {
            downloaded += bytes
        })
        .await?;
    assert_eq!(downloaded, payload.len() as u64);
    assert_eq!(fs::read(&local_download)?, payload);

    // Resumable upload: seed a remote prefix, then continue from that offset.
    let prefix_len = 100_000;
    let local_prefix = temp.path().join("prefix.bin");
    fs::write(&local_prefix, &payload[..prefix_len])?;
    let remote_resumed_upload = join_remote(&base, "resume-upload.bin");
    let mut prefix_written = 0_u64;
    client
        .upload_file_from(
            &local_prefix,
            &remote_resumed_upload,
            0,
            &cancel,
            &mut |bytes| prefix_written += bytes,
        )
        .await?;
    assert_eq!(prefix_written, prefix_len as u64);
    assert_eq!(
        client.file_size(&remote_resumed_upload).await?,
        Some(prefix_len as u64)
    );
    let mut resumed_uploaded = 0_u64;
    client
        .upload_file_from(
            &local_upload,
            &remote_resumed_upload,
            prefix_len as u64,
            &cancel,
            &mut |bytes| resumed_uploaded += bytes,
        )
        .await?;
    assert_eq!(
        resumed_uploaded,
        payload.len() as u64 - prefix_len as u64,
        "resume on_bytes must only count new bytes"
    );
    assert_eq!(
        client.file_size(&remote_resumed_upload).await?,
        Some(payload.len() as u64)
    );
    assert_eq!(
        client.sha256_file(&remote_resumed_upload, &cancel).await?,
        expected_hash
    );

    // Resumable download: preserve a local prefix and continue from the offset.
    let local_resumed = temp.path().join("resume-download.bin");
    fs::write(&local_resumed, &payload[..prefix_len])?;
    let mut resumed_downloaded = 0_u64;
    client
        .download_file_from(
            &remote_file,
            &local_resumed,
            prefix_len as u64,
            &cancel,
            &mut |bytes| resumed_downloaded += bytes,
        )
        .await?;
    assert_eq!(resumed_downloaded, payload.len() as u64 - prefix_len as u64);
    assert_eq!(fs::read(&local_resumed)?, payload);

    // A cancellation flag set before the call must prevent the transfer and
    // leave no local output for the download side.
    let cancelled = AtomicBool::new(true);
    let prevented = temp.path().join("cancelled.bin");
    let result = client
        .download_file(&remote_file, &prevented, &cancelled, &mut |_| {})
        .await;
    assert!(result.is_err(), "cancelled download must report an error");
    assert!(
        !prevented.exists(),
        "cancelled download must not create {prevented:?}"
    );

    Ok(())
}

#[tokio::test]
#[ignore = "needs local SFTP test server and SSHM_SMOKE_SFTP_* env vars"]
async fn sftp_roundtrip_real_server() -> Result<()> {
    roundtrip("SSHM_SMOKE_SFTP", ConnType::Sftp).await
}

#[tokio::test]
#[ignore = "needs local FTP test server and SSHM_SMOKE_FTP_* env vars"]
async fn ftp_roundtrip_real_server() -> Result<()> {
    roundtrip("SSHM_SMOKE_FTP", ConnType::Ftp).await
}
