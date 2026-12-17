# sshm 系统设计

| 项目 | 内容 |
| --- | --- |
| 版本 | 0.1.0 |
| 关联文档 | [需求规格](requirements.md) · [使用指南](user-guide.md) · [开发指南](development.md) |
| 状态 | 设计冻结，代码实现依据本文 |

## 1. 设计目标与原则

`sshm` 是一个单进程、多线程的终端应用，用同一套配置管理 SSH、SFTP、FTP 三类连接。设计遵循以下原则：

1. **SSH 走系统 OpenSSH**：SSH 不只是收发字节，还涉及终端、PTY、代理转发、跳板机与用户已有的 `~/.ssh/config`。v0.1 不在 Rust 中重写终端模拟器，而是"确认 → 退出 TUI → 交给 `ssh`"，保留完整交互体验。
2. **SFTP/FTP 留在 TUI 内**：这两类需求的核心是文件浏览与传输，由 Rust 原生协议库实现，不依赖外部 `sftp`/`ftp` 脚本。
3. **UI 线程只做渲染与状态**：网络、目录扫描、文件拷贝都在后台线程执行，通过消息与共享取消标志协作。
4. **模块边界即测试边界**：配置校验、路径规范化、输入编辑、传输计划等纯逻辑独立成函数，UI 只负责编排。
5. **失败可理解、可恢复**：配置写入失败不污染旧配置；连接/列表/任务失败转为界面状态；错误信息携带目标路径与上下文；终端始终恢复。
6. **显式限制**：密码存入系统凭据存储而非配置文件、FTP 明文、校验的额外 I/O、远程操作不覆盖/无事务回滚等限制在文档中明示，而不是隐藏。

## 2. 总体架构

```mermaid
flowchart TB
    User[用户终端] --> TUI

    subgraph Process[sshm 进程]
        TUI["主线程 / TUI<br/>App · ui.rs · event.rs · tui.rs"]
        Config["config.rs<br/>ConfigStore · 校验 · 原子写入"]
        PasswordStore["password_store.rs<br/>keyring / 内存模式"]
        BrowserWorker["浏览线程<br/>BrowserSession"]
        TransferWorker["传输线程池<br/>TransferManager workers"]
        Protocols["remote/<br/>RemoteClient = SFTP | FTP"]
        TransferEngine["transfer.rs<br/>计划 · 递归 · 进度 · 取消"]
        Files["本地文件系统"]
        ConfigFile[("~/.ssh/config.toml<br/>或 --config 指定文件")]
    end

    TUI -- 读/写配置 --> Config
    Config --> ConfigFile
    TUI -- 读/写密码 --> PasswordStore
    Config -. "启动时迁移旧 pwd" .-> PasswordStore
    PasswordStore --> KeyringStore[("OS 凭据存储<br/>钥匙串 / 凭据管理器 / Secret Service")]
    TUI -- 读取列表 --> Files
    TUI -- 命令/事件 --> BrowserWorker
    TUI -- 入队/事件 --> TransferWorker
    BrowserWorker --> Protocols
    TransferWorker --> TransferEngine
    TransferEngine --> Protocols
    TransferEngine --> Files

    Protocols --> SFTP["SFTP 服务器<br/>russh + russh-sftp"]
    Protocols --> FTP["FTP 服务器<br/>suppaftp"]
    TUI -- "确认后退出 TUI(main 中)" --> OpenSSH["系统 OpenSSH<br/>ssh / sshpass"]
    TUI -- "~/.ssh/known_hosts" --> KnownHosts[("known_hosts")]
    Protocols --> KnownHosts
```

### 2.1 线程与数据流

| 线程 | 职责 | 生命周期 |
| --- | --- | --- |
| 主线程（TUI） | 读取终端事件、驱动 `App` 状态机、渲染、扫描本地目录、启动/停止 worker、写配置 | 进程全程 |
| 浏览线程（每个 SFTP/FTP 会话一个） | 建立浏览连接、串行处理远程 `list` 与文件操作命令、回传 `Ready` / `Listed` / `OpDone` 事件；操作失败时重连重试一次 | 进入浏览界面时创建，离开时随 channel 关闭结束 |
| 传输线程池（每个浏览界面 N 个） | 从共享 FIFO 队列取任务、建立独立连接、准备计划、执行拷贝/校验、回传进度与终态 | 进入浏览界面时创建 N 个（默认 4，配置 1–16）；离开时设置取消标志并通知所有线程退出 |

主线程不直接阻塞在网络 I/O 上。`event.rs` 的 `EventHandler` 也**不再启动终端事件线程**：它使用 `crossterm::event::poll(timeout)` 在主循环中等待按键，并在到达 tick（100 ms）时返回 `Event::Tick`。这样在 SSH 交接启动子进程之前没有任何后台线程继续读取 stdin。

```mermaid
sequenceDiagram
    participant T as 主线程/TUI
    participant B as 浏览线程
    participant P as RemoteClient
    participant S as SFTP/FTP 服务器
    participant X as 传输线程

    T->>B: BrowserSession::spawn(conn, known_hosts)
    B->>P: connect(conn, known_hosts)
    P->>S: TCP 连接、认证、子系统/登录
    B->>P: list_dir(".")
    P->>S: 列出目录
    B-->>T: SessionEvent::Ready(RemoteListing)
    T->>T: 显示双栏界面

    T->>B: List { request_id, path }
    B->>P: list_dir(path)
    P->>S: 列出目录
    B-->>T: SessionEvent::Listed { request_id, result }
    T->>T: 更新远程面板、保留/重置选择

    T->>B: Op { request, RemoteOperation }
    B->>P: create_dir / delete_path / rename_path / copy_path
    P->>S: 远程文件操作
    B-->>T: SessionEvent::OpDone { request, result }
    T->>T: 清空标记；成功时刷新远程列表，剪切成功清空剪贴板

    T->>X: enqueue(Upload/Download request)
    X->>P: connect(conn, known_hosts)（独立连接）
    X->>X: 准备计划（扫描/统计）
    X-->>T: TransferEvent::{Connecting, Preparing, Started, Progress, Finished}
    T->>T: tick 排空事件并刷新视图
```

### 2.2 主循环

```text
app = App::load()
enable_bracketed_paste()
loop:
    tui.draw(&mut app)
    event = events.next()?            // 100ms tick 或终端事件
    match event:
        Tick      => app.tick()       // 排空浏览/传输事件、触发刷新
        Key(k)    => app.handle_key(k)
        Paste(s)  => app.handle_paste(s)
        Resize    => 不修改状态，下一帧自动重排
if app.ssh_to_launch:
    恢复终端 -> 启动 OpenSSH -> 退出并透传退出码
```

`tick` 间隔为 100 ms，满足按键即时响应、后台事件 ≤100 ms 可见的约束；远程请求与传输都不在 UI 线程。

## 3. 模块划分

```text
src/
├── main.rs            进程入口：CLI、TUI 生命周期、SSH 交接、退出码
├── lib.rs             模块导出，供单元/集成测试使用
├── cli.rs             命令行参数解析（可单测，不依赖环境）
├── config.rs          Connection/ConnType/Config、发现与校验、ConfigStore
├── password_store.rs  密码存储抽象：keyring / 内存模式、旧 pwd 迁移
├── event.rs           终端事件与 tick 的同步轮询
├── tui.rs             Terminal 封装与绘制
├── input.rs           单行输入框：字符、光标、掩码、粘贴
├── app.rs             应用状态机、按键分发、对话框、配置动作、SSH 交接决策
├── browser.rs         双栏浏览状态、本地目录、浏览会话 worker 与事件
├── transfer.rs        传输请求、计划、执行、队列 worker、任务视图
├── remote/
│   ├── mod.rs         RemoteClient/RemoteEntry/RemoteListing、路径工具、握手与分发
│   ├── sftp.rs        russh + russh-sftp：连接、known_hosts、列表、目录、上传、下载
│   └── ftp.rs         suppaftp：连接、MLSD/LIST、目录、上传、下载
└── ui.rs              全部渲染：主界面、浏览界面、表单、确认/消息/帮助、传输面板、状态栏
```

依赖方向（箭头表示"使用"）为单向，禁止循环：

```text
main -> app, config, cli, event, tui, remote, transfer, browser
app  -> config, password_store, browser, transfer, input, remote(path helpers)
ui   -> app, browser, transfer, config, input
browser -> config, remote
transfer -> config, remote
remote  -> config
password_store -> config
```

## 4. 数据模型

### 4.1 持久化配置

```toml
# 密码不写入配置文件：新增/编辑时存入系统凭据存储（keyring）。
# 旧配置中的 pwd 会在启动时迁移一次，下一次保存后从文件移除。
[[ssh]]
conn_type = "Ssh"
name = "prod-web"
host = "10.0.0.10"
port = 22
user = "deploy"

[[sftp]]
conn_type = "Sftp"
name = "asset-sftp"
host = "sftp.example.com"
port = 22
user = "uploader"

[[ftp]]
conn_type = "Ftp"
name = "legacy-ftp"
host = "192.168.1.20"
port = 21
user = "ftpuser"

[transfer]
parallel = 4      # 1–16；同时执行的任务数
verify = true     # 完成后做 SHA-256 校验
resume = true     # 复用目标已有前缀，断点续传
```

