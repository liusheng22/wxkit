# 存储盘点与清理：设计文档与实施记录

> **内部设计文档**——记录存储盘点与清理能力的设计决策、实施过程与复盘。
> 文中本机数据已匿名化（无真实账号、联系人或群聊标识）。
>
> 版本：v1 · 2026-12-05 起稿 · 基于 wxkit v0.2.0（4ed1a8b）与真实数据实测（约 84GB 样本）
>
> **实施状态**：Phase 0 工具链 + Phase 1（`storage`）+ Phase 2（`clean`）已全部实现并通过测试
> （21 个单元测试 + 27 个 CLI 集成测试，全绿；clippy 无警告）。真实数据只读验证通过
> （83.74GB / 1,074,160 文件，分类与人工盘点一致）。见文末「实施记录」。
> Phase 3 的视频/文件精确归因依赖 media 库密钥（微信退出后 `keys sync --scope media` 一次即可），步骤见 `docs/media-mapping.md`。

---

## 0. TL;DR

微信在用户电脑上动辄占用一两百 GB，但用户"不知道清什么、不敢清、微信客户端清理不彻底"。
本方案为 wxkit 增加两条能力线：

1. **`wxkit storage`（只读盘点）**：把微信数据目录按"可归因到会话的媒体 / 全局缓存 / 文件 / 遗留数据"拆开，告诉用户每 GB 在哪。
2. **`wxkit clean`（隔离式清理）**：默认 dry-run；执行时**只把文件移入 wxkit 隔离区**（同卷 rename，瞬时、可完整回滚），带 manifest、restore、gc。**永不触碰 `db_storage/`**，聊天记录永远安全。

四个阶段：Phase 0 映射探针（解密 `media_*.db`/`message_resource.db`，打通视频/文件归因）→ Phase 1 盘点 → Phase 2 清理 → Phase 3 精确归因与深度项。总工作量约 4–5 周（单人，三平台）。

**多端是一等公民**：macOS / Windows / Linux 从 Phase 1 起同步实现——数据根探测、平台守卫（进程检测、长路径、OneDrive 占位文件）、隔离区同卷策略全部走既有 `platform` 抽象（`platform/{macos,windows,linux}.rs` 已有三端骨架），不做 Phase 3 补丁式移植。

---

## 1. 背景与痛点

### 1.1 用户画像与场景

- 微信重度用户（聊天图片/视频/文件多），Mac/Windows 电脑磁盘被微信占 100–200GB。
- 三个痛点：
  - **不知道**：微信"存储空间"只给一个总数，Finder 里 `xwechat_files` 一堆黑盒目录（`msg/attach/<md5>`），看不懂。
  - **不敢**：怕删掉聊天记录、怕误删重要文件；目录名全是 md5，不敢动手。
  - **不彻底**：微信客户端的"清理"覆盖面有限（见 1.2），清完 Finder 数值几乎没变，用户失去信任。

### 1.2 微信客户端自带清理的盲区（wxkit 的机会）

| 盲区 | 说明 | 本机实测 |
| --- | --- | --- |
| 中缩略图 `_t_M.dat` | 每条图片消息一张中图，**82 万个文件、7.3GB**，客户端基本不清 | 7.33GB |
| 普通缩略图/视频封面 | `_t.dat`、`*_thumb.jpg`，可再生（CDN 回源） | 3.4GB |
| 高清原图副本 `_h.dat` | 点过"查看原图"后留存的 HD 副本 | 6.37GB |
| 转发/合并消息媒体 `attach/<md5>/<date>/Rec/<hash>/{Img,V,F,A}` | 客户端归因困难，易漏 | 3.62GB |
| 聊天文件 `msg/file` | zip/pptx/dmg/pdf 等真文件，客户端清理粒度粗且用户不敢勾 | ≈13.6GB |
| cache/、temp/ | 滚动缓存、崩溃残留 | 1.95GB |
| 3.x 遗留数据（旧版容器 `Message/`、`Stickers/` 等） | 客户端完全不管，老用户机器上可达几十 GB | 0.14GB（本机小，普遍不小） |
| 孤儿文件 | 客户端删了 DB 引用但文件残留（或反之） | Phase 3 检测 |
| 数据库膨胀 | 清完媒体 `message_N.db` 不收缩（freelist），占用照旧 | db_storage 9.38GB |

### 1.3 本机实测基线（84GB 样本，作为分类学依据）

