# sshm 开发指南

本文面向参与 `sshm` 开发、测试与发布的人员。需求背景见[需求规格](requirements.md)，架构与设计约束见[系统设计](system-design.md)，用户操作见[使用指南](user-guide.md)。

## 1. 开发环境与常用命令

- Rust stable（当前验证版本 1.96.0），edition 2024。`rust-toolchain.toml` 固定 stable 并安装 rustfmt/clippy。
- Linux 为首要验证平台；macOS 使用相同的 Unix 工具链。Windows 分支仅保留兼容代码，未验证。
- 运行或手工冒烟需要系统 `ssh`；带密码的 SSH 需要 `sshpass`（Windows 为 `win-sshpass`，未验证）。

```bash
make build          # cargo build
make release        # cargo build --release
make run            # cargo run
make fmt            # cargo fmt --all
make fmt-check      # cargo fmt --all -- --check
make lint           # cargo clippy --all-targets -- -D warnings
make test           # cargo test
make check          # fmt-check + lint + test + cargo check --all-targets
make smoke          # 需要先准备本地 SFTP/FTP 测试服务并设置 SSHM_SMOKE_* 环境变量
make clean
```

`make check` 是提交前必须通过的门禁。CI（`.github/workflows/ci.yml`）在 Ubuntu 上运行 format、Clippy 和 test 三个 job；协议冒烟与 TUI 冒烟不进入普通 CI，因为需要外部测试服务或交互终端。

交叉编译配置在 `Cross.toml`（Linux musl 目标），未纳入本次验证范围；使用前请按文件注释安装 `cross` 与目标工具链。

## 2. 代码结构

```text
src/
├── main.rs            进程入口；CLI 分发；终端生命周期；SSH 命令构造与交接；退出码
├── lib.rs             模块导出，供测试和 main 使用
├── cli.rs             参数解析与帮助文本（纯函数、可单测）
├── config.rs          ConnType/Connection/Config；校验；ConfigStore；原子写；路径发现
├── password_store.rs  密码存储抽象：keyring / 内存模式；凭据键；旧 pwd 迁移
├── event.rs           crossterm 事件轮询与 100 ms tick；不存在终端事件线程
├── tui.rs             Terminal 封装与绘制入口
├── input.rs           单行输入：Unicode 编辑、光标、掩码、可见窗口
├── app.rs             App 状态机、按键分发、对话框、配置动作、SSH 决策
├── browser.rs         浏览会话 worker、Pane/浏览器状态、本地目录读取、重连重试
├── transfer.rs        传输选项、并行工作池、续传/校验、进度/取消、TransferManager
├── remote/
│   ├── mod.rs         RemoteClient/RemoteEntry/RemoteListing；路径与安全组件工具
│   ├── sftp.rs        russh + russh-sftp；known_hosts TOFU；SFTP 传输入口
│   └── ftp.rs         suppaftp；MLSD/LIST 解析；FTP 传输入口
└── ui.rs              全部 TUI 渲染：主界面、浏览、传输面板、模态对话框
tests/
└── protocol_smoke.rs  需外部服务的真实协议冒烟测试（默认 ignored）
docs/                  需求、系统设计、使用与开发指南
```

依赖方向：`main → app/config/cli/event/tui/remote/transfer/browser`；`app → browser/transfer/input/remote(路径工具)`；`ui → app/browser/transfer`；`browser/transfer → remote → config`。`remote/` 不依赖 UI，传输 worker 不依赖 `App`。

### 2.1 线程模型

| 线程 | 生命周期 | 通信 |
| --- | --- | --- |
| 主线程 | 进程全程 | 轮询终端事件，100 ms tick 排空后台事件，渲染，读写本地目录与配置 |
| 浏览 worker | 进入 SFTP/FTP 浏览时创建 | 命令 channel（`List`/`Op`）→ 事件 channel（`Ready`/`Listed`/`OpDone`）；列目录与远程文件操作都在 current-thread Tokio runtime 上执行，失败后重连重试一次 |
| 传输工作池 | 进入浏览时创建 N 个（`[transfer].parallel`，默认 4，上限 16） | manager 将 `TransferJob`（含 `Arc<AtomicBool>` 取消标志）压入共享 FIFO 队列；空闲 worker 领取并在自己的 current-thread runtime/连接上执行 → 共享事件 channel（Connecting/Preparing/Started/Progress/Finished/Failed/Cancelled） |