```rust
pub struct Config {
    pub ssh: Vec<Connection>,
    pub sftp: Vec<Connection>,
    pub ftp: Vec<Connection>,
    pub transfer: TransferConfig,
}

pub struct Connection {
    pub conn_type: ConnType, // Ssh | Sftp | Ftp
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default, skip_serializing)] // 旧配置兼容字段，读取后迁移到凭据存储
    pub pwd: String,
}

pub struct TransferConfig {
    pub parallel: usize, // default 4, valid 1..=16
    pub verify: bool,    // default true
    pub resume: bool,    // default true
}

pub enum ConnType { Ssh, Sftp, Ftp }

pub trait PasswordStore {
    fn get(&self, connection: &Connection) -> Option<String>;
    fn set(&self, connection: &Connection, password: &str) -> Result<(), String>;
    fn delete(&self, connection: &Connection);
}

pub struct KeyringPasswordStore;  // 默认：keyring crate，服务 "sshm"
pub struct MemoryPasswordStore;   // SSHM_PASSWORD_STORE=memory，进程内、不持久
```

约定与不变量：

- 字段名 `pwd` 仅用于读取旧配置（`#[serde(default, skip_serializing)]`），不改为 `password`；保存时不写出，密码实际存于系统凭据存储。
- 凭据标识：服务名 `sshm`，用户名键为 `协议|user@host:port`（由 `ConnType::section()`、用户、主机、端口拼成），不含显示名。重命名连接不丢密码；协议/用户/主机/端口变化视为新凭据，不读取旧密码；删除连接时清除凭据。
- 默认 `KeyringPasswordStore` 通过 `keyring` crate 使用 macOS 钥匙串、Windows 凭据管理器或 Linux Secret Service；`SSHM_PASSWORD_STORE=memory` 选择 `MemoryPasswordStore`（进程内 `HashMap`），用于测试/临时会话，进程退出后不保留。
- 启动时 `migrate_legacy_passwords` 取走非空 `pwd`、写入凭据存储并从内存配置清除；配置文件在下一次保存时不再包含 `pwd`。
- `conn_type` 是历史兼容字段。加载时以所在段落为准进行**归一化**（`[[sftp]]` 下的条目强制为 `Sftp`），保存时写出一致的值；用户无需手工维护该字段。
- 密码允许为空（SSH 交给系统提示/密钥，SFTP 为不支持空密码的认证路径，FTP 匿名登录可能仍要求口令）；其他字段规则见需求 F2.6，加载和表单共用同一套校验函数。
- 加载时校验全部条目：非空名称/主机/用户、合法端口、同段名称唯一、无空白/控制字符、主机和用户不以 `-` 开头。任何失败都带文件路径返回错误，不进入 TUI。
- 空段落省略，不写出空数组；数组用 `[[section]]` 形式输出。读取同时接受 `section = []`。
- 密码不进入列表、确认框、错误、通知或调试输出；`connection_for_use` 在需要连接时才从存储解析密码。
- `[transfer]` 也采用缺省值：`parallel = 4`、`verify = true`、`resume = true`；若整表等于默认值则保存时省略。加载时校验 `parallel` 在 1–16，超出范围以配置错误退出。TUI 表单不编辑该表，用户直接编辑配置文件。
- 保存流程：序列化 → 写同目录临时文件（Unix 以 0600 打开）→ `sync_all` → 设置 0600 → 重命名覆盖。写失败清理临时文件并返回错误，调用方保持旧配置。临时文件权限在重命名后仍然有效。
- 配置发现优先级：`--config` / `-c` > 环境变量 `SSHM_CONFIG` > 已存在的 `~/.ssh/config.toml` > 已存在的 `./config.toml` > 默认 `~/.ssh/config.toml`（首次保存时创建）。显式路径或环境变量路径即使不存在也使用该路径，启动时视为空配置。

### 4.2 运行时状态

```rust
pub struct App {
    pub store: ConfigStore,              // path + config + dirty/merge 状态
    pub tab: usize,                      // 0 SSH / 1 SFTP / 2 FTP
    pub list_states: [TableState; 3],    // 每标签独立选择与滚动
    pub screen: Screen,                  // Connections | Browser
    pub dialog: Option<Dialog>,
    pub browser: Option<BrowserState>,
    pub transfers: Option<TransferManager>,
    pub notice: Option<Notice>,
    pub ssh_to_launch: Option<Connection>,
    pub should_quit: bool,
}

pub enum Screen { Connections, Browser }

pub enum Dialog {
    Confirm(ConfirmDialog),
    Form(ConnectionForm),
    Message(MessageDialog),
    Help(HelpContext),
}
```

- 对话框优先级最高；有对话框时按键只交给对话框。
- `App.password_store: Arc<dyn PasswordStore>` 提供密码读写；`App.remote_clipboard: Option<(ClipKind, Vec<String>)>` 保存 `c`/`x` 暂存的远程条目及复制/剪切意图。
- `BrowserState.operation: Option<u64>` 跟踪进行中的远程操作请求号；远程列表请求用 `pending` 跟踪，二者互斥，进行中屏蔽新的远程请求。
- `confirm` 动作携带执行所需的完整快照（连接、传输请求、要删除的连接名等），避免确认期间后台事件改变列表后产生错位。
- 传输面板是浏览界面之上的非模态焦点层（`BrowserState.transfer_panel`）；它打开时按键优先给面板，`q`/`Ctrl+C` 仍可发起退出确认。
- `notice` 为单行短暂提示；任意按键开始时清除，动作可设置新值。错误使用模态 `Message`，避免一闪而过。

### 4.3 文件条目

```rust
pub enum EntryKind { File, Directory, Symlink, Other }

pub struct PaneEntry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
}
```

`RemoteEntry` 与 `PaneEntry` 使用同一组类型/语义。排序规则统一为：目录优先，其次按名称的 Unicode 码点升序；原始列表包含以 `.` 开头的隐藏条目，浏览器层默认过滤，按 `h` 后显示。SFTP 的符号链接不跟随；本地使用 `symlink_metadata`/`DirEntry::file_type` 判断，避免把链接目标当作普通目录。

## 5. 状态机

### 5.1 界面状态机

```mermaid
stateDiagram-v2
    [*] --> Connections
    Connections --> Form: a / e
    Form --> Connections: Esc / 保存成功 / 校验失败(留守)
    Connections --> ConfirmDelete: d
    Connections --> ConfirmSsh: Enter(SSH)
    Connections --> BrowserConnecting: Enter(SFTP/FTP)
    Connections --> ConfirmQuit: q / Ctrl+C
    ConfirmDelete --> Connections: 确认/取消
    ConfirmSsh --> Connections: 取消
    ConfirmSsh --> [*]: 确认 -> 恢复终端 -> OpenSSH
    BrowserConnecting --> Browser: Ready(Ok)
    BrowserConnecting --> Connections: Ready(Err) + Message
    Browser --> ConfirmLeave: Esc（有活动任务）
    Browser --> Connections: Esc（无活动任务）
    ConfirmLeave --> Connections: 确认 -> 取消任务并断开
    ConfirmLeave --> Browser: 取消
    Browser --> ConfirmQuit: q / Ctrl+C
    Browser --> InputRemoteName: n / e
    InputRemoteName --> Browser: 提交 / 取消
    Browser --> ConfirmRemoteDelete: D
    Browser --> ConfirmRemoteMove: v（剪切）
    ConfirmRemoteDelete --> Browser: 确认/取消
    ConfirmRemoteMove --> Browser: 确认/取消
    ConfirmQuit --> [*]: 确认
    ConfirmQuit --> Connections: 取消(浏览时)
    ConfirmQuit --> Browser: 取消(浏览器)
    Connections --> [*]: 确认退出
```

补充：

- 连接管理界面中 `?` 打开 `Help(Connections)`；浏览界面中打开 `Help(Browser)`；帮助层用 `Esc`/`?` 关闭。
- 浏览界面请求远程目录时 `remote.loading = true` 且 `pending = Some(...)`；请求完成前阻止上传、下载、刷新和进入远程目录。远程失败保留原 `cwd` 与列表。worker 对失败的列表请求会用新连接重连并重试一次，以处理服务器空闲断开（例如 FTP 421）；重连与重试都失败才向 UI 报错。
- `BrowserConnecting` 阶段界面显示加载中；`Ready(Err)` 时执行 `leave_browser(force)`，然后打开错误对话框并回到连接管理界面。
- `n`/`e` 打开单行输入框（RemoteMkdir / RemoteRename）；`D` 与剪切后的 `v` 打开确认框（RemoteDelete / RemotePaste）；复制的 `v` 直接提交。对话框按键优先级高于浏览按键，取消不改变远程状态。
- 远程操作提交后 `BrowserState.operation = Some(request)`；收到 `OpDone` 后清空该标记与远程标记，成功时刷新远程列表，剪切成功时清空剪贴板。
- 离开浏览器（包括连接失败、确认离开）必须：设置所有任务取消标志 → 丢弃 `TransferManager` 与 `BrowserSession` → 清空浏览状态和传输面板 → 清空远程请求状态。后台线程在下一个检查点自行结束。
- 退出程序：`should_quit = true`，主循环结束时 drop `App`；`TransferManager::drop` 同样设置取消标志。进程退出后未完成输出可能不完整（见使用指南）。

### 5.2 浏览面板状态

本地面板（`cwd: PathBuf`）与远程面板（`cwd: String`）结构相同：`entries`、选中项（同时存于 `TableState`）、`marks: BTreeSet<String>`、`loading`/`pending`。`BrowserState` 另有 `show_hidden`（默认 `false`）以及本地/远程各自的导航栈（保存目录、选中名称、选中索引）。行为约定：

