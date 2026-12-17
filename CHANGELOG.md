# Changelog

本文件记录 `sshm` 的重要变更。格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循语义化版本。

## [Unreleased]

### Added

- 配置 `[transfer]`：`parallel`（1–16，默认 4）、`verify`（默认 `true`）、`resume`（默认 `true`）；缺省值省略保存，非法并行数启动时报错。
- 受控并行传输：N 个 `sshm-transfer-N` worker 共享 FIFO 队列，最多 N 个任务同时执行；每个任务独立连接/取消标志，一个任务失败不影响其他任务。
- 远端 API：`file_size`、`upload_file_from`、`download_file_from`、`sha256_file`；SFTP 使用 seek/metadata，FTP 使用 `SIZE`/`REST`。
- 文件级断点续传：上传/下载从目标已有前缀继续，已存在且大小一致的文件校验后跳过或从 0 重传；续传前缀计入进度。
- SHA-256 校验：每个文件完成后比较源/目标摘要；不匹配任务失败并显示双方摘要；校验阶段当前文件显示"校验：…"；校验字节不计进度。
- 传输确认框显示并行/续传/校验设置；传输面板标题显示并行运行数/上限，详情显示设置行；状态栏显示并行与排队数。
- 测试：`[transfer]` 配置、续传决策、本地哈希、并行队列/worker 退出、App 设置映射/确认文本；协议冒烟增加 `file_size`、offset 续传、远端 SHA-256；TUI 冒烟覆盖并行、取消后续传与完整目标跳过。
- 浏览隐藏文件：SFTP/FTP 双栏默认隐藏名称以 `.` 开头的条目，按 `h` 同时切换本地与远程显示（会话级，不持久化）；隐藏时立即过滤当前视图。
- 目录导航栈：进入子目录时记录上一级目录与选中项，返回上级成功后高亮刚离开的子目录；失败不弹栈，刷新不改变栈。
- 列表循环选择：本地/远程面板、连接列表与传输面板在首项按 `↑`/`k` 到末项、末项按 `↓`/`j` 到首项；`PgUp`/`PgDn`/`Home`/`End` 保持边界。
- 测试：隐藏过滤/切换、导航栈恢复、首尾循环的单元测试与 App/UI 覆盖；SFTP/FTP tmux 冒烟验证隐藏文件、返回上级恢复与循环选择。
- 安全密码存储：`Connection.pwd` 不再序列化进 TOML；密码默认存入操作系统凭据存储（`keyring`，服务名 `sshm`，凭据用户名 `协议|user@host:port`，重命名连接不丢密码）。`SSHM_PASSWORD_STORE=memory` 提供进程内非持久存储，供测试/临时会话使用；启动时把旧配置中的 `pwd` 迁移到凭据存储、从内存配置清除，下一次保存后配置文件不再含 `pwd`；错误与通知不展示密码。
- SFTP/FTP 远程文件操作：`n` 单行输入建目录、`D` 删除（需确认，目录递归）、`e` 重命名（单行输入）、`c`/`x` 复制/剪切到内部剪贴板、`v` 粘贴到远程当前目录（剪切需确认、复制不需确认）。以标记为多选来源，无标记时用当前高亮项；符号链接/特殊文件不可复制，删除按链接本身移除；目标已存在则失败不覆盖；操作异步执行，失败后重连重试一次，不事务回滚。
- 浏览会话新增 `SessionCommand::Op` / `SessionEvent::OpDone` 与 `BrowserState.operation` 跟踪进行中的远程操作；`RemoteOperation` 包含 `Mkdir`/`Delete`/`Rename`/`Copy`/`Move` 五种变体；操作完成后清空远程标记，剪切成功后清空剪贴板并刷新远程列表。
- `RemoteClient` 新增 `path_exists`、`create_dir`、`delete_path`、`rename_path`、`copy_path`；双栏帮助与底部提示增加 `n建 D删 e改 c/x/v 剪贴`。

### Changed

- 传输队列由单 worker 串行 FIFO 改为共享队列并行工作池；保留任务视图/事件/状态/取消语义。
- `TransferManager::new()` 继续使用默认选项；新增 `new_with_options()`/`options()`，App 从配置构造。
- 文档同步更新需求、系统设计、使用指南、开发指南和 README。
- 双栏帮助与底部提示增加 `h 隐藏`；连接列表、浏览与传输面板的帮助同步说明循环选择。
- `Connection.pwd` 降级为旧配置兼容字段（读取后跳过序列化），配置保存不再写入明文密码；相关文档与示例中的 `pwd` 行全部移除，改为说明系统凭据存储与 `SSHM_PASSWORD_STORE=memory`，并保留 FTP 明文协议、SSH 密码经 `SSHPASS` 传递给 `sshpass` 的提示。

### Testing

- `make check`：格式检查、Clippy（`-D warnings`）、135 个库单元测试、3 个二进制测试与全目标编译检查通过。
- `tests/protocol_smoke.rs`：本机 asyncssh SFTP 与 pyftpdlib FTP 下 2 项测试通过，覆盖 `file_size`、上传/下载 offset 续传、远端 SHA-256 与缺失文件。
- tmux TUI：80×24 下两个 5 MiB 并行上传（标题"并行 2/4"，均从 13% 到 100%，哈希一致）；5 MiB 取消后从 15% 续传到完成（哈希一致）；完整目标第三次上传校验后快速跳过。
- tmux TUI（浏览体验）：80×24 下 SFTP 验证默认隐藏与 `h` 同时显示/隐藏两栏、本地/远程返回上级恢复刚离开的子目录与首尾循环；FTP 验证默认隐藏与 `h` 切换、远程返回上级恢复与循环选择；帮助与底部提示含 `h`。
- tmux TUI（远程文件操作）：80×24 下 SFTP 与 FTP 均验证远程建目录、重命名、复制文件到 `dir2`、剪切移动到 `dir1`、递归删除；操作完成后远程列表刷新、标记清空，剪切后剪贴板清空。
- 密码存储验证：以 `SSHM_PASSWORD_STORE=memory` 加载含旧 `pwd` 的配置，迁移后保存，TOML 不再含 `pwd`；凭据键与连接显示名解耦，重命名后仍可读取密码。

