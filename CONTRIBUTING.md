# 贡献指南

感谢参与！wxkit 的目标是**严格只读、清理绝对可回滚**——所有贡献都必须遵守这条底线。

## 开发环境

- Rust 1.89+（CI 使用最新 stable；本地建议 `rustup update stable` 与 CI 对齐）
- macOS 构建需要 Xcode Command Line Tools（`build.rs` 编译内嵌密钥抓取动态库）

```sh
cargo build --release
cargo test
```

## 提交前必须全绿（与 CI 完全一致）

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

> CI 的 stable 可能领先本地。若 CI 的 clippy 报了本地没有的 lint，
> 先 `rustup update stable` 再复跑。

### 修改 Windows / Linux 专属代码（`#[cfg(...)]`）时

本机 macOS 无法编译这些代码路径，请用无依赖 scratch crate 本地验证：

```sh
mkdir -p /tmp/win-check/src && cd /tmp/win-check
# Cargo.toml 只放被测目标实际用到的依赖（如 windows-sys 及其 feature）
# 把被测函数镜像进 src/lib.rs（不带 cfg 门控），然后：
cargo clippy --target x86_64-pc-windows-msvc -- -D warnings
```

CI 会做最终裁判，但这样能省掉一轮往返。

## 代码约定

- **提交信息**：Conventional Commits（`feat:` / `fix:` / `docs:` / `chore:` / `test:`），
  中文描述，一行说清"做了什么"。
- **红线测试**：任何触碰 `clean` 路径的改动必须携带守卫测试——
  断言 `db_storage/**`、`Backup/**`、密钥与配置零触碰。
- **平台语义**：新增平台相关断言时用 `#[cfg(unix)]` / `#[cfg(windows)]` 门控
  （硬链接、符号链接、ctime 等语义在平台间不同）。
- **JSON 输出契约**：改字段名/结构视为破坏性变更，需要在
  [skill 仓库](https://github.com/liusheng22/skills/tree/main/skills/wxkit) 同步更新
  命令参考，并在 CHANGELOG 的 `Changed` 中注明。

## 提交 PR

1. Fork → 分支（`feat/xxx`）→ 提交（保持提交历史整洁，必要时 squash）。
2. PR 描述写清：动机、改动点、验证方式（本地 + CI）。
3. 三平台 CI 全绿后等待 review。

## 发布（维护者）

见 [docs/release.md](docs/release.md)。

## 报告安全问题

**不要在公开 issue 提交**。见 [SECURITY.md](SECURITY.md#报告漏洞)。