- 隐藏文件：本地读取与远程列表结果在进入 Pane 前过滤掉名称以 `.` 开头的条目；`h` 切换 `show_hidden` 并刷新本地/请求刷新远程；隐藏状态下立即过滤当前视图（包括远程刷新失败时），显示状态下重新加载以纳入隐藏条目。切换只影响本次浏览会话，不写入配置；标记只对当前可见条目保留。
- 进入目录：成功加载目标后，把当前目录与选中项压入该面板的导航栈，再清空新目录的选中与标记并选中第 0 项。失败不压栈。
- 返回父目录：根目录保持不动；加载父目录成功且栈顶目录等于上级时弹出栈顶并恢复原选中项（优先名称，其次原索引，均不可用则首项），使高亮回到刚离开的子目录；失败不弹栈。进入/返回都会清空标记，刷新不修改导航栈。
- 刷新：本地立即重读；远程请求当前目录。刷新成功后尽量按名称保留选中项和仍然存在的标记；刷新失败时列表保持原样。
- 选中位置在 `entries` 变化时 clamp 到有效范围；空目录选中为 `None`。`Up`/`Down` 在首/尾循环到另一端；页码移动固定为 10 行（PgUp/PgDn，边界不循环）；Home/End 到首/尾。
- 远程操作与上传/下载共用"标记优先、无标记用高亮项"的来源规则：`transfer_entries()`/`remote_sources()` 取标记集合（按列表顺序）或当前高亮条目，并要求每个名称通过 `is_safe_component`；操作完成后清空远程标记。
- 上传/下载来源选择：有标记时取标记集合（按名称排序），否则取当前高亮条目。空目录或空标记无操作并提示。
- 顶层选中项若为 `Symlink`/`Other`，拒绝整个操作并提示；递归过程中遇到的链接/特殊文件跳过。
- 导航栈保存在内存中，离开浏览器即丢弃；隐藏文件开关不持久化。隐藏开关切换与导航栈操作彼此独立：切换显示不会清空栈，返回上级仍按栈恢复可见的选中项。

### 5.3 传输任务状态机

```mermaid
stateDiagram-v2
    [*] --> Queued: 确认上传/下载
    Queued --> Connecting: worker 取出
    Queued --> Cancelled: 取消标志已置位
    Connecting --> Preparing: 连接成功
    Connecting --> Failed: 连接失败
    Preparing --> Running: 计划完成，发送 Started
    Preparing --> Failed: 扫描/计划失败
    Running --> Completed: 全部拷贝且校验通过
    Running --> Failed: I/O、协议或校验错误
    Queued --> Cancelling: 用户取消
    Connecting --> Cancelling: 用户取消
    Preparing --> Cancelling: 用户取消
    Running --> Cancelling: 用户取消
    Cancelling --> Cancelled: 下一检查点发现取消
    Running --> Running: Progress（100ms 节流）
    Connecting --> Connecting: 用户取消但未到检查点
    Completed --> [*]
    Failed --> [*]
    Cancelled --> [*]
```

- 并行执行：共享 FIFO 队列最多同时被 `parallel` 个 worker 取出；每个任务状态独立。排队中的取消只置标志并标记 `Cancelling`，被取到时直接 `Cancelled`。
- `Cancelling` 是 UI 状态；worker 在下一检查点（每个 64 KiB 块前后、每个文件前后、每个目录列表后）检查标志，发送 `Cancelled`。若取消与真实错误同时发生，且标志已置位，则以 `Cancelled` 结束（避免把用户取消显示为失败）。
- 准备阶段（统计目录）同样检查取消标志；对超大目录的"取消"可能在一次目录请求返回后生效。
- 终态包括 `Completed`、`Failed`、`Cancelled`。每个终态事件（除排队取消之外）都可能改变文件系统，App 据此调度刷新。

### 5.4 传输事件与视图

```rust
pub enum TransferEvent {
    Connecting(u64),
    Preparing(u64),
    Started { id: u64, total_bytes: u64, total_files: u64 },
    Progress { id: u64, done_bytes: u64, done_files: u64, current_file: String },
    Finished(u64),
    Failed { id: u64, error: String },
    Cancelled(u64),
}
```

`TransferManager` 维护 `Vec<TransferJobView>`（id、方向、名称、目标、状态、字节/文件进度、当前文件、错误、取消标志），`poll()` 消费 worker 事件并更新视图，返回终态事件供 App 触发刷新、退出确认等活动计数。进度发往 UI 前按 ~100 ms 节流；终态立即发送并附带最终进度（完成时 `done_bytes = total_bytes`）。

`TransferJobView` 状态的百分比计算：总字节 > 0 时按字节；否则总文件 > 0 时按文件；否则（纯空目录或 0 字节）在 `Running` 时显示 100%，其余阶段显示 0%。仅用于显示，不影响执行。

### 5.5 远程文件操作

远程文件管理与列表共用同一个浏览 worker 与同一条连接，命令与事件定义：

```rust
pub enum SessionCommand {
    List { request: u64, path: String },
    Op { request: u64, op: RemoteOperation },
}

pub enum RemoteOperation {
    Mkdir { path: String },
    Delete { paths: Vec<String> },
    Rename { from: String, to: String },
    Copy { sources: Vec<String>, dest_dir: String },
    Move { sources: Vec<String>, dest_dir: String },
}

pub enum SessionEvent {
    Ready(UiResult<RemoteListing>),
    Listed { request: u64, result: UiResult<RemoteListing> },
    OpDone { request: u64, result: UiResult<()> },
}
```

流程与语义：

- `App` 校验 `remote_ready()`（远程目录已加载、无进行中的列表请求或操作）后发起按键：`n`→`Input(RemoteMkdir)`、`e`→`Input(RemoteRename)`、`D`→`Confirm(RemoteDelete)`、`c`/`x`→`remote_clipboard = (Copy/Cut, paths)`、`v`→复制直接提交、剪切为 `Confirm(RemotePaste)`。
- 所有来源经 `remote_sources()`：`browser.remote.transfer_entries()` 取标记集合（无标记时取高亮项），名称须通过 `is_safe_component`，再拼成远程绝对路径。
- `BrowserState::request_operation` 复用 `next_request` 序号，设置 `operation = Some(request)`；worker 顺序处理命令，避免并发修改同一连接。
- worker 执行 `execute_remote_operation`：`Mkdir` 调 `create_dir`；`Delete` 依次 `delete_path`（目录递归，遇首个错误即停）；`Rename` 先 `path_exists(to)` 检测，目标存在则报"不覆盖"，否则 `rename_path`；`Copy` 对每个源 `join_remote(dest_dir, basename)` 后 `copy_path`；`Move` 先检查目标不存在再 `rename_path`。
- `operation_with_reconnect` 在首次失败后用新连接重连并重试一次；重连失败返回包含首次错误与重连原因的文本，重试仍失败返回第二次错误。列表请求也采用同样的"失败重连重试一次"策略。
- 操作**非事务**：多条目部分失败时先完成的更改保留，不回滚。复制拒绝符号链接/特殊文件；删除把符号链接作为链接本身移除，不跟随目标；`Rename`/`Move` 目标已存在一律失败、不覆盖。
- `OpDone` 到达后 `handle_operation_done` 校验请求号匹配，清空 `operation` 与远程标记；成功时提示并请求刷新远程目录，剪切（Move）成功时清空 `remote_clipboard`。错误以 `Message` 对话框展示（不含密码）。
- 完成后的刷新沿用目录导航与选择保留规则；若此时远程正在加载则延后到后续 tick。

## 6. 关键流程

### 6.1 SSH 交接

```mermaid
sequenceDiagram
    participant U as 用户
    participant A as App
    participant M as main
    participant T as 终端
    participant S as OpenSSH

    U->>A: Enter（SSH 标签选中主机）
    A-->>U: 确认框 user@host:port
    U->>A: Enter / y
    A->>M: should_quit = true, ssh_to_launch = Some(conn)
    M->>T: 退出 TUI 循环；关闭 bracketed paste；ratatui 恢复 raw/alt
    M->>S: Command::status（参数数组，不经过 shell）
    Note over M,S: 密码为空：ssh -p PORT -o StrictHostKeyChecking=accept-new -- user@host<br/>密码非空：sshpass -e ssh ...（SSHPASS 环境变量）
    S->>T: 交互式会话（继承 stdin/stdout/stderr）
    S-->>M: 退出码
    M->>M: 透传退出码并结束
```

- 子进程参数完全由程序构造，不经过 shell 拼接；目标参数前加 `--`，主机/用户已在配置校验中禁止以 `-` 开头和包含空白。
- 有密码时，Unix 使用 `sshpass -e` 并通过 `Command::env("SSHPASS", pwd)` 传递，密码不出现在进程参数中；Windows 按现有习惯使用 `win-sshpass -p`，文档标注未验证。
- 启动 SSH 的线程是主线程；`EventHandler` 不持有读 stdin 的后台线程，避免与子进程争抢输入。
- 子进程退出码通过 `std::process::exit(code)` 透传；若启动失败，错误在终端恢复后由 `main` 返回给 color-eyre 输出。

### 6.2 新增/编辑连接

```text
按 a:
    form = ConnectionForm::new(tab, 当前协议)   // 空字段、端口默认 22/21
按 e:
    form = ConnectionForm::edit(tab, 选中连接)  // 填入现有值
表单内:
    Tab/Shift+Tab/Up/Down 切换字段
    字符/Backspace/Delete/Left/Right/Home/End 修改 InputField
    Enter:
        收集并 trim 字段 -> validate（空值、控制字符、- 开头、端口、重名）
        失败: form.error = Some(原因)，停留
         成功:
             取走表单密码 -> password_store.set(conn, pwd)（空密码清除凭据）
             在 Config 副本上应用新增/替换（pwd 保持为空）-> Config::validate()
             store.save()（临时文件 + 重命名）
            失败: form.error = Some(保存错误)，内存配置不变，停留
            成功: 提交到 App，关闭表单，设置选中项，notice
    Esc: 放弃并关闭
保存后:
    conn_type 与所在段落保持一致；密码在凭据存储，配置不含 pwd；列表立即重绘
```

