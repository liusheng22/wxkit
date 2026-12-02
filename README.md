# wxkit

微信 4.x 跨平台本地只读数据引擎 CLI（macOS / Windows / Linux）。单文件纯 Rust 二进制，零 Python 与外部 SQLCipher 依赖，支持多库密钥增量管理、纯 Rust SQLCipher 4 解密、事务级 WAL 合并、表结构查看与明文快照导出。

构建需要 Rust 1.89+；macOS 额外需要 Xcode Command Line Tools（用于 `build.rs` 编译内嵌多库抓 key 动态库）。

```sh
cargo build --release
cargo test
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

- **严格只读原库**：永不写微信原库；`db decrypt --out` 拒绝写入 `xwechat_files` 目录内部。
- **最小暴露**：`accounts/<wxid>/keys.json` 原子写入且 Unix 权限固定 `0600`（目录 `0700`），CLI stdout/JSON 永不打印明文密钥。
- **按需增量缓存**：明文快照缓存在 `decrypted/<wxid>/` 下，源库或 `-wal` 变化后自动重建。
