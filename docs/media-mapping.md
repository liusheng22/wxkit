# 媒体资源映射（逆向结论）

> 内部设计文档。记录 wxkit 如何把视频与聊天文件归因到会话——
> 数据来自对微信 4.x `message_resource.db` 的逆向分析，已在真实账号上验证。
> 状态：**已完成**（2026-12-05）。真实密钥已抓取（`keys sync --scope media`，4/4），
> 映射已实装进 `wxkit storage` / `clean`（v0.3.0）。视频按字节归因率 63.3%、
> 聊天文件 70.4%（本机 83.7GB 实测；按文件数计视频 91.6%）。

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

## 4. 已确认的映射（逆向结论，2026-12-05）

### 4.1 表结构与语义

- `ChatName2Id(rowid, user_name)`：`Info.chat_id` 即本表 rowid（范围 1..1368 与 rowid 一致）。
- `MessageResourceInfo`（106 万行）：`chat_id, message_id, message_local_id, message_svr_id, …,
  packed_info`。**`packed_info` = protobuf `{2:{1:"<32位md5hex>"}}`，即资源文件的 md5**。
- `MessageResourceDetail`（289 万行）：`message_id, type, size, create_time, status, data_index,
  packed_info`。**文件类资源的 `packed_info` = `{1:{1:"文件名", 2:"显示名"}}`**；
  `type` 为 `major<<16|minor` 编码（实测 (2,2) 为视频原件，minor=3 多为"文件"，其余语义未完全枚举——
  实现采用"存在性验证"策略，不依赖 type 精确语义）。
- `media_N.db`（与消息分片同分片）：`VoiceInfo(chat_name_id, create_time, local_id, svr_id,
  voice_data BLOB, data_index)` —— **语音消息以 blob 存在库内**（磁盘无语音文件），属 `db_storage`，永不清理。
- `status`：0=未下载/已清理引用，1=本地存在（1.05M 行）。实现不依赖 status（磁盘存在性即真值）。

### 4.2 归因链路（已实装）

```text
磁盘文件名                → 资源库                        → 会话
msg/video/<月>/<md5>.mp4   → Info.packed_info md5 相等      → chat_id → ChatName2Id.user_name
msg/attach/<md5(会话)>/Img/<md5>{,_h,_t,_t_M}.dat → 同上（缩略图变体同 stem；中图另有独立 md5，
   未命中时回退 attach 目录 md5 归因）
msg/file/<月>/<文件名>      → Detail.packed_info 文件名      → message_id → Info → 会话
Rec/<hash>/…              → 外层 attach 目录 md5 归因（无需资源库）
```

### 4.3 本机实测（83.7GB）

| 指标 | 数值 |
| --- | --- |
| 视频归因（按字节） | 14.08GB / 22.26GB = **63.3%**（未归因多为更早期的视频/屏幕录制等） |
| 聊天文件归因（按字节） | 10.29GB / 14.61GB = **70.4%** |
| 磁盘视频按文件数命中 | 3357/3663 = **91.6%** |
| 多会话共享内容（同 md5/文件名） | 150 个文件 |
| 示例 | 单会话报告含视频+文件后：某私聊 9.6GB → **16.0GB**（真实占用） |

共享内容语义：同一 md5/文件名被多会话引用时，`storage files` 标记 `content_shared:true`，
占用计入每个属主会话；`clean --chat` 清理该类文件默认保护（`shared-content` 跳过，
`--include-shared` 解锁），时间窗批量清理不受限。

### 4.4 附件定位与导出的证据

- `messages attachments` 先用会话和消息 ID 查资源记录，再核对本地文件。图片和视频使用资源索引中的 MD5 文件标识。普通文件匹配到唯一同名、同大小文件时，结果为 `candidate`。多个磁盘候选为 `ambiguous`。语音保存在库内时，结果给出分片和载荷大小。
- 单条附件导出使用定位结果中的相对路径重新复核源文件。目标路径受微信数据目录围栏约束。目标已存在时返回错误。
- `clean export-files --chat … --preview` 报告路径确认、文件名候选、歧义、未知归属与其他会话的计数。匹配到的候选与可复制项可在 `entries` 查看，超过明细限制时返回 `entries_truncated`。按会话批量复制仅采用路径证据，发生目标重名时使用数字后缀。

## 5. 遗留与后续

1. 视频按字节归因率 63% 的缺口：可尝试用 Detail.type 精确枚举 + `msg/video` 文件 mtime 回溯补齐。
2. `hardlink.db` 位于 `hardlink/hardlink.db`（v0.3.0 已修正 scope 路径），密钥未抓取；
   抓取后可与本地 inode 统计交叉校验。抓取方式同 §3（微信退出 + `keys sync --db hardlink/hardlink.db`）。
3. Detail.type 全量语义枚举（便于报告给出更精确的资源类型）。

## 5. 本机基线数据（供回归对照）

- 账号（匿名）：83.74GB 逻辑 / 1,074,160 文件 / 38,614 目录。
- `storage plan`：建议集 19.08GB（预计释放 18.88GB）；窗口类 40.28GB；永不清 15.0GB + db_storage 9.38GB。
- 硬链接：~5,700 文件、逻辑 6.18GB 被多会话共享。
- 首次全量扫描（冷缓存）约 2 分 20 秒 / 1M 文件（I/O 密集，CPU 18%）；并行扫描列为后续优化。