删除流程类似：`d` 打开确认框（记录协议与名称）→ 确认后 `password_store.delete(conn)` → 从副本删除 → `validate` → 保存成功才提交；取消或失败不改内存配置。

启动时 `App::new` 调用 `migrate_legacy_passwords`：对每个非空 `pwd` 调 `password_store.set` 并 `mem::take` 清空内存字段；配置文件本身不改写，直到下一次 `save` 才写出不含 `pwd` 的版本。需要连接时 `connection_for_use` 从 `password_store.get` 解析密码并填入临时 `Connection.pwd`。

### 6.3 SFTP/FTP 连接与浏览

1. Enter 触发 `enter_browser(conn)`：读取本地 `current_dir`，本地列表失败则错误对话框并返回；创建 `BrowserSession` 与 `TransferManager`，`screen = Browser`，远程 `loading = true`。
2. 浏览线程在独立线程内创建 current-thread Tokio Runtime，连接并列出 `.`，发送 `Ready`；App 在 tick 中消费。
3. `Ready(Ok)`：设置远程 `cwd` 与条目，清空 loading。`Ready(Err)`：离开浏览器、回到连接管理并弹出消息。
4. 导航：本地同步；远程发送 `List`。请求序号保存在 `pending`，过期响应（序号不匹配）忽略。
5. 请求重试：浏览 worker 执行 `list_dir` 失败后，使用配置中的连接信息新建 `RemoteClient` 并重试一次该列表请求；重连成功但重试仍失败时返回第二次错误，重连失败时返回包含首次错误与重连失败原因的错误。只有重连或重试最终失败才向 UI 上报。
6. 刷新：本地立即；远程在无 pending 时发送。传输终态触发 `refresh_needed`，若当时远程正在加载则延后到下一个 tick，请求 `cwd` 并保留选中。
7. 离开：按 5.1 的顺序清理；浏览线程在处理完当前命令后因 sender 关闭退出。
8. 远程文件操作：按 5.5 发起 `Op`，worker 用同一连接执行并在失败时重连重试一次；`OpDone` 到达后清空标记、成功时刷新远程列表。

### 6.4 传输流程

```mermaid
sequenceDiagram
    participant A as App
    participant M as TransferManager
    participant W as 传输工作池
    participant E as 引擎
    participant C as RemoteClient
    participant F as 本地文件系统

    A->>A: Space 标记 / 高亮选择 -> 校验顶层类型
    A->>A: 生成确认框（携带 Vec<TransferRequest>）
    A->>M: enqueue 多个请求（确认后）
    M->>W: 入共享 FIFO 队列（不阻塞）
    W-->>M: Connecting(id)
    W->>C: RemoteClient::connect
    W-->>M: Preparing(id)
    W->>E: 构造计划（扫描本地/递归列出远程）
    E->>C: list_dir（下载）
    W-->>M: Started { totals }
    W->>E: execute（最多 N 个任务并行）
    E->>C: file_size（续传判断）
    E->>C: upload_file_from / download_file_from（按偏移续传）
    E->>F: 读写分块（64 KiB）
    E-->>W: on_bytes(n)
    W-->>M: Progress（节流）
    E->>C: sha256_file（远端目标/源）+ 本地 SHA-256
    E-->>W: 完成 / 错误（或取消标志）
    W-->>M: Finished / Failed / Cancelled
    M-->>A: poll 返回终态事件
    A->>A: 本地刷新；调度远程刷新
    ```

工作池由 `[transfer].parallel` 个线程组成（默认 4，上限 16）；任务在共享 FIFO 队列中等待，任一空闲线程可领取。每个任务独立连接、独立取消标志；最多 N 个任务同时运行。每个文件在拷贝后独立执行 SHA-256 校验；校验期间进度停在文件边界，`current_file` 显示"校验：文件名"。

## 7. 协议后端设计

### 7.1 统一远程接口

`remote/mod.rs` 定义唯一入口，App/传输引擎不直接依赖 SFTP/FTP 库：

```rust
pub const CHUNK_SIZE: usize = 64 * 1024;
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub enum RemoteKind { File, Directory, Symlink, Other }

pub struct RemoteEntry {
    pub name: String,
    pub kind: RemoteKind,
    pub size: u64,
}

pub struct RemoteListing {
    pub path: String,           // 服务器解析后的当前目录
    pub entries: Vec<RemoteEntry>, // 目录优先、名称升序
}

pub enum RemoteClient { Sftp(sftp::SftpClient), Ftp(ftp::FtpClient) }

impl RemoteClient {
    pub async fn connect(conn: &Connection, known_hosts: &Path) -> Result<Self>;
    pub async fn list_dir(&mut self, path: &str) -> Result<RemoteListing>;
    pub async fn ensure_dir(&mut self, path: &str) -> Result<()>;
    pub async fn upload_file(
        &mut self,
        local: &Path,
        remote: &str,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()>;
    pub async fn download_file(
        &mut self,
        remote: &str,
        local: &Path,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()>;
    /// None = 目标不存在；Some(len) = 普通文件长度；目录等类型错误。
    pub async fn file_size(&mut self, remote: &str) -> Result<Option<u64>>;
    pub async fn upload_file_from(
        &mut self,
        local: &Path,
        remote: &str,
        offset: u64,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()>;
    pub async fn download_file_from(
        &mut self,
        remote: &str,
        local: &Path,
        offset: u64,
        cancel: &AtomicBool,
        on_bytes: &mut dyn FnMut(u64),
    ) -> Result<()>;
    /// 读取远端完整文件并返回小写十六进制 SHA-256（64 字符）。
    pub async fn sha256_file(&mut self, remote: &str, cancel: &AtomicBool) -> Result<String>;
    /// 远端路径是否存在。
    pub async fn path_exists(&mut self, remote: &str) -> Result<bool>;
    /// 创建空目录（父目录须已存在）。
    pub async fn create_dir(&mut self, remote: &str) -> Result<()>;
    /// 删除文件、符号链接或整个目录树；符号链接按链接本身删除。
    pub async fn delete_path(&mut self, remote: &str) -> Result<()>;
    /// 重命名/移动路径（目标已存在时由调用方先检测，不覆盖）。
    pub async fn rename_path(&mut self, from: &str, to: &str) -> Result<()>;
    /// 在远端复制文件或目录树；符号链接/特殊文件拒绝，目标已存在报错。
    pub async fn copy_path(&mut self, from: &str, to: &str) -> Result<()>;
}
```

约定：

- 所有远程路径为 POSIX 字符串；`list_dir` 返回服务器解析后的路径（SFTP `canonicalize`，失败时回退传入路径；FTP `PWD`）。
- `ensure_dir` 只保证**最后一级**目录存在；父目录必须已存在（引擎按父→子顺序调用）。已存在目录视为成功；同名文件或其他类型报错。
- `upload_file`/`download_file` 是完整覆盖传输（offset 0）：覆盖目标、按 64 KiB 分块、每块成功写入后调用 `on_bytes(块长度)`；开始时和每块前检查 `cancel`，置位时返回带 "transfer cancelled" 的错误。
- `file_size` 不存在返回 `Ok(None)`，普通文件返回长度（空文件 0），目录/其他类型或协议错误返回带路径上下文的 `Err`；FTP 需服务器支持 `SIZE`。
- `upload_file_from`/`download_file_from` 的 `offset` 表示目标已有前缀大小：offset=0 等价于创建/截断；offset>0 不截断，校验目标已有长度等于 offset 后从该偏移继续。上传时本地从 offset 读取并写入远端 offset；下载时远端从 offset 读取并写入本地 offset。`on_bytes` 只统计本次新增字节。offset>0 要求目标续传数据已经存在且大小一致，由引擎在调用前确定。FTP 自动使用 `REST`；不支持 `REST` 的服务器返回可读错误。
- `sha256_file` 读取完整远端文件并返回小写十六进制 SHA-256（64 字符），用于完成后的传输校验；读取期间同样检查 `cancel`。
- `path_exists` 判断远端路径是否存在，用于重命名/移动前检查目标是否已存在（存在则失败、不覆盖）。
- `create_dir` 只创建最后一级空目录，父目录须已存在；已存在目录视为成功。
- `delete_path` 删除文件、符号链接或目录树；目录按自底向上递归删除，符号链接按链接本身删除、不跟随目标。
- `rename_path` 对应 SFTP `rename` 与 FTP `RNFR`/`RNTO`；调用方须先用 `path_exists` 检查目标，避免覆盖。
- `copy_path` 在远端复制：两端都通过本地临时文件中转（先 `download_file` 到临时文件、再 `upload_file` 到目标）；拒绝符号链接/特殊文件，目标已存在报错；目录递归复制；部分失败不回滚。
- `list_dir` 不跟随符号链接；符号链接与特殊文件以 `RemoteKind::Symlink/Other` 返回。
- 浏览 worker 在 `list_dir` 失败后会重连并重试该请求一次；接口本身不隐藏该重试，调用方（`BrowserSession`）负责实现。重试也必须遵守取消/失败语义，不无限重试。
- 错误统一为 `color_eyre::Result`，使用 `wrap_err_with` 补充主机/路径上下文。取消与真实错误的区分由引擎结合取消标志完成。
- `RemoteClient::connect` 按 `conn.conn_type` 分发；`Ssh` 不在 remote 中处理（编译期由 `ConnType` 匹配兜底）。

路径工具（`remote/mod.rs`，纯函数可单测）：

```rust
pub fn normalize_remote(path: &str) -> String; // 折叠 . 与 ..，保留前导 /
pub fn join_remote(base: &str, child: &str) -> String; // 仅拼接单个普通组件
pub fn parent_remote(path: &str) -> String;
pub fn is_safe_component(name: &str) -> bool; // 非空、非 ./..、不含路径分隔符、控制字符或 NUL
```