主线程不创建终端事件线程：`EventHandler::next_event` 使用 `crossterm::event::poll` 与弱超时合成 Tick。这样 SSH 交接前没有后台线程仍在读取 stdin，子进程可以独占终端输入。

### 2.2 关键不变量

- UI 线程不执行网络 I/O；本地目录读取是同步的，远程连接、列目录、传输全部在后台线程。
- `BrowserSession` 对失败的一次 `list_dir` 会用新建连接重连并重试一次；重连失败/重试失败才上报 UI。UI 保留失败前的远程目录。
- 远程文件操作（`n`/`D`/`e`/`c`/`x`/`v`）通过 `SessionCommand::Op` 提交给同一浏览 worker，完成事件为 `SessionEvent::OpDone`；`BrowserState.operation` 跟踪进行中的请求，与列表请求互斥。
- 远程操作以远程标记为多选来源，无标记时用高亮项；目标已存在一律失败、不覆盖；操作非事务，不回滚；复制拒绝符号链接/特殊文件，删除按链接本身移除。
- 凭据键为 `协议|user@host:port`（服务 `sshm`），不含显示名，重命名不丢密码；`SSHM_PASSWORD_STORE=memory` 使用进程内非持久存储；启动时把旧配置 `pwd` 迁移到存储并从内存清除，下一次保存后 TOML 不含 `pwd`。
- 每个传输任务建立独立连接；浏览连接与传输连接不共享，传输期间仍可浏览。
- 共享队列最多由 `parallel` 个 worker 同时消费；任务不绑定线程。续传/校验由 `TransferOptions { parallelism, verify, resume }` 控制，App 从 `[transfer]` 构造后传给 `TransferManager::new_with_options()`。
- 续传按文件进行：用远端/本地目标当前大小决定从 offset 继续、校验后跳过或从 0 重传；完整目标校验失败自动从 0 重传一次，续传后校验失败不自动重试。校验期间不增加字节进度，`current_file` 显示"校验：…"。
- `TransferManager::drop` 给所有非终态任务置取消标志；不阻塞 join。离开浏览器时 manager 与 browser session 一起丢弃。
- 取消是协作式的：每个 64 KiB 块、文件和目录列表边界检查 `AtomicBool`；错误发生时若取消标志已置位，任务判为 `Cancelled` 而不是 `Failed`。
- 配置写入只通过 `ConfigStore::save`/`save_config`：先校验，再写同目录临时文件并 `sync_all`，Unix 设 `0600`，最后 rename；内存配置只在成功后提交。
- SFTP 主机密钥必须先通过与/或成功学习 `known_hosts`；`KeyChanged` 或读取错误拒绝连接。密码不出现在错误、调试输出或 SSH 进程参数中（Unix 密码走 `SSHPASS`）。
- 任何以 `-` 开头的主机/用户名被拒绝；SSH 参数列表使用 `--` 分隔目标；FTP 路径拒绝控制字符以防 CRLF 命令注入。
- 终端恢复顺序：退出 TUI 循环前/错误路径由 ratatui 恢复 raw mode 与备用屏幕；bracketed paste 在正常退出与 panic hook 中关闭；SSH 交接只在 TUI 完全恢复后启动。

## 3. 开发约定

- 禁止 `unsafe`（`[workspace.lints.rust] unsafe_code = "forbid"`）。
- 生产路径不使用 `unwrap`/`expect` 处理外部输入；用 `color_eyre::WrapErr` 添加上下文。测试中可自由使用 `expect`。
- 用户可见错误信息为中文，且不包含密码；每层错误带协议/主机/路径上下文。
- 不向 stdout/stderr 打印 TUI 运行期日志；调试依赖错误对话框/传输面板与复现。
- 本地路径计算保留 `PathBuf`；目录条目名当前以 UTF-8/Lossy 字符串处理，非 UTF-8 本地文件名为已知限制。
- 新按键/行为必须同步更新：`App` 状态机、`ui.rs` 渲染或帮助、单元/渲染测试、`docs/user-guide.md` 与 `docs/system-design.md`。
- 依赖变更提交 `Cargo.lock`；新增协议库时尽量通过 `remote/mod.rs` 的统一接口暴露，不让 UI/App 依赖第三方客户端类型。

