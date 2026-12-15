//! 传输引擎、受控并行队列与文件级续传/校验。
//!
//! 每个传输任务由“计划 + 执行”两部分组成。`TransferManager` 启动 `parallelism` 个
//! 名为 `sshm-transfer-N` 的后台 worker 线程（默认 4，范围 1–16）；它们共享一个 FIFO
//! 任务队列（`Mutex<VecDeque<WorkerJob>>` + `Condvar` + `shutdown` 标志），任一空闲
//! worker 领取任务后执行，并为该任务创建独立的 current-thread Tokio runtime 与
//! [`RemoteClient`] 连接。UI 线程只通过 [`TransferManager`] 入队、请求取消并调用
//! [`TransferManager::poll`] 排空事件；[`TransferManager`] 负责把 worker 事件同步到
//! [`TransferJobView`]。
//!
//! 取消是协作式的：manager 置位共享的 `AtomicBool` 标志，计划与执行在检查点（目录
//! 列表、目录创建、每个文件、每个 64 KiB 块、每块哈希读取）观察该标志。任何步骤失败时
//! 若取消标志已置位，任务以 [`TransferStatus::Cancelled`] 而不是
//! [`TransferStatus::Failed`] 结束。
//!
//! 执行阶段受 [`TransferOptions`] 控制：`resume` 根据目标已有大小从偏移继续或跳过完整
//! 文件；`verify` 在拷贝/跳过后比较源与目标的 SHA-256。续传、校验与并行数均由调用方
//! 通过选项传入，本模块不读取配置文件。详细状态机见 `docs/system-design.md` 第 5.3、
//! 5.4、6.4、7、8 节。

use std::{
    collections::VecDeque,
    fmt, fs,
    future::Future,
    io::{self, Read},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use color_eyre::eyre::{Report, Result, WrapErr, bail};
use sha2::{Digest, Sha256};

use crate::{
    config::{ConnType, Connection, known_hosts_path},
    remote::{
        CANCELLED_MESSAGE, RemoteClient, RemoteKind, RemoteListing, is_safe_component, join_remote,
        normalize_remote,
    },
};

/// 后台传输 worker 线程名前缀。
const WORKER_NAME: &str = "sshm-transfer";
/// worker 意外退出时，所有未结束任务使用的错误文本。
const WORKER_EXITED_ERROR: &str = "传输线程已退出";
/// 进度事件的最小发送间隔（约 100 ms）。
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// 并行 worker 数下限。
const MIN_PARALLELISM: usize = 1;
/// 并行 worker 数上限（与配置校验一致）。
const MAX_PARALLELISM: usize = 16;
/// 本地 SHA-256 读取分块大小。
const HASH_CHUNK_SIZE: usize = 64 * 1024;

/// 传输方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    /// 本地 → 远程。
    Upload,
    /// 远程 → 本地。
    Download,
}

impl TransferDirection {
    /// 界面显示用的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            TransferDirection::Upload => "上传",
            TransferDirection::Download => "下载",
        }
    }
}

/// 传输引擎的运行时选项（由 App 根据配置传入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferOptions {
    /// 并行 worker 数，合法范围 1..=16。
    pub parallelism: usize,
    /// 文件拷贝/跳过后是否比较源与目标的 SHA-256。
    pub verify: bool,
    /// 是否利用目标已有前缀续传，以及跳过已有完整大小的目标。
    pub resume: bool,
}

impl Default for TransferOptions {
    fn default() -> Self {
        Self {
            parallelism: 4,
            verify: true,
            resume: true,
        }
    }
}

/// 一个传输任务在队列/界面中的状态。
///
/// 正常顺序为 `Queued → Connecting → Preparing → Running → Completed/Failed`；
/// 用户取消后进入 `Cancelling`，由 worker 在下一个检查点转入 `Cancelled`。
/// `Completed`、`Failed`、`Cancelled` 为终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferStatus {
    /// 已入队，等待 worker 取出。
    Queued,
    /// 正在建立独立连接。
    Connecting,
    /// 连接成功，正在统计文件、构造计划（下载还会递归列出远程目录）。
    Preparing,
    /// 计划完成，正在拷贝数据。
    Running,
    /// 用户已请求取消，worker 尚未到达检查点。
    Cancelling,
    /// 全部内容传输成功。
    Completed,
    /// 连接、计划或拷贝失败；错误文本保存在视图中。
    Failed,
    /// 已按取消请求终止。
    Cancelled,
}

impl TransferStatus {
    /// 界面显示用的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            TransferStatus::Queued => "排队",
            TransferStatus::Connecting => "连接中",
            TransferStatus::Preparing => "准备中",
            TransferStatus::Running => "运行中",
            TransferStatus::Cancelling => "取消中",
            TransferStatus::Completed => "已完成",
            TransferStatus::Failed => "失败",
            TransferStatus::Cancelled => "已取消",
        }
    }

    /// 是否为终态。终态任务不会再接收 worker 事件，也不可取消。
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TransferStatus::Completed | TransferStatus::Failed | TransferStatus::Cancelled
        )
    }
}

/// 入队一个传输任务所需的全部信息（由 App 在确认对话框中生成）。
///
/// `Debug` 输出会隐藏连接密码，便于诊断时安全打印。
#[derive(Clone, PartialEq, Eq)]
pub enum TransferRequest {
    /// 上传本地文件或目录到远程 `target_dir/name`。
    Upload {
        /// 连接配置（含密码，仅传给 worker，不用于显示/错误文本）。
        connection: Connection,
        /// 本地源路径；实际类型由文件系统元数据决定，不使用 `is_dir`。
        local: PathBuf,
        /// 远程目标名称，必须是安全的单个路径组件。
        name: String,
        /// 仅用于确认/展示；计划以上传源的真实类型为准。
        is_dir: bool,
        /// 远程目标父目录。
        target_dir: String,
    },
    /// 从远程 `remote` 下载到本地 `target_dir/name`。
    Download {
        /// 连接配置（含密码，仅传给 worker，不用于显示/错误文本）。
        connection: Connection,
        /// 顶层远程路径，单文件下载时直接使用；目录下载时作为根目录列出。
        remote: String,
        /// 本地目标名称，必须是安全的单个路径组件。
        name: String,
        /// 顶层是否为目录；由请求给定，目录时递归列出远程内容。
        is_dir: bool,
        /// 顶层为文件时的大小（用于进度统计）；目录时忽略。
        size: u64,
        /// 本地目标父目录。
        target_dir: PathBuf,
    },
}

impl fmt::Debug for TransferRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransferRequest::Upload {
                connection,
                local,
                name,
                is_dir,
                target_dir,
            } => f
                .debug_struct("Upload")
                .field("connection", &RedactedConnection(connection))
                .field("local", local)
                .field("name", name)
                .field("is_dir", is_dir)
                .field("target_dir", target_dir)
                .finish(),
            TransferRequest::Download {
                connection,
                remote,
                name,
                is_dir,
                size,
                target_dir,
            } => f
                .debug_struct("Download")
                .field("connection", &RedactedConnection(connection))
                .field("remote", remote)
                .field("name", name)
                .field("is_dir", is_dir)
                .field("size", size)
                .field("target_dir", target_dir)
                .finish(),
        }
    }
}

/// 打印连接信息时隐藏密码的包装类型（仅用于 `Debug`）。
struct RedactedConnection<'a>(&'a Connection);

impl fmt::Debug for RedactedConnection<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("conn_type", &self.0.conn_type)
            .field("name", &self.0.name)
            .field("host", &self.0.host)
            .field("port", &self.0.port)
            .field("user", &self.0.user)
            .field("pwd", &"<redacted>")
            .finish()
    }
}

/// 任务在界面上的只读视图。`TransferManager` 根据 worker 事件同步这些字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferJobView {
    /// 任务编号，从 1 开始递增。
    pub id: u64,
    /// 传输方向。
    pub direction: TransferDirection,
    /// 顶层文件/目录名称（即请求中的 `name`）。
    pub name: String,
    /// 目标路径：上传为 `join_remote(target_dir, name)`，下载为 `target_dir.join(name)` 的展示文本。
    pub target: String,
    /// 当前状态。
    pub status: TransferStatus,
    /// 已传输字节数。
    pub bytes_done: u64,
    /// 计划统计的总字节数（`Started` 之后有效）。
    pub bytes_total: u64,
    /// 已完成文件数。
    pub files_done: u64,
    /// 计划统计的总文件数（`Started` 之后有效）。
    pub files_total: u64,
    /// 正在处理的文件（相对传输根的路径）；空闲或终态时为 `None`。
    pub current_file: Option<String>,
    /// 失败原因（成功、取消或进行中时为 `None`）。
    pub error: Option<String>,
}

impl TransferJobView {
    /// 进度百分比（0–100），只用于显示。
    ///
    /// 规则：总字节 > 0 时按字节；否则总文件 > 0 时按文件；否则（空目录或 0 字节任务）
    /// 在 [`TransferStatus::Running`] 或 [`TransferStatus::Completed`] 时返回 100，
    /// 其余阶段返回 0。结果始终被限制在 0..=100；当前实现总是返回 `Some`，`Option`
    /// 仅为保持公开签名。
    pub fn percent(&self) -> Option<u8> {
        let percent = if self.bytes_total > 0 {
            scaled_percent(self.bytes_done, self.bytes_total)
        } else if self.files_total > 0 {
            scaled_percent(self.files_done, self.files_total)
        } else if matches!(
            self.status,
            TransferStatus::Running | TransferStatus::Completed
        ) {
            100
        } else {
            0
        };
        Some(percent)
    }
}

/// 计算 `done / total * 100`，用 `u128` 避免溢出并按 100 截断。
fn scaled_percent(done: u64, total: u64) -> u8 {
    if total == 0 {
        return 0;
    }
    let scaled = u128::from(done) * 100 / u128::from(total);
    u8::try_from(scaled.min(100)).unwrap_or(100)
}

/// worker 发给 [`TransferManager`] 的任务事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferEvent {
    /// 即将建立连接（worker 已取出任务）。
    Connecting(u64),
    /// 连接成功，开始构造计划。
    Preparing(u64),
    /// 计划完成，开始执行；带总计用于初始化进度。
    Started {
        /// 任务编号。
        id: u64,
        /// 计划总字节数。
        total_bytes: u64,
        /// 计划总文件数。
        total_files: u64,
    },
    /// 进度更新（约 100 ms 节流）。
    Progress {
        /// 任务编号。
        id: u64,
        /// 已传输字节数。
        done_bytes: u64,
        /// 已完成文件数。
        done_files: u64,
        /// 当前文件（相对传输根）。
        current_file: String,
    },
    /// 全部成功。
    Finished(u64),
    /// 失败，附带可读错误（不含密码）。
    Failed {
        /// 任务编号。
        id: u64,
        /// 失败原因。
        error: String,
    },
    /// 已取消。
    Cancelled(u64),
}

impl TransferEvent {
    /// 事件所属任务编号。
    pub fn id(&self) -> u64 {
        match self {
            TransferEvent::Connecting(id)
            | TransferEvent::Preparing(id)
            | TransferEvent::Finished(id)
            | TransferEvent::Cancelled(id) => *id,
            TransferEvent::Started { id, .. }
            | TransferEvent::Progress { id, .. }
            | TransferEvent::Failed { id, .. } => *id,
        }
    }

    /// 是否为终态事件（`Finished` / `Failed` / `Cancelled`）。
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            TransferEvent::Finished(_) | TransferEvent::Failed { .. } | TransferEvent::Cancelled(_)
        )
    }
}

/// 给 worker 线程的任务描述。
struct WorkerJob {
    id: u64,
    request: TransferRequest,
    cancel: Arc<AtomicBool>,
    options: TransferOptions,
}

/// 上传计划中的一个文件。
#[derive(Debug, PartialEq, Eq)]
struct UploadFile {
    local: PathBuf,
    remote: String,
    size: u64,
}

/// 下载计划中的一个文件。
#[derive(Debug, PartialEq, Eq)]
struct DownloadFile {
    remote: String,
    local: PathBuf,
    size: u64,
}

/// 上传计划：先在远程创建目录，再逐个上传文件。
#[derive(Debug, PartialEq, Eq)]
struct UploadPlan {
    /// 先于所有目录创建的目标父目录（已规范化）。
    base_dir: String,
    /// 顶层目标远程路径 `join_remote(base_dir, name)`。
    root_remote: String,
    /// 顶层名称，用于单文件任务的当前文件显示。
    root_name: String,
    /// 需要创建的远程目录，按父→子顺序；目录任务包含顶层目标目录。
    dirs: Vec<String>,
    /// 需要上传的文件。
    files: Vec<UploadFile>,
    /// 计划总字节数。
    total_bytes: u64,
    /// 计划总文件数。
    total_files: u64,
}

/// 下载计划：先在本地创建目录，再逐个下载文件。
#[derive(Debug, PartialEq, Eq)]
struct DownloadPlan {
    /// 请求中的本地目标父目录。
    target_dir: PathBuf,
    /// 顶层本地路径 `target_dir/name`。
    root_local: PathBuf,
    /// 顶层名称，用于单文件任务的当前文件显示。
    root_name: String,
    /// 需要创建的本地目录，按父→子顺序；目录任务包含顶层目标目录。
    dirs: Vec<PathBuf>,
    /// 需要下载的文件。
    files: Vec<DownloadFile>,
    /// 计划总字节数。
    total_bytes: u64,
    /// 计划总文件数。
    total_files: u64,
}

