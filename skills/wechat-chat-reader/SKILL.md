---
name: wechat-chat-reader
description: >-
  本地只读查询微信聊天记录、查群聊、看最近会话、查联系人或群成员、搜聊天关键词、写微信群聊总结或日报、导出聊天记录为 Markdown 或 JSONL。
  Use for local WeChat chat history, recent sessions, contacts, group members, keyword search, group digests, and Markdown or JSONL chat exports.
---

# 微信聊天记录

全程在本机只读分析微信数据。不发消息，不写微信原库，不打印、复制或上传明文密钥。只把用户要求的结果写到本地；导出路径解析符号链接后也必须位于 `xwechat_files` 之外。

## 预检与缺钥处理

1. macOS / Linux 用 `command -v wxkit` 检查安装，Windows PowerShell 用 `Get-Command wxkit`。找不到时提示先将构建好的 `wxkit` 加入 PATH。
2. 运行 `wxkit accounts --json`。若有多个账号，请用户选择，后续每条命令都带全局参数 `--wxid "<所选账号目录名>"`。账号目录名和会话的 `username` 分别用于选库和选聊天。
3. 运行 `wxkit keys status --scope chat --json`，按本次查询用到的库检查状态。`valid` 或 `plaintext` 可读。若所需库为 `missing` 或 `stale`，请用户在本机执行 `wxkit keys sync --scope chat`：
   - macOS / Linux：先完全退出微信，再运行命令。由 wxkit 启动临时实例，按提示登录；需要历史消息时打开对应聊天并向前滚动。
   - Windows：保持微信运行并登录，命令直接扫描运行中的微信，无需退出。
4. 同步后复查同一范围的状态。只汇报仍不可读的库及其影响，不读取密钥文件。

## 定位会话并执行查询

用户给出昵称、备注或群名时，先查联系人，必要时查最近会话。从结果取精确 `username` 并替换下表的占位符。遇到多个候选，列出显示名和对应标识，请用户确认后再读消息、查成员或导出；零匹配时请用户补充线索。关键词若限定了聊天，也遵循此步骤。

| 用户意图 | 命令 |
| --- | --- |
| 查联系人、定位某人或某个群 | `wxkit contacts search "<名称>" --limit 20 --json` |
| 列出群聊 | `wxkit contacts list --kind group --limit 20 --offset 0 --json` |
| 看最近会话、未读数 | `wxkit sessions list --limit 20 --offset 0 --json` |
| 查群成员 | `wxkit contacts members --chat "<username>" --json` |
| 查某人聊天、看群里最近说了什么 | `wxkit messages list --chat "<username>" --limit 50 --offset 0 --json` |
| 在聊天里搜关键词 | `wxkit messages search "<关键词>" --chat "<username>" --limit 20 --json`；用户要求跨会话搜索时省略 `--chat` |
| 写群日报、生成可发回群的精简摘要 | `wxkit messages list --chat "<username>" --since "<起点>" --until "<终点>" --limit 50 --offset 0 --json` |
| 导出 Markdown 留档 | `wxkit messages export --chat "<username>" --format md --out "./聊天记录.md" --json` |
| 导出 JSONL 供分析 | `wxkit messages export --chat "<username>" --format jsonl --out "./聊天记录.jsonl" --json` |

## 控制读取范围与交付

- 用户说“今天”或“昨天”时，按其时区生成带偏移的 RFC3339 起止时间。两端都包含；无时区的日期按 UTC 解释。导出也支持 `--since`、`--until` 和 `--limit`，沿用用户给定的范围。
- 列表从最新记录起取一页，消息页内默认按时间正序。需继续时保持同一筛选条件，将偏移量增加一页。日报按固定时段逐页提取议题和原话，直到末页。搜索满页时用更精确的词或更短的时间窗；群成员命令无分页，群较大时在本地筛出所需成员再展示。
- 查询结果写明对象、时段与命中内容。消息 JSON 的 `skipped_shards` 非空时注明覆盖不完整。导出后核对 `out`、`count` 与 `skipped_shards`，回复文件位置和条数，避免将整份记录贴回对话。
- 仅当用户需要可直接发回微信群的精简摘要时，读取[群聊摘要格式](references/group-summary.md)，生成供用户复制的正文。