## 4. 测试与质量门禁

### 4.1 自动测试

```bash
cargo test                         # 单元测试 + 渲染测试（离线）
cargo test --all-targets           # 同时编译测试目标
```

当前测试组成：

- 配置：发现优先级、`[transfer]` 默认值/边界/序列化、归一化、校验、TOML 往返、保存权限、失败不覆盖旧文件。
- 密码存储：内存存储读写/清空、凭据键重命名不变、端点变化不读旧凭据、配置序列化不含 `pwd`、启动时旧 `pwd` 迁移、保存后 TOML 不含明文密码。
- 输入：编辑、控制字符过滤、宽字符显示、掩码、滚动窗口。
- 路径与协议解析：SFTP 类型/known_hosts TOFU 与密钥变化拒绝；FTP MLSD/POSIX/DOS 解析、回退错误、路径拆分、取消消息。
- 传输：上传/下载计划（嵌套目录、空目录、符号链接/特殊文件跳过、非法名称、取消）、选项默认/边界、续传决策、本地 SHA-256、校验不匹配错误、状态迁移、进度百分比、并行上限/队列排空、Drop 取消、事件同步。
- App：标签独立选择、表单新增/校验/编辑/删除、SSH 确认、退出确认、空列表安全、帮助、粘贴、配置持久化、`[transfer]` 映射与确认文本；浏览器 `h` 切换隐藏文件、上下键首尾循环、连接与传输面板列表循环、目录导航栈恢复；远程操作按键（`n`/`D`/`e`/`c`/`x`/`v`）打开输入框/确认框、暂存剪贴板、`OpDone` 后清理标记与剪切剪贴板。
- UI：用 `ratatui::TestBackend` 在 80×24 下渲染连接管理/空状态/表格/表单/确认/消息/帮助/双栏/传输面板，并覆盖 40×10/40×12 不 panic；断言关键文本存在、帮助含 `h` 隐藏文件、密码不渲染。
- `main`：OpenSSH 参数、`sshpass -e` 与 `SSHPASS`、退出码归一化。

当前结果：`make check` 通过；库测试 135 个、二进制测试 3 个通过；2 个协议冒烟测试默认 ignored。

### 4.2 真实协议冒烟

`tests/protocol_smoke.rs` 默认忽略。需要先准备本地可写的 SFTP 与 FTP 测试服务（用户 `test`、密码 `test`），然后：

```bash
export SSHM_SMOKE_SFTP_HOST=127.0.0.1
export SSHM_SMOKE_SFTP_PORT=22222
export SSHM_SMOKE_SFTP_USER=test
export SSHM_SMOKE_SFTP_PASSWORD=test
export SSHM_SMOKE_FTP_HOST=127.0.0.1
export SSHM_SMOKE_FTP_PORT=21212
export SSHM_SMOKE_FTP_USER=test
export SSHM_SMOKE_FTP_PASSWORD=test
make smoke
# 等价于 cargo test --test protocol_smoke -- --ignored --nocapture
```

测试内容（每条协议独立）：连接、SFTP 使用临时 known_hosts 触发 TOFU、解析 `.`、创建唯一测试目录、上传 200,000 字节文件并统计回调、`file_size`（含缺失文件 -> `None`）、远端 `sha256_file`、上传前缀后按 offset 续传到完整内容、下载时保留本地前缀并按 offset 续传、列表校验、下载并逐字节比对、预置取消标志时拒绝下载且不创建本地文件。

测试服务可以用任意实现；本次验证使用 Python 的 `asyncssh 2.24.2`（SFTP）与 `pyftpdlib 2.2.0`（FTP），例如 FTP 可用：

```bash
python -m pyftpdlib --port 21212 --interface 127.0.0.1 --write \
  --directory /tmp/sshm-smoke/ftp-root --username test --password test
```