impl UploadPlan {
    /// 当前文件显示名：相对传输根的远程路径；顶层文件回退为名称。
    fn file_display_name(&self, file: &UploadFile) -> String {
        let prefix = format!("{}/", self.root_remote.trim_end_matches('/'));
        file.remote
            .strip_prefix(&prefix)
            .map(str::to_owned)
            .unwrap_or_else(|| self.root_name.clone())
    }
}

impl DownloadPlan {
    /// 当前文件显示名：相对传输根的本地路径；顶层文件回退为名称。
    fn file_display_name(&self, file: &DownloadFile) -> String {
        match file.local.strip_prefix(&self.root_local) {
            Ok(relative) if !relative.as_os_str().is_empty() => relative.display().to_string(),
            _ => self.root_name.clone(),
        }
    }
}

/// 取消标志是否已置位。
fn is_cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

/// 在检查点检查取消标志；置位时返回带 [`CANCELLED_MESSAGE`] 的错误。
fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if is_cancelled(cancel) {
        bail!("{}", CANCELLED_MESSAGE);
    }
    Ok(())
}

/// 单个文件的续传决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeDecision {
    /// 从偏移 0 重新传输（目标不存在、为空、大于源，或关闭续传）。
    Fresh,
    /// 目标已有部分前缀，从该偏移继续。
    Resume(u64),
    /// 目标已有与源相同的大小，跳过拷贝（启用校验时仍需比较内容）。
    Skip,
}

/// 根据源大小、目标已有大小与 `resume` 选项决定单文件如何开始传输。
///
/// 目标为空文件时与“从头开始”等价，因此归入 [`ResumeDecision::Fresh`]；目标大于源时
/// 需要从 0 截断重传，同样归入 `Fresh`。关闭续传时始终从 0 开始。
fn decide_resume(source_size: u64, target_size: Option<u64>, resume: bool) -> ResumeDecision {
    if !resume {
        return ResumeDecision::Fresh;
    }
    match target_size {
        None => ResumeDecision::Fresh,
        Some(target) if target < source_size => {
            if target == 0 {
                ResumeDecision::Fresh
            } else {
                ResumeDecision::Resume(target)
            }
        }
        Some(target) if target == source_size => ResumeDecision::Skip,
        Some(_) => ResumeDecision::Fresh,
    }
}

/// 比较源与目标的 SHA-256 十六进制摘要；不匹配时返回包含文件名与摘要的错误。
fn ensure_hash_match(
    display: &str,
    source_label: &str,
    source_hash: &str,
    target_label: &str,
    target_hash: &str,
) -> Result<()> {
    if source_hash != target_hash {
        bail!(
            "文件 {display} 的 SHA-256 不匹配（源 {source_label} {source_hash}，目标 {target_label} {target_hash}）"
        );
    }
    Ok(())
}

/// 读取本地目标文件大小：不存在返回 `None`，非普通文件返回错误。
fn local_target_size(path: &Path) -> Result<Option<u64>> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata.len())),
        Ok(_) => bail!("目标不是普通文件：{}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).wrap_err_with(|| format!("读取本地目标 {} 失败", path.display())),
    }
}

