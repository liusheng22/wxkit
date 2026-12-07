<div align="center">

# wxkit

**微信 4.x 跨平台本地数据引擎 CLI（macOS / Windows / Linux）**

单文件纯 Rust 二进制 · 零 Python / SQLCipher 外部依赖 · 严格只读 · 清理可回滚

[![CI](https://github.com/liusheng22/wxkit/actions/workflows/ci.yml/badge.svg)](https://github.com/liusheng22/wxkit/actions/workflows/ci.yml)
[![Release](https://github.com/liusheng22/wxkit/actions/workflows/release.yml/badge.svg)](https://github.com/liusheng22/wxkit/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

[简体中文](README.md) · [English](README.en.md)

</div>

---

微信把电脑占掉几十上百 GB，却没人说得清"空间到底花在哪、什么能删、删了会不会坏"。
wxkit 用三条命令回答这件事：

| 能力 | 命令 | 说明 |
| --- | --- | --- |
| **查** | `wxkit chats` / `messages` / `stats` … | 聊天记录、会话、统计、收藏、表情，全部本地只读 |
| **盘点** | `wxkit storage summary` / `chats` / `files` | 每个 GB 在哪：按会话、按类型、按时间，含去重与归因率 |
| **清** | `wxkit clean plan` → `apply` | 隔离式清理：先存清单，复核后移动到隔离区，随时完整还原 |

## 快速开始

```bash
# 安装（macOS / Linux / Windows，见下方全部方式）
curl -fsSL https://raw.githubusercontent.com/liusheng22/wxkit/main/scripts/install-wxkit.sh | bash

# 列出账号与库状态
wxkit accounts --json

# 盘点：谁最占空间（含视频/文件的会话归因）
wxkit storage chats --top 20 --json

# 清理：预览建议集（缩略图/缓存等可再生内容），满意后存清单并执行
wxkit clean plan --json
wxkit clean plan --save first --json
wxkit clean apply --plan first --execute --yes
```

其他安装方式：

```bash
brew tap liusheng22/wxkit && brew install wxkit   # macOS（Homebrew）
# Windows cmd：见 README.en.md 或 scripts/install-wxkit.cmd
# 源码构建：cargo build --release（需要 Rust 1.89+）
```

## 安全承诺

1. **严格只读**：查询与盘点绝不写微信数据目录；导出路径必须位于微信目录之外。
2. **密钥不出本机**：数据库密钥保存在本机 wxkit 数据目录（权限 0600），任何输出不打印明文密钥。
3. **清理可回滚**：`clean` 只把文件移动到隔离区并记录清单；`restore` 一键放回，`gc --force` 是唯一的物理删除入口。
4. **禁区永不触碰**：`db_storage/**`（聊天记录数据库）、`Backup/**`、配置与密钥永不在清理候选集；执行前强制校验微信已退出。

完整威胁模型与报告渠道见 [SECURITY.md](SECURITY.md)。

## 文档

| 内容 | 位置 |
| --- | --- |
| 命令完整参考（面向用户与 Agent，含 JSON 契约） | [liusheng22/skills · wxkit](https://github.com/liusheng22/skills/tree/main/skills/wxkit) |
| 版本历史 | [CHANGELOG.md](CHANGELOG.md) |
| 架构与数据格式、术语表 | [docs/architecture.md](docs/architecture.md) |
| 媒体资源映射（视频/文件如何归因到会话） | [docs/media-mapping.md](docs/media-mapping.md) |
| 存储清理设计（内部设计记录） | [docs/plan-storage-cleanup.md](docs/plan-storage-cleanup.md) |
| 发布流程 | [docs/release.md](docs/release.md) |
| 参与贡献 | [CONTRIBUTING.md](CONTRIBUTING.md) |
| 安全与隐私 | [SECURITY.md](SECURITY.md) |

Agent 用户可一键安装配套 skill（含聊天查询、盘点与清理的标准工作流）：

```bash
npx skills add liusheng22/skills --skill wxkit
```

## License

[MIT](LICENSE)