SFTP 服务需启用密码认证、提供 SFTP 子系统并允许写目录（本次验证使用 `asyncssh.SFTPServer` + chroot 到临时目录，密码校验 `test/test`）。服务不进入仓库；请确保测试目录为临时目录，且不要将真实账号写入测试脚本。

## 5. TUI 冒烟（tmux 手工验证）

TUI 的终端布局、真实键序列与终端恢复通过 tmux 验证。建议始终使用**临时 HOME** 与**显式 `--config`**，避免写用户的真实 `known_hosts`/配置：

```bash
cargo build
export BIN="$PWD/target/debug/sshm"
tmux new-session -d -s sshm-test -x 100 -y 30 -c /tmp/sshm-smoke/local \
  "env HOME=/tmp/sshm-smoke/home '$BIN' --config /tmp/sshm-smoke/config.toml"
```

`HOME` 重定向后，SFTP 的 TOFU 主机密钥会写入临时 `known_hosts`；启动后可用 `tmux capture-pane -p -t sshm-test` 检查屏幕。tmux 键名注意：Backspace 是 `BSpace`；需要输入以 `-` 开头的字面文本时使用 `tmux send-keys -l -- '-x'`。

测试配置可包含 `[transfer]`（`parallel`/`verify`/`resume`）来验证并行、续传和校验；用大文件或限速代理让任务保持运行。本次验证使用本地限速代理（每 4 KiB 延迟 10 ms）。

### 5.1 手工检查清单

1. **连接管理**：三个标签独立选择；`a` 打开表单；空表单保存显示校验错误；填写名称/主机/端口/用户/密码并保存；确认配置文件权限 `0600`、密码不在列表中显示；`e` 修改名称并保存；`d` 确认删除。
2. **SFTP**：`Tab` 切到 SFTP，`Enter` 连接；确认临时 `known_hosts` 生成；本地/远程双栏显示；进入本地目录；用 `Space` 标记或直接高亮；按 `u` 并在确认框确认；检查远程树（含空目录）以及自动刷新；在远程面板按 `d` 下载并在确认后检查本地树；按 `t` 查看任务状态、`x` 取消非终态任务、`Esc`/`t` 关闭面板。注意确认框应显示"并行 N，续传开/关，校验开/关"；job 详情显示设置行。
3. **FTP**：同样验证上传/下载目录；用一个空闲超时很短的测试 FTP 服务验证控制连接被关闭后的列表请求：等待超时、触发刷新/传输后自动刷新，应透明重连且不弹出错误。
4. **并行队列**：用一个会限速的测试服务（或足够大的文件），同时标记两个任务上传；`t` 打开面板应同时看到两个 `运行中`，标题为"并行 2/N"；完成后两行 `已完成 100%`，逐一比较远程与本地哈希。
5. **在途取消与续传**：用大文件/限速代理让上传保持运行；`x` 后变为 `已取消`/`取消中`，远程只留下部分文件；再发起同一上传，进度应从已有前缀开始（非 0），完成后哈希一致；再次上传完整目标应迅速校验并跳过。
6. **SSH 交接**：把临时 `bin` 目录放到 `PATH` 前，放一个记录参数的假 `ssh` 脚本（退出码自定）；确认交接后 TUI 退出、参数正确、退出码透传、恢复后的终端 `stty` 有 `icanon`/`echo`。用假 `sshpass` 验证 `-e ssh` 与 `SSHPASS` 环境变量，密码不出现在参数；把 `sshpass` 从 PATH 去除，验证错误在终端恢复后输出且退出码非零。
7. **80×24**：在 80×24 下检查连接管理、双栏、帮助、表单、并行传输面板与详情设置行全部可读可操作；`q` 退出确认后 tmux 会话正常结束。
8. **终端恢复**：正常 `q`、SSH 交接、缺少 `sshpass` 错误路径后终端状态正常；panic hook 关闭 bracketed paste（代码路径，未单独注入 panic）。
9. **隐藏文件、导航栈与循环**：本地与远程根目录各放可见/隐藏文件与目录；默认不应出现隐藏项；按 `h` 同时显示两栏隐藏项，再按隐藏；选中非首项目录进入后再按 `BSpace`，返回上级应高亮刚离开的子目录（连续多层也应逐级恢复）；首项按 `↑` 到末项、末项按 `↓` 到首项（本地/远程、连接列表与传输面板都要验证）；80×24 帮助含 `h 隐藏文件` 行且底部确认提示可见。
10. **远程文件操作**：在远程根目录按 `n` 建目录 `dir1`/`dir2`；用 `e` 重命名条目并为同名目标验证"目标已存在"失败；标记多个条目后按 `c`，进入 `dir2` 按 `v` 复制；再按 `x` 剪切，进入 `dir1` 按 `v` 确认移动（目标已存在应失败）；按 `D` 确认递归删除目录；每项完成后远程列表刷新、标记清空，剪切后剪贴板清空；错误框不含密码；80×24 底部提示含 `n建 D删 e改 c/x/v 剪贴`。SFTP 与 FTP 都要验证。
11. **密码不落盘**：用 `SSHM_PASSWORD_STORE=memory` 与一份含旧 `pwd` 的配置启动；连接/保存后检查配置文件不再含 `pwd` 或明文密码，密码可通过凭据接口读取；重命名连接后仍能读到密码。

