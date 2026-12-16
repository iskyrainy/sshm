# sshm

`sshm` 是一个用 Rust 编写的终端 TUI 工具，用来统一管理 **SSH / SFTP / FTP** 连接，并在终端内完成 SFTP/FTP 文件与目录传输。

- **SSH**：确认后退出 TUI，把终端交给系统 OpenSSH；会话结束后 `sshm` 退出并透传退出码。
- **SFTP / FTP**：连接保留在 TUI 中，提供本地/远程双栏浏览、文件与目录（含空目录）上传下载。
- **连接管理**：在 TUI 中新增、编辑、删除 SSH/SFTP/FTP 配置并持久化到 TOML 文件。

> [!NOTE]
> SSH 采用"确认后退出 TUI 再交给 OpenSSH"的交接模式，因此 SSH 会话结束后不会自动回到管理器；需要再次运行 `sshm`。SFTP/FTP 会话则始终留在 TUI 中。

## 功能

- 三标签连接管理：SSH / SFTP / FTP，独立选中状态；表单支持光标编辑、密码掩码与剪贴板粘贴。
- 新增、编辑、删除连接；校验字段、端口与重名；保存采用临时文件 + 重命名，Unix 权限为 `0600`。
- SSH 交接：确认对话框、参数注入防护、`StrictHostKeyChecking=accept-new`；有密码时 Unix 使用 `sshpass -e` 与 `SSHPASS` 环境变量，避免密码出现在进程参数中。
- SFTP：`russh` + `russh-sftp`，密码认证，`~/.ssh/known_hosts` 主机密钥校验（首次 TOFU 学习，变化拒绝）。
- FTP：`suppaftp` 同步客户端，`MLSD` 优先、`LIST` 回退；二元传输模式；支持被动模式与多地址连接回退。
- 双栏浏览：目录优先排序、目录进出、父目录、标记、刷新、加载中状态；默认隐藏以 `.` 开头的文件，按 `h` 切换；返回上级恢复之前选中的子目录；列表首尾按 `↑`/`↓` 循环选择；远程目录请求异步执行。
- 传输：递归目录、空目录、多选标记、上传/下载前确认、覆盖/合并提示。
- 传输队列：FIFO 并行执行，默认最多 4 个任务同时运行（`[transfer].parallel` 可配 1–16）；每任务独立连接、约 100 ms 进度节流、进度/传输面板、取消非终态任务。
- 断点续传：文件上传/下载可从目标已有前缀继续；完整目标在 SHA-256 匹配时跳过；取消/失败后再次发起同一传输即可继续。文件级生效，目录逐文件处理。
- 传输校验：每个文件完成后比较源与目标的 SHA-256（默认开启，可通过 `[transfer].verify` 关闭）；不匹配时任务失败并显示摘要；校验需要额外读取源/目标。
- 容错：浏览请求失败时自动重连并重试一次（例如 FTP 服务器关闭空闲控制连接）；配置写入失败不改变已提交内容；终端在正常/错误/SSH 交接路径恢复。
- 测试与文档：系统设计、需求规格、使用/开发指南、单元测试、渲染测试、可选的本地 SFTP/FTP 协议冒烟测试、GitHub Actions CI。

## 快速开始

### 前置条件

- Rust stable 1.96 或兼容版本（edition 2024）。
- Linux 或 macOS 终端（建议至少 80×24）。
- 系统 OpenSSH 客户端（`ssh`）。带密码的 SSH 连接在 Unix 上需要 `sshpass`；密码留空时不需要。
- 构建需要网络访问 crates 源（也可先准备离线缓存）。

### 构建与运行

```bash
cargo build --release
./target/release/sshm
# 或安装到 Cargo 的 bin 目录
cargo install --path .
```

也可以用 Makefile：

```bash
make build      # cargo build
make release    # cargo build --release
make run        # cargo run
```

### 启动参数

```text
sshm [--config <PATH>]
sshm --help
sshm --version
```

`--config`（或 `-c`）与 `SSHM_CONFIG` 均受支持。配置文件发现优先级：

1. `--config` / `-c`
2. 环境变量 `SSHM_CONFIG`
3. 已存在的 `~/.ssh/config.toml`
4. 已存在的当前目录 `./config.toml`
5. 默认 `~/.ssh/config.toml`（首次保存时创建；启动时不强制创建空文件）

