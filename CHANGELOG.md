# Changelog

所有重要变更都会记录在本文件。

格式遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)（0.x 阶段：新增能力升 minor，修复升 patch）。

## [Unreleased]

## [0.8.0] - 2026-12-10

### Added

- `mcp` 启动时自动后台预热 session/message/contact 库的明文快照：客户端拉起服务器后，第一次消息类查询不再等待全量解密（本机实测从约 15 分钟降到秒级）。预热只写 stderr 日志，失败不影响服务；`WXKIT_MCP_WARMUP=0` 可关闭。快照本身按源库大小、修改时间和 WAL 状态打戳，只有变化的库会重建。
- MCP 配置支持 `WXKIT_MCP_TIMEOUT_SECS` 环境变量调整单次工具调用超时（默认 900 秒）。

## [0.7.2] - 2026-12-09

### Fixed

- MCP 工具调用的子进程输出改写临时文件，不再使用管道。大体积 JSON（如 `new_messages` 的 16 万字符输出）此前会占满管道缓冲区，导致子进程卡死、调用只能等到超时。

## [0.7.1] - 2026-12-09

### Added

- README 加入 MCP Registry 所需的 `mcp-name` 归属标记（crates.io 校验用），并新增官方 MCP Registry 的 `server.json` 元数据。

## [0.7.0] - 2026-12-09

### Added

- 新增 `mcp` 子命令：内置 MCP 服务器（stdio JSON-RPC），Claude Desktop、Cursor、OpenCode 等客户端可通过 `wxkit mcp` 直接调用 wxkit 能力，无需任何外部服务。
- 暴露 15 个工具：账号、会话、未读、跨会话新消息、消息列表/搜索/上下文/导出、联系人列表/搜索/详情、统计、磁盘占用汇总与会话排行、清理预览。
- 清理类工具只暴露只读预览（`clean_plan`），不接受任何删除或移动操作；工具调用超时可用 `WXKIT_MCP_TIMEOUT_SECS` 调整（默认 900 秒）。
- crates.io 发布：`cargo install wxkit` 现已可用（0.6.0）。

## [0.6.0] - 2026-12-09

### Added

- `articles` 支持查询本机公众号推送、按链接归档正文、导入已保存的网页、搜索和导出归档，以及查看归档占用。正文与图片限额可按次调整。
- `messages search` 支持多会话、发言人、消息类型和游标续页。指定类型或发言人时可省略关键词。消息列表、搜索与导出、收藏列表与导出、聊天统计支持用 `--tz` 解释没有偏移的时间。
- `messages context` 可按消息 ID 查看前后文，`messages attachments` 可定位附件并复制明确选中的文件。`clean export-files --preview` 可查看归属证据和预计复制范围。
- `contacts detail` 可按联系人 ID 或名称查询详情，聊天导出支持 `txt`。`keys sync --reuse-local` 可离线校验并复用同账号已有密钥。

### Changed

- `messages search --json` 保留 `messages` 和 `skipped_shards`，增加 `has_more` 和 `next_cursor`。终端的消息列表和搜索结果显示 `server_id` 和 `local_id`。
- 附件定位仅能核对文件名与大小时，状态为 `candidate`。`clean export-files` 保留 `out`、`copied`、`copied_bytes` 和 `skipped`，增加预览、文件归属、复制计划和报错明细。

### Fixed

- 缺少联系人映射时，可用搜索返回的会话标识打开原消息上下文。
- 含 SQLite 保留锁页的大型加密数据库可正常生成明文快照。
- 新版创建的部分文章归档可以直接重试缺图地址。旧归档缺少补图信息时，首次重试仍需重新读取原文。

## [0.5.0] - 2026-12-07

### Added

- `unread --scope all/unmuted/muted/aggregate`：按提醒状态筛选未读会话（未开免打扰/已开免打扰/折叠聚合入口），
  汇总分别列出各分组计数；`--notification-layout` 可显式指定三端通知字段口径
  （macOS 本机自动判定；Windows 群聊字段有两种公开解释，默认标为未知，可指定
  `windows-zero-muted` / `windows-one-muted`；导入数据默认未知）。
- 正文来源字段 `messages_basis`（本地未读 ID 精确对应 / `recent_preview` 最近消息）。
- `docs/unread-scopes.md`：未读与免打扰口径、三平台判定依据及参考实现。

### Changed

- README 重构：场景速查表 + 能力清单双表结构；未读口径细节移至 `docs/unread-scopes.md`。


## [0.4.0] - 2026-12-07

### Added

