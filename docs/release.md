# 发布流程

面向维护者的操作手册。发布前提：`main` 分支三平台 CI 全绿。

## 1. 准备

```sh
# 与 CI 对齐工具链，跑完整门禁
rustup update stable
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## 2. 版本号与变更记录

1. `Cargo.toml` 升版本（新增能力升 minor，修复升 patch），`cargo build` 刷新 `Cargo.lock`。
2. `CHANGELOG.md` 新增版本小节（Keep a Changelog 格式，日期为发布日）。
3. 检查 [skill 仓库](https://github.com/liusheng22/skills/tree/main/skills/wxkit) 的
   `references/cli-reference.md` 是否与本次命令/JSON 契约一致（不一致先同步）。

## 3. 提交与打标

```sh
git commit -am "chore(release): v0.X.Y"
git push origin main          # 触发 CI（三平台 fmt+clippy+test）
git tag vX.Y.Z && git push origin vX.Y.Z   # CI 绿后再打标，触发 Release
```

## 4. Release 工作流（自动）

`release.yml` 会：三平台跑测试 → 构建二进制 → 上传产物与 SHA256SUMS →
确保 GitHub Release 存在 → 用 `HOMEBREW_TAP_TOKEN`/`HOMEBREW_TAP_REPO` secrets
把 formula 发布到 `liusheng22/homebrew-wxkit` tap。

secrets 缺失时该步骤跳过（日志会提示）。重跑 Release 工作流会重建产物并覆盖 assets，
formula 的 sha 会随新产物更新（工作流自动生成）。

## 5. 发布后验证清单

- [ ] Release 页产物齐全：4 平台二进制包 + 3 份 SHA256SUMS + 2 个安装脚本
- [ ] 下载一个平台产物，`shasum -a 256 -c` 通过，`wxkit --version` 正确
- [ ] tap 仓库 formula 的 version/sha 与 Release 一致
- [ ] 安装脚本冒烟：`curl -fsSL .../install-wxkit.sh | bash`（在干净目录测试）
- [ ] 真实数据只读冒烟：`wxkit storage summary --media-only`

## 6. 常见问题

| 现象 | 处置 |
| --- | --- |
| CI 的 clippy 报本地没有的 lint | `rustup update stable` 对齐后修复；windows-only 代码用 scratch crate 本地验证 |
| Homebrew 步骤被跳过 | 检查仓库 secrets `HOMEBREW_TAP_TOKEN` / `HOMEBREW_TAP_REPO` |
| tap formula 与 release 不一致 | 重跑 Release 工作流（工作流会用新产物的 sha 重新生成） |