### Notes

- 当前限制：校验需要额外读取源/目标，大文件可能接近加倍；FTP 续传依赖 `SIZE`/`REST`；没有跨会话断点清单/自动重试/带宽或优先级调度；并行 1–16；失败/取消保留部分输出且不回滚。
- 隐藏文件仅按名称前缀 `.` 判断，不识别 Windows 隐藏属性；服务器不返回的隐藏条目无法显示；隐藏开关与目录导航栈仅保留在当前浏览会话。
- 远程操作不做事务回滚：多条目操作部分失败时，先完成的更改保留；失败后仅重连重试一次，仍失败才上报。
- 远程复制/移动的目标已存在时操作失败、不覆盖；复制不接受符号链接/特殊文件，删除会把符号链接当作链接本身移除而不跟随目标。
- `SSHM_PASSWORD_STORE=memory` 不持久化，进程退出后密码丢失；系统凭据存储模式依赖操作系统提供钥匙串/凭据管理器/Secret Service。FTP 仍为明文协议；SSH 有密码时仍通过 `SSHPASS` 环境变量交给 `sshpass`，不进入进程参数。

## [0.1.0] - 2026-12-15

### Added

- 系统设计文档、需求规格、使用指南、开发指南与配置示例。
- SSH、SFTP、FTP 三标签连接管理：TUI 新增、编辑、删除、校验、确认与 TOML 持久化。
- SSH 确认后退出 TUI 的 OpenSSH 交接：`StrictHostKeyChecking=accept-new`、参数注入防护、退出码透传。
- 密码 SSH 的 Unix `sshpass -e` 支持，密码经 `SSHPASS` 环境变量传递，不出现在进程参数中。
- SFTP 后端（`russh` + `russh-sftp`）：密码认证、`~/.ssh/known_hosts` 校验与首次 TOFU 学习、列表、建目录、64 KiB 分块上传/下载、取消。
- FTP 后端（`suppaftp`）：多地址连接回退、二进制模式、`MLSD` 优先并在不支持时回退 `LIST`（POSIX/DOS）、解析错误不静默丢条目、取消。
- SFTP/FTP 本地与远程双栏浏览：目录优先排序、标记、加载状态、错误对话框、帮助。
- 传输确认、递归文件/目录（含空目录）上传下载、符号链接与特殊文件跳过、覆盖/合并语义说明。
- 后台 FIFO 传输队列、每任务独立连接、约 100 ms 进度节流、传输面板、取消非终态任务、自动刷新。
- 浏览请求失败时自动重连并重试一次（处理 FTP/SSH 空闲断开）。
- 单行输入框：Unicode 编辑、宽字符显示、密码掩码、剪贴板粘贴过滤。
- 基础设施：`rustfmt.toml`、`.editorconfig`、`.gitattributes`、`Makefile`、GitHub Actions CI、`rust-toolchain.toml`、`Cross.toml`。
- 单元测试、`ratatui::TestBackend` 渲染测试、可选的真实 SFTP/FTP 协议冒烟测试与 tmux TUI 冒烟记录。

### Changed

- 配置加载时以段落为准归一化 `conn_type`，并校验名称唯一性、端口与主机/用户字符规则。
- 配置保存改为同目录临时文件原子替换；Unix 权限强制 `0600`；写入失败不修改内存中的已提交配置。
- SSH 命令由 `exec` 改为终端恢复后的子进程调用，并透传退出码；不再创建后台终端读取线程。
- 移除旧的 `update.rs` 原型模块；应用状态机与 UI 重构为 `app.rs`、`browser.rs`、`transfer.rs`、`ui.rs` 等模块。

### Security

- SFTP 主机密钥变化或读取失败一律拒绝连接，不使用"接受所有主机密钥"。
- 下载名称、上传目标名称使用安全组件规则（拒绝空名、`.`、`..`、`/`、`\`、NUL、控制字符），防止路径穿越与 FTP 命令注入。
- SSH 不使用 shell 拼接参数；主机/用户名禁止前导 `-` 与空白/控制字符；目标参数前使用 `--`。
- 文档明确说明配置密码明文与 FTP 明文传输的限制，并强制配置文件 `0600` 权限。

### Testing

- `make check`：格式检查、Clippy（`-D warnings`）、104 个库单元测试、3 个二进制测试与全目标编译检查全部通过。
- `tests/protocol_smoke.rs`：在本机 asyncssh SFTP 与 pyftpdlib FTP 服务下 2 项冒烟测试通过。
- TUI（tmux）验证：SFTP/FTP 目录上传下载与空目录、FTP 空闲断开后自动重连、5 MiB 上传在途取消、SSH 空密码/密码/缺少 `sshpass` 交接、表单增改删、80×24 帮助与表单、终端恢复。

### Notes

- 0.1.0 初始版本的已知限制（传输串行、无断点续传、无校验已由 Unreleased 扩展）：SFTP 仅密码认证、无 FTPS、无远程删除/重命名、无内嵌 SSH 终端、本地非 UTF-8 文件名不可靠、Windows 未验证。详见[需求规格](docs/requirements.md)与[系统设计](docs/system-design.md)。
