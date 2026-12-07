# wxkit

[![CI](https://github.com/liusheng22/wxkit/actions/workflows/ci.yml/badge.svg)](https://github.com/liusheng22/wxkit/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/liusheng22/wxkit)](https://github.com/liusheng22/wxkit/releases)

微信 4.x 跨平台本地只读数据引擎 CLI（macOS / Windows / Linux）。单文件纯 Rust 二进制，零 Python 与外部 SQLCipher 依赖，支持多库密钥增量管理、纯 Rust SQLCipher 4 解密、事务级 WAL 合并、表结构查看与明文快照导出。

## 安装

### 一键安装（推荐）

macOS / Linux：

```bash
curl -fsSL https://raw.githubusercontent.com/liusheng22/wxkit/main/scripts/install-wxkit.sh | bash
```

Windows（cmd，需 Windows 10 1803+）：

```cmd
curl -fsSL https://raw.githubusercontent.com/liusheng22/wxkit/main/scripts/install-wxkit.cmd -o "%TEMP%\install-wxkit.cmd" && "%TEMP%\install-wxkit.cmd"
```

### Homebrew（macOS，需先配置 Tap）

```bash
brew tap liusheng22/wxkit
brew install wxkit
```

### 源码构建

构建需要 Rust 1.89+；macOS 额外需要 Xcode Command Line Tools（用于 `build.rs` 编译内嵌多库抓 key 动态库）。

```sh
cargo build --release
cargo test
```

## Agent Skill

配套 Agent Skill 统一维护在 [liusheng22/skills](https://github.com/liusheng22/skills/tree/main/skills/wxkit)，覆盖聊天记录查询、群聊防折叠摘要、联系人/群成员检索、收藏表情分组导出，以及磁盘占用盘点与可回滚的隔离式清理：

```sh
npx skills add liusheng22/skills --skill wxkit
```

## 常用命令

```sh
# 1) 列出本机账号与数据库分类统计
wxkit accounts --json

# 2) 查看各库密钥状态（plaintext / missing / valid / stale，绝不输出明文密钥）
wxkit keys status --scope chat --json

# 3) 自动抓取并增量合并缺失密钥（macOS/Linux 需先退出微信；Windows 优先扫运行中微信）
wxkit keys sync --scope chat

# 4) 也可从已有 TSV 文件离线导入（每行：<rel_path>\t<raw|passphrase>\t<64hex>）
wxkit keys sync --scope chat --from ./keys.tsv

# 5) 查看库清单、只读表结构（零行数据）或导出明文快照
wxkit db list --scope chat --json
wxkit db schema --db contact/contact.db --json
wxkit db decrypt --db contact/contact.db --out ./contact.sqlite
```

## Phase 2 业务命令

以下查询通过已验证密钥打开只读快照。多账号时可用 `--wxid` 指定账号，脚本可组合使用 `--wechat-data-dir`、`--no-interactive` 和 `--json`。

### 通讯录与会话

```sh
wxkit contacts list --kind group --limit 50 --offset 0
wxkit contacts search 小李 --limit 20
wxkit contacts members --chat 项目群
wxkit sessions list --include-hidden --limit 20 --offset 0
```

`contacts list` 默认列出全部类型，可按 `person`、`group` 或 `official` 筛选。搜索覆盖账号、备注、昵称、别名及拼音。`--chat` 优先匹配完整账号，再匹配备注、昵称、别名，最后尝试唯一的子串匹配。有重名时用候选列表中的账号重试。会话默认隐藏已折叠记录，按置顶排序时间和最后消息时间降序，最多返回 200 条。

### 消息查询与导出

```sh
wxkit messages list --chat 项目群 --limit 50 --offset 0
wxkit messages list --chat 项目群 --since 2026-11-01 --until 2026-11-30 --desc --raw
wxkit messages search 发票 --limit 50 --json
wxkit messages search 发票 --chat 小李
wxkit messages export --chat 项目群 --format md --out ./聊天记录.md
wxkit messages export --chat 项目群 --format jsonl --out ./聊天记录.jsonl --limit 100 --raw
```

- 列表和搜索默认取最近 50 条，上限 500。`--offset` 从最新消息起跳过指定条数。列表按正序展示选中窗口，`--desc` 改为倒序。搜索按倒序输出，省略 `--chat` 会搜索所有数字分片中的会话。
- `--since` 与 `--until` 均含边界，接受 Unix 秒、`YYYY-MM-DD`、`YYYY-MM-DD HH:MM:SS` 或 RFC3339。无时区输入按 UTC 解释，结束日期包含当天整日。
- 消息 JSON 查询返回 `messages` 与 `skipped_shards`。部分分片不可读时 stderr 提示具体分片，全部不可读时命令失败。导出默认包含时间范围内的全部去重消息，使用 `--limit` 可仅保留最近若干条。`--raw` 在摘要外附加解码后的原文。

### 收藏表情

```sh
wxkit emoji urls --print
wxkit emoji urls --out ./emoji-urls.txt
wxkit emoji export --out-dir ./表情 --skip-existing
wxkit emoji export --urls-file ./emoji-urls.txt --out-dir ./表情 --flat --concurrency 6 --http-timeout 30
```

地址按收藏面板顺序提取，无可用收藏时依次尝试自定义顺序表与非商店表。每个 MD5 选一个 HTTPS 地址，优先微信下载 CDN。下载默认保存到 `~/Downloads/wxkit_emoji_<timestamp>`，按列表位置编号，每 50 张一组。`--group-size` 调整分组大小，`--flat` 或 `--group-size 0` 平铺文件。`--skip-existing` 跳过同位置已有的图片，适用于同一份地址列表续传。默认并发 6，每次 HTTP 请求超时 30 秒。

## v0.2.0 新增命令

### 联系人标签与群公告

```sh
wxkit contacts labels --json
wxkit contacts list --label 同事
wxkit contacts list --label 5 --kind person
wxkit contacts announcement --chat 项目群 --json
wxkit contacts announcement --limit 10
```

`labels` 按标签顺序列出 ID、名称和联系人数，保留人数为零的标签。`--label` 接受完整 ID 或完整名称，名称匹配忽略大小写。指定群时，公告结果包含正文、编辑者和发布时间。省略 `--chat` 时按发布时间从新到旧列出有公告的群，默认 50 个。

### 未读摘要、增量消息与统计

```sh
wxkit unread --limit 20 --messages-per-chat 5 --json
wxkit new-messages --hours 24 --limit-chats 30 --messages-per-chat 20 --json
wxkit new-messages --since 2026-12-01T08:00:00+08:00 --include-hidden --raw
wxkit stats --since 2026-11-01 --until 2026-11-30 --top 10 --json
wxkit stats --chat 项目群 --top 5 --json
```

- `unread` 按会话排序时间、最后消息时间降序取最近会话。默认取 20 个，每个最多展示 5 条未读对应的最近消息，上限分别为 100 和 20。总会话数和未读消息总数涵盖所有符合可见性条件的未读会话。
- `new-messages` 默认查询最近 24 小时，显式 `--since` 优先生效。默认取最近活跃的 30 个会话，每个取最近 20 条范围内的消息，两项上限均为 100。会话内按时间正序展示，合计数对应本次返回的会话与消息。两种查询均可用 `--include-hidden` 包含折叠会话，用 `--raw` 附带原文。
- `stats` 返回收发数、消息类型和 UTC 0 至 23 时的计数。全局模式按消息数列出活跃会话，指定会话时按发言数列出发送者。`--top` 默认 10，上限 100。跨分片相同的非零 `server_id` 只计一次，零值逐条计数。部分分片不可读时，以上命令均在 `skipped_shards` 中列出其路径。

### 微信收藏夹

```sh
wxkit favorites list --kind article --since 2026-11-01 --limit 30 --offset 0 --json
wxkit favorites search 发票 --limit 10 --raw --json
wxkit favorites export --format md --out ./收藏.md
wxkit favorites export --format jsonl --out ./收藏.jsonl --until 2026-11-30 --limit 100 --raw
```

列表与搜索默认返回最近 30 项。搜索忽略大小写，匹配标题、摘要、网址、来源、发送者、会话名和标签。列表和导出支持 `all`、`text`、`image`、`voice`、`video`、`link`、`article`、`file`、`location`、`other` 类型过滤。收藏按更新时间降序排列，导出默认写入范围内全部匹配项。`--raw` 附带解码后的 XML 原文，输出路径须位于微信数据目录外。若收藏库缺少有效密钥，运行 `wxkit keys sync --scope favorite` 并在微信中打开一次“收藏”页面。

## 存储盘点与清理（v0.3.0）

微信数据目录动辄几十上百 GB。`storage` 只读盘点"每一 GB 在哪"，`clean` 以隔离区方式清理——**只移动、可完整还原**，永不触碰 `db_storage/` 与聊天记录。

### 盘点（只读，不写微信目录）

```sh
wxkit storage summary --json               # 总量、分类、种类、去重与对账口径
wxkit storage summary --media-only         # 不读任何数据库（完全无需密钥）
wxkit storage chats --top 50 --json        # 每会话：媒体 + 消息库占用排行
wxkit storage files --kind thumb --chat 张三 --before 2025-01-01 --json
wxkit storage plan --json                  # 清理建议与预计释放
```

- `files/--kind` 取值：`thumb`（三类缩略图，可再生）、`img-hd`（高清副本，清后退回普通清晰度）、`img-orig`（图片原件，清后气泡变占位图）、`rec`（转发/合并内容媒体）、`video`（视频）、`cache`、`temp`、`migrate`、`business`；缺省=全部可清理组。
- 图片、视频与聊天文件均归因到会话：图片/转发内容按 `msg/attach/<md5(用户名)>` 与资源库 md5；
  视频与聊天文件经 `message_resource.db`（`keys sync --scope media` 抓取后自动启用，详见 `docs/media-mapping.md`）。
  未命中资源走"按时间/大小"路径。多会话共享内容标记 `content_shared:true`。
- `--media-only` 不解密通讯录与消息库：attach 目录以 md5 前缀展示，完全无需密钥。

### 清理（隔离式）

```sh
wxkit clean plan [--kind thumb] [--chat 张三] [--before 2025-01-01]   # 只读预览
wxkit clean run --kind thumb,img-hd --execute --yes                  # 移入隔离区
wxkit clean list                                                     # 历史批次
wxkit clean verify --batch <id> [--full]                             # 对账（--full 逐文件 sha256）
wxkit clean restore --batch <id> [--path 前缀]                       # 移回原位
wxkit clean gc --older-than 30d [--force]                            # 物理删除过期隔离区
wxkit clean export-files --out ~/Downloads/微信归档                   # 聊天文件复制归档（不删除）
```

安全边界（详见 `docs/plan-storage-cleanup.md`）：

- **微信必须完全退出**才能 `--execute`（进程守卫，按 `--wechat-bin` 定位）。
- 默认 dry-run；无交互模式必须 `--yes`；超过 20GB 或 20 万文件要求再次确认。
- 24 小时内修改的文件一律不动（`--allow-recent` 覆盖）；硬链接共享文件默认跳过（`--include-shared`）。
- 候选仅限 `msg/attach|video|file|migrate`、`cache/`、`temp/`、`business/` 前缀；`db_storage/**`、`Backup/`、配置与密钥永不在候选集。
- `img-orig`/`rec`/`video`/`migrate`/`business` 等不可再生内容必须显式给出 `--chat` 或 `--before`，防止误删全量。
- 清理后：被清原件的气泡显示"图片已过期或被清理"，**文字记录与未清理项完全不受影响**；缩略图可能随浏览从 CDN 回填（报告中已标注"可再生"）。
- 隔离区默认写入 wxkit 数据目录（与数据根同卷校验，必要时回退到 `xwechat_files` 父目录旁的 `wxkit-quarantine/`）；`gc --force` 是唯一的物理删除入口。

### 媒体映射库密钥

`--scope media` 覆盖 `message/message_resource.db`、`message/media_<N>.db`、`hardlink/hardlink.db` 与 `message/message_fts.db`——视频/文件的会话归因依赖资源库（抓取后 `storage` 自动启用，实测视频按字节归因 63%、聊天文件 70%，详见 `docs/media-mapping.md`）：

```sh
wxkit keys sync --scope media              # 与 chat 一样需先退出微信
wxkit db schema --db message/message_resource.db --json
```

## Scope 与参数说明

- `--scope chat`：`contact/contact.db`、`session/session.db` 以及数字分片 `message/message_<N>.db`（自动排除 `message_fts.db`、`message_resource.db` 与 `biz_message_*.db`）。
- `--scope media`：`message/message_resource.db`、`message/media_<N>.db`、`message/hardlink.db`、`message/message_fts.db`（媒体映射库，供存储归因使用）。
- `--scope emoji`：`emoticon/emoticon.db`。
- `--scope favorite` 匹配 `favorite/favorite.db`。账号清单中 `favorite/` 下的库归入 `favorite` 分类。
- `--scope all`：`db_storage/` 下全部数据库。
- `--db <rel_path>`：显式指定单个数据库，优先于 `--scope`。
- `--wechat-data-dir` / `--wechat-bin`（别名 `--wechat-app`）/ `--wxid` / `--no-interactive` / `--json`。

## 存储与安全边界

| 平台 | wxkit 数据目录 | wxkit 缓存目录 |
| --- | --- | --- |
| macOS | `~/Library/Application Support/wxkit` | `~/Library/Caches/wxkit` |
| Linux | `$XDG_DATA_HOME/wxkit`（默认 `~/.local/share/wxkit`） | `$XDG_CACHE_HOME/wxkit`（默认 `~/.cache/wxkit`） |
| Windows | `%LOCALAPPDATA%\wxkit` | `%LOCALAPPDATA%\wxkit\cache` |

- **严格只读原库**：数据库快照、消息导出、表情 URL 文件及图片输出路径均须位于 `xwechat_files` 外部，包括符号链接解析后的路径。
- **最小暴露**：`accounts/<wxid>/keys.json` 原子写入且 Unix 权限固定 `0600`（目录 `0700`），CLI stdout/JSON 永不打印明文密钥。
- **按需增量缓存**：明文快照缓存在 `decrypted/<wxid>/` 下，源库或 `-wal` 变化后自动重建。