### 5.2 2026-12-15 验证记录

环境：Linux，Rust/Cargo 1.96.0；本地 SFTP（`asyncssh 2.24.2`）与 FTP（`pyftpdlib 2.2.0`）；在 127.0.0.1:22224 用本地限速代理（每 4 KiB 延迟 10 ms）放慢 SFTP；tmux 80×24/100×30。

| 项目 | 结果 |
| --- | --- |
| `make check` | 通过（fmt-check、clippy `-D warnings`、120 lib tests、3 bin tests、cargo check） |
| `make smoke` / `protocol_smoke` | SFTP 与 FTP 各 1 项通过（真实连接、`file_size`、上传/下载 offset 续传、远端 SHA-256、列表、下载、预置取消拒绝） |
| SFTP TUI | 连接；临时 known_hosts 写入；`upload-src/`（`root.txt`、`nested/child.txt`、`empty-dir/`）上传到远程并自动刷新；下载到本地新目录后目录树与文件字节一致；传输面板显示 1 上传 + 1 下载均为已完成 100%；帮助/离开/退出确认正常 |
| FTP TUI | 80×24 下上传/下载同一目录树；服务器 5 s 空闲断开浏览器控制连接后，传输完成触发的自动刷新透明重连成功，无错误对话框；服务器日志记录超时与新连接 |
| 并行队列（80×24） | 两个 5 MiB 文件同时上传；面板标题"并行 2/4"，两行从 `运行中 13%` 到 `已完成 100%`；目标/源 SHA-256 均为 `c036cbb7…`；确认框显示"并行 4，续传开，校验开"，job 详情显示设置行 |
| 取消后续传（80×24） | 5 MiB 上传从 `运行中 12%` 被取消为 `已取消 15%`，远程保留 491,491 字节；再次上传从已有前缀开始（`运行中 24%`），最终 `已完成 100%`，远程/本地 SHA-256 一致；第三次上传完整目标在 1.6 s 内完成（校验后跳过） |
| 在途取消（旧版） | 5 MiB 上传经每 4 KiB 延迟 10 ms 的本地代理；面板从 `运行中 13%` 变为 `已取消 15%`，远程 `big.bin` 保留 786,374 字节部分输出；随后可继续操作并正常退出 |
| SSH（空密码） | 假 `ssh` 收到 `-p 2222 -o StrictHostKeyChecking=accept-new -- tester@smoke.example.com`；`sshm` 退出码 42 透传；子进程与父 shell 的 `stty` 均显示 canonical/echo 已恢复 |
| SSH（密码） | 假 `sshpass` 收到 `-e ssh ...`，`SSHPASS` 为配置密码，子进程参数无密码；退出码 42 |
| 缺少 `sshpass` | 终端恢复后输出可读错误，退出码 1，`stty` 正常 |
| 表单 | `a` 空表单回车显示"名称不能为空"；填写并保存写入配置（0600）；`e` 改名保存；`d` 确认删除后列表为空；80×24 表单字段与提示完整 |
| 80×24 帮助 | 双栏帮助底部"每次上传/下载前会确认；同名文件覆盖、已有目录合并。"与关闭提示可见 |