### 7.2 SFTP 后端（`remote/sftp.rs`）

- 依赖：`russh = 0.62`、`russh-sftp = 3.x`、`tokio`（current-thread runtime，由 worker 创建）。
- **主机密钥**：`russh::client::Handler` 实现 `check_server_key`：
  - 用 `russh::keys::check_known_hosts_path(host, port, key, known_hosts)` 校验 `~/.ssh/known_hosts`；
  - 已知且匹配 → 接受；
  - 未知（返回 `Ok(false)`）→ `learn_known_hosts_path` 追加记录（TOFU，首次信任），再接受；目录不存在时创建；
  - 密钥变化（`KeyChanged`）→ 返回错误并拒绝连接，错误文本包含主机、端口与 known_hosts 行号；
  - 其他 known_hosts 读取错误也拒绝，不静默接受。
  - `known_hosts` 路径由调用方传入（`~/.ssh/known_hosts`），便于测试用临时文件。
- **连接**：`tokio::time::timeout(CONNECT_TIMEOUT, client::connect(Arc::new(config), (host, port), handler))`；认证 `authenticate_password(user, pwd)`；`AuthResult::success()` 为假时返回"认证失败"，不细分密码/账户以免泄露。打开 session 通道，请求 `sftp` 子系统，`SftpSession::new_with_config(stream, Config { request_timeout_secs: 30, ..Default })`。同时保留 `Handle` 防止连接被释放。
- **列表**：`canonicalize(path)`（失败回退原路径）后 `read_dir`；`file_type()` → Dir/File/Symlink/Other；目录大小置 0；元数据大小转 `u64`；过滤 `.`/`..`；排序。
- **目录**：`metadata`/`try_exists` 判断存在且为目录；不存在则 `create_dir`；已存在同名文件报错。
- **大小**：`metadata(remote)`；不存在返回 `None`，普通文件返回长度，目录/其他类型报错。
- **上传**：offset=0 用 `CREATE | TRUNCATE | WRITE`；offset>0 打开 `CREATE | WRITE`（不截断）并校验远端元数据长度等于 offset，本地 `File` seek(offset)（`tokio::io::AsyncSeekExt` / `SeekFrom::Start`）→ 64 KiB 循环读取 → `write_all` → `flush`/`shutdown`；每块检查取消；每个新块写成功后 `on_bytes(n)`。目标父目录由引擎保证。旧的 `upload_file` 等价于 offset=0。
- **下载**：`open(remote)`；offset>0 时远端 seek(offset)、本地打开已有文件并校验长度后 seek(offset)；offset=0 时本地创建/截断。64 KiB 读取写入，flush；取消/失败时丢弃未完成句柄。先打开远端再动本地，避免远端错误截断已有本地文件。
- **哈希**：打开远端普通文件，64 KiB 读取更新 `sha2::Sha256`，返回小写 `hex`；每块前检查取消。
- **远程操作**：`path_exists` 用 `try_exists`；`create_dir` 用 `create_dir`；`delete_path` 用 `symlink_metadata` 判断类型，目录自底向上递归 `remove_dir`，链接/文件用 `remove_file`；`rename_path` 用 `rename`；`copy_path` 传输普通文件到本地临时文件再上传，链接/特殊文件报错，先检查目标不存在。
- **并发**：每个浏览/传输连接只在其线程内使用；`SftpSession` 自身支持并发请求，但 v0.1 不跨线程共享。

### 7.3 FTP 后端（`remote/ftp.rs`）

- 依赖：`suppaftp = 13.x`（同步 API，纯 FTP；不启用 TLS feature）。
- **连接**：解析目标地址（`ToSocketAddrs`，取首个地址）→ `FtpStream::connect_timeout(addr, CONNECT_TIMEOUT)` → 设置控制连接读超时（30 s）→ `login(user, pwd)`。登录失败带主机与端口上下文。连接后使用二进制传输类型（`TYPE I`），避免 ASCII 转换破坏文件。
- **当前目录**：FTP 是会话有状态协议。后端记录/依赖服务器当前工作目录；`list_dir(path)` 先 `CWD(path)`，再 `PWD` 取解析后路径，然后列出内容。所有引擎传入的远程路径来自列表返回的绝对 `PWD` 或 `join_remote`，按绝对路径处理。
- **列表**：先尝试 `MLSD`，逐行用 `suppaftp::list::ListParser::parse_mlsd` 解析，过滤 `.`/`..`；如果服务器不支持 `MLSD`（命令失败），回退到 `LIST`，优先尝试 POSIX 解析再尝试 DOS 解析。解析失败不静默丢条目：返回带原始行的错误。`type=dir` 映射目录，`type=OS.unix=slink:*` 映射符号链接，其他映射文件。大小取自解析结果。排序。
- **目录**：`ensure_dir(path)`：根路径直接成功；否则先 `MKD(path)`，失败则尝试 `CWD(path)` 验证它确实是已存在目录并成功，否则返回原错误；成功后当前目录可能变化，后续操作都会重新定位到目标父目录。已有同名文件时 `CWD` 会失败，因此报错。
- **大小**：定位父目录后 `SIZE(basename)`；文件不存在返回 `None`（识别 550 FileUnavailable），网络/权限错误照常返回。
- **上传**：定位到目标父目录（`CWD(parent)`）→ offset>0 时 `resume_transfer(offset as usize)` 发送 `REST`，offset=0 不发送 → `put_with_stream(basename)` → 本地 seek(offset) 后分块写入 → 每块成功写入后 `on_bytes(n)` → `finish()` 读取服务器 226/250 完成应答。取消/错误时丢弃 `TransferStream`（Drop 尽力关闭数据连接并完成控制序列，最多等待约 1 秒）。
- **下载**：定位父目录 → offset>0 时 `resume_transfer(offset as usize)` → `retr_as_stream(basename)` → 本地按 offset 打开并写入 → `finish()`。取消/错误时丢弃流。每个任务使用独立连接，失败/取消不会影响浏览会话。
- **哈希**：定位父目录 → `retr_as_stream(basename)` → 分块读取更新 SHA-256 → `finish()`；不写本地文件。
- **远程操作**：`path_exists` 通过父目录列表判断；`create_dir` 用 `MKD`（已存在目录视为成功）；`delete_path` 从父列表读取类型，目录递归 `RMD`、文件/链接用 `DELE`（链接不跟随）；`rename_path` 用 `RNFR`/`RNTO`；`copy_path` 下载到本地临时文件再上传，拒绝链接/特殊文件，先检查目标不存在。
- FTP 的 `SIZE` 与 `REST` 是续传所需的服务端能力；服务器不支持时相关续传任务失败并显示该能力错误。SHA-256 校验通过 `RETR` 读取完整文件，不依赖 `SIZE`/`REST`；关闭续传后普通完整传输也不依赖它们。
- 文件名中的空格与常见 UTF-8 字符按服务器支持处理；含换行/控制字符的名称不保证可用（v0.1 不支持此类名称）。FTP 路径按 POSIX 语义。
- 明文 FTP 的限制与警告写入文档；不尝试自动升级 TLS（非目标）。

### 7.4 路径安全

- 远程列出的名称在写入本地前必须通过 `is_safe_component`：拒绝空串、`.`、`..`、包含 `/`、`\`、NUL 或控制字符的名称（FTP 解析器可能返回带路径的异常条目）。控制字符的拒绝同时避免 FTP 命令注入。下载计划只把通过校验的名称拼到目标目录下，测试覆盖 `../../etc/passwd` 类名称。
- 上传到远程的目标名来自本地条目名或用户选择时的名称；同样通过组件校验，且不含 `/`、`\` 与控制字符。
- 远程导航的 `join_remote` 只接受单个组件；父目录用 `parent_remote` 并限制在根。UI 不应把用户输入直接当远程路径；v0.1 不提供路径直接输入。
- 本地当前目录与本地路径计算使用 `PathBuf`；目录条目名会转为 `String`（有损 UTF-8）用于展示、标记与传输目标名。因此 v0.1 要求参与传输的本地条目名为合法 UTF-8 且满足安全组件规则；非 UTF-8 本地文件名显示可能含替换字符，并按不支持处理（列入路线图）。

## 8. 传输引擎设计

传输引擎位于 `transfer.rs`，由纯计划函数与执行函数组成，在传输线程内通过 current-thread Tokio runtime 调用异步后端。

### 8.1 请求与计划

```rust
pub enum TransferRequest {
    Upload {
        connection: Connection,
        local: PathBuf,
        name: String,
        is_dir: bool,
        target_dir: String,
    },
    Download {
        connection: Connection,
        remote: String,
        name: String,
        is_dir: bool,
        size: u64,
        target_dir: PathBuf,
    },
}

struct UploadFile { local: PathBuf, remote: String, size: u64 }
struct DownloadFile { remote: String, local: PathBuf, size: u64 }

