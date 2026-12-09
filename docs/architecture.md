# 架构与数据格式

面向贡献者的技术文档：模块职责、数据流、持久化格式与安全边界。
命令用法见 [skill 仓库的命令参考](https://github.com/liusheng22/skills/tree/main/skills/wxkit)。

## 模块图

```text
src/
├─ main.rs              # 入口：CLI 解析 → 退出码
├─ cli.rs               # clap 命令定义与分发；输出格式（表格/JSON）
├─ core/                # 与业务无关的底层能力
│  ├─ accounts.rs       # 账号发现（db_storage 目录扫描）、Scope 过滤、库元数据
│  ├─ keystore.rs       # 密钥库（keys.json 0600）、密钥状态机（missing/valid/stale/plaintext）
│  ├─ sqlcipher.rs      # 纯 Rust SQLCipher 4 页解密（HMAC 校验 + AES-256-CBC）
│  ├─ wal.rs            # 事务级 WAL 合并（解密快照包含已提交事务）
│  ├─ cache.rs          # 明文快照缓存：源库/WAL 指纹比对，增量重建，进程锁
│  └─ paths.rs          # 路径围栏（逐段 resolve）、私有目录、锁文件
├─ domain/              # 业务层
│  ├─ contact.rs        # 通讯录（含 protobuf 解析标签/成员）
│  ├─ message.rs        # 消息分片读取（Msg_<md5> 表）、WCDB 文本解码（zstd）
│  ├─ message_attachment.rs # 按消息定位附件、复核身份和复制本地文件
│  ├─ session.rs        # 会话/未读/增量
│  ├─ stats.rs          # 统计与排行
│  ├─ favorite.rs       # 收藏夹
│  ├─ emoji.rs          # 表情地址与下载
│  ├─ articles.rs       # 本机公众号推送查询、分片覆盖和增量回执
│  ├─ article_archive.rs # 归档修订、搜索、补图和导出
│  ├─ storage.rs        # 磁盘盘点：walk/classify/归因/去重/汇总
│  ├─ resource.rs       # 资源索引：message_resource.db → md5/文件名 → 会话
│  ├─ storage_snapshot.rs # 盘点快照的保存/列举/差分
│  ├─ clean.rs          # 隔离式清理：选择器/执行/恢复/对账/回收
│  └─ clean_plan.rs     # 清理计划：保存/复核（plan 即合同）
└─ platform/            # 三平台差异
   ├─ macos.rs          # 数据根、密钥抓取（临时副本 + DYLD 注入）、进程检测
   ├─ windows.rs        # 数据根、Toolhelp 进程扫描
   ├─ linux.rs          # XDG 数据根、/proc 扫描
   └─ volume.rs         # 卷可用空间（df -Pk / GetDiskFreeSpaceExW）
```

## 关键数据流

### 读取（严格只读）

```text
微信库(加密) --快照+指纹--> wxkit缓存/decrypted/<wxid>/*.db(明文) --rusqlite 只读--> 查询结果
```

- 源库零写入；快照按 `size+mtime(+wal)` 指纹增量重建，重建时三重校验（期间变化则重试）。
- 明文快照与密钥均保存在 wxkit 自身数据/缓存目录（0600/0700）。

消息搜索的游标绑定账号、筛选条件、上页边界和分片可用情况。分页时筛选先于限额，跨分片的服务器消息副本参与去重。分片可用情况改变后需从第一页查询。缺少联系人映射的会话可用查询返回的表标识定位消息。

### 清理（隔离式）

```text
walk+classify+归因 --> select(选择器/守卫) --> [plan --save] --> apply复核 --> create_batch(manifest v2)
    --> 逐文件: 身份复核 --> rename 到隔离区 --> journal
    --> restore(移回) / gc --force(物理删除) / resume(续跑)
```

安全边界（详见 [SECURITY.md](../SECURITY.md)）：

- 候选白名单前缀：`msg/attach|video|file|migrate`、`cache`、`temp`、`business`；
  `db_storage/**`、`Backup/**`、config/MMKV/密钥永不在候选。
- 路径围栏：逐段 resolve，杜绝 symlink/`..`/重定向；隔离区强制与数据根同卷。
- 守卫：微信进程检测（计划与移动各一次）、账号级操作锁（flock）、`--yes` 强制、大批量二次确认。

## 持久化格式

### 清理批次（quarantine/<wxid>/<batch>/，格式 v2）

| 文件 | 内容 |
| --- | --- |
| `batch.json` | 批次元数据：`batch/wxid/root/quarantine/status/planned*/hash/finished_at` |
| `manifest.jsonl` | 首行 meta + 每行 entry：`rel/kind/size/mtime/nlink/chat` + `identity{dev,ino,mtime_ns,ctime_ns}` + `replacement_rel` |
| `journal.jsonl` | 执行日志：entry（含 sha256，仅 `--hash` 模式逐条落盘）/ skip / dir |
| `restore.jsonl` | 还原记录 |

- 位置对账以 manifest 为准（执行日志可丢失）；`--hash` 的哈希必须先于移动落盘。
- v1 批次（无 identity）仍可 `verify`/`restore`。
- 状态机：`running → done / aborted`；恢复产生 `restored / restore-partial / restore-empty`。

### 清理计划（<data>/plans/<wxid>/plan-<名>.jsonl）

首行 header（版本/统计/账号目录/选择器）+ 每行 `(rel, 指纹)`。
`apply` 时重新扫描并逐项比对指纹，仅"仍存在且身份未变"的条目进入执行。

### 存储快照（<data>/storage-snapshots/<hash(source,wxid)>/<id>.json）

`info`（统计与归因可用性）+ `by_kind` + 每会话 `kinds`。
`diff` 输出总量/类型/会话的变化，并提示两次盘点归因可用性差异。

### 文章归档（`<data>/articles/<id>/`）

`current` 指向当前修订。修订目录保存 `metadata.json`、`article.md`、`article.html`、供本机查询的 `search.txt`，以及已保存的 `images/`。新修订准备完毕后才替换 `current`。

部分归档的修订还保存 `retry-body.json`，记录经过清理的图文结构。补图使用归档中的缺图地址，保留原正文和已存媒体。图片全部齐备的修订省去该文件。搬移导出包含正文、元数据和图片。

## 术语表

| 术语 | 含义 |
| --- | --- |
| **数据根** | `xwechat_files` 目录（含一个或多个账号子目录） |
| **账号目录** | `<数据根>/<wxid>`，wxkit 以目录名作为账号标识 |
| **明文快照** | 源库解密后的副本，缓存在 wxkit 缓存目录 |
| **建议集** | 低风险清理组：thumb / img-hd / cache / temp |
| **隔离区** | 清理文件的中转目录（与数据根同卷），`restore` 可移回 |
| **批次** | 一次清理的完整记录（manifest + journal + batch.json） |
| **计划** | `plan --save` 保存的候选清单，`apply` 复核后执行 |
| **归因** | 把磁盘文件映射到会话（attach 目录 md5 / 资源库 md5 / 文件名） |
| **共享内容** | 同一 md5/文件名被多会话引用（或硬链接 nlink>1）的文件 |
| **孤儿** | 磁盘存在但资源库不再引用的媒体（规划中） |
