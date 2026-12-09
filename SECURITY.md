# 安全策略

wxkit 直接操作用户的微信本地数据（数据库密钥、消息库、媒体文件）。
本文件回答两个问题：**wxkit 如何保证不破坏你的数据**，以及**发现安全问题怎么办**。

## 数据边界

| 位置 | wxkit 的行为 |
| --- | --- |
| `xwechat_files/<wxid>/db_storage/**` | **只读**。所有解密都发生在 wxkit 自己的缓存目录（明文快照），源库零写入 |
| `xwechat_files/<wxid>/msg|cache|temp|business/**` | 清理候选区。`clean` 只做**同卷 rename 到隔离区**，绝不原地删除 |
| `xwechat_files/<wxid>/**` 其它（config、Backup、MMKV 等） | 永不读取、永不写入 |
| `xwechat_files/all_users/**`、`Backup/**` | 永不在清理候选集 |
| wxkit 自身数据目录（密钥库、隔离区、快照、计划） | 0600/0700 权限；唯一可写入的"外部"位置 |

## 密钥管理

- 数据库密钥从**微信进程内存**抓取（macOS/Linux 需退出微信，通过临时副本 + DYLD 注入；
  Windows 扫描运行中进程），或由用户以 TSV 离线导入。
- 密钥仅保存在 `~/<wxkit 数据目录>/accounts/<wxid>/keys.json`（Unix 权限 0600，目录 0700）。
- **任何命令输出都不包含明文密钥**；`keys sync` 回执只含计数。
- 密钥仅用于本机操作。显式下载表情或运行 `articles fetch` 会请求选中的地址和媒体。
- 文章归档限制 HTTPS 来源、逐跳验证重定向，并限制页面和图片的大小。归档 HTML 使用清理后的正文、相对图片路径和明确可点击的来源链接。
- `articles import-html` 仅处理传入的 HTML 和它旁边同名 `_files` 目录中的常规光栅图片。路径穿越和符号链接会被跳过，远程图片以缺失状态记入结果。

## 清理的可回滚保证

1. 执行前生成 `manifest.jsonl`（计划清单，含每文件 dev/ino/mtime_ns/ctime_ns/nlink 身份指纹）并落盘。
2. 移动前逐文件复核身份指纹；不匹配的文件跳过（`changed-since-plan`），不再整批回滚。
3. 隔离区与微信数据**同卷**（rename 原子、瞬时）；跨卷配置被拒绝。
4. `clean verify` 可对账每个条目的位置；`clean restore` 把文件移回原位，**绝不覆盖已存在的目标**。
5. `clean gc --force` 是唯一的物理删除入口；`lost-found` 非空或批次含未知内容时拒绝回收。
6. 微信运行时禁止执行（进程守卫在确认后、移动前各检查一次）。

## 已知限制（诚实清单）

- Windows 暂不提供硬链接去重统计（std 无稳定 API），`shared-hardlink` 守卫在 Windows 上不生效。
- 解密后的明文快照保存在 wxkit 缓存目录（与源库同权限主体可见）；如你的威胁模型包含
  "本机其他管理员账户"，请对 wxkit 数据目录额外加密。
- 清理后的媒体在微信中显示为"已过期或被清理"；文字记录不受影响，但被清内容不可从微信恢复
  （隔离区未 `gc` 前可 `restore`）。

## 报告漏洞

**请不要在公开 issue 中描述漏洞。**

1. 首选：GitHub 仓库的 **Security → Report a vulnerability**（私有漏洞报告）。
2. 报告请包含：wxkit 版本（`wxkit --version`）、平台、复现步骤、影响评估。

我们会在 72 小时内确认，修复发布后公开致谢（可要求匿名）。

## 范围外

- 微信本体、Tencent 服务端、用户机器上其他软件的漏洞。
- 社交工程获取用户密钥（wxkit 的密钥与微信进程同信任级别）。