struct UploadPlan {
    base_dir: String,
    dirs: Vec<String>,          // 先创建；按父→子
    files: Vec<UploadFile>,
    total_bytes: u64,
    total_files: u64,
}
struct DownloadPlan {
    target_dir: PathBuf,
    dirs: Vec<PathBuf>,         // 先创建；按父→子
    files: Vec<DownloadFile>,
    total_bytes: u64,
    total_files: u64,
}
```

**上传计划**：

1. 校验 `name = is_safe_component`；`source = local`；读取 `symlink_metadata(source)`，错误带本地路径。
2. 顶层若是符号链接或其他特殊文件 → 失败；目录则 `target_root = join_remote(target_dir, name)`，先把 `target_root` 加入 `dirs`，再递归扫描；文件则只生成一条 `UploadFile { remote = join_remote(target_dir, name) }`。传入的 `is_dir` 只作展示/确认，实际以文件系统元数据为准。
3. 递归使用 `read_dir`，对每个子项用 `symlink_metadata`：目录 → 加入 `dirs` 并递归；普通文件 → 加入 `files` 并累加大小；符号链接/特殊文件 → 跳过。
4. 排序子项名称以获得稳定计划；目录先于文件写入计划。`base_dir` 总是先调用 `ensure_dir`，以容忍目标目录在传输期间被删除（创建失败则任务失败）。
5. 若顶层文件已不可读，准备阶段返回错误；文件在传输中消失则在打开/读取时报错。

**下载计划**：

1. 校验 `name`；`local_root = target_dir.join(name)`；顶层 `remote` 来自请求（已经由远程当前目录 + 名称拼成）。
2. 顶层为文件：计划只有一条 `DownloadFile { remote, local: local_root, size: 请求中的 size }`；不调用列表。
3. 顶层为目录：先把 `local_root` 加入 `dirs`，递归调用 `list_dir`。每个条目：`Symlink/Other` 跳过；`Directory` 构造安全的本地子路径、加入 `dirs` 并递归（远程路径 = `join_remote(dir_remote, name)`）；`File` 构造本地路径、加入 `files` 并累加大小。每次列目录与递归前检查取消。
4. 任何远程条目名称不通过 `is_safe_component` → 整个计划失败（不静默跳过）。本地目录创建在计划中不产生副作用；执行阶段才 `create_dir_all`。
5. 空目录：`files` 为空但 `dirs` 含根，因此下载/上传都会创建空目录。

**执行**：

- 上传：`ensure_dir(base_dir)` → 按 `dirs` 顺序 `ensure_dir` → 对每个文件 `upload_file`。`done_files` 在文件成功结束后递增；字节进度来自 `on_bytes`。
- 下载：`fs::create_dir_all(target_dir)` 确保目标根存在（可能被删除）→ 按 `dirs` 顺序 `create_dir_all` → 对每个文件 `download_file`。
- 两种方向都在每个文件和每块前后检查取消；失败时立即停止后续步骤并保留已完成/部分文件；错误加上方向、源和目标的上下文。
- 进度回调由 worker 包装：`on_bytes` 更新 `done_bytes` 并按 100 ms 节流发送 `Progress`；`Started` 在计划完成后发送，包含总计；`Finished` 前发送一次最终 `Progress`（如有需要）。

### 8.2 队列与 worker

- `TransferManager::new()` 创建通道并启动名为 `sshm-transfer` 的线程。线程创建 current-thread Tokio runtime；循环 `recv()` 接收 `(TransferJob, Arc<AtomicBool>)`。
- 每个任务：检查取消 → 发送 `Connecting` → `RemoteClient::connect`（连接失败 → `Failed`）→ 发送 `Preparing` → 调用计划函数 → 发送 `Started` → 执行 → `Finished`/`Failed`/`Cancelled`。每个任务使用新连接，任务结束丢弃客户端；不再复用连接，避免认证/状态污染。
- 任务结束（包括失败/取消）后继续下一任务。worker 退出条件：命令 channel 关闭；若在任务中，先完成或取消当前任务再退出。
- 取消标志由 `Arc<AtomicBool>` 表示，Manager 存入任务视图（不暴露给 UI 渲染）。`cancel(id)` 对非终态任务置位并把状态设为 `Cancelling`；worker 上报 `Cancelled` 后恢复终态。
- App 的 `tick` 调用 `poll()` 排空事件；每个终态事件使 `refresh_needed = true`，在 tick 末尾尝试本地刷新与远程刷新。刷新不阻塞 UI。若远程当前正在加载，刷新延后到后续 tick。
- 进度百分比与显示：总字节 > 0 用字节，否则总文件 > 0 用文件，否则按空目录处理。`TransferJobView` 保存总计、当前文件与错误文本。

## 9. 界面设计

### 9.1 连接管理界面

```text
 sshm — 连接管理                                          ? 帮助  q 退出
 ┌ SSH ─┐ SFTP   FTP
 │                                                                        │
 │  名称                 主机                    端口    用户              │
 │ ▸ prod-web            10.0.0.10               22      deploy            │
 │   staging              staging.example.com    2222    ops               │
 │                                                                        │
 └ 连接列表 ─────────────────────────────────────────────────────────────┘
 ↑/↓ 循环移动  Tab/←/→ 切换标签  Enter 连接  a 新增  e 编辑  d 删除  状态提示
```

- 标签顺序固定为 `SSH / SFTP / FTP`，与配置文件段落分离但由 `ConnType` 对应；每个标签保留自己的 `TableState`。
- 列表 `Up`/`Down`（及 `k`/`j`）在首尾循环；空列表不改变选中。
- 空列表显示居中的空状态提示（如"暂无 SSH 连接，按 a 新增"），不显示空表头也可。
- 选中行使用反显/青色粗体；协议标签高亮；活动标签与边框一致。颜色只作辅助，文字与符号（`▸`）仍表达状态。
- 底部状态行优先显示 `notice`，否则显示按键提示。窗口宽度不足时由 ratatui 截断，不 panic。

### 9.2 双栏浏览界面

```text
 SFTP · asset-sftp (sftp@127.0.0.1:22)                  已连接
 ┌ 本地 /home/dev/project ───────────┐ ┌ 远程 /srv/app ─────────────────┐
 │ 名称           大小      类型     │ │ 名称             大小   类型   │
 │ ▸ src/         -         DIR      │ │ ▸ releases/      -      DIR    │
 │   Cargo.toml   2.1 KiB   FILE     │ │   run.sh         410 B   FILE  │
 │   logs ->       -         LNK     │ │                                │
 └──────────────────────────────────┘ └────────────────────────────────┘
 上传 1/2  inbox.tar 45% [██████░░░░] · 队列 1 进行中 1 排队 · t 传输
  Tab 切换面板  Enter 进入  Backspace 上级  Space 标记  h 隐藏  u 上传  d 下载
  n建 D删 e改 c/x/v 剪贴  t 面板  ? 帮助
```

- 活动面板边框/标题高亮；非活动面板使用暗色。远程加载时在面板内容区域显示"加载中…"，并暂时屏蔽远程操作；本地面板仍可移动。
- 默认隐藏以 `.` 开头的条目；`h` 同时切换本地与远程面板并在通知中提示状态（会话级，不持久化）。切换显示后重新加载；隐藏时立即从当前视图过滤。刷新失败时隐藏状态仍一致，显示隐藏文件则等待下一次成功刷新。
- 目录导航使用栈：进入子目录保存父目录及选中项；返回上级成功后恢复高亮到刚离开的子目录；根目录或失败请求不改变栈。刷新与 `h` 切换不清空栈。
- 表格列：名称（`Fill`，目录以 `/` 结尾，符号链接以 `@` 结尾，可附加标记 `●`）、大小（右对齐，人类可读）、类型（`DIR/FILE/LNK/OTH`）。`PaneEntry` 保证目录优先。
- `Up`/`Down` 在首尾循环；`PgUp`/`PgDn`/`Home`/`End` 保持边界行为。
- 进度条仅显示当前活动任务；无任务时显示空。全局队列统计来自 `TransferManager::active_count` 等。
- 底栏按键提示在宽度不足时截断；`?` 提供完整帮助。
- 远程操作按键 `n`/`D`/`e`/`c`/`x`/`v` 与上传下载共用标记来源；帮助中含"远程：n 建目录 D 删除 e 重命名 c/x/v 复制/剪切/粘贴"，80×24 下底部提示含 `n建 D删 e改 c/x/v 剪贴`。
- 传输面板为居中弹出层，详见 9.4。
- 错误（列表失败、操作失败）使用居中 `Message` 对话框并暂停当前屏幕按键，避免误操作。

### 9.3 对话框

- **确认框**：标题（如"确认交接 SSH"）、多行说明（目标/影响/覆盖提示）、底部"Enter/y 确认 · Esc/n 取消"。确认动作携带快照。传输确认明确提示：同名文件覆盖、目录合并、可续传已有部分文件、完成后进行 SHA-256 校验；SSH 确认明确退出 TUI 并交给系统 OpenSSH。
- **表单**：标题"新增 SSH 连接"/"编辑 SFTP 连接"；顶部显示协议（不可编辑）；字段依次名称、主机、端口、用户、密码；焦点行左侧标记 `▸`，字段使用明显边框/反显前缀；密码用 `•` 掩码；底部显示错误（红色）与操作提示。终端光标定位在当前字段的编辑位置。
- **消息**：标题 + 自动换行的错误/提示文本 + "Enter/Esc 关闭"。长错误将保留完整文本，可通过提高高度/换行显示；必要时内容超出可使用滚动（v0.1 至少保证常见错误完整显示）。
- **单行输入（远程）**：`n` 标题"新建远程目录"、`e` 标题"重命名远程条目"，字段为目录/新名称；提交前校验安全组件，目标已存在则失败不覆盖；与连接表单共用 `InputField`，密码掩码规则不适用于此输入框。
- **远程操作确认**：`D` 显示"确认删除远程条目"（最多预览 5 条，提示目录递归删除、不可撤销）；剪切后 `v` 显示"确认移动远程条目"（提示目标已存在时失败、不覆盖）。复制的 `v` 不确认。
- **帮助**：标题"帮助" + 当前界面分组按键列表 + Esc/? 关闭。
- 所有对话框使用 `Clear` 清除背景并以 `Block::bordered().title(...)` 绘制；颜色与主界面一致。

### 9.4 传输面板

```text
 ┌ 传输任务 · 并行 2/4 ──────────────────────────────────────────┐
 │ #  方向   名称                  状态       进度                 │
 │ 1  上传   app/                 运行中     67%  12.4/18.5 MiB  │
 │ 2  下载   backups/             运行中     12%                  │
 │ 3  上传   logs/                排队       -                    │
 │ 4  上传   notes.txt            失败       permission denied    │
 │                                                                │
 │ 选中 #1：上传 ./app -> /srv/app/app                            │
 │ 当前文件：src/assets/logo.png                                  │
 │ ↑/↓ 循环选择  x 取消  Esc/t 关闭                                │
 └────────────────────────────────────────────────────────────────┘
