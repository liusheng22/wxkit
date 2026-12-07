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
| 群里谁话最多？几点最活跃？ | `wxkit stats --chat 群名` |

## 能力一览

| 领域 | 能做什么 | 命令 |
| --- | --- | --- |
| **聊天记录** | 查询、关键词搜索、按时间窗、导出 Markdown / JSONL | `messages` |
| **会话与未读** | 会话列表、未读汇总（免打扰/聚合入口口径，详见 [unread-scopes](docs/unread-scopes.md)）、新消息增量 | `sessions` / `unread` / `new-messages` |
| **联系人与群** | 联系人检索、标签、群成员、群公告 | `contacts` |
| **统计** | 发送者排行、时段分布、消息类型 | `stats` |
| **收藏与表情** | 收藏搜索与导出、表情地址提取与批量下载 | `favorites` / `emoji` |
| **磁盘盘点** | 总量、会话排行、文件明细、快照差分（看增量） | `storage` |
| **隔离清理** | 计划 → 复核 → 执行 → 还原，物理删除前全部可逆 | `clean` |

所有命令支持 `--json`，参数与 JSON 契约见
[skill 仓库的命令参考](https://github.com/liusheng22/skills/tree/main/skills/wxkit)。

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

## 三条承诺

1. **只读查询**：查和盘点绝不写微信数据目录，聊天记录一个字不会变。
2. **本机运行**：不联网、不上传任何数据；数据库密钥只存在你自己电脑上（权限 0600）。
3. **清理可撤销**：清理先把文件移入隔离区并记录清单，`restore` 一键放回；
   `gc --force` 是唯一的物理删除入口，且永不触碰聊天数据库与备份。

完整威胁模型见 [SECURITY.md](SECURITY.md)。

## 交给 Agent

配套 Agent Skill 覆盖查询、盘点与清理的标准工作流（含确认与回滚协议）：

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