```
xwechat_files/<wxid>/
├─ msg/                     72.21 GB / 1,054,002 files
│  ├─ attach/<md5(用户名)>/<YYYY-MM>/…   34.9 GB
│  │    Img: 原图 14.63 + 中缩略图(_t_M) 7.33 + 高清(_h) 6.37 + 小缩略图(_t) 2.96
│  │    Rec/<hash>/{Img,V,F,A}: 3.62（转发/合并内容）
│  ├─ video/<YYYY-MM>/<md5>.mp4(+_thumb)  22.7 GB（mp4 22.2）
│  └─ file/<YYYY-MM>/<文件名>             ≈13.6 GB（zip 5.2 / pptx 2.2 / dmg 1.6 / pdf 1.4 …）
├─ db_storage/               9.38 GB（message 分片 + fts 1.2 + resource 0.42 + media 0.28）
├─ cache/<YYYY-MM>/          1.95 GB（仅最近 2 个月，微信自滚动）
├─ business/                 0.19 GB（emoticon 0.16 / sns / xweb）
├─ temp/、config/、resource/、apm_record/   ~0
xwechat_files/all_users/     共享（登录态、头像缓存）
xwechat_files/Backup/        聊天备份归档
旧版 3.x 容器(2.0b4.0.9)     0.14 GB（独立目录，客户端不再访问）
```

关键验证结论（已有实验支撑）：

- `attach/<md5>` 的 md5 = md5(联系人/群 username)：945 个目录中 943 个与 contact 表匹配（余 2 个为已删除/异常账号）→ **图片/语音类媒体可精确归因到会话**，无需新逆向。
- 消息库按 `Msg_<md5(username)>` 表存，SQLite `dbstat` 可按表统计页字节（bundled SQLite 已启用 `SQLITE_ENABLE_DBSTAT_VTAB`）→ **聊天文本+元数据的每会话库占用可算**。
- `msg/video`、`msg/file` 按月份+文件名散放，目录本身不含会话信息 → 需要 `media_*.db` / `message_resource.db` 做"消息↔文件"映射（键目前缺失，见 Phase 0）。
- 硬链接普遍存在：5,702 个文件、逻辑 6.18GB 被多会话共享 → 清理与统计都必须按 inode 组处理，否则"清了没释放"或重复计数。
- `message_resource.db`(416MB)、`media_0.db`(251MB)、`media_1.db`、`hardlink.db` 的密钥当前 missing——wxkit 的 chat scope 故意排除了它们，Phase 0 要把抓 key 范围扩过去。

### 1.4 多端布局与文件系统语义（storage / clean 的平台差异清单）