未做/不在 v0.1 范围：Windows 实测、长时间稳定性/压力测试、高延迟真实公网环境、FTPS、SFTP 公钥认证、远程权限修改/在线编辑、跨会话断点清单/自动重试、原子回滚、带宽/优先级调度。FTP 的新增协议路径由 `protocol_smoke` 覆盖，未重复做 FTP TUI 续传冒烟。

### 5.3 2026-12-15 浏览体验回归

环境：Linux，Rust/Cargo 1.96.0；tmux 80×24；临时 `HOME` 与显式 `--config`；本地目录含 `.hidden-local`、`adir/`、`bdir/`、`zdir/`、`afile.txt`、`zfile.txt`；SFTP（asyncssh 2.24.2，端口 22226）与 FTP（pyftpdlib 2.2.0，端口 21226）远端根目录均含 `.hidden-*` 条目及 `adir/`、`bdir/`、可见文件。

| 项目 | 结果 |
| --- | --- |
| `make check` | 通过（fmt-check、clippy `-D warnings`、129 lib tests、3 bin tests、cargo check） |
| 浏览器单测/渲染测试 | 隐藏过滤与 `h` 切换、本地/远程导航栈恢复、`Pane` 首尾循环、App 键位切换与连接/传输面板循环通过；80×24 帮助含 `h 隐藏文件` 与底部确认提示 |
| SFTP TUI | 初始两栏均不显示 `.hidden-*`；`h` 后本地显示 `.hidden-local`，远程显示 `.hidden-dir/`、`.hidden-remote`，再按 `h` 隐藏；本地 `adir` 上按 `↑` 选中 `zfile.txt`；远程 `adir` 上按 `↑` 选中 `rfile.txt`，`↓` 循环回 `adir` 后可进入 `bdir`；远程进入 `/bdir` 后按 `BSpace` 返回 `/` 且高亮 `bdir/`；本地进入 `bdir/` 返回后高亮 `bdir/`；80×24 底部提示与帮助均含 `h` |
| FTP TUI | 初始远程不显示 `.hidden-ftp-dir/`、`.hidden-ftp`；`↑` 从 `adir` 循环到 `rfile-ftp.txt`，再 `↓` 回到 `adir` 后可进入 `bdir`；返回 `/` 后高亮 `bdir/`；`h` 后显示隐藏远程目录/文件与本地 `.hidden-local`，再次 `h` 隐藏；80×24 布局正常 |

### 5.4 2026-12-17 远程操作与安全密码验证记录

环境：Linux，Rust/Cargo 1.96.0；tmux 80×24；临时 `HOME` 与显式 `--config`；本地 SFTP（`asyncssh 2.24.2`）与 FTP（`pyftpdlib 2.2.0`）服务。

| 项目 | 结果 |
| --- | --- |
| `make check` | 通过（fmt-check、clippy `-D warnings`、135 lib tests、3 bin tests、cargo check）；2 个协议冒烟测试默认 ignored |
| SFTP 远程操作（80×24） | 在远程根目录用 `n` 建 `newdir`；`e` 将 `file.txt` 重命名为 `renamed.txt`；`c` 复制文件，进入 `dir2` 按 `v` 粘贴；`x` 剪切后返回根目录、进入 `dir1` 按 `v` 确认移动；`D` 确认删除文件；操作完成提示出现，远程列表刷新、标记清空，剪切后剪贴板清空；帮助与底部提示含 `n建 D删 e改 c/x/v 剪贴` |
| FTP 远程操作（80×24） | 同样验证 `n` 建目录、`e` 重命名、`c` 复制文件到 `dir2`、`x`+`v` 移动到 `dir1`、`D` 递归删除；操作完成后列表刷新、标记清空，剪切后剪贴板清空，错误框不含密码 |
| 密码不落盘 | 以 `SSHM_PASSWORD_STORE=memory` 加载含旧 `pwd` 的临时配置；编辑并保存后检查 TOML 不含 `pwd` 字段或明文密码；单元测试验证凭据键与显示名解耦、错误/通知不显示密码 |

