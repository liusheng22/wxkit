<div align="center">

# wxkit

**微信 4.x 本地数据引擎 CLI · 单文件 · macOS / Windows / Linux**

把电脑上的微信数据变成**可查询、可统计、可治理**：
聊天记录、会话与未读、联系人、收藏、表情、磁盘占用——全部只读，全程本机，清理可回滚。

[![CI](https://github.com/liusheng22/wxkit/actions/workflows/ci.yml/badge.svg)](https://github.com/liusheng22/wxkit/actions/workflows/ci.yml)
[![Release](https://github.com/liusheng22/wxkit/actions/workflows/release.yml/badge.svg)](https://github.com/liusheng22/wxkit/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

[简体中文](README.md) · [English](README.en.md)

</div>

## 你的问题，直接问

| 你想知道 | 一条命令 |
| --- | --- |
| 上周和谁聊了什么？能不能导出？ | `wxkit messages list --chat 某人 --since 2026-11-30`（可导出 md/JSON） |
| 我有多少没读的消息？哪些被免打扰了？ | `wxkit unread --scope muted` |
| 这几个 G 的磁盘被谁吃掉的？ | `wxkit storage chats` |
| 这周微信又胖了多少？胖在哪？ | `wxkit storage snapshot` → `diff` |
| 什么能清？清了会不会坏？ | `wxkit clean plan` → `apply`（先预览，可完整还原） |
| 收藏的文件、表情包想批量拿出来？ | `wxkit favorites search` / `wxkit emoji export` |
| 这台电脑收到了哪些公众号文章？ | `wxkit articles list --json` |
| 群里谁话最多？几点最活跃？ | `wxkit stats --chat 群名` |

## 能力一览

| 领域 | 能做什么 | 命令 |
| --- | --- | --- |
| **聊天记录** | 查询、关键词搜索、按时间窗、导出 Markdown / JSONL | `messages` |
| **会话与未读** | 会话列表、未读汇总（免打扰/聚合入口口径，详见 [unread-scopes](docs/unread-scopes.md)）、新消息增量 | `sessions` / `unread` / `new-messages` |
| **联系人与群** | 联系人检索、标签、群成员、群公告 | `contacts` |
| **统计** | 发送者排行、时段分布、消息类型 | `stats` |
| **收藏与表情** | 收藏搜索与导出、表情地址提取与批量下载 | `favorites` / `emoji` |
| **公众号文章** | 查本机推送、按链接离线归档正文、搜索与导出归档 | `articles` |
| **磁盘盘点** | 总量、会话排行、文件明细、快照差分（看增量） | `storage` |
| **隔离清理** | 计划 → 复核 → 执行 → 还原，物理删除前全部可逆 | `clean` |

所有命令支持 `--json`，参数与 JSON 契约见
[skill 仓库的命令参考](https://github.com/liusheng22/skills/tree/main/skills/wxkit)。

> 只要表情包导出？同作者的 [export-wechat-emoji](https://github.com/liusheng22/export-wechat-emoji)
> 提供一键 GUI 导出（macOS / Linux / Windows），还能批量导入飞书、企微、钉钉。

## 快速开始

```bash
# 安装（macOS / Linux）
curl -fsSL https://raw.githubusercontent.com/liusheng22/wxkit/main/scripts/install-wxkit.sh | bash
# Windows（cmd）：scripts/install-wxkit.cmd
# Homebrew：brew tap liusheng22/wxkit && brew install wxkit
# 源码构建：cargo build --release（Rust 1.89+）

# 看看有哪些账号
wxkit accounts --json

# 磁盘占用排行（谁最占空间）
wxkit storage chats --top 20 --json

# 清理预览（建议集：缩略图/缓存等可再生内容）
wxkit clean plan --json
```

## 查找和归档公众号文章

```bash
wxkit articles status --json
wxkit articles accounts --json
wxkit articles list --account 某公众号 --keyword 关键词 --since 2026-12-01T00:00:00+08:00 --json
wxkit articles export --account 某公众号 --format md --out articles.md
wxkit articles new --limit 20 --peek --json
```

推送查询读取本机微信已保存的记录。`accounts` 按公众号汇总，`total_accounts` 是符合查询条件的公众号条目数，`accounts_with_pushes` 是其中有可读推送的公众号数。每个数据库分片可保存多个公众号的记录。`list` 和 `export` 返回标题、摘要、链接和收取时间，源记录包含发表时间时也会返回。仅日期参数按 UTC 解释。`new` 分页返回此前未被该命令确认的推送，首次从本机可读记录开始。`--peek` 可预览并保留本次结果供下次查询。

`articles status` 报告分片和收取时间覆盖，`keys status --scope articles` 检查分片密钥状态。分片缺钥时可运行 `wxkit keys sync --scope articles --reuse-local`，用同账号已保存的有效密钥逐库离线校验，只保存校验通过的结果。已有 TSV 密钥文件时，也可通过 `wxkit keys sync --scope articles --from <文件>` 导入。可读分片里的文章构成本机查询结果。

```bash
wxkit articles fetch --url 'https://mp.weixin.qq.com/s/文章标识' --json
wxkit articles fetch --urls-file selected-urls.txt --json
wxkit articles search '正文关键词' --json
wxkit articles export-archive --id 归档ID --out archived-articles --json
wxkit articles usage --json
```

`fetch` 接受选中的公开原文链接，清单为一行一个 URL 的 UTF-8 文本。归档保存 Markdown、HTML、元数据和下载成功的图片。`--no-images` 只保存正文与元数据，视频保留原文入口。归档结果包含本地路径和媒体覆盖情况，重跑可以补齐缺失的图片。`search` 返回归档 ID，`export-archive` 接受一个或多个 `--id` 并将归档文件及相对路径引用的图片导出到新目录。

`fetch` 和 `import-html` 都支持按次调整限额。默认 HTML 8 MiB、每篇尝试 48 张图、单图 5 MiB、单篇单次图片总量 24 MiB。四项参数的上限依次为 32 MiB、256 张、20 MiB 和 96 MiB。新版创建的部分归档会保留补图信息，重跑 `fetch` 时可直接尝试缺失的图片链接。

```bash
wxkit articles fetch --url '原文链接' --max-html-mib 32 --max-images 100 --max-image-mib 10 --max-total-image-mib 80 --json
```

若 `fetch` 遇到微信访问验证，可以在普通浏览器打开原文。页面显示正文后，另存为「网页，完整」，保留 HTML 和旁边同名的 `_files` 文件夹，再导入本地文件。

```bash
wxkit articles import-html --file '文章.html' --url 'https://mp.weixin.qq.com/s/文章标识' --json
```

`import-html` 离线归档正文与随网页保存的 JPEG、PNG、GIF、WebP。只剩远程地址的正文图片会标为缺失。导入后仍用 `search`、`export-archive` 和 `usage`。

## 多会话检索与逐条核对

```bash
wxkit messages search '会议资料' --chat '项目群' --chat '交付群' --type file --limit 50 --json
wxkit messages search --chat '项目群' --chat '交付群' --type file --json
wxkit messages search '我会' --chat '项目群' --sender '小李' --since 2026-12-08 --until 2026-12-08 --tz +08:00 --json
wxkit messages context --chat '项目群' --server-id 123456 --before 3 --after 3 --json
wxkit messages attachments --chat '项目群' --server-id 123456 --json
wxkit messages attachments --chat '项目群' --server-id 123456 --file 'msg/file/2026-12/预算.pdf' --out './交付/预算.pdf' --json
wxkit clean export-files --chat '项目群' --out './交付' --preview --json
wxkit contacts detail '联系人名称或微信 ID' --json
wxkit messages export --chat '项目群' --format txt --out chat.txt --json
```

搜索可以重复指定 `--chat`、`--sender` 和 `--type`。指定发言人或消息类型时可省略关键词，`--sender @me` 查询自己的发言。`--tz` 为没有偏移的日期或时间指定固定偏移，默认为 UTC。翻页时保留筛选条件并传入 `next_cursor`。上下文也接受 `--local-id`，本地编号发生冲突时优先使用服务器消息 ID。查询同时报告 `skipped_shards`。

先用 `messages attachments` 定位附件。普通文件只匹配到名称和大小时会返回 `candidate`，核对后可把返回的 `relative_path` 传给 `--file`。导出只复制选定文件，目标已存在时会报错。语音保存在数据库时，报告给出所在分片和载荷大小。按群批量导出时，`--preview` 报告路径归属、文件名候选及归属冲突。指定会话的批量复制只采纳路径能确认归属的文件。

## 三条承诺

1. **只读查询**：查和盘点绝不写微信数据目录，聊天记录一个字不会变。
2. **本机运行。** 查询、搜索和导出在本机完成。显式下载表情或归档文章时，wxkit 请求选中的链接和媒体。数据库密钥只保存在本机（Unix 权限 0600）。
3. **清理可撤销**：清理先把文件移入隔离区并记录清单，`restore` 一键放回；
   `gc --force` 是唯一的物理删除入口，且永不触碰聊天数据库与备份。

完整威胁模型见 [SECURITY.md](SECURITY.md)。

## 交给 Agent

两种方式让 Claude / Cursor / OpenCode 直接调用 wxkit：

**MCP 服务器**（推荐）——在客户端的 MCP 配置里加一条：

```json
{
  "mcpServers": {
    "wxkit": { "command": "wxkit", "args": ["mcp"] }
  }
}
```

多账号时显式指定：`"args": ["mcp", "--wxid", "wxid_xxx"]`。

MCP 服务器启动后会在后台自动预热消息库的明文快照，首次查询不必等待全量解密；`WXKIT_MCP_WARMUP=0` 可关闭，`WXKIT_MCP_TIMEOUT_SECS` 调整单次调用超时。

配置后 Agent 自动获得 15 个只读工具（会话、消息搜索、联系人、磁盘盘点、清理预览等），直接用中文提问即可：“看看我微信最近 30 天和谁聊得最多”“微信占了 80GB，帮我看哪些能清”。清理工具只提供只读预览，不暴露删除操作。

**Agent Skill**——覆盖查询、盘点与清理的标准工作流（含确认与回滚协议）：

```bash
npx skills add liusheng22/skills --skill wxkit
```

装好后对 Agent 说人话即可：“帮我看看微信占了多少空间，能不能清一点”。

## 文档

| 内容 | 位置 |
| --- | --- |
| 命令完整参考（含 JSON 契约） | [liusheng22/skills · wxkit](https://github.com/liusheng22/skills/tree/main/skills/wxkit) |
| 版本历史 | [CHANGELOG.md](CHANGELOG.md) |
| 架构与数据格式、术语表 | [docs/architecture.md](docs/architecture.md) |
| 媒体资源映射 | [docs/media-mapping.md](docs/media-mapping.md) |
| 存储清理设计（内部记录） | [docs/plan-storage-cleanup.md](docs/plan-storage-cleanup.md) |
| 发布流程 | [docs/release.md](docs/release.md) |
| 参与贡献 | [CONTRIBUTING.md](CONTRIBUTING.md) |
| 安全与隐私 | [SECURITY.md](SECURITY.md) |

## License

[MIT](LICENSE)