- **清理计划（plan 即合同）**：`clean plan --save <名>` 保存候选清单（含每文件的
  size / mtime_ns / ctime_ns / dev / ino / nlink / 属主指纹）；`clean apply --plan <名>`
  复核后执行，**变更、消失或漂移的文件自动剔除**；清单不可覆盖、绑定账号目录、防路径注入。
- **断点续跑**：`clean resume --batch <id>` 续跑被中断的批次，已隔离文件自动识别、不重复移动。
- **精确回收**：`clean gc --batch <id>`（可重复）预览/回收指定批次；删除时保留清单、
  遇错中断；`lost-found` 非空时拒绝回收。
- **真实释放量**：通过系统 API 读取卷可用空间，回收/清理报告给出操作前后的净增量
  （注明受其他进程影响）。
- **存储快照差分**：`storage snapshot` / `snapshots` / `diff [--from --to --top]`，
  按类型和会话对比两次盘点，含归属数据可用性提示（对应"自动巡检"场景）。
- **按会话定制清理**：`--chat` 可重复指定；`--chat-kind '会话=类型'` 为单个会话选择类型；
  `--protect 会话` 保护会话（属主或目录归属命中即整文件保护）。
- **缩略图安全防护**：清理缩略图/视频封面默认要求本地存在原件或高清替代
  （且不在本批被清理），否则跳过并标注状态；`--allow-unverified-thumbs` 显式放行。
- **并发防护**：清理执行期间对账号加操作锁（flock），防止多进程同时清理。
- 批次格式 v2：清单条目记录文件身份（dev/ino/mtime_ns/ctime_ns）与替代文件路径，
  v1 批次仍可 `verify` / `restore`。
- `clean plan --details` / `--json` 输出逐文件明细；人类可读输出改为按会话汇总。
- 扫描与清理的终端进度显示；扫描错误计数（`read_errors`）进入报告。

### Changed

- 执行日志（journal）只在 `--hash` 模式逐文件落盘；位置对账依据 manifest，
  大批量清理速度显著提升。
- `changed-since-plan` 从"整批回滚"改为"软跳过该文件并继续"。
- summary 的 `dedupe.reclaimable_if_deduped` 语义修正：硬链接本已共享物理数据，
  不再虚报可回收空间（字段更名为 `already_shared_logical_bytes`）。
- `fatal` 回滚只回滚本次进程移动的文件；续跑场景批次保持 `running` 以便恢复。

### Security

- 微信运行检测在确认之后、移动文件之前再次执行（消除计划与执行之间的窗口）。
- 批次路径/账号目录/计划名全面增加规范化校验（safe_component / canonicalize 一致性）。

## [0.3.0] - 2026-12-07

### Added

- **存储盘点**：`storage summary / chats / files / plan`——分类学（chat_media/transient/
  business/db_storage/misc）、图片按 `md5(用户名)` 目录归因、消息库按会话（dbstat）、
  inode 去重统计、`--media-only` 零密钥模式、布局指纹。
- **隔离式清理**：`clean plan / run / list / verify / restore / gc / export-files`。
  安全红线：白名单前缀、微信退出守卫、同卷隔离区、24h 保护窗、硬链接组跳过、
  `--yes` 强制、大批量二次确认、manifest+journal、两级失败策略（致命回滚/软跳过）。
- **媒体资源归因**：`--scope media`（message_resource / media_N / fts / hardlink）；
  通过 `message_resource.db` 把视频与聊天文件归因到会话（详见 `docs/media-mapping.md`）。
- 多会话共享内容识别（`content_shared`）与保护。

### Fixed

- Windows：避免未稳定 API（`windows_by_handle`），去重统计在 Windows 暂时禁用。

## [0.2.0] - 2026-12-03

### Added

- 未读摘要 `unread`、增量消息 `new-messages`、统计 `stats`。
- 收藏夹 `favorites list/search/export`。
- 联系人标签 `contacts labels`、群公告 `contacts announcement`。
- CI 三平台矩阵、Release 工作流、安装脚本与 Homebrew formula 生成脚本。

## [0.1.0] - 2026-12-02

### Added

- 多账号发现与数据库清单（`accounts`、`keys status/sync`、`db list/schema/decrypt`）。
- 纯 Rust SQLCipher 4 解密、事务级 WAL 合并。
- 联系人/会话/消息/群成员查询与导出（`contacts`、`sessions`、`messages`）。
- 收藏表情地址提取与下载（`emoji urls/export`）。
- macOS / Windows / Linux 三平台密钥抓取。
