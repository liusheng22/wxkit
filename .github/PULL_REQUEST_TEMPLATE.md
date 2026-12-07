<!-- 标题格式：<type>: <中文描述>，如 feat: 清理支持多会话 -->

## 动机

<!-- 为什么做这个改动？关联 issue 请用 Fixes #N -->

## 改动点

-

## 安全自检（触碰 clean / 数据路径时必填）

- [ ] 不新增对 `db_storage/**`、`Backup/**`、密钥与配置的写路径
- [ ] 清理候选仍限于白名单前缀（`msg/*`、`cache/`、`temp/`、`business/`）
- [ ] 路径围栏（resolve / safe_component）未被绕过
- [ ] 新行为有测试覆盖（含平台差异断言的 cfg 门控）

## 验证

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

- [ ] 本地全绿；若改动涉及 windows/linux 专属代码，已用 scratch crate 本地验证或说明依赖 CI
- [ ] JSON 输出契约如有变更，已在 [skill 仓库命令参考](https://github.com/liusheng22/skills/tree/main/skills/wxkit) 同步，并在 CHANGELOG 注明