远程操作不做事务回滚：多条目部分失败时先完成的更改保留；失败后仅重连重试一次。未做：目标已存在不覆盖与符号链接复制拒绝的真实服务器冒烟（代码与单测覆盖）、Windows 实测、系统凭据存储在无桌面/无 Secret Service 环境下的端到端验证（`memory` 模式已验证）、远程权限修改/在线编辑。

## 6. 扩展指南

### 6.1 增加协议或目录操作

1. 在 `remote/` 新增实现相同的 `connect/list_dir/ensure_dir/upload_file/download_file/file_size/upload_file_from/download_file_from/sha256_file/path_exists/create_dir/delete_path/rename_path/copy_path` 方法（或按设计扩展统一接口）。
2. 在 `remote/mod.rs` 的 `RemoteClient` 增加分发分支和所需类型；保持错误不含密码、每块前检查取消、`on_bytes` 在块成功后调用。
3. 为解析、路径处理、取消与错误映射添加 `#[cfg(test)]` 单元测试；协议冒烟加入 `tests/protocol_smoke.rs` 或在开发指南登记验证。
4. 更新 `docs/requirements.md`、`docs/system-design.md`、`docs/user-guide.md` 与 `CHANGELOG.md`。

### 6.2 增加 TUI 操作

1. 在 `app.rs` 中增加按键分支或对话框状态，保持对话框优先级、确认快照与 `notice` 清理规则。
2. 在 `ui.rs` 中渲染，并更新 `help_lines` 中对应界面的按键说明。
3. 在 `app.rs`/`ui.rs` 增加按键与 TestBackend 渲染测试；验证 80×24 下不裁剪关键内容。
4. 更新用户指南按键表。
5. 若为远程操作，同步 `RemoteOperation` 变体、`SessionCommand::Op`/`SessionEvent::OpDone`、`BrowserState.operation` 跟踪、worker 重连重试与"目标已存在不覆盖/不回滚"语义。

### 6.3 传输语义调整

计划/执行在 `transfer.rs`，协议底层的分块与取消在 `remote/*`。修改递归/覆盖/取消语义时同步更新第 8 节设计、传输单元测试与冒烟测试；不要把网络 I/O 移回 UI 线程。

## 7. 发布检查清单

- [ ] `make check` 通过。
- [ ] `make smoke` 在本地 SFTP/FTP 服务下通过（如有代码触及 remote/transfer）。
- [ ] 完成第 5 节 TUI 冒烟清单，重点覆盖终端恢复与确认流程。
- [ ] 覆盖远程操作（`n`/`D`/`e`/`c`/`x`/`v`）与密码不落盘检查（5.1 第 10、11 项）。
- [ ] 文档与实现一致：README、需求、系统设计、使用指南、开发指南中的模块/按键/限制。
- [ ] 更新 `CHANGELOG.md` 与 `Cargo.toml` 版本。
- [ ] 检查 `git diff`：不包含真实凭据、临时测试目录、构建产物。
- [ ] 保留 `Cargo.lock` 与 `rust-toolchain.toml`。

## 8. 已知开发注意事项

- 文件权限：`ConfigStore::save` 在 Unix 下总是将临时文件权限设为 `0600`；如果你在某些受限文件系统（如不支持 chmod/rename 语义）上运行，请检查错误信息。
- `make build` 生成的 112 MB 级 debug 二进制为 russh/加密依赖的正常结果；发布时用 `--release`。
- 测试并行时不要依赖真实 `$HOME`；配置测试使用 `tempdir`，协议冒烟使用测试目录；TUI 冒烟使用临时 `HOME`。
- 校验失败时表单保留输入；保存失败时内存配置不提交。修改这些路径时请保留这一不变量并补充测试。
- 帮助内容要能在 80×24 下完整显示；新增按键时精简其他行，不要只追加导致裁剪。
- 修改密码流程时：密码只经 `password_store` 读写，配置序列化必须跳过 `pwd`；新增错误/通知时确保不包含密码。
- 远程操作统一走浏览 worker 的 `Op`/`OpDone` 通道；不要在主线程直接调用 `RemoteClient` 的删除/复制方法，且必须保持"目标已存在不覆盖、不回滚、删除不跟随符号链接"的语义。
