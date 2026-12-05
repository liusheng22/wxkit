# 媒体映射库探针（Phase 0 交付物）

> 状态：工具链已就绪（2026-12-05）；真实密钥抓取待用户在**微信完全退出**后执行一次。
> 本文记录已确认的事实、抓取步骤与下一步 join 方案。

## 1. 背景

`wxkit storage` 已实现图片/转发内容的会话归因（`msg/attach/<md5(用户名)>`，本机 945 目录命中 943）。
但**视频（`msg/video`，本机 22.7GB）与聊天文件（`msg/file`，本机 13.6GB）按月份+文件名散放**，
目录本身不含会话信息。微信 4.x 的"消息↔媒体文件"映射预期保存在以下库中（本机实测大小）：

| 库 | 大小 | 推测职责 | 密钥状态（2026-12-05） |
| --- | --- | --- | --- |
| `db_storage/message/message_resource.db` | 416MB | 图片/缩略图 ↔ 消息映射 | missing |
| `db_storage/message/media_0.db` | 251MB | 视频/文件资源映射（分片 0） | missing |
| `db_storage/message/media_1.db` | 26MB | 同上（分片 1） | missing |
| `db_storage/message/hardlink.db` | 7.4MB | 同内容去重（md5 → 引用） | missing |
| `db_storage/message/message_fts.db` | 1.2GB | 全文检索索引（可重建，与归因无关） | missing |

## 2. 已交付的工具链（v0.3.0）

- **`--scope media`**：`wxkit keys status/sync --scope media` 与 `--db` 显式指定均可用；
  `keys sync --scope media` 复用现有多库抓取机制（macOS/Linux 需微信完全退出；Windows 支持运行中扫描）。
- **schema 探针**：`wxkit db schema --db message/media_0.db --json` 输出全部表结构（只读、零行数据）。
- **明文快照**：`wxkit db decrypt --db message/media_0.db --out /path/out.sqlite` 可拿明文副本做离线分析。

## 3. 抓取步骤（需要退出微信一次）

```sh
# 1) 完全退出微信（macOS：⌘Q，确认无 WeChat 进程）
# 2) 抓取并校验 media 库密钥（自动去重已有密钥，不重复抓）
wxkit keys sync --scope media
# 3) 查看映射库表结构
wxkit db schema --db message/message_resource.db --json
wxkit db schema --db message/media_0.db --json
wxkit db schema --db message/hardlink.db --json
```

抓取成功后 `wxkit storage chats` / `storage files` 的视频与聊天文件归因率将出现在
`summary.attribution` 指标中（当前版本视频/文件固定走"时间/大小"清理路径，不依赖这些库）。

## 4. 下一步（Phase 3 实现 join 前的确认清单）

1. 从 `media_*.db` / `message_resource.db` 表结构中定位映射键：
   预期形如 `msg_id/local_id/svr_id ↔ 相对路径或文件名`；记录每表字段含义与样例行（脱敏）。
2. 验证 `msg/video/<YYYY-MM>/<md5>.mp4` 中 `<md5>` 的语义（候选：cdn url 的 md5、
   `MsgSvrID` 的 md5、media id 的 md5）——若可免 DB 归因则无需 join。
3. 用 100 条抽样验证 join 命中率 ≥95% 后，把归因结果接入：
   - `storage chats` 的 `video_bytes` / `file_bytes` 按会话拆分；
   - `clean --chat` 对 `video` / `chat_file`（配合 export-files）生效；
   - 新增 `summary.attribution_rate` 指标。
4. `hardlink.db` 与本地 inode 统计交叉校验，完善"reclaimable"口径。
5. 失败预案：若 join 不可行，维持现状（unattributed 桶 + 时间/大小清理），并在
   `docs/plan-storage-cleanup.md` 的风险表记录结论。

## 5. 本机基线数据（供回归对照）

- 账号 `wxid_jwt8h56gpdtq21_0cbe`：83.74GB 逻辑 / 1,074,160 文件 / 38,614 目录。
- `storage plan`：建议集 19.08GB（预计释放 18.88GB）；窗口类 40.28GB；永不清 15.0GB + db_storage 9.38GB。
- 硬链接：~5,700 文件、逻辑 6.18GB 被多会话共享。
- 首次全量扫描（冷缓存）约 2 分 20 秒 / 1M 文件（I/O 密集，CPU 18%）；并行扫描列为后续优化。