/// 分块计算本地文件的 SHA-256，返回小写十六进制摘要。
///
/// 每读取一块（64 KiB）前检查取消标志；空文件也会返回空内容的哈希。读取期间不计入
/// 传输进度字节。
fn sha256_local_file(path: &Path, cancel: &AtomicBool) -> Result<String> {
    check_cancel(cancel)?;
    let mut file =
        fs::File::open(path).wrap_err_with(|| format!("打开本地文件 {} 失败", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_CHUNK_SIZE];
    loop {
        check_cancel(cancel)?;
        let read = file
            .read(&mut buffer)
            .wrap_err_with(|| format!("读取本地文件 {} 失败", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    check_cancel(cancel)?;
    Ok(hex::encode(hasher.finalize()))
}

/// 下载计划所需的异步目录列表能力。
///
/// 抽成最小抽象是为了让下载计划的递归、名称安全校验与统计逻辑可以离线单测，
/// 不必连接真实的 SFTP/FTP 服务。
trait RemoteLister {
    /// 列出远程目录。
    fn list_dir<'a>(&'a mut self, path: &'a str) -> ListDirFuture<'a>;
}

/// [`RemoteLister::list_dir`] 的返回类型。
type ListDirFuture<'a> = Pin<Box<dyn Future<Output = Result<RemoteListing>> + 'a>>;

impl RemoteLister for RemoteClient {
    fn list_dir<'a>(&'a mut self, path: &'a str) -> ListDirFuture<'a> {
        Box::pin(async move { RemoteClient::list_dir(self, path).await })
    }
}

/// 重新计算上传计划的总字节/总文件数。
fn finish_upload_totals(plan: &mut UploadPlan) {
    plan.total_bytes = plan
        .files
        .iter()
        .fold(0u64, |total, file| total.saturating_add(file.size));
    plan.total_files = u64::try_from(plan.files.len()).unwrap_or(u64::MAX);
}

/// 重新计算下载计划的总字节/总文件数。
fn finish_download_totals(plan: &mut DownloadPlan) {
    plan.total_bytes = plan
        .files
        .iter()
        .fold(0u64, |total, file| total.saturating_add(file.size));
    plan.total_files = u64::try_from(plan.files.len()).unwrap_or(u64::MAX);
}

/// 构造上传计划（纯本地扫描，不访问远程）。
///
/// 顶层名称必须是安全组件；顶层符号链接或特殊文件直接失败。目录递归使用
/// `symlink_metadata`，只纳入真实目录与普通文件，符号链接/特殊文件跳过；空目录
/// 也会加入 `dirs`。文件与子目录按名称排序，目录按父→子顺序加入计划。
fn plan_upload(
    local: &Path,
    name: &str,
    target_dir: &str,
    cancel: &AtomicBool,
) -> Result<UploadPlan> {
    check_cancel(cancel)?;
    if !is_safe_component(name) {
        bail!("非法的传输名称：{name:?}");
    }
    let base_dir = normalize_remote(target_dir);
    let metadata = fs::symlink_metadata(local)
        .wrap_err_with(|| format!("读取本地路径 {} 失败", local.display()))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        bail!("不支持传输符号链接：{}", local.display());
    }
    if !file_type.is_dir() && !file_type.is_file() {
        bail!("不支持传输特殊文件：{}", local.display());
    }

    let root_remote = join_remote(&base_dir, name);
    let mut plan = UploadPlan {
        base_dir,
        root_remote: root_remote.clone(),
        root_name: name.to_owned(),
        dirs: Vec::new(),
        files: Vec::new(),
        total_bytes: 0,
        total_files: 0,
    };

    if file_type.is_file() {
        plan.files.push(UploadFile {
            local: local.to_path_buf(),
            remote: root_remote,
            size: metadata.len(),
        });
        finish_upload_totals(&mut plan);
        return Ok(plan);
    }

    // 顶层目录：先创建目标目录本身，再按父→子创建子目录。
    plan.dirs.push(root_remote.clone());
    let mut pending: Vec<(PathBuf, String)> = vec![(local.to_path_buf(), root_remote)];
    while let Some((local_dir, remote_dir)) = pending.pop() {
        check_cancel(cancel)?;
        let read_dir = fs::read_dir(&local_dir)
            .wrap_err_with(|| format!("读取本地目录 {} 失败", local_dir.display()))?;
        let mut entries = Vec::new();
        for entry in read_dir {
            let entry =
                entry.wrap_err_with(|| format!("读取本地目录 {} 失败", local_dir.display()))?;
            entries.push(entry);
        }
        entries.sort_by_key(|entry| entry.file_name());

        let mut child_dirs = Vec::new();
        for entry in entries {
            check_cancel(cancel)?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .wrap_err_with(|| format!("读取本地路径 {} 失败", path.display()))?;
            let file_type = metadata.file_type();
            if !file_type.is_dir() && !file_type.is_file() {
                // 递归中的符号链接与特殊文件跳过，不跟随、不参与任务。
                continue;
            }
            let file_name = entry.file_name();
            let Some(child_name) = file_name.to_str() else {
                bail!("本地文件名不是有效的 UTF-8：{}", path.display());
            };
            if !is_safe_component(child_name) {
                bail!("本地文件名包含不安全的路径字符：{}", path.display());
            }
            let child_remote = join_remote(&remote_dir, child_name);
            if file_type.is_dir() {
                plan.dirs.push(child_remote.clone());
                child_dirs.push((path, child_remote));
            } else {
                plan.files.push(UploadFile {
                    local: path,
                    remote: child_remote,
                    size: metadata.len(),
                });
            }
        }
        // 栈按排序后的名称逆序压入，保证子目录按名称顺序被处理。
        for child in child_dirs.into_iter().rev() {
            pending.push(child);
        }
    }

    finish_upload_totals(&mut plan);
    Ok(plan)
}

/// 构造下载计划。
///
/// 顶层名称必须是安全组件。顶层为文件时不调用 [`RemoteLister::list_dir`]，直接使用
/// 请求中的 `remote` 与 `size`；顶层为目录时按广度优先递归列出远程目录，跳过
/// `Symlink`/`Other`，但任何条目名称（包括被跳过的条目）不安全都会让整个计划失败。
/// 子项远程路径以每次列表返回的服务器解析路径（`RemoteListing::path`）为基准拼接。
async fn plan_download<L: RemoteLister + ?Sized>(
    lister: &mut L,
    remote: &str,
    name: &str,
    is_dir: bool,
    size: u64,
    target_dir: &Path,
    cancel: &AtomicBool,
) -> Result<DownloadPlan> {
    check_cancel(cancel)?;
    if !is_safe_component(name) {
        bail!("非法的传输名称：{name:?}");
    }
    let root_local = target_dir.join(name);
    let mut plan = DownloadPlan {
        target_dir: target_dir.to_path_buf(),
        root_local: root_local.clone(),
        root_name: name.to_owned(),
        dirs: Vec::new(),
        files: Vec::new(),
        total_bytes: 0,
        total_files: 0,
    };

    if !is_dir {
        plan.files.push(DownloadFile {
            remote: remote.to_owned(),
            local: root_local,
            size,
        });
        finish_download_totals(&mut plan);
        return Ok(plan);
    }

    plan.dirs.push(root_local.clone());
    let mut pending: VecDeque<(String, PathBuf)> = VecDeque::new();
    pending.push_back((remote.to_owned(), root_local));
    while let Some((remote_dir, local_dir)) = pending.pop_front() {
        check_cancel(cancel)?;
        let listing = lister
            .list_dir(&remote_dir)
            .await
            .wrap_err_with(|| format!("列出远程目录 {remote_dir} 失败"))?;
        // 目录列表可能在阻塞等待期间用户已请求取消。
        check_cancel(cancel)?;
        let base_remote = if listing.path.is_empty() {
            remote_dir.clone()
        } else {
            listing.path
        };
        for entry in listing.entries {
            if !is_safe_component(&entry.name) {
                bail!(
                    "远程目录 {remote_dir} 返回了不安全的条目名称：{:?}",
                    entry.name
                );
            }
            check_cancel(cancel)?;
            match entry.kind {
                RemoteKind::Directory => {
                    let child_local = local_dir.join(&entry.name);
                    let child_remote = join_remote(&base_remote, &entry.name);
                    plan.dirs.push(child_local.clone());
                    pending.push_back((child_remote, child_local));
                }
                RemoteKind::File => {
                    let child_local = local_dir.join(&entry.name);
                    let child_remote = join_remote(&base_remote, &entry.name);
                    plan.files.push(DownloadFile {
                        remote: child_remote,
                        local: child_local,
                        size: entry.size,
                    });
                }
                RemoteKind::Symlink | RemoteKind::Other => {
                    // 不跟随符号链接，也不传输特殊文件。
                }
            }
        }
    }

    finish_download_totals(&mut plan);
    Ok(plan)
}

/// 进度节流与事件发送。
struct ProgressTracker<'a> {
    events: &'a Sender<TransferEvent>,
    id: u64,
    bytes_total: u64,
    files_total: u64,
    done_bytes: u64,
    done_files: u64,
    current_file: String,
    last_emit: Option<Instant>,
}

impl<'a> ProgressTracker<'a> {
    fn new(events: &'a Sender<TransferEvent>, id: u64, bytes_total: u64, files_total: u64) -> Self {
        Self {
            events,
            id,
            bytes_total,
            files_total,
            done_bytes: 0,
            done_files: 0,
            current_file: String::new(),
            last_emit: None,
        }
    }

    fn set_current(&mut self, file: String) {
        self.current_file = file;
    }

    /// 进入 SHA-256 校验阶段：显示“校验：<文件>”并立即发送一次进度。
    ///
    /// 校验只读取文件、不计入 `done_bytes`；`last_emit` 随之更新，避免校验结束后同一
    /// 时间窗内重复发送。
    fn begin_verify(&mut self, file: &str) {
        self.current_file = format!("校验：{file}");
        self.emit();
        self.last_emit = Some(Instant::now());
    }

    /// 后端每成功写入/读取一块数据后回调。
    fn add_bytes(&mut self, bytes: u64) {
        self.done_bytes = self.done_bytes.saturating_add(bytes);
        self.maybe_emit();
    }

    /// 一个文件成功结束后调用。
    fn finish_file(&mut self) {
        self.done_files = self.done_files.saturating_add(1);
        self.maybe_emit();
    }

    fn maybe_emit(&mut self) {
        let now = Instant::now();
        let due = match self.last_emit {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= PROGRESS_INTERVAL,
        };
        if due {
            self.emit();
            self.last_emit = Some(now);
        }
    }

    fn emit(&self) {
        let _ = self.events.send(TransferEvent::Progress {
            id: self.id,
            done_bytes: self.done_bytes,
            done_files: self.done_files,
            current_file: self.current_file.clone(),
        });
    }

    /// 成功完成前发送最终进度，使终态进度与计划总计一致。
    fn finish(&mut self) {
        self.done_bytes = self.bytes_total;
        self.done_files = self.files_total;
        self.emit();
    }
}

/// 计算上传文件源（本地）与目标（远程）的 SHA-256。
async fn upload_hashes(
    client: &mut RemoteClient,
    file: &UploadFile,
    cancel: &AtomicBool,
) -> Result<(String, String)> {
    let source_hash = sha256_local_file(&file.local, cancel)
        .wrap_err_with(|| format!("计算本地文件 {} 的 SHA-256 失败", file.local.display()))?;
    check_cancel(cancel)?;
    let target_hash = client
        .sha256_file(&file.remote, cancel)
        .await
        .wrap_err_with(|| format!("计算远程文件 {} 的 SHA-256 失败", file.remote))?;
    Ok((source_hash, target_hash))
}

/// 计算下载文件源（远程）与目标（本地）的 SHA-256。
async fn download_hashes(
    client: &mut RemoteClient,
    file: &DownloadFile,
    cancel: &AtomicBool,
) -> Result<(String, String)> {
    let source_hash = client
        .sha256_file(&file.remote, cancel)
        .await
        .wrap_err_with(|| format!("计算远程文件 {} 的 SHA-256 失败", file.remote))?;
    check_cancel(cancel)?;
    let target_hash = sha256_local_file(&file.local, cancel)
        .wrap_err_with(|| format!("计算本地文件 {} 的 SHA-256 失败", file.local.display()))?;
    Ok((source_hash, target_hash))
}

/// 从 `offset` 上传一个文件并在需要时校验，成功后计入文件完成数。
async fn upload_with_verification(
    client: &mut RemoteClient,
    file: &UploadFile,
    display: &str,
    offset: u64,
    cancel: &AtomicBool,
    tracker: &mut ProgressTracker<'_>,
    options: TransferOptions,
) -> Result<()> {
    tracker.set_current(display.to_owned());
    if offset > 0 {
        // 目标已有前缀在本次拷贝前就视为已完成进度。
        tracker.add_bytes(offset);
    }
    {
        let mut on_bytes = |bytes: u64| tracker.add_bytes(bytes);
        client
            .upload_file_from(&file.local, &file.remote, offset, cancel, &mut on_bytes)
            .await
            .wrap_err_with(|| format!("上传 {} 到 {} 失败", file.local.display(), file.remote))?;
    }
    if options.verify {
        tracker.begin_verify(display);
        let (source_hash, target_hash) = upload_hashes(client, file, cancel).await?;
        ensure_hash_match(display, "本地", &source_hash, "远程", &target_hash)?;
    }
    tracker.finish_file();
    Ok(())
}

/// 从 `offset` 下载一个文件并在需要时校验，成功后计入文件完成数。
async fn download_with_verification(
    client: &mut RemoteClient,
    file: &DownloadFile,
    display: &str,
    offset: u64,
    cancel: &AtomicBool,
    tracker: &mut ProgressTracker<'_>,
    options: TransferOptions,
) -> Result<()> {
    tracker.set_current(display.to_owned());
    if offset > 0 {
        // 目标已有前缀在本次拷贝前就视为已完成进度。
        tracker.add_bytes(offset);
    }
    {
        let mut on_bytes = |bytes: u64| tracker.add_bytes(bytes);
        client
            .download_file_from(&file.remote, &file.local, offset, cancel, &mut on_bytes)
            .await
            .wrap_err_with(|| format!("下载 {} 到 {} 失败", file.remote, file.local.display()))?;
    }
    if options.verify {
        tracker.begin_verify(display);
        let (source_hash, target_hash) = download_hashes(client, file, cancel).await?;
        ensure_hash_match(display, "远程", &source_hash, "本地", &target_hash)?;
    }
    tracker.finish_file();
    Ok(())
}

/// 执行上传计划：创建目录，再逐个上传文件（支持续传与 SHA-256 校验）。
async fn execute_upload(
    client: &mut RemoteClient,
    plan: &UploadPlan,
    cancel: &AtomicBool,
    tracker: &mut ProgressTracker<'_>,
    options: TransferOptions,
) -> Result<()> {
    check_cancel(cancel)?;
    client
        .ensure_dir(&plan.base_dir)
        .await
        .wrap_err_with(|| format!("创建远程目录 {} 失败", plan.base_dir))?;
    check_cancel(cancel)?;
    for dir in &plan.dirs {
        check_cancel(cancel)?;
        client
            .ensure_dir(dir)
            .await
            .wrap_err_with(|| format!("创建远程目录 {dir} 失败"))?;
        check_cancel(cancel)?;
    }
    for file in &plan.files {
        check_cancel(cancel)?;
        let display = plan.file_display_name(file);
        tracker.set_current(display.clone());
        let decision = if options.resume {
            let target_size = client
                .file_size(&file.remote)
                .await
                .wrap_err_with(|| format!("读取远程目标 {} 大小失败", file.remote))?;
            check_cancel(cancel)?;
            decide_resume(file.size, target_size, true)
        } else {
            ResumeDecision::Fresh
        };
        match decision {
            ResumeDecision::Skip => {
                if !options.verify {
                    tracker.add_bytes(file.size);
                    tracker.finish_file();
                    continue;
                }
                tracker.begin_verify(&display);
                let (source_hash, target_hash) = upload_hashes(client, file, cancel).await?;
                if source_hash == target_hash {
                    tracker.add_bytes(file.size);
                    tracker.finish_file();
                    continue;
                }
                // 目标大小完整但内容不一致：从 0 重传一次并再次校验。
                check_cancel(cancel)?;
                upload_with_verification(client, file, &display, 0, cancel, tracker, options)
                    .await?;
            }
            ResumeDecision::Resume(offset) => {
                upload_with_verification(client, file, &display, offset, cancel, tracker, options)
                    .await?;
            }
            ResumeDecision::Fresh => {
                upload_with_verification(client, file, &display, 0, cancel, tracker, options)
                    .await?;
            }
        }
    }
    Ok(())
}

/// 执行下载计划：创建本地目录，再逐个下载文件（支持续传与 SHA-256 校验）。
async fn execute_download(
    client: &mut RemoteClient,
    plan: &DownloadPlan,
    cancel: &AtomicBool,
    tracker: &mut ProgressTracker<'_>,
    options: TransferOptions,
) -> Result<()> {
    check_cancel(cancel)?;
    // 计划阶段不产生本地副作用；执行时重新确保目标根存在（容忍准备期间被删除）。
    fs::create_dir_all(&plan.target_dir)
        .wrap_err_with(|| format!("创建本地目录 {} 失败", plan.target_dir.display()))?;
    check_cancel(cancel)?;
    for dir in &plan.dirs {
        check_cancel(cancel)?;
        fs::create_dir_all(dir).wrap_err_with(|| format!("创建本地目录 {} 失败", dir.display()))?;
        check_cancel(cancel)?;
    }
    for file in &plan.files {
        check_cancel(cancel)?;
        let display = plan.file_display_name(file);
        tracker.set_current(display.clone());
        let decision = if options.resume {
            let target_size = local_target_size(&file.local)?;
            check_cancel(cancel)?;
            decide_resume(file.size, target_size, true)
        } else {
            ResumeDecision::Fresh
        };
        match decision {
            ResumeDecision::Skip => {
                if !options.verify {
                    tracker.add_bytes(file.size);
                    tracker.finish_file();
                    continue;
                }
                tracker.begin_verify(&display);
                let (source_hash, target_hash) = download_hashes(client, file, cancel).await?;
                if source_hash == target_hash {
                    tracker.add_bytes(file.size);
                    tracker.finish_file();
                    continue;
                }
                // 目标大小完整但内容不一致：从 0 重传一次并再次校验。
                check_cancel(cancel)?;
                download_with_verification(client, file, &display, 0, cancel, tracker, options)
                    .await?;
            }
            ResumeDecision::Resume(offset) => {
                download_with_verification(
                    client, file, &display, offset, cancel, tracker, options,
                )
                .await?;
            }
            ResumeDecision::Fresh => {
                download_with_verification(client, file, &display, 0, cancel, tracker, options)
                    .await?;
            }
        }
    }
    Ok(())
}

/// 失败时按取消标志分类终态：取消优先于真实错误。
fn abort_or_fail(events: &Sender<TransferEvent>, id: u64, cancel: &AtomicBool, error: Report) {
    if is_cancelled(cancel) {
        let _ = events.send(TransferEvent::Cancelled(id));
    } else {
        let _ = events.send(TransferEvent::Failed {
            id,
            error: format!("{error:#}"),
        });
    }
}

/// 发送 Finished 或按取消标志发送 Failed/Cancelled 的公共收尾。
fn finish_transfer(
    events: &Sender<TransferEvent>,
    id: u64,
    cancel: &AtomicBool,
    tracker: &mut ProgressTracker<'_>,
    outcome: Result<()>,
) {
    match outcome {
        Ok(()) => {
            // 确保 Finished 之前有最终进度。
            tracker.finish();
            let _ = events.send(TransferEvent::Finished(id));
        }
        Err(error) => abort_or_fail(events, id, cancel, error),
    }
}

/// 处理单个任务：连接 → 计划 → 执行 → 终态事件。无论结果如何都不影响后续任务。
async fn run_job(job: WorkerJob, events: &Sender<TransferEvent>) {
    let WorkerJob {
        id,
        request,
        cancel,
        options,
    } = job;
    if is_cancelled(&cancel) {
        // 排队期间被取消：不建立连接，直接进入终态。
        let _ = events.send(TransferEvent::Cancelled(id));
        return;
    }
    let _ = events.send(TransferEvent::Connecting(id));

    let connection = match &request {
        TransferRequest::Upload { connection, .. }
        | TransferRequest::Download { connection, .. } => connection,
    };
    let endpoint = format!("{} {}", connection.conn_type.label(), connection.endpoint());

    let known_hosts = match known_hosts_path() {
        Ok(path) => path,
        // FTP does not use known_hosts; only SFTP needs a home directory.
        Err(_) if connection.conn_type == ConnType::Ftp => PathBuf::new(),
        Err(error) => {
            abort_or_fail(
                events,
                id,
                &cancel,
                error.wrap_err(format!("连接 {endpoint} 失败")),
            );
            return;
        }
    };
    if is_cancelled(&cancel) {
        let _ = events.send(TransferEvent::Cancelled(id));
        return;
    }

    // 每个任务独立连接，不复用浏览会话或其他任务的连接。
    let mut client = match RemoteClient::connect(connection, &known_hosts).await {
        Ok(client) => client,
        Err(error) => {
            abort_or_fail(
                events,
                id,
                &cancel,
                error.wrap_err(format!("连接 {endpoint} 失败")),
            );
            return;
        }
    };
    if is_cancelled(&cancel) {
        let _ = events.send(TransferEvent::Cancelled(id));
        return;
    }

    let _ = events.send(TransferEvent::Preparing(id));
    if is_cancelled(&cancel) {
        let _ = events.send(TransferEvent::Cancelled(id));
        return;
    }

    match request {
        TransferRequest::Upload {
            local,
            name,
            target_dir,
            ..
        } => {
            let planned = plan_upload(&local, &name, &target_dir, &cancel)
                .wrap_err_with(|| format!("准备上传任务「{name}」到 {endpoint} 失败"));
            let plan = match planned {
                Ok(plan) => plan,
                Err(error) => {
                    abort_or_fail(events, id, &cancel, error);
                    return;
                }
            };
            if is_cancelled(&cancel) {
                let _ = events.send(TransferEvent::Cancelled(id));
                return;
            }
            let _ = events.send(TransferEvent::Started {
                id,
                total_bytes: plan.total_bytes,
                total_files: plan.total_files,
            });
            let mut tracker = ProgressTracker::new(events, id, plan.total_bytes, plan.total_files);
            let outcome = execute_upload(&mut client, &plan, &cancel, &mut tracker, options)
                .await
                .wrap_err_with(|| format!("上传任务「{name}」到 {endpoint} 失败"));
            finish_transfer(events, id, &cancel, &mut tracker, outcome);
        }
        TransferRequest::Download {
            remote,
            name,
            is_dir,
            size,
            target_dir,
            ..
        } => {
            let planned = plan_download(
                &mut client,
                &remote,
                &name,
                is_dir,
                size,
                &target_dir,
                &cancel,
            )
            .await
            .wrap_err_with(|| format!("准备下载任务「{name}」从 {endpoint} 失败"));
            let plan = match planned {
                Ok(plan) => plan,
                Err(error) => {
                    abort_or_fail(events, id, &cancel, error);
                    return;
                }
            };
            if is_cancelled(&cancel) {
                let _ = events.send(TransferEvent::Cancelled(id));
                return;
            }
            let _ = events.send(TransferEvent::Started {
                id,
                total_bytes: plan.total_bytes,
                total_files: plan.total_files,
            });
            let mut tracker = ProgressTracker::new(events, id, plan.total_bytes, plan.total_files);
            let outcome = execute_download(&mut client, &plan, &cancel, &mut tracker, options)
                .await
                .wrap_err_with(|| format!("下载任务「{name}」从 {endpoint} 失败"));
            finish_transfer(events, id, &cancel, &mut tracker, outcome);
        }
    }
}

/// 所有 worker 共享的任务队列与退出标志。
struct WorkerQueue {
    /// FIFO 待处理任务；worker 取到任务后立即释放锁。
    jobs: Mutex<VecDeque<WorkerJob>>,
    /// 队列非空或进入 shutdown 时唤醒等待的 worker。
    ready: Condvar,
    /// 关闭标志：只在持有 `jobs` 锁时修改，避免与 worker 的“检查后等待”丢失唤醒。
    shutdown: AtomicBool,
}

impl WorkerQueue {
    fn new() -> Self {
        Self {
            jobs: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            shutdown: AtomicBool::new(false),
        }
    }
}

/// 锁定共享任务队列；即使锁已中毒也继续使用内部数据。
fn lock_jobs(queue: &WorkerQueue) -> MutexGuard<'_, VecDeque<WorkerJob>> {
    queue
        .jobs
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// worker 循环：等待并取出共享队列中的下一个任务，交给 `run` 执行。
///
/// 取到任务后立即释放队列锁，因此多个 worker 可以并行执行；`shutdown` 置位后
/// 即使队列中仍有任务也会退出（遗留任务随队列一起丢弃）。
fn worker_loop(queue: &WorkerQueue, run: &mut dyn FnMut(WorkerJob)) {
    loop {
        let job = {
            let mut jobs = lock_jobs(queue);
            loop {
                if queue.shutdown.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(job) = jobs.pop_front() {
                    break job;
                }
                jobs = queue
                    .ready
                    .wait(jobs)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        run(job);
    }
}

/// 为单个任务创建独立的 current-thread Tokio runtime 并执行。
///
/// runtime 创建失败时该任务以失败结束（取消标志优先），worker 继续处理后续任务。
fn execute_job(job: WorkerJob, events: &Sender<TransferEvent>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let WorkerJob { id, cancel, .. } = job;
            abort_or_fail(
                events,
                id,
                &cancel,
                Report::new(error).wrap_err("创建 Tokio runtime 失败"),
            );
            return;
        }
    };
    runtime.block_on(run_job(job, events));
}

/// worker 线程入口：从共享队列领取任务并逐个执行。
fn worker_main(queue: Arc<WorkerQueue>, events: Sender<TransferEvent>) {
    let mut run = |job: WorkerJob| execute_job(job, &events);
    worker_loop(&queue, &mut run);
}

/// 传输队列管理器，供 App/UI 入队、取消和轮询任务状态。
///
/// [`TransferManager::new`] / [`TransferManager::new_with_options`] 会启动
/// `parallelism` 个后台 `sshm-transfer-N` worker 线程（默认 4，范围 1–16），共享同一
/// FIFO 队列；任务不绑定固定线程，每个任务使用独立连接和 current-thread Tokio runtime。
/// manager 被丢弃时会给所有非终态任务置取消标志、设置 shutdown 并唤醒所有 worker，
/// 但不阻塞等待线程退出。
pub struct TransferManager {
    jobs: Vec<TransferJobView>,
    /// 与 `jobs` 下标一一对应（任务不会从列表移除）。
    cancels: Vec<Arc<AtomicBool>>,
    /// 与所有 worker 共享的任务队列。
    queue: Arc<WorkerQueue>,
    event_rx: Receiver<TransferEvent>,
    next_id: u64,
    /// worker 已退出或队列已关闭；此后所有未结束任务在下次 poll 时失败。
    worker_exited: bool,
    /// 入队任务时复制给 worker 的选项。
    options: TransferOptions,
}

impl TransferManager {
    /// 使用默认 [`TransferOptions`]（并行 4、校验开、续传开）创建 manager。
    pub fn new() -> Result<Self> {
        Self::new_with_options(TransferOptions::default())
    }

    /// 校验选项、创建事件通道并启动 `parallelism` 个后台 worker 线程。
    ///
    /// 并行数必须在 1..=16 之间，否则返回可读错误。任一 worker 的 Tokio runtime 创建
    /// 失败只会让该任务失败；若所有 worker 都意外退出，事件通道断开，后续未结束任务在
    /// [`TransferManager::poll`] 中被标记为失败而不是永久卡住。
    pub fn new_with_options(options: TransferOptions) -> Result<Self> {
        if !(MIN_PARALLELISM..=MAX_PARALLELISM).contains(&options.parallelism) {
            bail!(
                "并行数必须在 {MIN_PARALLELISM}..={MAX_PARALLELISM} 之间，当前为 {}",
                options.parallelism
            );
        }
        let (event_tx, event_rx) = mpsc::channel::<TransferEvent>();
        let queue = Arc::new(WorkerQueue::new());
        let mut handles = Vec::with_capacity(options.parallelism);
        for index in 0..options.parallelism {
            let worker_queue = Arc::clone(&queue);
            let worker_events = event_tx.clone();
            let spawned = thread::Builder::new()
                .name(format!("{WORKER_NAME}-{}", index + 1))
                .spawn(move || worker_main(worker_queue, worker_events));
            match spawned {
                Ok(handle) => handles.push(handle),
                Err(error) => {
                    // 让已启动的 worker 退出，避免遗留线程。
                    {
                        let _jobs = lock_jobs(&queue);
                        queue.shutdown.store(true, Ordering::Relaxed);
                        queue.ready.notify_all();
                    }
                    return Err(error).wrap_err("启动传输线程失败");
                }
            }
        }
        // worker 自行退出，不 join。
        drop(handles);
        drop(event_tx);
        Ok(Self {
            jobs: Vec::new(),
            cancels: Vec::new(),
            queue,
            event_rx,
            next_id: 1,
            worker_exited: false,
            options,
        })
    }

    /// 返回创建 manager 时使用的选项。
    pub fn options(&self) -> TransferOptions {
        self.options
    }

    /// 入队一个传输请求，返回从 1 递增的任务编号。
    ///
    /// 任务立即以 [`TransferStatus::Queued`] 加入 [`TransferManager::jobs`] 并压入共享
    /// FIFO 队列，由任一空闲 worker 领取；如果队列已关闭（worker 已全部退出），任务不会
    /// 入队，并在下次 `poll` 时转为失败。
    pub fn enqueue(&mut self, request: TransferRequest) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);

        let (direction, name, target) = match &request {
            TransferRequest::Upload {
                name, target_dir, ..
            } => (
                TransferDirection::Upload,
                name.clone(),
                join_remote(target_dir, name),
            ),
            TransferRequest::Download {
                name, target_dir, ..
            } => (
                TransferDirection::Download,
                name.clone(),
                target_dir.join(name).display().to_string(),
            ),
        };

        let cancel = Arc::new(AtomicBool::new(false));
        self.jobs.push(TransferJobView {
            id,
            direction,
            name,
            target,
            status: TransferStatus::Queued,
            bytes_done: 0,
            bytes_total: 0,
            files_done: 0,
            files_total: 0,
            current_file: None,
            error: None,
        });
        self.cancels.push(Arc::clone(&cancel));

        if !self.worker_exited {
            let job = WorkerJob {
                id,
                request,
                cancel,
                options: self.options,
            };
            let shutdown = {
                let mut jobs = lock_jobs(&self.queue);
                if self.queue.shutdown.load(Ordering::Relaxed) {
                    true
                } else {
                    jobs.push_back(job);
                    self.queue.ready.notify_one();
                    false
                }
            };
            if shutdown {
                self.worker_exited = true;
            }
        }
        id
    }

    /// 请求取消一个任务。
    ///
    /// 对非终态任务置位共享取消标志并把视图状态设为 [`TransferStatus::Cancelling`]，
    /// 返回 `true`；未知或已终态任务返回 `false`。终态由 worker 随后的
    /// `Cancelled` 事件（或竞争完成的 `Finished`）决定。
    pub fn cancel(&mut self, id: u64) -> bool {
        let Some(index) = self.jobs.iter().position(|job| job.id == id) else {
            return false;
        };
        let Some(view) = self.jobs.get_mut(index) else {
            return false;
        };
        if view.status.is_terminal() {
            return false;
        }
        if let Some(flag) = self.cancels.get(index) {
            flag.store(true, Ordering::Relaxed);
        }
        view.status = TransferStatus::Cancelling;
        true
    }

    /// 非阻塞排空 worker 事件、应用到任务视图，并返回本次处理的事件。
    ///
    /// 返回的列表包含非终态事件（`Connecting`/`Preparing`/`Started`/`Progress`）；
    /// 调用方可用 [`TransferEvent::is_terminal`] 判断是否需要刷新。未知任务编号或已
    /// 终态任务的迟到事件会被忽略且不出现在返回值中。
    ///
    /// 若 worker 线程意外退出（事件通道断开），所有未结束任务立即转为
    /// [`TransferStatus::Failed`]（错误文本为 “传输线程已退出”），并为每个任务返回一个
    /// `Failed` 事件，避免任务永久停留在排队/运行状态。
    pub fn poll(&mut self) -> Vec<TransferEvent> {
        let mut processed = Vec::new();
        loop {
            match self.event_rx.try_recv() {
                Ok(event) => {
                    if self.apply_event(&event) {
                        processed.push(event);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.worker_exited = true;
                    break;
                }
            }
        }
        if self.worker_exited {
            self.fail_pending(&mut processed);
        }
        processed
    }

    /// 全部任务视图（含已完成/失败/已取消），按入队顺序排列。
    pub fn jobs(&self) -> &[TransferJobView] {
        &self.jobs
    }

    /// 未结束任务数（`Queued`/`Connecting`/`Preparing`/`Running`/`Cancelling`）。
    pub fn active_count(&self) -> usize {
        self.jobs
            .iter()
            .filter(|job| !job.status.is_terminal())
            .count()
    }

    /// 全部任务数（含终态）。
    pub fn total_count(&self) -> usize {
        self.jobs.len()
    }

    /// 当前应展示的任务：优先第一个 `Connecting`/`Preparing`/`Running`/`Cancelling`
    /// 的任务，否则返回首个非终态（即排队中的）任务。
    pub fn current(&self) -> Option<&TransferJobView> {
        self.jobs
            .iter()
            .find(|job| {
                matches!(
                    job.status,
                    TransferStatus::Connecting
                        | TransferStatus::Preparing
                        | TransferStatus::Running
                        | TransferStatus::Cancelling
                )
            })
            .or_else(|| self.jobs.iter().find(|job| !job.status.is_terminal()))
    }

    /// 把一个事件应用到对应任务视图；未知编号或已终态任务返回 `false`。
    fn apply_event(&mut self, event: &TransferEvent) -> bool {
        let id = event.id();
        let Some(index) = self.jobs.iter().position(|job| job.id == id) else {
            return false;
        };
        let Some(view) = self.jobs.get_mut(index) else {
            return false;
        };
        if view.status.is_terminal() {
            return false;
        }
        match event {
            TransferEvent::Connecting(_) => {
                // 用户已请求取消时不回退 Cancelling 状态。
                // 只允许从 Queued 前进，避免迟到的旧事件让状态倒退。
                if view.status == TransferStatus::Queued {
                    view.status = TransferStatus::Connecting;
                }
            }
            TransferEvent::Preparing(_) => {
                if matches!(
                    view.status,
                    TransferStatus::Queued | TransferStatus::Connecting | TransferStatus::Preparing
                ) {
                    view.status = TransferStatus::Preparing;
                }
            }
            TransferEvent::Started {
                total_bytes,
                total_files,
                ..
            } => {
                view.bytes_done = 0;
                view.files_done = 0;
                view.bytes_total = *total_bytes;
                view.files_total = *total_files;
                view.current_file = None;
                view.error = None;
                if view.status != TransferStatus::Cancelling {
                    view.status = TransferStatus::Running;
                }
            }
            TransferEvent::Progress {
                done_bytes,
                done_files,
                current_file,
                ..
            } => {
                view.bytes_done = *done_bytes;
                view.files_done = *done_files;
                view.current_file = if current_file.is_empty() {
                    None
                } else {
                    Some(current_file.clone())
                };
                if view.status != TransferStatus::Cancelling {
                    view.status = TransferStatus::Running;
                }
            }
            TransferEvent::Finished(_) => {
                // 完成时进度与计划总计对齐（覆盖远端文件大小变化等情况）。
                view.bytes_done = view.bytes_total;
                view.files_done = view.files_total;
                view.status = TransferStatus::Completed;
                view.current_file = None;
                view.error = None;
            }
            TransferEvent::Failed { error, .. } => {
                view.status = TransferStatus::Failed;
                view.error = Some(error.clone());
                view.current_file = None;
            }
            TransferEvent::Cancelled(_) => {
                view.status = TransferStatus::Cancelled;
                view.current_file = None;
                view.error = None;
            }
        }
        true
    }

    /// 把 worker 退出后仍非终态的任务标记为失败，并为每个任务追加 `Failed` 事件。
    fn fail_pending(&mut self, processed: &mut Vec<TransferEvent>) {
        for view in &mut self.jobs {
            if !view.status.is_terminal() {
                view.status = TransferStatus::Failed;
                view.error = Some(WORKER_EXITED_ERROR.to_owned());
                view.current_file = None;
                processed.push(TransferEvent::Failed {
                    id: view.id,
                    error: WORKER_EXITED_ERROR.to_owned(),
                });
            }
        }
    }
}

impl Drop for TransferManager {
    fn drop(&mut self) {
        // 先取消所有非终态任务，再设置 shutdown 并唤醒所有等待中的 worker；不 join，
        // worker 在下一个检查点自行退出。shutdown 在持有队列锁时修改，避免丢失唤醒。
        for (view, flag) in self.jobs.iter().zip(self.cancels.iter()) {
            if !view.status.is_terminal() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        {
            let _jobs = lock_jobs(&self.queue);
            self.queue.shutdown.store(true, Ordering::Relaxed);
            self.queue.ready.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use color_eyre::eyre::eyre;

    use super::*;
    use crate::config::ConnType;
    use crate::remote::RemoteEntry;

    // ------------------------------------------------------------------
    // 公共类型与视图
    // ------------------------------------------------------------------

    fn sample_view(status: TransferStatus) -> TransferJobView {
        TransferJobView {
            id: 1,
            direction: TransferDirection::Upload,
            name: "app".to_owned(),
            target: "/srv/app".to_owned(),
            status,
            bytes_done: 0,
            bytes_total: 0,
            files_done: 0,
            files_total: 0,
            current_file: None,
            error: None,
        }
    }

    #[test]
    fn direction_and_status_labels_are_chinese() {
        assert_eq!(TransferDirection::Upload.label(), "上传");
        assert_eq!(TransferDirection::Download.label(), "下载");

        assert_eq!(TransferStatus::Queued.label(), "排队");
        assert_eq!(TransferStatus::Connecting.label(), "连接中");
        assert_eq!(TransferStatus::Preparing.label(), "准备中");
        assert_eq!(TransferStatus::Running.label(), "运行中");
        assert_eq!(TransferStatus::Cancelling.label(), "取消中");
        assert_eq!(TransferStatus::Completed.label(), "已完成");
        assert_eq!(TransferStatus::Failed.label(), "失败");
        assert_eq!(TransferStatus::Cancelled.label(), "已取消");
    }

    #[test]
    fn only_completed_failed_and_cancelled_are_terminal() {
        for status in [
            TransferStatus::Queued,
            TransferStatus::Connecting,
            TransferStatus::Preparing,
            TransferStatus::Running,
            TransferStatus::Cancelling,
        ] {
            assert!(!status.is_terminal(), "{status:?} must not be terminal");
        }
        for status in [
            TransferStatus::Completed,
            TransferStatus::Failed,
            TransferStatus::Cancelled,
        ] {
            assert!(status.is_terminal(), "{status:?} must be terminal");
        }
    }

    #[test]
    fn event_ids_and_terminal_flags() {
        let id = 7;
        let non_terminal = [
            TransferEvent::Connecting(id),
            TransferEvent::Preparing(id),
            TransferEvent::Started {
                id,
                total_bytes: 1,
                total_files: 1,
            },
            TransferEvent::Progress {
                id,
                done_bytes: 1,
                done_files: 1,
                current_file: "a".to_owned(),
            },
        ];
        for event in &non_terminal {
            assert_eq!(event.id(), id);
            assert!(!event.is_terminal(), "{event:?} must not be terminal");
        }

        let terminal = [
            TransferEvent::Finished(id),
            TransferEvent::Failed {
                id,
                error: "boom".to_owned(),
            },
            TransferEvent::Cancelled(id),
        ];
        for event in &terminal {
            assert_eq!(event.id(), id);
            assert!(event.is_terminal(), "{event:?} must be terminal");
        }
        assert_eq!(
            TransferEvent::Failed {
                id,
                error: "boom".to_owned()
            }
            .id(),
            id
        );
    }

    #[test]
    fn percent_uses_bytes_then_files_then_status() {
        // 有字节：按字节计算并截断到 100。
        let mut view = sample_view(TransferStatus::Running);
        view.bytes_total = 200;
        view.files_total = 10;
        view.files_done = 1;
        view.bytes_done = 100;
        assert_eq!(view.percent(), Some(50));
        view.bytes_done = 0;
        assert_eq!(view.percent(), Some(0));
        view.bytes_done = 250;
        assert_eq!(view.percent(), Some(100));
        // 大数值不能溢出。
        view.bytes_total = u64::MAX;
        view.bytes_done = u64::MAX;
        assert_eq!(view.percent(), Some(100));

        // 0 字节但有文件：按文件计算并截断到 100。
        let mut view = sample_view(TransferStatus::Running);
        view.bytes_total = 0;
        view.files_total = 4;
        view.files_done = 1;
        assert_eq!(view.percent(), Some(25));
        view.files_done = 3;
        assert_eq!(view.percent(), Some(75));
        view.files_done = 5;
        assert_eq!(view.percent(), Some(100));

        // 空目录/0 字节任务：Running 或 Completed 显示 100，其余阶段显示 0。
        for status in [
            TransferStatus::Queued,
            TransferStatus::Connecting,
            TransferStatus::Preparing,
            TransferStatus::Cancelling,
            TransferStatus::Failed,
            TransferStatus::Cancelled,
        ] {
            assert_eq!(sample_view(status).percent(), Some(0), "{status:?}");
        }
        assert_eq!(sample_view(TransferStatus::Running).percent(), Some(100));
        assert_eq!(sample_view(TransferStatus::Completed).percent(), Some(100));
    }

    // ------------------------------------------------------------------
    // TransferManager 队列与状态机（使用内存通道，不启动 worker）
    // ------------------------------------------------------------------

    fn dummy_connection() -> Connection {
        Connection::new(ConnType::Sftp, "test", "127.0.0.1", 2222, "user", "secret")
    }

    fn upload_request() -> TransferRequest {
        TransferRequest::Upload {
            connection: dummy_connection(),
            local: PathBuf::from("/tmp/sshm-test/app"),
            name: "app".to_owned(),
            is_dir: true,
            target_dir: "/srv/files".to_owned(),
        }
    }

    fn download_request() -> TransferRequest {
        TransferRequest::Download {
            connection: dummy_connection(),
            remote: "/srv/files/app".to_owned(),
            name: "app".to_owned(),
            is_dir: true,
            size: 0,
            target_dir: PathBuf::from("/tmp/sshm-download"),
        }
    }

    #[test]
    fn request_debug_output_redacts_password() {
        for request in [upload_request(), download_request()] {
            let text = format!("{request:?}");
            assert!(!text.contains("secret"), "{text}");
            assert!(text.contains("<redacted>"), "{text}");
            assert!(text.contains("app"), "{text}");
        }
    }

    #[test]
    fn stale_non_terminal_events_do_not_regress_state() {
        let (mut manager, events) = harness();
        let id = manager.enqueue(upload_request());
        events.send(TransferEvent::Preparing(id)).unwrap();
        manager.poll();
        assert_eq!(manager.jobs()[0].status, TransferStatus::Preparing);
        // 迟到的 Connecting 不应让 Preparing 倒退。
        events.send(TransferEvent::Connecting(id)).unwrap();
        manager.poll();
        assert_eq!(manager.jobs()[0].status, TransferStatus::Preparing);
        events
            .send(TransferEvent::Started {
                id,
                total_bytes: 1,
                total_files: 1,
            })
            .unwrap();
        manager.poll();
        assert_eq!(manager.jobs()[0].status, TransferStatus::Running);
        events.send(TransferEvent::Preparing(id)).unwrap();
        manager.poll();
        assert_eq!(manager.jobs()[0].status, TransferStatus::Running);
    }

    /// 构造一个不启动 worker 的 manager 与可手动驱动的事件通道。
    fn harness_with_queue(
        queue: Arc<WorkerQueue>,
        options: TransferOptions,
    ) -> (TransferManager, Sender<TransferEvent>) {
        let (event_tx, event_rx) = mpsc::channel::<TransferEvent>();
        let manager = TransferManager {
            jobs: Vec::new(),
            cancels: Vec::new(),
            queue,
            event_rx,
            next_id: 1,
            worker_exited: false,
            options,
        };
        (manager, event_tx)
    }

    /// 使用默认选项和新的空队列构造 harness。
    fn harness() -> (TransferManager, Sender<TransferEvent>) {
        harness_with_queue(Arc::new(WorkerQueue::new()), TransferOptions::default())
    }

    #[test]
    fn new_manager_polls_empty_queue_and_drops() {
        let mut manager = TransferManager::new().unwrap();
        assert!(manager.jobs().is_empty());
        assert_eq!(manager.total_count(), 0);
        assert_eq!(manager.active_count(), 0);
        assert!(manager.current().is_none());
        assert!(manager.poll().is_empty());
        drop(manager);
    }

    #[test]
    fn enqueue_assigns_ids_builds_views_and_sends_jobs() {
        let (mut manager, _events) = harness();
        let upload = upload_request();
        let download = download_request();

        let first = manager.enqueue(upload.clone());
        let second = manager.enqueue(download.clone());
        assert_eq!((first, second), (1, 2));
        assert_eq!(manager.total_count(), 2);
        assert_eq!(manager.active_count(), 2);
        assert_eq!(manager.jobs().len(), 2);

        let job = &manager.jobs()[0];
        assert_eq!(job.id, 1);
        assert_eq!(job.direction, TransferDirection::Upload);
        assert_eq!(job.name, "app");
        assert_eq!(job.target, "/srv/files/app");
        assert_eq!(job.status, TransferStatus::Queued);
        assert_eq!(job.bytes_done, 0);
        assert_eq!(job.bytes_total, 0);
        assert_eq!(job.files_done, 0);
        assert_eq!(job.files_total, 0);
        assert_eq!(job.current_file, None);
        assert_eq!(job.error, None);

        let job = &manager.jobs()[1];
        assert_eq!(job.id, 2);
        assert_eq!(job.direction, TransferDirection::Download);
        assert_eq!(job.name, "app");
        assert_eq!(job.target, "/tmp/sshm-download/app");
        assert_eq!(job.status, TransferStatus::Queued);

        // 任务已按 FIFO 进入共享队列，且共享取消标志初始为未取消。
        let (sent_first, sent_second) = {
            let mut jobs = lock_jobs(&manager.queue);
            (
                jobs.pop_front().expect("first job must be queued"),
                jobs.pop_front().expect("second job must be queued"),
            )
        };
        let sent = sent_first;
        assert_eq!(sent.id, 1);
        assert_eq!(sent.request, upload);
        assert!(!sent.cancel.load(Ordering::Relaxed));
        let sent = sent_second;
        assert_eq!(sent.id, 2);
        assert_eq!(sent.request, download);
        assert!(!sent.cancel.load(Ordering::Relaxed));

        // 没有进行中的任务时，current 返回首个排队任务。
        assert_eq!(manager.current().map(|job| job.id), Some(1));
    }

    #[test]
    fn worker_events_update_view_and_current() {
        let (mut manager, events) = harness();
        let first = manager.enqueue(upload_request());
        let second = manager.enqueue(download_request());

        // 两个都排队：current 取首个。
        assert_eq!(manager.current().map(|job| job.id), Some(first));

        // 第二个开始连接：优先显示进行中的任务。
        events.send(TransferEvent::Connecting(second)).unwrap();
        assert_eq!(manager.poll(), vec![TransferEvent::Connecting(second)]);
        assert_eq!(manager.jobs()[1].status, TransferStatus::Connecting);
        assert_eq!(manager.current().map(|job| job.id), Some(second));

        events.send(TransferEvent::Preparing(second)).unwrap();
        assert_eq!(manager.poll(), vec![TransferEvent::Preparing(second)]);
        assert_eq!(manager.jobs()[1].status, TransferStatus::Preparing);

        events
            .send(TransferEvent::Started {
                id: second,
                total_bytes: 100,
                total_files: 2,
            })
            .unwrap();
        assert_eq!(
            manager.poll(),
            vec![TransferEvent::Started {
                id: second,
                total_bytes: 100,
                total_files: 2,
            }]
        );
        let view = &manager.jobs()[1];
        assert_eq!(view.status, TransferStatus::Running);
        assert_eq!(view.bytes_total, 100);
        assert_eq!(view.files_total, 2);
        assert_eq!(view.percent(), Some(0));

        events
            .send(TransferEvent::Progress {
                id: second,
                done_bytes: 40,
                done_files: 1,
                current_file: "sub/a.txt".to_owned(),
            })
            .unwrap();
        assert_eq!(manager.poll().len(), 1);
        let view = &manager.jobs()[1];
        assert_eq!(view.status, TransferStatus::Running);
        assert_eq!(view.bytes_done, 40);
        assert_eq!(view.files_done, 1);
        assert_eq!(view.current_file.as_deref(), Some("sub/a.txt"));
        assert_eq!(view.percent(), Some(40));
        assert_eq!(manager.current().map(|job| job.id), Some(second));

        // 空字符串 current_file 转换为 None。
        events
            .send(TransferEvent::Progress {
                id: second,
                done_bytes: 100,
                done_files: 2,
                current_file: String::new(),
            })
            .unwrap();
        assert_eq!(manager.poll().len(), 1);
        let view = &manager.jobs()[1];
        assert_eq!(view.current_file, None);
        assert_eq!(view.percent(), Some(100));

        // 终态事件前仍为 Running；Finished 后 Completed 且进度与总计对齐。
        events
            .send(TransferEvent::Progress {
                id: second,
                done_bytes: 90,
                done_files: 1,
                current_file: "last.txt".to_owned(),
            })
            .unwrap();
        assert_eq!(manager.poll().len(), 1);
        events.send(TransferEvent::Finished(second)).unwrap();
        assert_eq!(manager.poll(), vec![TransferEvent::Finished(second)]);
        let view = &manager.jobs()[1];
        assert_eq!(view.status, TransferStatus::Completed);
        assert_eq!(view.bytes_done, 100);
        assert_eq!(view.files_done, 2);
        assert_eq!(view.current_file, None);
        assert_eq!(view.error, None);
        assert_eq!(manager.active_count(), 1);
        assert_eq!(manager.current().map(|job| job.id), Some(first));

        // 迟到/未知事件被忽略。
        events
            .send(TransferEvent::Failed {
                id: second,
                error: "late".to_owned(),
            })
            .unwrap();
        events
            .send(TransferEvent::Progress {
                id: 999,
                done_bytes: 1,
                done_files: 0,
                current_file: "x".to_owned(),
            })
            .unwrap();
        assert!(manager.poll().is_empty());

        // 第一个任务取消并结束。
        assert!(manager.cancel(first));
        assert_eq!(manager.jobs()[0].status, TransferStatus::Cancelling);
        assert_eq!(manager.current().map(|job| job.id), Some(first));
        events.send(TransferEvent::Cancelled(first)).unwrap();
        assert_eq!(manager.poll(), vec![TransferEvent::Cancelled(first)]);
        assert_eq!(manager.jobs()[0].status, TransferStatus::Cancelled);
        assert_eq!(manager.active_count(), 0);
        assert_eq!(manager.total_count(), 2);
        assert!(manager.current().is_none());
    }

    #[test]
    fn cancel_keeps_cancelling_until_cancelled_event() {
        let (mut manager, events) = harness();
        let id = manager.enqueue(upload_request());
        let worker_job = lock_jobs(&manager.queue).pop_front().unwrap();

        assert!(manager.cancel(id));
        assert!(worker_job.cancel.load(Ordering::Relaxed));
        assert_eq!(manager.jobs()[0].status, TransferStatus::Cancelling);
        assert_eq!(manager.active_count(), 1);
        assert_eq!(manager.current().map(|job| job.id), Some(id));

        // worker 在观察取消前仍可能发出进行中事件；状态保持 Cancelling。
        events.send(TransferEvent::Connecting(id)).unwrap();
        assert_eq!(manager.poll(), vec![TransferEvent::Connecting(id)]);
        assert_eq!(manager.jobs()[0].status, TransferStatus::Cancelling);

        events.send(TransferEvent::Preparing(id)).unwrap();
        assert_eq!(manager.poll().len(), 1);
        assert_eq!(manager.jobs()[0].status, TransferStatus::Cancelling);

        events
            .send(TransferEvent::Started {
                id,
                total_bytes: 10,
                total_files: 1,
            })
            .unwrap();
        assert_eq!(manager.poll().len(), 1);
        assert_eq!(manager.jobs()[0].status, TransferStatus::Cancelling);
        assert_eq!(manager.jobs()[0].bytes_total, 10);

        events
            .send(TransferEvent::Progress {
                id,
                done_bytes: 5,
                done_files: 0,
                current_file: "a.txt".to_owned(),
            })
            .unwrap();
        assert_eq!(manager.poll().len(), 1);
        assert_eq!(manager.jobs()[0].status, TransferStatus::Cancelling);
        assert_eq!(manager.jobs()[0].bytes_done, 5);

        events.send(TransferEvent::Cancelled(id)).unwrap();
        assert_eq!(manager.poll(), vec![TransferEvent::Cancelled(id)]);
        let view = &manager.jobs()[0];
        assert_eq!(view.status, TransferStatus::Cancelled);
        assert_eq!(view.error, None);
        assert_eq!(view.current_file, None);
        assert_eq!(manager.active_count(), 0);
        assert!(manager.current().is_none());

        // 终态任务不可再次取消。
        assert!(!manager.cancel(id));
        assert_eq!(manager.jobs()[0].status, TransferStatus::Cancelled);
        assert!(!manager.cancel(4242));
    }

    #[test]
    fn finished_after_late_cancel_request_is_completed() {
        let (mut manager, events) = harness();
        let id = manager.enqueue(upload_request());
        events.send(TransferEvent::Connecting(id)).unwrap();
        manager.poll();
        assert!(manager.cancel(id));
        assert_eq!(manager.jobs()[0].status, TransferStatus::Cancelling);

        // 若 worker 在检查点前已经全部完成，则以 Completed 结束。
        events.send(TransferEvent::Finished(id)).unwrap();
        assert_eq!(manager.poll(), vec![TransferEvent::Finished(id)]);
        assert_eq!(manager.jobs()[0].status, TransferStatus::Completed);
        // 空目录/0 字节任务完成后也显示 100%。
        assert_eq!(manager.jobs()[0].percent(), Some(100));
        assert!(!manager.cancel(id));
        assert_eq!(manager.active_count(), 0);
    }

    #[test]
    fn failed_status_keeps_error_and_ignores_late_events() {
        let (mut manager, events) = harness();
        let id = manager.enqueue(upload_request());
        events.send(TransferEvent::Connecting(id)).unwrap();
        assert_eq!(manager.poll().len(), 1);

        events
            .send(TransferEvent::Failed {
                id,
                error: "连接失败".to_owned(),
            })
            .unwrap();
        assert_eq!(
            manager.poll(),
            vec![TransferEvent::Failed {
                id,
                error: "连接失败".to_owned(),
            }]
        );
        let view = &manager.jobs()[0];
        assert_eq!(view.status, TransferStatus::Failed);
        assert_eq!(view.error.as_deref(), Some("连接失败"));
        assert_eq!(manager.active_count(), 0);
        assert!(manager.current().is_none());
        assert!(!manager.cancel(id));

        events
            .send(TransferEvent::Progress {
                id,
                done_bytes: 5,
                done_files: 1,
                current_file: "x".to_owned(),
            })
            .unwrap();
        events.send(TransferEvent::Finished(id)).unwrap();
        assert!(manager.poll().is_empty());
        assert_eq!(manager.jobs()[0].status, TransferStatus::Failed);
        assert_eq!(manager.jobs()[0].error.as_deref(), Some("连接失败"));
    }

    #[test]
    fn worker_exit_marks_pending_jobs_failed() {
        let (mut manager, events) = harness();
        let first = manager.enqueue(upload_request());
        let second = manager.enqueue(download_request());
        events.send(TransferEvent::Connecting(first)).unwrap();
        assert_eq!(manager.poll().len(), 1);

        // 模拟 worker 线程意外退出（事件发送端全部丢失）。
        drop(events);
        let terminal = manager.poll();
        assert_eq!(
            terminal,
            vec![
                TransferEvent::Failed {
                    id: first,
                    error: WORKER_EXITED_ERROR.to_owned(),
                },
                TransferEvent::Failed {
                    id: second,
                    error: WORKER_EXITED_ERROR.to_owned(),
                },
            ]
        );
        for job in manager.jobs() {
            assert_eq!(job.status, TransferStatus::Failed);
            assert_eq!(job.error.as_deref(), Some(WORKER_EXITED_ERROR));
            assert_eq!(job.current_file, None);
        }
        assert_eq!(manager.active_count(), 0);
        assert!(manager.current().is_none());
        assert!(manager.poll().is_empty());

        // worker 退出后新入队的任务也会在 poll 时失败，而不是永久排队。
        let third = manager.enqueue(upload_request());
        assert_eq!(manager.jobs()[2].status, TransferStatus::Queued);
        let terminal = manager.poll();
        assert_eq!(
            terminal,
            vec![TransferEvent::Failed {
                id: third,
                error: WORKER_EXITED_ERROR.to_owned(),
            }]
        );
        assert_eq!(manager.jobs()[2].status, TransferStatus::Failed);
    }

    #[test]
    fn enqueue_after_queue_shutdown_is_reported_on_poll() {
        let (mut manager, _events) = harness();
        // 共享队列已关闭（模拟 worker 已全部退出）：任务不再入队，poll 把它标记为失败。
        manager.queue.shutdown.store(true, Ordering::Relaxed);
        let id = manager.enqueue(upload_request());
        assert_eq!(manager.jobs()[0].status, TransferStatus::Queued);
        assert_eq!(manager.active_count(), 1);
        assert!(lock_jobs(&manager.queue).is_empty());

        let terminal = manager.poll();
        assert_eq!(
            terminal,
            vec![TransferEvent::Failed {
                id,
                error: WORKER_EXITED_ERROR.to_owned(),
            }]
        );
        assert_eq!(manager.jobs()[0].status, TransferStatus::Failed);
        assert_eq!(
            manager.jobs()[0].error.as_deref(),
            Some(WORKER_EXITED_ERROR)
        );
        assert_eq!(manager.active_count(), 0);
    }

    #[test]
    fn drop_cancels_only_non_terminal_jobs() {
        let (mut manager, events) = harness();
        let first = manager.enqueue(upload_request());
        manager.enqueue(download_request());
        let (first_job, second_job) = {
            let mut jobs = lock_jobs(&manager.queue);
            (
                jobs.pop_front().expect("first job must be queued"),
                jobs.pop_front().expect("second job must be queued"),
            )
        };

        events.send(TransferEvent::Finished(first)).unwrap();
        assert_eq!(manager.poll(), vec![TransferEvent::Finished(first)]);

        drop(manager);
        assert!(
            !first_job.cancel.load(Ordering::Relaxed),
            "terminal jobs must not be cancelled on drop"
        );
        assert!(
            second_job.cancel.load(Ordering::Relaxed),
            "pending jobs must be cancelled on drop"
        );
    }

    // ------------------------------------------------------------------
    // 选项、续传决策与本地 SHA-256
    // ------------------------------------------------------------------

    #[test]
    fn transfer_options_defaults_and_validation() {
        let defaults = TransferOptions::default();
        assert_eq!(defaults.parallelism, 4);
        assert!(defaults.verify);
        assert!(defaults.resume);

        let manager = TransferManager::new().unwrap();
        assert_eq!(manager.options(), defaults);
        drop(manager);

        for (parallelism, verify, resume) in [(1, false, false), (16, true, false)] {
            let options = TransferOptions {
                parallelism,
                verify,
                resume,
            };
            let manager = TransferManager::new_with_options(options).unwrap();
            assert_eq!(manager.options(), options);
            drop(manager);
        }

        for parallelism in [0, 17, usize::MAX] {
            let options = TransferOptions {
                parallelism,
                ..TransferOptions::default()
            };
            let error = match TransferManager::new_with_options(options) {
                Ok(_) => panic!("parallelism {parallelism} must be rejected"),
                Err(error) => error,
            };
            let text = format!("{error:#}");
            assert!(text.contains("1..=16"), "{text}");
            assert!(text.contains(&parallelism.to_string()), "{text}");
        }

        // enqueue 会把创建 manager 时的选项复制给任务。
        let queue = Arc::new(WorkerQueue::new());
        let options = TransferOptions {
            parallelism: 2,
            verify: false,
            resume: false,
        };
        let (mut manager, _events) = harness_with_queue(Arc::clone(&queue), options);
        let _ = manager.enqueue(upload_request());
        let job = lock_jobs(&queue).pop_front().unwrap();
        assert_eq!(job.options, options);
    }

    #[test]
    fn local_sha256_hashes_empty_small_and_chunked_files() {
        use sha2::{Digest, Sha256};

        let temp = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(false);

        let empty = temp.path().join("empty.bin");
        fs::write(&empty, b"").unwrap();
        assert_eq!(
            sha256_local_file(&empty, &cancel).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let small = temp.path().join("small.txt");
        fs::write(&small, b"abc").unwrap();
        assert_eq!(
            sha256_local_file(&small, &cancel).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // 跨多个 64 KiB 分块的数据应与一次性哈希结果一致，不能漏字节或重复。
        let big = temp.path().join("big.bin");
        let data: Vec<u8> = (0..(HASH_CHUNK_SIZE * 2 + 17))
            .map(|index| (index % 251) as u8)
            .collect();
        fs::write(&big, &data).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(&data);
        let expected = hex::encode(hasher.finalize());
        assert_eq!(expected.len(), 64);
        assert_eq!(sha256_local_file(&big, &cancel).unwrap(), expected);
    }

    #[test]
    fn local_sha256_honours_cancel_and_missing_files() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file.bin");
        fs::write(&file, b"data").unwrap();

        let missing = temp.path().join("missing.bin");
        let error = sha256_local_file(&missing, &AtomicBool::new(false)).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("missing.bin"), "{text}");

        // 取消优先：小文件在开始读取前就检查取消标志。
        let error = sha256_local_file(&file, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(error.to_string(), CANCELLED_MESSAGE);
    }

    #[test]
    fn local_target_size_reports_missing_regular_and_other_entries() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(
            local_target_size(&temp.path().join("missing")).unwrap(),
            None
        );

        let file = temp.path().join("target.bin");
        fs::write(&file, b"12345").unwrap();
        assert_eq!(local_target_size(&file).unwrap(), Some(5));

        let dir = temp.path().join("dir");
        fs::create_dir_all(&dir).unwrap();
        let error = local_target_size(&dir).unwrap_err();
        assert!(error.to_string().contains("普通文件"), "{error}");
    }

    #[test]
    fn resume_decision_covers_all_size_cases() {
        // 关闭续传：一律从头开始。
        assert_eq!(decide_resume(100, Some(40), false), ResumeDecision::Fresh);
        assert_eq!(decide_resume(100, None, false), ResumeDecision::Fresh);

        // 目标不存在或为空：从头开始。
        assert_eq!(decide_resume(100, None, true), ResumeDecision::Fresh);
        assert_eq!(decide_resume(100, Some(0), true), ResumeDecision::Fresh);

        // 目标为部分前缀：从目标大小继续。
        assert_eq!(
            decide_resume(100, Some(40), true),
            ResumeDecision::Resume(40)
        );

        // 目标与源等大：跳过拷贝（空文件与空目标也属于这一类）。
        assert_eq!(decide_resume(100, Some(100), true), ResumeDecision::Skip);
        assert_eq!(decide_resume(0, Some(0), true), ResumeDecision::Skip);

        // 目标大于源或源为空而目标非空：从 0 截断重传。
        assert_eq!(decide_resume(100, Some(120), true), ResumeDecision::Fresh);
        assert_eq!(decide_resume(0, Some(1), true), ResumeDecision::Fresh);
        assert_eq!(decide_resume(0, None, true), ResumeDecision::Fresh);
    }

    #[test]
    fn hash_mismatch_error_names_file_and_digests() {
        assert!(ensure_hash_match("sub/a.txt", "本地", "abc", "远程", "abc").is_ok());
        let error = ensure_hash_match("sub/a.txt", "本地", "aaa", "远程", "bbb").unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("sub/a.txt"), "{text}");
        assert!(text.contains("SHA-256 不匹配"), "{text}");
        assert!(text.contains("aaa"), "{text}");
        assert!(text.contains("bbb"), "{text}");
    }

    // ------------------------------------------------------------------
    // 共享队列与并行 worker 调度
    // ------------------------------------------------------------------

    /// 用测试 runner 启动 `count` 个共享队列 worker，并记录每个线程的退出。
    struct TestWorkers {
        handles: Vec<thread::JoinHandle<()>>,
        done: Receiver<()>,
        count: usize,
    }

    impl TestWorkers {
        fn spawn(
            queue: &Arc<WorkerQueue>,
            count: usize,
            run: impl Fn(WorkerJob) + Send + Sync + 'static,
        ) -> Self {
            let run = Arc::new(run);
            let (done_tx, done) = mpsc::channel::<()>();
            let handles = (0..count)
                .map(|_| {
                    let queue = Arc::clone(queue);
                    let run = Arc::clone(&run);
                    let done_tx = done_tx.clone();
                    thread::spawn(move || {
                        let mut runner = |job: WorkerJob| (*run)(job);
                        worker_loop(&queue, &mut runner);
                        let _ = done_tx.send(());
                    })
                })
                .collect();
            Self {
                handles,
                done,
                count,
            }
        }

        /// 等待所有 worker 退出（超时则 panic），然后 join。
        fn finish(self) {
            for _ in 0..self.count {
                self.done
                    .recv_timeout(Duration::from_secs(5))
                    .expect("workers must exit after manager drop");
            }
            for handle in self.handles {
                handle.join().unwrap();
            }
        }
    }

    #[derive(Default)]
    struct PoolProbe {
        started: Vec<u64>,
        active: usize,
        max_active: usize,
        finished: usize,
    }

    fn wait_for_probe<F>(probe: &Arc<(Mutex<PoolProbe>, Condvar)>, predicate: F)
    where
        F: Fn(&PoolProbe) -> bool,
    {
        let (lock, ready) = &**probe;
        let mut state = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !predicate(&state) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for workers: started={:?} active={} finished={}",
                state.started,
                state.active,
                state.finished
            );
            let (guard, _) = ready.wait_timeout(state, remaining).unwrap();
            state = guard;
        }
    }

    #[test]
    fn single_worker_processes_shared_queue_in_fifo_order() {
        let queue = Arc::new(WorkerQueue::new());
        let probe = Arc::new((Mutex::new(PoolProbe::default()), Condvar::new()));
        let runner = {
            let probe = Arc::clone(&probe);
            move |job: WorkerJob| {
                let (lock, ready) = &*probe;
                let mut state = lock.lock().unwrap();
                state.started.push(job.id);
                state.finished += 1;
                ready.notify_all();
            }
        };
        let workers = TestWorkers::spawn(&queue, 1, runner);
        let (mut manager, _events) =
            harness_with_queue(Arc::clone(&queue), TransferOptions::default());
        for _ in 0..3 {
            let _ = manager.enqueue(upload_request());
        }

        wait_for_probe(&probe, |state| state.finished == 3);
        {
            let (lock, _) = &*probe;
            let state = lock.lock().unwrap();
            assert_eq!(state.started, vec![1, 2, 3]);
        }

        drop(manager);
        workers.finish();
    }

    #[test]
    fn worker_pool_limits_parallelism_and_drains_queue() {
        let queue = Arc::new(WorkerQueue::new());
        let probe = Arc::new((Mutex::new(PoolProbe::default()), Condvar::new()));
        let gate = Arc::new((Mutex::new(0usize), Condvar::new()));
        let runner = {
            let probe = Arc::clone(&probe);
            let gate = Arc::clone(&gate);
            move |job: WorkerJob| {
                // 先登记为活跃并阻塞在 gate 上，让测试观察实际并发数。
                {
                    let (lock, ready) = &*probe;
                    let mut state = lock.lock().unwrap();
                    state.active += 1;
                    state.max_active = state.max_active.max(state.active);
                    state.started.push(job.id);
                    ready.notify_all();
                }
                {
                    let (lock, ready) = &*gate;
                    let mut permits = lock.lock().unwrap();
                    while *permits == 0 {
                        permits = ready.wait(permits).unwrap();
                    }
                    *permits -= 1;
                }
                {
                    let (lock, ready) = &*probe;
                    let mut state = lock.lock().unwrap();
                    state.active -= 1;
                    state.finished += 1;
                    ready.notify_all();
                }
            }
        };
        let workers = TestWorkers::spawn(&queue, 2, runner);
        let (mut manager, _events) =
            harness_with_queue(Arc::clone(&queue), TransferOptions::default());
        for _ in 0..4 {
            let _ = manager.enqueue(upload_request());
        }

        // 两个 worker 各领取一个任务，其余两个任务留在队列中。
        wait_for_probe(&probe, |state| {
            state.started.len() == 2 && state.active == 2
        });
        {
            let (lock, _) = &*probe;
            let state = lock.lock().unwrap();
            let mut started = state.started.clone();
            started.sort_unstable();
            assert_eq!(started, vec![1, 2]);
            assert_eq!(state.max_active, 2);
            assert_eq!(state.finished, 0);
        }

        // 释放后两个 worker 继续领取队列中的剩余任务。
        {
            let (lock, ready) = &*gate;
            *lock.lock().unwrap() = 4;
            ready.notify_all();
        }
        wait_for_probe(&probe, |state| state.finished == 4);
        {
            let (lock, _) = &*probe;
            let state = lock.lock().unwrap();
            let mut started = state.started.clone();
            started.sort_unstable();
            assert_eq!(started, vec![1, 2, 3, 4]);
            assert_eq!(state.max_active, 2);
            assert_eq!(state.active, 0);
        }

        drop(manager);
        workers.finish();
    }

    #[test]
    fn drop_shuts_down_idle_workers_and_cancels_pending_job() {
        let queue = Arc::new(WorkerQueue::new());
        let (mut manager, _events) =
            harness_with_queue(Arc::clone(&queue), TransferOptions::default());
        let id = manager.enqueue(upload_request());
        // 模拟任务已被 worker 取走但尚未完成（队列为空，worker 处于空闲等待）。
        let job = lock_jobs(&queue).pop_front().unwrap();
        assert_eq!(job.id, id);

        let workers = TestWorkers::spawn(&queue, 2, |_job: WorkerJob| {
            unreachable!("idle workers must not run jobs")
        });
        drop(manager);
        assert!(
            job.cancel.load(Ordering::Relaxed),
            "pending jobs must be cancelled on drop"
        );
        workers.finish();
    }

    #[test]
    fn worker_pool_emits_cancelled_for_pre_cancelled_queued_job() {
        let queue = Arc::new(WorkerQueue::new());
        let (events, event_rx) = mpsc::channel::<TransferEvent>();
        let worker_queue = Arc::clone(&queue);
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            worker_main(worker_queue, events);
            let _ = done_tx.send(());
        });

        {
            let mut jobs = lock_jobs(&queue);
            jobs.push_back(WorkerJob {
                id: 11,
                request: upload_request(),
                cancel: Arc::new(AtomicBool::new(true)),
                options: TransferOptions::default(),
            });
            queue.ready.notify_one();
        }

        // 排队期间已取消：不建立连接，直接发出 Cancelled。
        let event = event_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("pre-cancelled job must emit a terminal event");
        assert_eq!(event, TransferEvent::Cancelled(11));
        assert!(matches!(event_rx.try_recv(), Err(TryRecvError::Empty)));

        {
            let _jobs = lock_jobs(&queue);
            queue.shutdown.store(true, Ordering::Relaxed);
            queue.ready.notify_all();
        }
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker must exit after shutdown");
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn cancelled_job_emits_cancelled_without_connecting() {
        let (events, event_rx) = mpsc::channel::<TransferEvent>();
        let job = WorkerJob {
            id: 7,
            request: upload_request(),
            cancel: Arc::new(AtomicBool::new(true)),
            options: TransferOptions::default(),
        };

        run_job(job, &events).await;

        assert_eq!(event_rx.try_recv().unwrap(), TransferEvent::Cancelled(7));
        assert!(matches!(event_rx.try_recv(), Err(TryRecvError::Empty)));
    }

    // ------------------------------------------------------------------
    // 上传计划
    // ------------------------------------------------------------------

    fn write_file(path: &Path, len: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, vec![b'x'; len]).unwrap();
    }

    #[test]
    fn upload_plan_nested_directories_and_files() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("project");
        write_file(&source.join("a.txt"), 5);
        write_file(&source.join("z.bin"), 7);
        write_file(&source.join("docs").join("guide.md"), 3);
        write_file(&source.join("docs").join("deep").join("leaf.bin"), 4);
        fs::create_dir_all(source.join("empty")).unwrap();

        let cancel = AtomicBool::new(false);
        // target_dir 的冗余斜杠与结尾斜杠在计划中被规范化。
        let plan = plan_upload(&source, "app", "/srv//app/", &cancel).unwrap();

        assert_eq!(plan.base_dir, "/srv/app");
        assert_eq!(plan.root_remote, "/srv/app/app");
        assert_eq!(plan.root_name, "app");
        assert_eq!(
            plan.dirs,
            vec![
                "/srv/app/app".to_owned(),
                "/srv/app/app/docs".to_owned(),
                "/srv/app/app/empty".to_owned(),
                "/srv/app/app/docs/deep".to_owned(),
            ]
        );
        let remotes: Vec<&str> = plan.files.iter().map(|file| file.remote.as_str()).collect();
        assert_eq!(
            remotes,
            vec![
                "/srv/app/app/a.txt",
                "/srv/app/app/z.bin",
                "/srv/app/app/docs/guide.md",
                "/srv/app/app/docs/deep/leaf.bin",
            ]
        );
        let locals: Vec<PathBuf> = plan.files.iter().map(|file| file.local.clone()).collect();
        assert_eq!(
            locals,
            vec![
                source.join("a.txt"),
                source.join("z.bin"),
                source.join("docs").join("guide.md"),
                source.join("docs").join("deep").join("leaf.bin"),
            ]
        );
        let sizes: Vec<u64> = plan.files.iter().map(|file| file.size).collect();
        assert_eq!(sizes, vec![5, 7, 3, 4]);
        assert_eq!(plan.total_bytes, 19);
        assert_eq!(plan.total_files, 4);
        let displays: Vec<String> = plan
            .files
            .iter()
            .map(|file| plan.file_display_name(file))
            .collect();
        assert_eq!(
            displays,
            vec!["a.txt", "z.bin", "docs/guide.md", "docs/deep/leaf.bin",]
        );
    }

    #[test]
    fn upload_plan_top_level_file() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("notes.txt");
        write_file(&file, 3);
        let cancel = AtomicBool::new(false);

        let plan = plan_upload(&file, "renamed.txt", "/srv/docs", &cancel).unwrap();
        assert_eq!(plan.base_dir, "/srv/docs");
        assert_eq!(plan.root_remote, "/srv/docs/renamed.txt");
        assert_eq!(plan.root_name, "renamed.txt");
        assert!(plan.dirs.is_empty());
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].local, file);
        assert_eq!(plan.files[0].remote, "/srv/docs/renamed.txt");
        assert_eq!(plan.files[0].size, 3);
        assert_eq!(plan.total_bytes, 3);
        assert_eq!(plan.total_files, 1);
        assert_eq!(plan.file_display_name(&plan.files[0]), "renamed.txt");
    }

    #[test]
    fn upload_plan_empty_directory_is_included() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("empty");
        fs::create_dir_all(&source).unwrap();
        let cancel = AtomicBool::new(false);

        let plan = plan_upload(&source, "empty", "/srv", &cancel).unwrap();
        assert_eq!(plan.base_dir, "/srv");
        assert_eq!(plan.dirs, vec!["/srv/empty".to_owned()]);
        assert!(plan.files.is_empty());
        assert_eq!(plan.total_bytes, 0);
        assert_eq!(plan.total_files, 0);
    }

    #[test]
    fn upload_plan_rejects_illegal_names_and_missing_sources() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file.txt");
        write_file(&file, 1);
        let dir = temp.path().join("dir");
        fs::create_dir_all(&dir).unwrap();
        let cancel = AtomicBool::new(false);

        for bad in ["", ".", "..", "a/b", "/abs", "a\\b", "x\0y"] {
            assert!(
                plan_upload(&file, bad, "/srv", &cancel).is_err(),
                "name {bad:?} must be rejected for files"
            );
            assert!(
                plan_upload(&dir, bad, "/srv", &cancel).is_err(),
                "name {bad:?} must be rejected for directories"
            );
        }
        assert!(plan_upload(&temp.path().join("missing"), "ok.txt", "/srv", &cancel).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn upload_plan_rejects_unsafe_child_names() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        fs::create_dir_all(&source).unwrap();
        // 反斜杠在 Unix 文件名中合法，但作为远程/跨平台路径组件不安全。
        fs::write(source.join("bad\\name.txt"), b"x").unwrap();
        let cancel = AtomicBool::new(false);

        let error = plan_upload(&source, "src", "/srv", &cancel).unwrap_err();
        assert!(
            error.to_string().contains("不安全"),
            "unexpected error: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn upload_plan_skips_symlinks_and_special_files() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        write_file(&source.join("real.txt"), 4);
        write_file(&source.join("target-dir").join("inner.txt"), 2);
        symlink(source.join("real.txt"), source.join("link-file")).unwrap();
        symlink(source.join("target-dir"), source.join("link-dir")).unwrap();
        // Unix 域套接字是“特殊文件”，应被跳过。
        let _socket = UnixListener::bind(source.join("sock")).unwrap();
        let cancel = AtomicBool::new(false);

        let plan = plan_upload(&source, "src", "/srv", &cancel).unwrap();
        assert_eq!(
            plan.dirs,
            vec!["/srv/src".to_owned(), "/srv/src/target-dir".to_owned()]
        );
        let remotes: Vec<&str> = plan.files.iter().map(|file| file.remote.as_str()).collect();
        assert_eq!(
            remotes,
            vec!["/srv/src/real.txt", "/srv/src/target-dir/inner.txt"]
        );
        assert_eq!(plan.total_bytes, 6);
        assert_eq!(plan.total_files, 2);
    }

    #[cfg(unix)]
    #[test]
    fn upload_plan_rejects_top_level_symlink_and_special_file() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file.txt");
        write_file(&file, 1);
        let link = temp.path().join("link");
        symlink(&file, &link).unwrap();
        let socket_path = temp.path().join("sock");
        let _socket = UnixListener::bind(&socket_path).unwrap();
        let cancel = AtomicBool::new(false);

        assert!(plan_upload(&link, "link", "/srv", &cancel).is_err());
        assert!(plan_upload(&socket_path, "sock", "/srv", &cancel).is_err());
    }

    #[test]
    fn upload_plan_honours_cancel_flag() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        write_file(&source.join("a.txt"), 1);
        let cancel = AtomicBool::new(true);

        let error = plan_upload(&source, "src", "/srv", &cancel).unwrap_err();
        assert_eq!(error.to_string(), CANCELLED_MESSAGE);
    }

    // ------------------------------------------------------------------
    // 下载计划（使用假目录列表器，不访问网络）
    // ------------------------------------------------------------------

    fn dir_entry(name: &str) -> RemoteEntry {
        RemoteEntry::new(name, RemoteKind::Directory, 0)
    }

    fn file_entry(name: &str, size: u64) -> RemoteEntry {
        RemoteEntry::new(name, RemoteKind::File, size)
    }

    /// 内存中的目录列表器：按“请求路径”查找预置列表，并记录调用顺序。
    struct FakeLister {
        listings: BTreeMap<String, RemoteListing>,
        calls: Vec<String>,
        /// 列出指定路径后置位取消标志，用于测试列表返回后的取消检查。
        cancel_after: Option<(String, Arc<AtomicBool>)>,
    }

    impl FakeLister {
        fn new() -> Self {
            Self {
                listings: BTreeMap::new(),
                calls: Vec::new(),
                cancel_after: None,
            }
        }

        fn with(mut self, requested: &str, listing: RemoteListing) -> Self {
            self.listings.insert(requested.to_owned(), listing);
            self
        }
    }

    impl RemoteLister for FakeLister {
        fn list_dir<'a>(&'a mut self, path: &'a str) -> ListDirFuture<'a> {
            self.calls.push(path.to_owned());
            let result = self
                .listings
                .get(path)
                .cloned()
                .ok_or_else(|| eyre!("fake listing missing for {path}"));
            if let Some((target, flag)) = &self.cancel_after
                && target == path
            {
                flag.store(true, Ordering::Relaxed);
            }
            Box::pin(async move { result })
        }
    }

    #[tokio::test]
    async fn download_plan_nested_directory_skips_links_and_creates_empty_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("downloads");
        let cancel = AtomicBool::new(false);
        let mut lister = FakeLister::new()
            .with(
                "/srv/backups",
                RemoteListing::new(
                    "/srv/backups",
                    vec![
                        dir_entry("sub"),
                        dir_entry("empty"),
                        file_entry("a.txt", 10),
                        file_entry("b.txt", 20),
                        RemoteEntry::new("link", RemoteKind::Symlink, 0),
                        RemoteEntry::new("odd", RemoteKind::Other, 0),
                    ],
                ),
            )
            .with(
                "/srv/backups/empty",
                RemoteListing::new("/srv/backups/empty", vec![]),
            )
            .with(
                "/srv/backups/sub",
                RemoteListing::new(
                    "/srv/backups/sub",
                    vec![
                        dir_entry("deep"),
                        file_entry("c.bin", 5),
                        RemoteEntry::new("sl", RemoteKind::Symlink, 0),
                    ],
                ),
            )
            .with(
                "/srv/backups/sub/deep",
                RemoteListing::new("/srv/backups/sub/deep", vec![file_entry("d.txt", 7)]),
            );

        let plan = plan_download(
            &mut lister,
            "/srv/backups",
            "backups",
            true,
            999,
            &target,
            &cancel,
        )
        .await
        .unwrap();

        assert_eq!(
            lister.calls,
            vec![
                "/srv/backups",
                "/srv/backups/empty",
                "/srv/backups/sub",
                "/srv/backups/sub/deep",
            ]
        );
        assert_eq!(plan.target_dir, target);
        assert_eq!(plan.root_local, target.join("backups"));
        assert_eq!(
            plan.dirs,
            vec![
                target.join("backups"),
                target.join("backups").join("empty"),
                target.join("backups").join("sub"),
                target.join("backups").join("sub").join("deep"),
            ]
        );
        let remotes: Vec<&str> = plan.files.iter().map(|file| file.remote.as_str()).collect();
        assert_eq!(
            remotes,
            vec![
                "/srv/backups/a.txt",
                "/srv/backups/b.txt",
                "/srv/backups/sub/c.bin",
                "/srv/backups/sub/deep/d.txt",
            ]
        );
        let locals: Vec<PathBuf> = plan.files.iter().map(|file| file.local.clone()).collect();
        assert_eq!(
            locals,
            vec![
                target.join("backups").join("a.txt"),
                target.join("backups").join("b.txt"),
                target.join("backups").join("sub").join("c.bin"),
                target
                    .join("backups")
                    .join("sub")
                    .join("deep")
                    .join("d.txt"),
            ]
        );
        let sizes: Vec<u64> = plan.files.iter().map(|file| file.size).collect();
        assert_eq!(sizes, vec![10, 20, 5, 7]);
        assert_eq!(plan.total_bytes, 42);
        assert_eq!(plan.total_files, 4);
        let displays: Vec<String> = plan
            .files
            .iter()
            .map(|file| plan.file_display_name(file))
            .collect();
        assert_eq!(
            displays,
            vec!["a.txt", "b.txt", "sub/c.bin", "sub/deep/d.txt"]
        );
    }

    #[tokio::test]
    async fn download_plan_top_level_file_does_not_list() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("downloads");
        let cancel = AtomicBool::new(false);
        let mut lister = FakeLister::new();

        let plan = plan_download(
            &mut lister,
            "/srv/file.iso",
            "file.iso",
            false,
            1234,
            &target,
            &cancel,
        )
        .await
        .unwrap();

        assert!(lister.calls.is_empty(), "top-level file must not list");
        assert_eq!(plan.target_dir, target);
        assert_eq!(plan.root_local, target.join("file.iso"));
        assert!(plan.dirs.is_empty());
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].remote, "/srv/file.iso");
        assert_eq!(plan.files[0].local, target.join("file.iso"));
        assert_eq!(plan.files[0].size, 1234);
        assert_eq!(plan.total_bytes, 1234);
        assert_eq!(plan.total_files, 1);
        assert_eq!(plan.file_display_name(&plan.files[0]), "file.iso");
    }

    #[tokio::test]
    async fn download_plan_empty_directory_is_included() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("downloads");
        let cancel = AtomicBool::new(false);
        let mut lister =
            FakeLister::new().with("/srv/empty", RemoteListing::new("/srv/empty", vec![]));

        let plan = plan_download(
            &mut lister,
            "/srv/empty",
            "empty",
            true,
            0,
            &target,
            &cancel,
        )
        .await
        .unwrap();

        assert_eq!(lister.calls, vec!["/srv/empty"]);
        assert_eq!(plan.dirs, vec![target.join("empty")]);
        assert!(plan.files.is_empty());
        assert_eq!(plan.total_bytes, 0);
        assert_eq!(plan.total_files, 0);
    }

    #[tokio::test]
    async fn download_plan_uses_server_resolved_path_for_children() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("downloads");
        let cancel = AtomicBool::new(false);
        let mut lister = FakeLister::new()
            .with(
                "/srv/link/backups",
                RemoteListing::new(
                    "/mnt/real/backups",
                    vec![dir_entry("sub"), file_entry("a.txt", 1)],
                ),
            )
            .with(
                "/mnt/real/backups/sub",
                RemoteListing::new("/mnt/real/backups/sub", vec![file_entry("b.txt", 2)]),
            );

        let plan = plan_download(
            &mut lister,
            "/srv/link/backups",
            "backups",
            true,
            0,
            &target,
            &cancel,
        )
        .await
        .unwrap();

        assert_eq!(
            lister.calls,
            vec!["/srv/link/backups", "/mnt/real/backups/sub"]
        );
        let remotes: Vec<&str> = plan.files.iter().map(|file| file.remote.as_str()).collect();
        assert_eq!(
            remotes,
            vec!["/mnt/real/backups/a.txt", "/mnt/real/backups/sub/b.txt"]
        );
        assert_eq!(plan.total_bytes, 3);
        assert_eq!(plan.total_files, 2);
    }

    #[tokio::test]
    async fn download_plan_rejects_unsafe_remote_entry_names() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("downloads");
        let cancel = AtomicBool::new(false);

        // 文件或目录条目名称不安全：整个计划失败。
        for bad in ["", ".", "..", "aa/evil", "a\\b", "x\0y"] {
            let mut lister = FakeLister::new().with(
                "/srv/backups",
                RemoteListing::new("/srv/backups", vec![file_entry(bad, 1)]),
            );
            let result = plan_download(
                &mut lister,
                "/srv/backups",
                "backups",
                true,
                0,
                &target,
                &cancel,
            )
            .await;
            assert!(result.is_err(), "entry name {bad:?} must fail the plan");
        }

        // 即使符号链接会被跳过，其名称也必须安全（不能静默忽略）。
        for bad in ["..", "a/b"] {
            let mut lister = FakeLister::new().with(
                "/srv/backups",
                RemoteListing::new(
                    "/srv/backups",
                    vec![RemoteEntry::new(bad, RemoteKind::Symlink, 0)],
                ),
            );
            let result = plan_download(
                &mut lister,
                "/srv/backups",
                "backups",
                true,
                0,
                &target,
                &cancel,
            )
            .await;
            assert!(result.is_err(), "symlink name {bad:?} must fail the plan");
        }
    }

    #[tokio::test]
    async fn download_plan_rejects_unsafe_top_level_name() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("downloads");
        let cancel = AtomicBool::new(false);

        for bad in ["", ".", "..", "a/b", "/abs", "a\\b", "x\0y"] {
            let mut lister = FakeLister::new();
            let result =
                plan_download(&mut lister, "/srv/backups", bad, false, 0, &target, &cancel).await;
            assert!(result.is_err(), "name {bad:?} must be rejected");
            assert!(lister.calls.is_empty());
        }
    }

    #[tokio::test]
    async fn download_plan_propagates_listing_errors_with_context() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("downloads");
        let cancel = AtomicBool::new(false);
        // 根目录列出了 sub，但没有为 /srv/backups/sub 提供列表，模拟 list_dir 失败。
        let mut lister = FakeLister::new().with(
            "/srv/backups",
            RemoteListing::new("/srv/backups", vec![dir_entry("sub")]),
        );

        let error = plan_download(
            &mut lister,
            "/srv/backups",
            "backups",
            true,
            0,
            &target,
            &cancel,
        )
        .await
        .unwrap_err();

        let text = format!("{error:#}");
        assert!(
            text.contains("列出远程目录 /srv/backups/sub 失败"),
            "{text}"
        );
        assert!(text.contains("fake listing missing"), "{text}");
    }

    #[tokio::test]
    async fn download_plan_honours_cancel_flag() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("downloads");
        let cancel = AtomicBool::new(true);

        // 目录与单文件任务都在计划最开始检查取消。
        let mut lister = FakeLister::new().with(
            "/srv/backups",
            RemoteListing::new("/srv/backups", vec![file_entry("a.txt", 1)]),
        );
        let error = plan_download(
            &mut lister,
            "/srv/backups",
            "backups",
            true,
            0,
            &target,
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), CANCELLED_MESSAGE);
        assert!(lister.calls.is_empty());

        let mut lister = FakeLister::new();
        let error = plan_download(
            &mut lister,
            "/srv/backups/a.txt",
            "a.txt",
            false,
            1,
            &target,
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), CANCELLED_MESSAGE);
        assert!(lister.calls.is_empty());
    }

    #[tokio::test]
    async fn download_plan_checks_cancel_after_listing() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("downloads");
        let cancel = Arc::new(AtomicBool::new(false));
        let mut lister = FakeLister::new()
            .with(
                "/srv/backups",
                RemoteListing::new(
                    "/srv/backups",
                    vec![dir_entry("sub"), file_entry("a.txt", 1)],
                ),
            )
            .with(
                "/srv/backups/sub",
                RemoteListing::new("/srv/backups/sub", vec![]),
            );
        lister.cancel_after = Some(("/srv/backups".to_owned(), Arc::clone(&cancel)));

        let error = plan_download(
            &mut lister,
            "/srv/backups",
            "backups",
            true,
            0,
            &target,
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), CANCELLED_MESSAGE);
        // 第一次列表返回后即发现取消，不再递归列子目录。
        assert_eq!(lister.calls, vec!["/srv/backups"]);
    }

    #[test]
    fn wrapped_error_display_includes_context_chain() {
        // 错误文本用于 Failed 事件；确保外层上下文和原因都能被 UI 读到。
        let error: Result<()> = Err(eyre!("inner cause")).wrap_err("outer context");
        let report = error.unwrap_err();
        let text = format!("{report:#}");
        assert!(text.contains("outer context"), "{text}");
        assert!(text.contains("inner cause"), "{text}");
    }
}
