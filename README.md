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

配套 Agent Skill 统一维护在 [liusheng22/skills](https://github.com/liusheng22/skills/tree/main/skills/wxkit)，覆盖聊天记录查询、群聊防折叠摘要、联系人/群成员检索以及收藏表情分组导出：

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

## Scope 与参数说明

- `--scope chat`：`contact/contact.db`、`session/session.db` 以及数字分片 `message/message_<N>.db`（自动排除 `message_fts.db`、`message_resource.db` 与 `biz_message_*.db`）。
- `--scope emoji`：`emoticon/emoticon.db`。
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