仓库根目录的 [`config.toml`](config.toml) 是示例，可用 `sshm --config config.toml` 直接加载。完整字段与校验规则见[使用指南](docs/user-guide.md#2-配置参考)。

## 界面与常用按键

### 连接管理

| 按键 | 动作 |
| --- | --- |
| `↑`/`k`、`↓`/`j` | 移动选中项（首尾循环） |
| `←`/`→`、`Tab`、`Shift+Tab` | 切换 SSH/SFTP/FTP 标签 |
| `Enter` | 连接；SSH 需确认后退出 TUI 并交给 OpenSSH |
| `a` / `e` / `d` | 新增 / 编辑 / 删除连接 |
| `?` | 当前界面帮助 |
| `q` / `Esc` / `Ctrl+C` | 退出（需确认；`Esc` 在有对话框时优先作用于对话框） |

### 双栏浏览（SFTP/FTP）

| 按键 | 动作 |
| --- | --- |
| `Tab` | 切换本地/远程面板 |
| `↑`/`↓` 或 `k`/`j`，`PgUp`/`PgDn`，`Home`/`End` | 移动选中项（`↑`/`↓` 首尾循环；翻页与首尾键保持边界） |
| `Enter` 或 `→` | 进入目录 |
| `Backspace` 或 `←` | 返回上级目录 |
| `Space` | 标记/取消当前条目 |
| `r` | 刷新本地与远程 |
| `h` | 显示/隐藏隐藏文件（同时作用于本地与远程；会话级） |
| `u` / `d` | 上传本地选中项 / 下载远程选中项到对面当前目录 |
| `t` | 打开/关闭传输面板 |
| `Esc` | 返回连接管理；仍有活动传输时先确认 |
| `q` / `Ctrl+C` | 退出（需确认） |
| `?` | 当前界面帮助 |

`u`/`d` 在有标记时传输标记项，否则传输当前高亮项；每次都会先显示确认框。传输面板中 `↑`/`↓` 或 `j`/`k` 选择任务，`x` 取消非终态任务，`Esc`/`t` 关闭面板，`?` 查看帮助。完整按键与行为说明见[使用指南](docs/user-guide.md#3-界面与按键)。

浏览器默认隐藏名称以 `.` 开头的条目；`h` 切换本地与远程面板的显示状态（不写入配置）。进入子目录后再返回上级，会恢复之前选中的子目录。列表在首项按 `↑` 到末项、末项按 `↓` 到首项；连接列表与传输面板同样循环。

## SSH 交接

在 SSH 标签选中主机按 `Enter` 后，确认框会显示 `user@host:port` 并说明将退出 TUI。确认后：

- 终端恢复（原始模式、备用屏幕、粘贴模式、光标）后启动系统 `ssh`：
  ```text
  ssh -p <port> -o StrictHostKeyChecking=accept-new -- <user>@<host>
  ```
- 配置了密码时（Unix）改为 `sshpass -e ssh ...`，密码通过 `SSHPASS` 环境变量传入，不出现在命令行参数中。
- 缺少 `ssh` 或对应 `sshpass`/`win-sshpass` 时，在终端恢复后输出错误并以非零状态退出。
- OpenSSH 会话结束后，`sshm` 以相同退出码结束。

SSH 会话的密钥、agent、`~/.ssh/config`、跳板机与端口转发均由系统 OpenSSH 处理；`sshm` 不实现内嵌终端。

## 传输、续传与校验

- 并行队列：共享 FIFO 队列由 `parallel` 个 worker 消费；达到上限后新任务排队。每个活动任务使用独立连接与取消标志，单个任务失败/取消不影响其他任务。
- 断点续传（默认开启）：目标小于源时从目标大小对应的偏移续写；目标大于源或不存在时从 0 开始；目标与源同样大小时先校验，匹配则跳过，不匹配则从 0 重传。进度会包含续传前缀/跳过的文件大小。
- 校验（默认开启）：上传比较本地源与远端目标，下载比较远端源与本地目标；SHA-256 不匹配时任务为失败状态，错误包含相对文件名和摘要。校验通过后任务才显示"已完成"；完整大小目标的校验失败会自动从 0 重传并复验一次，续传后校验失败不会自动重试。
- 取消/失败会保留已写入的部分输出，不做回滚；再次发起同一路径传输会按上述规则续传/校验。没有跨会话断点清单或自动重试。
- FTP 续传要求服务器支持 `SIZE` 与 `REST`；校验通过 `RETR` 读取。关闭 `resume` 后完整传输不依赖这两项能力。
- 设置位于配置的 `[transfer]` 表；缺省即 `parallel = 4`、`verify = true`、`resume = true`。并行任务各自建立连接，注意服务器并发登录限制；校验会额外读取文件，大文件完成时间可能接近翻倍。

## 配置与安全

```toml
[[ssh]]
conn_type = "Ssh"
name = "prod-web"
host = "10.0.0.10"
port = 22
user = "deploy"
pwd = ""

[[sftp]]
conn_type = "Sftp"
name = "asset-sftp"
host = "sftp.example.com"
port = 22
user = "uploader"
pwd = ""

[[ftp]]
conn_type = "Ftp"
name = "legacy-ftp"
host = "192.168.1.20"
port = 21
user = "ftpuser"
pwd = ""

[transfer]
parallel = 4      # 1–16；默认 4
verify = true     # 完成后 SHA-256 校验
resume = true     # 复用目标已有前缀
```

`conn_type` 是兼容字段：加载时以所在段落为准自动归一化。`pwd` 允许为空；SSH 留空时使用 OpenSSH 自己的提示/密钥/agent，SFTP 仅支持密码认证，FTP 空密码仍会尝试登录。`[transfer]` 省略时使用默认值；`parallel` 超出 1–16 会在启动时报配置错误。

> [!WARNING]
> 配置中的密码以**明文**保存（文件权限 `0600`），FTP 是**明文协议**。请使用全盘加密、限制本机账号权限与最小权限远程账号；高安全场景请改用 SSH 密钥并避免在 FTP 上传输敏感数据。v0.1 不提供 keyring/配置加密或 FTPS。

> [!NOTE]
> SFTP 使用 `~/.ssh/known_hosts` 校验主机密钥：首次连接自动学习并写入，记录发生变化会拒绝连接。若服务器确实更换了主机密钥，请确认后手动执行 `ssh-keygen -R` 清理旧记录再连接。

更完整的安全说明与限制见[系统设计 · 安全设计](docs/system-design.md#10-安全设计)。

## 文档

- [需求规格](docs/requirements.md)：范围、用户故事、验收标准、非目标与风险。
- [系统设计](docs/system-design.md)：总体架构、模块、数据模型、状态机、协议后端、传输引擎、安全设计与 ADR。
- [使用指南](docs/user-guide.md)：配置、完整按键、SSH/SFTP/FTP 操作流程、常见问题。
- [开发指南](docs/development.md)：代码结构、质量门禁、协议冒烟、TUI 冒烟清单与验证记录。
- [变更日志](CHANGELOG.md)。

## 开发与验证

```bash
make check        # cargo fmt --check + clippy -D warnings + cargo test + cargo check --all-targets
make lint
make test
make fmt-check
```

当前验证结果（Linux，Rust 1.96.0）：

- `make check` 通过。
- 库单元测试 129 个、二进制测试 3 个通过；2 个需外部服务的协议冒烟测试默认忽略。
- 本地 SFTP（asyncssh）与 FTP（pyftpdlib）服务下的 `tests/protocol_smoke.rs` 2 个测试通过，覆盖 `file_size`、上传/下载 offset 续传、远端 SHA-256 与缺失文件判断。
- 通过 tmux 手工验证了：SFTP/FTP 隐藏文件默认隐藏与 `h` 切换；SFTP 覆盖本地/远程的返回上级恢复与首尾循环，FTP 覆盖远程的返回上级恢复与循环（80×24）；两个 5 MiB 任务并行上传（80×24，面板显示"并行 2/4"）、5 MiB 上传取消后从 15% 续传到完成（哈希一致）、完整目标再次上传校验后快速跳过；以及此前的 SFTP/FTP 目录上传下载（含空目录）、FTP 空闲断开自动重连、SSH 交接（空密码/密码/缺少 sshpass）、表单新增/编辑/删除、80×24 布局下的帮助与表单。

复跑协议冒烟需要本地 SFTP/FTP 测试服务，并设置 `SSHM_SMOKE_SFTP_*` / `SSHM_SMOKE_FTP_*` 环境变量后执行 `make smoke`；详见[开发指南 · 测试与质量门禁](docs/development.md#4-测试与质量门禁)。TUI 手工冒烟步骤与记录同样在该文档中。

## 已知限制

- SSH 依赖系统 OpenSSH；有密码时需要 `sshpass`；无内嵌终端、无会话管理/端口转发 UI。
- SFTP 仅密码认证；FTP 不支持 FTPS。没有远程删除/重命名/权限修改；没有限速、压缩或冲突合并策略选择。
- 最多并行 4 个任务（可配 1–16），没有优先级/带宽配额；每个活动任务独立连接。取消是协作式的，可能在阻塞的 socket 读取上延迟。
- 文件级断点续传与 SHA-256 校验不支持跨会话断点清单/自动重试；校验会额外读取源/目标，大文件完成时间可能接近翻倍；校验不证明远端服务器本身可信。FTP 续传依赖 `SIZE`/`REST`。
- 失败或取消会保留已写入的部分文件，不回滚；再次发起可续传/校验。
- 传输前确认后，同名文件覆盖、已有目录合并；空目录会创建。
- 符号链接不跟随：顶层选中会被拒绝，递归中的链接与特殊文件跳过。
- 不支持可靠的本地非 UTF-8 文件名操作。
- 隐藏文件按名称是否以 `.` 开头判断；不识别 Windows 隐藏属性，服务器不返回的隐藏条目无法显示；隐藏开关与目录导航栈仅在当前浏览会话内有效。
- Windows 分支保留但未验证；完整验证平台为 Linux。
- 浏览器连接没有主动心跳；若服务器关闭空闲连接，下一次列表请求会自动重连并重试一次。

更多细节见[系统设计 · 限制与路线图](docs/system-design.md#14-限制与路线图)与[使用指南](docs/user-guide.md#6-支持范围速查)。
