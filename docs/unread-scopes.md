# 查看未读和免打扰状态

```sh
wxkit unread --messages-per-chat 0                # 按提醒状态统计本地会话未读
wxkit unread --scope unmuted                       # 只看可确认未开启免打扰的会话
wxkit unread --scope muted --limit 10              # 只看开启免打扰的会话
wxkit unread --scope aggregate --messages-per-chat 0  # 折叠群聊、公众号等聚合入口
```

- 汇总分别列出未免打扰、免打扰、未知和聚合入口的未读计数。会话库计数与客户端实时红点属于不同口径。聚合入口可能与单个会话重叠，比较个人会话时看分组计数。
- 正文来源标在 `messages_basis`。有本地未读 ID 时按 ID 查找正文，否则返回标为 `recent_preview` 的最近消息。查询失败的分片列在 `skipped_shards`。
- macOS 本机数据按群通知字段和私聊标记识别。Windows 的群通知字段存在两种公开解释，默认将这类群聊标为未知。已核实数据来源时可指定 `--notification-layout windows-zero-muted` 或 `windows-one-muted`。Linux 及来源未确认的导入数据默认显示未知，已知来源的导入数据可指定对应口径。
- 字段与口径参考了 [macOS 的 yichen skill](https://github.com/mcncarl/yichen-skills/blob/48d270320c27d88c1f5a57eb06dfe0ce443e6be6/yichen-wechat-local-vault/scripts/vault_cli.py#L1719-L1721)、[Top Island](https://github.com/MindsMaster/top-island/blob/82215775f9af505b945978ced0d91d1433176456/crates/island-wechat/src/reader.rs#L244-L250) 和 [WxToastNotifier](https://github.com/TerminatorForMHT/wechat-message-assistant-windows/blob/fc287cf7d3e29b6dc6179b9feb8ecb5288773390/WxToastNotifier/Data/WeChatDatabase.cs#L14-L23)。