```

- 列表显示全部任务（包括已完成/失败/已取消，最多由内存保留；v0.1 不限制，关闭浏览器即清除）。
- `Up`/`Down`（及 `k`/`j`）在首尾循环；`PgUp`/`PgDn` 每次 10 行并保持边界。
- 多个任务可同时为 `运行中`；面板标题/状态栏显示并行运行数/上限与排队数。选中任务后下方详情显示完整名称、方向与目标、设置行（并行/续传/校验）、当前文件、错误文本（换行）；校验阶段当前文件显示"校验：…"。
- 取消终态任务无效果并提示；取消非终态任务置取消标志并显示 `Cancelling`。
- 关闭面板不取消任务；任务继续在后台运行并刷新进度条。
- 面板打开时 `q`/`Ctrl+C` 仍可请求退出（确认框取消后回到面板，面板保持打开）；其他按键优先由面板处理。

### 9.5 颜色与可访问性

- 主色：青色（活动/选中边框与标题），绿色成功，黄色警告/取消中，红色错误，暗灰辅助文本。无背景色块依赖，适配浅色/深色终端。
- 所有状态既有颜色也有文字/符号；删除、退出、覆盖、连接交接等破坏性操作需确认。
- 密码不显示、不写入通知/错误/dialog；连接配置行不显示密码。
- 终端最小推荐 80×24；更小窗口由 ratatui 裁剪，不 panic；表单/弹出层按百分比布局并设置最小可读约束。

## 10. 安全设计

### 10.1 信任边界与威胁

| 资产/入口 | 威胁 | 缓解 |
| --- | --- | --- |
| 远程凭证 | 配置文件泄露、本机其他用户读取、日志/通知泄露 | 密码不写入 TOML，默认存入系统凭据存储（keyring，服务 `sshm`）；`SSHM_PASSWORD_STORE=memory` 用于测试/临时会话；配置 0600 仅含非敏感字段；列表/对话框/错误/通知不展示密码；凭据用户名不含显示名，重命名不丢密码 |
| SSH 命令参数 | 主机/用户名被构造为选项注入 | 配置校验禁止空白、控制字符、前导 `-`；使用参数数组与 `--`；不使用 shell |
| SSH 密码传递 | 进程列表泄露 | Unix 用 `sshpass -e` + `SSHPASS` 环境变量；Windows 兼容分支使用 `-p` 并标注限制 |
| SFTP 主机密钥 | MITM | known_hosts 校验；首次 TOFU 写入；变化拒绝；读取失败拒绝；不使用"接受所有" |
| FTP | 明文嗅探 | 文档明确警告；不作安全传输承诺；未来 FTPS |
| 远程/本地路径 | 路径穿越、覆盖/删除意外 | 下载名称组件校验；目录只在用户确认后覆盖/合并；不跟随符号链接；上传目标限制在所选远程当前目录 |
| 传输覆盖 | 误覆盖重要文件 | 每次传输前确认，提示将覆盖/合并；目录合并需确认 |
| 远程文件操作 | 误删/误覆盖、符号链接逃逸、部分失败难恢复 | 删除与剪切（移动）需确认；目标已存在一律失败、不覆盖；复制拒绝符号链接/特殊文件，删除按链接本身移除；操作在 worker 中异步执行，失败重连重试一次，不事务回滚 |
| 传输内容损坏/静默篡改 | 数据完整性受损 | 默认对每个文件做 SHA-256 源/目标校验；不匹配即失败；校验是完整性检查，不替代 SFTP 主机认证或对 FTP 明文的信任判断 |
| 终端状态 | raw mode/备用屏幕未恢复导致终端不可用 | ratatui `run` 清理 + 退出前显式退出；bracketed paste 在正常退出与 panic hook 中关闭 |
| 依赖供应链 | 恶意 crate | 仅使用 crates.io 主流库；Cargo.lock 固定版本；`cargo deny` 可在后续加入（v0.1 未启用） |

### 10.2 已知限制（明确接受）

- 密码不写入配置、默认存于系统凭据存储；`SSHM_PASSWORD_STORE=memory` 为非持久模式，进程退出后丢失；依赖 OS 提供钥匙串/凭据管理器/Secret Service。FTP 仍为明文传输。
- SFTP 仅密码认证；没有 known_hosts 管理界面，TOFU 首次自动信任，依赖用户核对指纹（错误/日志不提供指纹 UI，只能通过 `~/.ssh/known_hosts` 查看；属于路线图）。
- 路径校验只针对名称组件与当前目录拼接，不处理恶意服务器在目录列表之外返回的任意路径；SFTP/FTP 服务器被视为受信任对端（FTP 明文则不可信）。
- 远程复制/移动目标已存在时失败、不覆盖；远程操作非事务，多条目部分失败不回滚；复制拒绝符号链接/特殊文件，删除按链接本身移除。
- `sshpass` 的环境变量在同用户进程内可见；需要更强的密码保护应改用密钥/agent 认证，密码本身虽已存入系统凭据存储，但传递给 `sshpass` 时仍会进入环境变量。
- 非 UTF-8 本地文件名不支持可靠操作；FTP 浏览连接没有主动心跳，仅在某次列表失败时重连并重试一次。
- SHA-256 校验需要额外读取源/目标，完成时间可能接近翻倍；可在 `[transfer]` 关闭。校验保证本次源与目标内容一致（下载只保证与远端当前内容一致），不证明远端服务器本身可信。
- 断点续传是文件级、按目标已有大小与路径匹配进行的；没有跨会话断点清单、传输记录或自动重试。FTP 服务器必须支持 `SIZE`/`REST` 才能续传；不支持时任务失败。已校验/跳过的文件只比较大小与内容哈希，不比较修改时间、权限等元数据。
- 并行传输可配置为 1–16（默认 4），没有优先级、带宽配额或公平调度；每个活动任务独立占用一条连接。FTP 服务器可能限制并发登录数。
- 隐藏文件仅按名称前缀 `.` 判断；Windows 隐藏属性不处理。若服务器或协议列表不返回隐藏条目，`h` 也无法显示。隐藏开关为会话级，不持久化；导航栈同样只保留到离开当前浏览会话。

## 11. 错误处理与可观测性

- 错误分层：
  1. **启动错误**（CLI、配置解析/校验）：打印到 stderr，非零退出，未进入 TUI。
  2. **UI 操作错误**（表单校验/保存、本地目录读取、传输确认）：表单内错误或 `Message` 对话框；不改变已提交状态。
   3. **连接/列表错误**（浏览会话）：`Message` 对话框；连接失败回连接列表；列表失败（含一次重连重试后仍失败）保留原目录。
   4. **远程操作错误**（浏览会话）：`OpDone` 的失败结果转为 `Message` 对话框（不含密码）；重连重试一次后仍失败才上报，部分完成的更改不回滚。
   5. **任务错误**（传输/校验）：任务 `Failed`，错误存入任务视图，在进度条/传输面板展示；重连/续传/哈希错误带文件与方向上下文，任务失败不终止其他 worker 与队列中的任务。
   6. **终端/SSH 启动错误**：先恢复终端，再由 `main` 输出错误/非零退出。
- 错误 context 使用 `color_eyre::WrapErr`，包含协议、主机、端口（不含密码）和远程/本地路径。UI 展示用 `format!("{:#}", err)` 合并上下文为一到多行文本；不打印 backtrace 到 TUI。启动错误允许 color-eyre 的常规报表。
- 不实现持久化日志文件；需要调试时通过终端输出与重跑定位。TUI 内不得写 stderr，避免破坏画面。
- 幂等/恢复：配置原子写；列表失败无副作用；任务失败保留部分输出并报告，后续重试可续传/校验；取消尽力而为；退出即丢弃后台线程。

## 12. 测试设计

| 层次 | 内容 | 运行方式 |
| --- | --- | --- |
| 单元测试 | CLI 解析；配置发现优先级、`[transfer]` 默认值/边界、归一化、校验、TOML 往返（不含 `pwd`）、0600 权限、原子写失败路径；密码存储（keyring/内存模式、凭据键重命名不变、旧 `pwd` 迁移、保存不写出 pwd）；输入框编辑/粘贴/掩码；远端路径函数与安全组件；条目排序；隐藏条目过滤与切换、导航栈恢复、首尾循环；远程操作（`RemoteOperation` 执行、目标存在不覆盖、重连重试、标记来源与完成后清理）；上传计划（嵌套目录、空目录、符号链接跳过、非法名称）；传输 options、续传决策、本地 SHA-256、并行队列/状态/百分比；按键分发（新增/编辑/删除/SSH 确认/退出/离开浏览器确认、`n`/`D`/`e`/`c`/`x`/`v`） | `cargo test` 离线 |
| 渲染测试 | 用 `ratatui::TestBackend` 渲染连接管理、空状态、表单、确认、帮助、双栏浏览（含 `n建 D删 e改 c/x/v 剪贴` 提示）、远程操作输入/确认框、传输面板（含多个并行任务），断言不 panic 且关键文本存在、密码不渲染，宽 80×24 与小尺寸 40×10 均覆盖 | `cargo test` |
| 真实协议冒烟 | `tests/protocol_smoke.rs` 通过环境变量连接本机 SFTP/FTP 测试服务，验证连接、SFTP TOFU、建目录、`file_size`、offset 续传（上传/下载）、远端 SHA-256、列表、取消前置检查；TUI 冒烟（tmux）另行覆盖目录递归、空目录、并行任务、取消后续传、FTP 空闲重连、隐藏文件与 `h` 切换、导航栈恢复、首尾循环、远程建目录/重命名/复制/移动/递归删除、SSH 交接与终端恢复、`SSHM_PASSWORD_STORE=memory` 下配置保存不含 `pwd` | `cargo test --test protocol_smoke -- --ignored`；TUI 步骤见[开发指南](development.md) |
| 终端生命周期 | 正常运行 `q` 确认退出、SSH 交接后 `exit`、启动错误、SIGINT：确认终端恢复、退出码正确 | 手工（tmux/真实终端） |
| 质量门禁 | `make fmt-check`、`make lint`、`make test`、`make check`；CI 在 Ubuntu 上执行 | 本地/CI |

测试不依赖外部网络；真实协议测试使用本机临时服务与临时目录，禁止写入用户真实配置（`SSHM_CONFIG` 指向临时文件）。

## 13. 工程化

- Rust 2024 edition，工具链 stable（`rust-toolchain.toml` 固定 stable + rustfmt/clippy）；`unsafe_code = "forbid"`。
- 依赖：`ratatui`、`crossterm`、`color-eyre`、`serde`、`toml`、`russh`、`russh-sftp`、`suppaftp`、`tokio`、`unicode-width`（表单宽度计算）、`sha2` + `hex`（SHA-256 校验）、`keyring`（系统凭据存储）；开发依赖 `tempfile`。
- 文件：`rustfmt.toml`、`.editorconfig`、`.gitattributes`、`Makefile`、`.github/workflows/ci.yml`、`Cross.toml`（按需目标）、`rust-toolchain.toml`；`.gitignore` 沿用既有文件（仅忽略 target，后续可补全）。
- CI：fmt、clippy（`-D warnings`）、test（`--all-targets`）三个 job，Ubuntu + stable。
- 命令统一由 Makefile 暴露：`make check` 串联格式、lint、测试；`make run`、`make build`、`make release` 等。
- 代码注释：对模块职责、并发/线程边界、安全不变量和复杂算法写 Rustdoc；不为显而易见的赋值写注释。
- 版本发布前更新 `CHANGELOG.md`（v0.1 初版创建）与文档中的模块/按键/限制。

## 14. 限制与路线图

### v0.1 限制

- SSH 依赖系统 OpenSSH；有密码时需要 `sshpass`；无内嵌终端；
- SFTP 仅密码认证；远程支持建目录/删除/重命名/复制/剪切/粘贴，但不支持权限修改与在线编辑；无 FTPS；远程操作不覆盖已存在目标、不事务回滚。
- 传输默认并行 4（配置 1–16），没有优先级/带宽配额；每个活动任务独立连接；无原子落盘/回滚；
- 文件级断点续传与 SHA-256 校验可用；没有跨会话断点清单或自动重试，校验额外读取源/目标，FTP 续传依赖 `SIZE`/`REST`；
- 取消是协作式、可能延迟；socket 读取卡住时无法立即中止；
- 非 UTF-8 本地文件名的可靠操作不支持（条目名按 UTF-8/有损转换处理）；
- Windows 未验证；只在 Linux 做完整验证。

### 后续候选（非本期承诺）

1. 更丰富的凭据后端与配置加密迁移（当前已使用系统 keyring）；
2. SFTP 公钥/agent 认证与 host key 指纹确认；
3. FTPS（rustls）与更严格的 TLS 校验；
4. 传输临时文件 + 原子重命名/回滚；
5. 跨会话断点清单/自动重试、优先级与带宽调度、服务端校验扩展（SFTP `check-file` / FTP `HASH`）；
6. 远程权限修改、在线编辑与更完善的远程操作（带危险操作确认与回滚/临时目录支持）；
7. 路径直接输入自动补全、书签/最近目录；
8. 浏览会话主动心跳/后台保活、更多会话恢复策略与多个浏览标签；
9. 集成测试服务器（Rust 内嵌）与 Windows CI。

## 15. 架构决策记录（ADR）

| 编号 | 决策 | 理由与权衡 |
| --- | --- | --- |
| ADR-1 | SSH 交接给系统 OpenSSH，而不是内嵌终端 | 保留 PTY/终端能力/用户已有配置，减少大量终端模拟复杂度；代价是 TUI 必须退出，且无法在同一界面显示 SSH 会话 |
| ADR-2 | 使用 `russh` + `russh-sftp` 而非外部 `sftp` 命令 | 能精确控制进度、取消、目录递归与错误；避免依赖交互式工具；代价是增加异步协议栈与实现量 |
| ADR-3 | 使用 `suppaftp` 同步 API，在传输线程内调用 | FTP 客户端成熟稳定、同时支持 MLSD/LIST；同步调用放在独立线程中不影响 UI；代价是每个任务独立连接且 FTP 状态处理需显式 `CWD` |
| ADR-4 | 浏览与传输使用独立连接 | 传输大文件时仍可浏览目录；FTP 控制连接不能被数据操作阻塞；代价是服务器上多一个并发登录 |
| ADR-5 | 受控并行工作池（默认 4，可配 1–16） | 提高多任务吞吐，同时用共享 FIFO 队列与并行上限控制资源；每任务独立连接；代价是并发登录/带宽竞争，进度需同时展示多个任务 |
| ADR-6 | 传输前确认覆盖/合并；失败不回滚，保留部分输出供续传 | 保护重要文件并避免误操作；原子临时文件/回滚增加复杂度，改为文件级续传 + SHA-256 校验 |
| ADR-7 | 配置使用 TOML 并以原子临时文件写回 | 与现有 `config.toml` 兼容，可读可编辑；临时文件避免半写入破坏；代价是注释/未知字段不保留（需要时可改 `toml_edit`） |
| ADR-8 | 使用同步终端事件轮询，不创建终端事件线程 | 避免 SSH 子进程启动后后台线程继续读取 stdin；tick 驱动后台事件排空，逻辑更简单、测试更可控 |
| ADR-9 | SFTP known_hosts 采用 TOFU 自动学习 | 兼顾首次可用性与 changes 检测；不如交互式指纹确认安全，文档与后续版本明确改进空间 |
| ADR-10 | 不引入终端输入库，自实现单行 InputField | 只支持本项目需要的编辑能力，减少依赖与版本冲突；表单宽度/光标用 `unicode-width` 处理 |
| ADR-11 | 文件级断点续传基于目标已有大小 + 协议 offset | SFTP seek、FTP `SIZE`/`REST` 直接支持；不引入跨会话 manifest，边界简单；整文件校验保证最终内容 |
| ADR-12 | SHA-256 通过重新读取源与目标计算，不依赖服务端扩展 | SFTP/FTP 没有统一校验命令，客户端读回最可移植；代价是额外 I/O，可通过 `[transfer].verify` 关闭 |
| ADR-13 | 密码存入系统凭据存储（keyring），TOML 不保存密码 | 避免配置文件明文泄露；凭据键用 `协议|user@host:port` 解耦显示名，重命名不丢密码；`SSHM_PASSWORD_STORE=memory` 供测试/临时会话；代价是依赖 OS 凭据服务，`sshpass` 路径仍需把密码放入环境变量 |
| ADR-14 | 远程文件操作复用浏览 worker 与单连接，使用 `Op`/`OpDone` 消息 | 与列表共用顺序化命令通道，避免并发修改同一连接状态；失败重连重试一次；代价是操作串行且不做事务回滚、目标已存在即失败 |

## 16. 与验收的对应关系

- 需求 F1/F2、N2 → 配置模块、表单/确认逻辑、`config.rs` 单测与 App 按键测试。
- F3、N1/N4 → `main` 的 SSH 命令构造与交接流程、单测与手工终端验证。
- F4/F5/F6、N3/N4 → 浏览 worker、RemoteClient、传输计划/并行队列/worker、续传/校验、隐藏过滤与 `h` 切换、导航栈、循环选择、UI 与真实协议冒烟。
- F8/F9、N1/N2 → `password_store`、配置不序列化 pwd、旧 `pwd` 迁移、`RemoteOperation`/`Op`/`OpDone`、远程操作确认与安全规则、UI 帮助与测试。
- F7、N8 → `ui.rs` 渲染测试、确认/帮助/退出流程、手工终端生命周期验证。
- N7、N9 → Makefile/CI、文档与最终检查清单。

## 17. 变更记录

| 日期 | 版本 | 说明 |
| --- | --- | --- |
| 2026-12-14 | 0.1 | 初始系统设计：进程/线程、模块、数据模型、状态机、协议后端、传输与安全设计 |
| 2026-12-15 | 0.1 | 实现后同步：补充浏览 worker 失败重连并重试一次、本地非 UTF-8 路径限制、安全组件规则、真实协议冒烟与 TUI 验证说明 |
| 2026-12-15 | 0.1 | 增加传输配置、N worker 并行队列、文件级断点续传、SHA-256 校验及相关 UI/测试/限制 |
| 2026-12-15 | 0.1 | 增加浏览隐藏文件默认过滤与 `h` 切换、目录导航栈恢复子项选中、列表首尾循环；同步界面、状态设计、测试与限制说明 |
| 2026-12-17 | 0.1 | 增加安全密码存储（`password_store`、keyring、内存模式、旧 `pwd` 迁移）与远程文件操作（`RemoteOperation`/`Op`/`OpDone`、新 RemoteClient 方法、worker 重连、确认与不覆盖语义）；同步数据模型、状态机、协议后端、安全设计、测试、限制、ADR 与变更记录 |