| 平台 | 4.x 数据根（wxkit 已实现探测） | 文件系统/OS 特有语义 | 对 storage / clean 的影响 |
| --- | --- | --- | --- |
| macOS | `~/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files` | APFS；硬链接(nlink)可用；**clonefile 克隆**共享物理块但 nlink=1；容器目录不在 iCloud 同步范围 | 释放量口径按"保守（reclaimable）"；clonefile 导致 df 实测 < 逻辑释放，报告需注明 |
| Windows | `~/xwechat_files` 或 `~/Documents/xwechat_files`（双候选已实现）；**用户常把数据目录改到 D: 等盘**，必须依赖 `--wechat-data-dir` | NTFS：硬链接可用；默认大小写不敏感；路径 260 上限（隔离区路径需 `\\?\` 长路径前缀）；**OneDrive"文件随选"占位文件**：st_size 虚高、实际 0 占用 | 占位文件必须检测（Offline/Recall 属性）并单列——移动它等于动云端副本，默认跳过并提示用户把 xwechat_files 移出 OneDrive 同步范围 |
| Linux | XDG Documents 目录解析（`user-dirs.dirs`）+ `~/xwechat_files` 候选（linux.rs 已实现） | ext4 硬链接可用；注意以非数据属主用户运行时的权限 | 清理候选需校验属主/写权限；权限不足的文件单列跳过 |
| 三端共同 | —— | **隔离区必须与数据根同卷**（否则 rename 返回 EXDEV 变成拷贝，慢且不原子） | 运行时 `st_dev` 校验 + 降级链（见 6.3）；微信进程检测三端各有实现（macos pgrep / windows Toolhelp / linux /proc），clean 统一要求退出 |

> 布局风险对冲：微信版本升级可能调整目录结构。scan 阶段做"布局指纹"（顶层目录树签名），遇到不认识的布局 → scan 降级为纯文件统计并明确标注"未识别布局"，clean 直接拒绝。

---

## 2. 设计原则与安全红线（不可妥协项）

- **S1 只读红线分两层**：`storage` 全程零写入（连缓存都只写 wxkit 自己的目录）；`clean` 是本工具第一次"写微信目录"，必须独立评审。
- **S2 隔离优先于删除**：`clean run` 只做同卷 `rename` 到 wxkit 隔离区，**默认没有任何不可逆操作**；真正删除只存在于 `clean gc --force`。
- **S3 数据库神圣不可侵犯**：`db_storage/**`、`*.mmkv`、`keys.json`、`config/**` 一律不进清理候选集（含 symlink 解析后判定）。VACUUM/FTS 重建是 Phase 3 的"高级实验项"，默认关闭且单独开关。
- **S4 运行保护**：微信进程在运行时禁止 `clean run`（复用 key capture 的进程检测）；检测失败宁可不干活。
- **S5 路径围栏**：所有候选路径 realpath 后必须仍位于 `xwechat_files/<wxid>/` 内、且命中白名单前缀（`msg/`、`cache/`、`temp/`、`business/`、`all_users/head_imgs`、旧 3.x 容器）。任何逃逸（symlink、`..`、改名攻击、TOCTOU）直接中止整批。
- **S6 硬链接按组处理**：默认跳过 `nlink>1` 的文件；仅当整组都被选中时才移动，释放量按"组内剩余链接数"计算。
- **S7 可审计**：每批清理生成 batch（JSONL manifest，含原路径、大小、mtime、category、归因会话、可选 sha256），`clean verify` 可对账，`clean restore` 可整批/按路径还原，`clean gc` 默认保留 30 天。
- **S8 防误删三闸门**：dry-run 为默认输出；`--execute` 必须显式；超过阈值（默认 20GB 或 50 万文件）需交互二次确认（`--no-interactive` 下要求 `--yes`）。
- **S9 输出诚实**：所有"预计释放"区分 `logical`（逻辑大小）与 `reclaimable`（按硬链接折算后的真实释放）；缩略图类标注"可再生、可能随浏览回填"。

---

## 3. 数据模型：占用分类学与归因置信度

每条候选文件记录：`{abs_path, rel_path, size, mtime, nlink, dev, inode, category, kind, attribution, chat_username?, chat_name?, last_message_time?}`。

### 3.1 分类（category × kind）

| category | kind 示例 | 归因 | 清理风险 | 默认建议 |
| --- | --- | --- | --- | --- |
| `chat_media` | `img_orig` / `img_hd` / `img_thumb` / `thumb_M` / `voice` | exact（目录 md5→contact） | 中（原件不可恢复，缩略图可再生） | thumb 类可清；orig 按会话/时间 |
| `chat_media_rec` | `rec_img` / `rec_video` / `rec_file` / `rec_audio`（`Rec/<hash>/…`） | exact（外层 md5）| 中 | 跟随所属会话 |
| `chat_video` | `video` / `video_thumb` | joined/heuristic（Phase 0/3） | 高（不可恢复） | 按会话+时间窗 |
| `chat_file` | 文档/压缩包/安装包 | joined/heuristic | **极高**（用户资产） | 默认只"搬出归档"，不删 |
| `cache` | `cache/YYYY-MM/**` | account | 低（可再生） | 可清 |
| `temp` | temp/**、ImageTemp | account | 低 | 可清 |
| `business_cache` | `business/sns`、`emoticon/…`、`xweb` | account | 中低 | 用户决定 |
| `shared` | `all_users/head_imgs`、`Backup` | 全局 | 中 | 默认不动，Backup 永不建议 |
| `legacy` | 旧 3.x 容器 | 全局 | 中低（客户端已不用） | 提示 + 可整目录移入隔离区 |
| `db_storage` | message/contact/… | per-chat（只统计） | — | **只报告，不清理** |
| `orphan` | 未被引用的媒体 | — | 中 | Phase 3 |

### 3.2 归因置信度（attribution）

- `exact`：目录/表名 md5 直接映射 contact username。
- `joined`：通过 `media_*.db` / `message_resource.db` 的表把文件路径连到 `Msg_` 表 → 会话。
- `heuristic`：mtime 与会话消息时间窗相关（仅当 join 不可用时，输出需带 `confidence`）。
- `unattributed`：无归因，只能按时间/大小/类型清。报告必须单独列出该桶（本机初测：video 22GB + file 13.6GB 若 Phase 0 失败将落入此桶，因此 Phase 0 是整个方案的关键路径）。

---

## 4. Phase 0（关键路径，约 2–3 天）：媒体映射探针

目标：把"视频/文件 → 会话"打通，并把 key 抓取范围扩展到非 chat 库。

1. **扩展 key scope**：新增 `--scope media`（或并入 chat），覆盖 `message/message_resource.db`、`message/media_<N>.db`、`message/hardlink.db`（可选 `message_fts.db`、`emoticon/emoticon.db`）。抓取机制与现有相同（微信退出后内存抓取 / TSV 导入）。
2. **解密并 dump schema**：用现有 `db schema --json` 输出上述库的表结构 + 每表 `EXPLAIN` 字段类型 + 少量脱敏样例行，人工确认映射键（预期存在 `msg_id/local_id ↔ media_path/cdn url` 类映射；`hardlink.db` 预期是 md5→引用计数）。
3. **小脚本验证 join**：随机抽 100 条视频/文件，验证 join 命中率；同时验证 `msg/video/<md5>.mp4` 的 md5 到底是 cdn url、svr_id 还是 media id（决定能否免 DB 归因）。
4. **产出**：`docs/media-mapping.md`（表结构、键、join SQL、命中率），作为 Phase 1/3 的实现依据。
5. **风险预案**：若 `media_*.db` 无法归因 → video/file 降级为 `unattributed` 桶（按时间/大小清理依然可用），Phase 3 改用消息 XML 中的文件名/cdn url 模糊匹配。

## 5. Phase 1（v0.3.0，约 5–7 天）：`wxkit storage` 只读盘点

### 5.1 CLI

```sh
wxkit storage scan [--json] [--media-only] [--refresh]     # 生成/更新盘点快照（写入 wxkit 缓存目录）
wxkit storage summary [--json]                             # 总量 + 分类 + 可再生/不可再生
wxkit storage chats  [--top 50] [--json]                   # 每会话：db_bytes + media_bytes + 明细
wxkit storage files  [--category …] [--kind …] [--chat …] [--before …] [--min-size 100M] [--json]  # 文件级明细（供 clean plan 消费）
wxkit storage plan   [--json]                              # = files + 预设清理建议 + 预计释放
```

- `--media-only`：零密钥模式（不需要 contact key），输出 attach 目录的 md5 标签与大小 —— 让没有 key 的用户第一步就能跑起来。
- 盘点快照缓存在 `~/Library/Caches/wxkit/storage/<wxid>/scan.json`（或 SQLite），带 mtime/size 指纹做增量刷新；1M 文件全量 Rust 扫描目标 < 30s，增量 < 5s。

### 5.2 算法要点

- **媒体归因**：walk `msg/attach`，`md5(路径段[2])` 查 contact 快照（复用现有解密缓存与增量重建）；`Msg_` 表同法。
- **库占用**：对已解密快照执行 `SELECT name,sum(pgsize) FROM dbstat GROUP BY name`，把 `Msg_x` + `sqlite_autoindex_Msg_x_*` 折叠到会话；freelist/共享页单列 `db_overhead`，不摊派。
- **去重统计**：`(dev, inode)` 分组，输出 `logical_size` 与 `unique_size`；hardlink.db（Phase 0 后）可交叉校验引用计数。
- **可信对账**：`summary.total_bytes` 必须与 `du -s` 差异 ≤1%，作为验收断言（防漏扫）。

### 5.3 报告（人类可读示例）

```
微信占用 84.2 GB（Finder 对账通过）
├─ 聊天媒体 34.9 GB   TOP: 张三(9.6G) 李四群(2.6G) …
│    可再生缩略图 10.8 GB（清了会随浏览回填）
│    高清原图副本 6.4 GB（清了退回普通清晰度）
│    原图 14.6 GB（清了气泡变占位图）
├─ 视频 22.7 GB（归因率 92%，TOP 会话…）
├─ 聊天文件 13.6 GB（建议"搬出归档"而非删除）
├─ 数据库 9.4 GB（不清理；FTS 索引 1.2GB 可重建→高级）
├─ 缓存/临时 2.0 GB（可清）
├─ 共享/备份 0.1 GB（不动）
└─ 遗留 3.x 数据 0.1 GB（可清）
预计安全释放（默认建议集）：18.9 GB；全部激进选项：63.1 GB
```

### 5.4 验收标准

1. 零写入微信目录（测试用只读挂载/权限守护验证）。
2. `summary` 与 `du` 对账 ≤1%；分类之和 = 总量。
3. attach 归因覆盖率 ≥99%（未匹配目录单独列出）。
4. 无 key 时 `--media-only` 可用；有 key 时 chats 归因完整。
5. 1M 文件扫描 <30s（M 系列 Mac），增量 <5s。

---

## 6. Phase 2（v0.4.0，约 8–10 天）：`wxkit clean` 隔离式清理

### 6.1 命令族

```sh
wxkit clean plan   [--category …] [--kind …] [--chat …] [--before 2025-01-01] [--min-size …] [--json]   # 只读预览
wxkit clean run    <同上选择器> --execute [--yes] [--verify sha256]                                       # 隔离式移动
wxkit clean list   [--batch …] [--json]                                                                  # 查看历史批次
wxkit clean restore --batch <id> [--path …] [--json]                                                     # 整批/按路径还原
wxkit clean verify --batch <id> [--json]                                                                 # manifest 对账
wxkit clean gc     [--older-than 30d] [--force] [--json]                                                 # 过期批次物理删除
```

### 6.2 执行流程（事务性）

1. **前置守卫**：微信未运行（三端进程检测）→ 路径围栏自检 → 隔离区同卷校验（st_dev）→ 平台守卫（Windows 长路径前缀、OneDrive 占位文件检测、Linux 属主/权限校验）→ 选择器非空。
2. **plan 生成**：从 scan 缓存 + 选择器构造候选；应用硬链接组策略、mtime 保护窗（24h 内一律不动，可 `--allow-recent` 覆盖）、`db_storage` 永排除；输出 plan 文件（batch-id、条目、logical/reclaimable）。
3. **确认**：交互模式显示"将移动 X 个文件 / Y GB 到隔离区（可还原），输入 yes"；`--no-interactive` 需 `--yes` 且阈值翻倍警告。
4. **执行**：逐文件 `lstat` 复核（size+mtime 与 plan 一致）→ 隔离区建目录 → `rename` → 追加 manifest 行（带 fsync）。失败分两级：**致命错误**（围栏逃逸、lstat 与 plan 不一致、TOCTOU）→ 立即逆向回滚本批并标记 `aborted`；**单文件非致命**（文件已消失、被占用/共享冲突、OneDrive 占位、权限不足）→ 跳过并记录，继续执行（用户数据安全优先于批完整性）。
5. **收尾**：清空的空目录一并移除（也记 manifest，`dir_remove` 记录）；输出 freed-by-inode 折算值；建议用户 `du` 复核。

### 6.3 隔离区位置与 manifest

**位置策略（同卷优先，三端统一）**：运行时用 `st_dev` 校验，按降级链取第一个与数据根同卷且可写的位置：
1. wxkit 数据目录（`~/Library/Application Support/wxkit/quarantine/<wxid>/<batch>/` 等，三端见 README 表）；
2. `xwechat_files` 的父目录下新建 `wxkit-quarantine/`（同卷、在微信目录外）；
3. 都不同卷/不可写时 → 拒绝执行，要求显式 `--quarantine-dir` 并再次校验 st_dev。
绝不接受跨卷配置（EXDEV 会把"瞬时 rename"变成拷贝+删除，破坏原子性与可回滚性）。

```
<quarantine>/<wxid>/<batch-id>/<原相对路径…>
<quarantine>/<wxid>/<batch-id>/manifest.jsonl
```

manifest 每行：`{v, action, account, orig_rel_path, quarantine_rel_path, size, mtime_ns, dev, inode, nlink, sha256?, category, kind, chat_username?, reason, ts}`。
`restore`：校验 quarantine 文件存在 → 目标不存在则 rename 回去；目标已存在则跳过并报告（绝不覆盖）。`verify`：抽查/全量 sha256 比对。`gc`：`--older-than` 列出 → 交互确认 → 删除；默认 30 天。

### 6.4 清理类别矩阵（v1）

| 选择器 kind | 默认 | 说明 |
| --- | --- | --- |
| `thumb`（img_thumb + thumb_M + video_thumb） | ✅ 建议集 | 可再生；报告标注回填可能性 |
| `img_hd`（_h.dat） | ✅ 建议集 | 退回普通清晰度 |
| `cache` / `temp` | ✅ 建议集 | 可再生 |
| `legacy`（旧 3.x 容器） | ✅ 建议集（独立确认） | 需用户确认该账号已迁移 4.x |
| `img_orig` / `rec_*` / `video` | ⚪ 用户决定 | 必须带 `--chat` 或 `--before`（防"一键全删"） |
| `chat_file` | ❌ 默认禁删 | 提供 `wxkit clean export-files --chat … --out …`（复制出微信目录归档，不删） |
| `db_storage` / `Backup` / `all_users`（除 head_imgs） | 🚫 永不在候选集 | 红线 |

### 6.5 清理后的微信表现（文档必须写清）

- 被清原件：气泡显示缩略图/占位，点开提示"图片/视频已过期或被清理"——**文字记录、未清理项完全不受影响**。
- 被清缩略图：浏览时微信按需从 CDN 拉回（若已过期则占位）。
- 这正是与微信客户端行为的差异：wxkit 是"移动可还原"，客户端是"真删不可逆"。

### 6.6 验收标准

1. dry-run 与 execute 的候选集逐条一致（属性测试）。
2. kill -9 中途注入 → 重跑 `clean run` 先对账：已移动项不再重复移动，批次可 restore 到字节级一致。
3. 微信运行时 execute 直接拒绝；伪造 symlink 逃逸 → 整批中止且零移动。
4. 硬链接组：单链接选择默认跳过；整组执行后 `df` 释放量 = 预估 reclaimable（误差 ≤2%）。
5. manifest 100% 覆盖（每移动一个文件一行），restore 后 `diff -r` 无差异。

---

## 7. Phase 3（v0.5.0，约 6–8 天）：精确归因与深度项

1. **video/file 归因落地**：按 Phase 0 结论 join `media_*.db`/`message_resource.db` → `storage chats` 与 `clean --chat` 全覆盖；给出归因率指标与 `--strict-attribution`（只清能精确归因的）。
2. **孤儿检测**：引用计数（DB 引用集合 ∪ 正在用）反向扫描 `msg/**` 未引用文件 → `orphan` 类，中风险单开关。
3. **`clean export-files`**：聊天文件批量搬出归档（按会话/时间建目录，含 manifest）。
4. **高级（默认关，需 `--advanced` + 单独确认）**：
   - `message_fts.db`（1.2GB）隔离后让微信重建（收益：检索需重建，诚实提示）。
   - DB VACUUM：前置 = 全量明文快照 + 密钥校验 + 微信退出 + 完整性校验（`integrity_check` + 行数比对），失败自动还原快照。仅建议给"DB 占比 >30%"的极端用户。
5. **跨平台验证**：parity 已前移到 Phase 1/2（三平台同步实现与测试，见 9/11）；本阶段只做深度归因的跨平台实测（Windows 客户端的 media 库布局是否与 macOS 一致、D: 盘/OneDrive 场景回归）与平台特有深度项（clonefile 口径校正、OneDrive 占位扫描）。
6. **增量守护**：微信每天新增媒体，提供 `wxkit storage watch --json`（供自动化/agent 周期巡检，输出超过阈值提醒）。

## 8. Phase 4（v0.6.0，约 3–5 天）：体验与生态

- **Agent Skill**：`wechat-storage-cleaner` 注册进 liusheng22/skills（场景契约与反模式清单见 §13：盘点→建议→确认→执行→verify 的标准话术，强调必须先 plan 后 execute）。
- **交互 TUI**（dialoguer 已有依赖）：分类勾选、TOP 会话勾选、预计释放实时汇总。
- **报告导出**：`--report html|md` 输出带图表的盘点报告（可选）。
- **文档**：README 增"磁盘清理"章节；`docs/media-mapping.md`、`docs/clean-safety.md`。

## 9. 测试与质量保障

- **合成 fixture**：复用 `core/tests` 的 SQLCipher 加密工具生成迷你数据根（含多账号、Msg 表、attach/video/file 结构、硬链接、symlink 攻击样本、WAL）。
- **属性测试**：scan 幂等与 du 对账；plan==execute 候选一致；restore 往返字节一致；崩溃注入恢复；路径围栏 fuzz（`../`、symlink、rename 竞态）。
- **平台矩阵**：GitHub Actions 已是 3-OS CI（`ci.yml`），scan/clean 核心逻辑全部跑在 Linux CI（tempfile fixture 注入各平台目录形态）；macOS/Windows runner 跑冒烟（真实布局只读 scan + 干跑 clean）。Windows 专项用例：长路径、大小写冲突还原、OneDrive 占位（模拟属性）、sharing violation 跳过。
- **发布门禁**：clean 相关任何改动必须携带"红线测试"（db_storage/keys/config 零触碰断言）；三平台全绿才可发版。

## 10. 风险与对策

| 风险 | 等级 | 对策 |
| --- | --- | --- |
| 误删用户重要文件 | 高 | 隔离区+manifest+restore；chat_file 默认禁删只搬出；mtime/大小复核 |
| 微信运行时写冲突 | 中 | 进程检测强制退出才可执行；24h 新鲜文件保护窗 |
| 归因错误（把 A 会话文件算给 B） | 中 | 归因置信度分级；`--strict-attribution`；join 命中率入库为验收指标 |
| 硬链接/克隆导致"清了没释放" | 中 | inode 组策略 + reclaimable 口径 + df 实测验收 |
| 微信版本升级改布局 | 中 | 布局指纹校验（目录树签名），不识别则拒绝 clean、允许 scan 降级 |
| 缩略图回填让清理收益被质疑 | 低 | 报告明示"可再生"属性，区分一次性收益与持续收益 |
| 隔离区自身占空间 | 低 | gc 默认 30 天 + 隔离区占用纳入 summary 展示 |

## 11. 里程碑

| 里程碑 | 内容 | 估时 |
| --- | --- | --- |
| M0 | Phase 0 映射探针 + key scope 扩展（三平台抓 key 已有，media 库纳入） | 2–3 天 |
| M1 = v0.3.0 | `wxkit storage`（scan/summary/chats/files/plan）**三平台同步**：平台布局探测、布局指纹、scan 缓存 | 6–8 天 |
| M2 = v0.4.0 | `wxkit clean`（plan/run/restore/verify/gc + 矩阵 + 崩溃安全）**三平台守卫**：进程检测、st_dev 同卷、长路径、占位文件、权限 | 10–12 天 |
| M3 = v0.5.0 | video/file 归因、孤儿、export-files、高级项、跨平台深度实测 | 5–7 天 |
| M4 = v0.6.0 | Agent skill / TUI / 报告 / 文档 | 3–5 天 |

> 多端成本说明：相比单平台约 +4~5 天，但换来"发布即三端可用"，避免 Phase 3 式二次移植与行为不一致的口碑风险。

## 12. 成功指标

- 北极星：新用户从安装到"完成一次有报告、可回滚的清理"≤ 10 分钟，单次释放 ≥10GB（重度用户）。
- 质量：0 数据丢失事故（restore 覆盖率 100%）；du 对账误差 ≤1%；归因覆盖 ≥95%（join 落地后）。
- 信任：`clean run` 无一例"微信异常"；`gc` 前所有删除都可撤销。
- 多端：三平台验收用例全绿；任何平台不出现"另一端能跑我不能跑"的能力差（除平台固有语义差异，且需在报告中显式说明）。

## 14. 实施记录（2026-12-05）

### 已交付

| 项 | 内容 | 测试 |
| --- | --- | --- |
| Phase 0 | `--scope media`（message_resource / media_N / hardlink / message_fts）；schema 探针沿用 `db schema`；`docs/media-mapping.md` | scope 单测 |
| Phase 1 | `storage summary / chats / files / plan`：分类学、attach md5 归因、dbstat 每会话库占用、inode 去重、`--media-only` 零密钥模式、布局指纹 | 6 个 CLI 集成测试 + 4 个单元测试 |
| Phase 2 | `clean plan / run / list / verify / restore / gc / export-files`：白名单围栏、24h 保护窗、硬链接组、两级失败策略（致命回滚/软跳过）、manifest+journal、同卷隔离区降级链、Windows 长路径与云占位检测 | 8 个 CLI 集成测试（含崩溃模拟部分恢复、symlink 逃逸、幂等、gc） |
| 守卫 | 三端 `wechat_running` 进程守卫；无交互 `--yes` 强制；大批量二次确认 | 守卫负路径测试（假 bin） |

### 实测修正（与本方案原文的差异）

1. **du 对账口径**：原文"≤1%"不成立——wxkit 的 `allocated`（4KiB 块向上取整）系统性高于 `du -k`（1024 块），
   本机实测 allocated 85.85GB vs du 82.34GB（差 4.2%，来自 82 万个 <4KiB 缩略图）。
   修正口径：报告同时给出 `logical` 与 `allocated`，对账以"分类之和 = 总量"与"allocated ≥ logical"为断言。
2. **性能**：1M 文件冷缓存扫描实测 2m20s（I/O 密集，CPU 仅 18%）——单线程遍历已到 I/O 上限，
   并行扫描列为 Phase 4 优化项；增量缓存收益有限（微信持续写入）。
3. **消息库密钥时效**：本机 `message_1/2.db` 密钥已失效（微信更新轮换），`storage chats` 正确降级为
   `unavailable_shards` 并给出可执行提示——验证了优雅降级路径。
4. **Windows/Linux 交叉编译**：`ring`（reqwest 依赖）无法在 macOS 上为 windows-msvc/linux 目标编译
   （缺 SDK 头文件/交叉工具链），三平台编译验证依赖仓库既有 3-OS CI；本平台 cfg 代码已人工复核
   （Windows：`\\?\` 长路径、云占位属性、卷前缀同卷判定；Linux：XDG 路径、属主校验）。

### 发布记录（2026-12-07）

- `v0.3.0` 已发布：CI 三平台全绿 → Release 工作流产物（mac arm64/x86_64、linux、windows、SHA256SUMS、安装脚本）
- 过程中修复四类 CI 差异：clippy 新 lint（本地工具链已升级对齐 1.100）、std 未稳定 API
  `windows_by_handle`（Windows 去重统计降级，留 FFI TODO）、windows 测试的 unix 语义断言门控
- **Homebrew 链路补全**：`HOMEBREW_TAP_TOKEN`/`HOMEBREW_TAP_REPO` secrets 此前从未配置（v0.2.0 的
  `brew tap` 说明实际不可用）；已创建 `liusheng22/homebrew-wxkit` tap 仓库、配置 secrets，
  Release 重跑确认 formula 自动发布端到端可用（commit cc40ea6）
- 端到端验证：Release 产物下载 → SHA256 校验 OK → 二进制 `wxkit 0.3.0` 在真实数据上跑通盘点

### 未尽事项（按优先级）

1. ~~真实 media 库密钥抓取 + join~~ **已完成（同日）**：密钥 4/4 抓取成功，映射逆向确认
   （`Info.packed_info`={2:{1:md5}}、`Detail.packed_info`={1:{1:文件名}}、`chat_id`=ChatName2Id.rowid），
   `resource.rs` 实装，视频按字节归因 63.3%、聊天文件 70.4%；详见 `docs/media-mapping.md` §4。
2. 孤儿检测（引用集合即 `MessageResourceInfo`/`Detail`，工具已就绪）。
3. `storage watch` 差分（两次盘点对比）与自动化巡检样例。
4. 并行扫描、`--report html`、FTS/VACUUM 高级项、`wechat-storage-cleaner` skill（独立仓库）。
5. 视频归因缺口补齐（mtime/Detail.type 精确枚举）；`hardlink.db` 密钥抓取与 inode 交叉校验。

## 13. Agent 使用场景目录（skill / Agent 生态设计输入）

wxkit 的"第二用户"是 Agent（Claude / OpenCode / 其它 CLI agent）。本章把用户痛点翻译成 Agent 驱动的标准场景，是 `wechat-storage-cleaner` skill 与 `--json` 输出契约的设计依据。

### 13.1 Agent 交互协议（skill 必须固化的五条）

1. **先盘点后行动**：任何 clean 之前必须先跑 `storage scan/plan`，把数字亮给用户；禁止跳过盘点直接清理。
2. **plan 即合同**：plan JSON 以 batch-id 存档，`--execute` 只能基于已确认的 plan；改选择器 = 重新 plan 重新确认。
3. **确认协议**：`--execute` 前必须向用户展示"将移动 N 个文件 / X GB（可还原）"并获明确同意；无人值守只能跑预授权白名单（thumb / cache / temp / legacy），单批上限默认 20GB，且禁止包含 `img_orig`/`video`/`chat_file`。
4. **红线提示词**：`db_storage/**`、`Backup/`、`keys.json` 永不清理；微信运行时不可执行；`gc --force` 必须人工在场确认。
5. **报告模板**：盘点报告 / 清理报告（freed、skip+原因、du 复核）/ 回滚报告 三套固定 JSON+人话结构，Agent 直接复述。

### 13.2 场景目录

| # | 场景 | 用户说法示例 | 命令链 | Agent 注意点 |
| --- | --- | --- | --- | --- |
| **A. 盘点与理解** |
| A1 | 总账 | "我微信占了 180G，都花在哪了" | `storage summary` → du 对账 | 解释逻辑大小/分配/硬链接口径差异 |
| A2 | 谁最占 | "哪个群/人最费空间" | `storage chats --top` | 展示 db+media 合计，附归因率 |
| A3 | 时间分布 | "2023 年的东西还留着多少" | `storage files --before` + 月份分布 | 提示老数据是清理主目标 |
| A4 | 单会话明细 | "张三的群 2.6G 都是啥" | `storage files --chat 张三 --json` | 按 kind/月份汇总，给"值不值得清"判断 |
| A5 | 重复与浪费 | "有没有重复文件" | summary（unique vs logical）+ dedupe 明细 | 解释硬链接是微信的去重机制，不算浪费 |
| A6 | 卸载/旧版残留 | "旧版微信的数据还在吗" | legacy 扫描（3.x 容器） | 三端路径不同，用平台探测 |
| A7 | 云盘干扰 | "是不是 OneDrive 在同步微信文件" | 占位文件/同步目录检测（Windows） | 先建议移出同步范围再谈清理 |
| **B. 决策辅助** |
| B1 | 生成方案 | "给我个清理方案，先别动手" | `clean plan --json` → 分档摘要 | 只输出方案+预估，绝不执行 |
| B2 | 安全线科普 | "清什么不影响聊天记录和文件" | 建议集解释（thumb/hd/cache/legacy） | 明确"清原件后气泡变占位图"的后果 |
| B3 | 预估收益 | "只清建议集能出多少 G" | plan 预估（logical vs reclaimable） | 区分可再生（缩略图会回填）与一次性 |
| B4 | 大文件清单 | "列出所有 >100M 的文件" | `storage files --min-size 100M` | 附所属会话（能归因时） |
| B5 | 按类型捞 | "把安装包/压缩包都列出来" | `files --kind file --ext zip,dmg,exe` | 这类多为 chat_file，建议归档不删 |
| B6 | 定向对比 | "清 2024 年前的视频 vs 清全部视频差多少" | 两次 plan 对比 | 用数字支撑用户决策 |
| **C. 执行与回滚** |
| C1 | 按建议清 | "按你的建议清理，完事告诉我释放了多少" | `clean run --execute` → `verify` → du 复核 | 先确认 plan；报告 freed/skip 及原因 |
| C2 | 定向清理 | "清掉 2024 年以前所有群的视频" | `--kind video --before 2024-01-01` | 时间窗必须显式；报告归因率 |
| C3 | 归档不删 | "把微信里的文档搬到 ~/Documents/微信归档，别删" | `clean export-files` | chat_file 永远只搬不删 |
| C4 | 后悔回滚 | "把昨天清的都还原" | `clean list` → `restore --batch` | 校验批次、报告还原冲突 |
| C5 | 彻底删除 | "隔离区确认没问题，删了吧" | `clean gc --force` | 必须人工在场；展示批次清单再删 |
| C6 | 释疑 | "清完 Finder 数字没变？！" | `verify` + du 对账 | 解释硬链接/clonefile/回填三类原因 |
| **D. 巡检与自动化** |
| D1 | 周期提醒 | "每周一看看微信占用，超 100G 提醒我" | automation + `storage summary --json` | 只读巡检，无需确认协议 |
| D2 | 增量对比 | "这周又涨了 20G，涨在哪" | scan diff（两次盘点快照对比） | 增量缓存是前提 |
| D3 | 目标导向 | "帮我腾出 50G" | 迭代 plan 选择器直到 ≥50G → 确认 → 执行 | 优先从建议集凑，不够再降级到定向清 |
| D4 | 定时归档 | "每月把聊天文件归档到移动硬盘" | automation + `export-files` | 检查目标盘空间与挂载状态 |
| **E. 与 wxkit 其他能力组合** |
| E1 | 清前备份 | "清理前把重要群的聊天记录导出一份" | `messages export` / `favorites export` | 防手滑的组合拳，skill 应主动建议 |
| E2 | 多账号 | "我有 3 个微信号，都盘点一遍" | `--wxid` 循环 + 汇总报告 | 汇总表对齐口径 |
| E3 | 迁移瘦身 | "换电脑前把微信瘦身到只带最近一年" | `clean --before` + 备份 + 迁移检查清单 | 明确"瘦身≠备份"，给出备份建议 |

### 13.3 反模式（skill 必须拒绝）

- 未经用户确认直接 `--execute`；
- 清理 `db_storage/**`、`Backup/`、`keys.json`；
- 微信进程运行时执行清理；
- 把 `gc --force` 塞进无人值守自动化；
- 对 OneDrive/云盘占位文件执行移动；
- 以"反正能 restore"为由跳过 plan 与确认环节。
