---
name: wechat-emoji-export
description: >-
  导出微信表情包或收藏表情、提取表情 URL、按 50 张分组供导入飞书、企微或钉钉，支持断点续传导出表情。
  Use to extract favorite WeChat emoji URLs, download sticker images, resume exports, or group stickers in batches of 50 for Feishu, WeCom, or DingTalk.
---

# 微信收藏表情导出

只读本机微信库，图片通过 HTTPS 下载到本地。URL 清单与图片目录都须位于 `xwechat_files` 外，包括符号链接解析后的路径。不打印、复制或上传明文密钥。

## 预检

1. macOS / Linux 用 `command -v wxkit`，Windows PowerShell 用 `Get-Command wxkit`。找不到时提示先将构建好的 `wxkit` 加入 PATH。
2. 用户已提供 URL 清单时，直接使用下表的清单导出命令，无需访问账号或密钥。要读取微信收藏时，先运行 `wxkit accounts --json`；多个账号请用户选择，后续访问账号的命令都加 `--wxid "<所选账号目录名>"`。
3. 运行 `wxkit keys status --scope emoji --json`。`valid` 或 `plaintext` 可继续；若为 `missing` 或 `stale`，引导用户在本机执行 `wxkit keys sync --scope emoji`：
   - macOS / Linux：先完全退出微信，再运行命令，在 wxkit 启动的临时实例中登录，打开一次表情面板。
   - Windows：保持微信运行并登录，直接扫描运行中的微信，无需退出；同步期间打开一次表情面板。
4. 同步后复查同一状态。若未找到表情库或仍不可读，报告状态并停止从该库提取。

## 执行与交付

| 用户意图 | 命令 |
| --- | --- |
| 提取收藏表情 URL | `wxkit emoji urls --out "./emoji-urls.txt"` |
| 按 50 张一组导出，供导入飞书、企微或钉钉 | `wxkit emoji export --group-size 50 --skip-existing --json --out-dir "./表情"` |
| 从固定清单导出或续传 | `wxkit emoji export --urls-file "./emoji-urls.txt" --out-dir "./表情" --group-size 50 --skip-existing --json` |
| 放在同一个目录 | `wxkit emoji export --flat --out-dir "./平铺表情" --json` |

需要断点续传时，首次下载前先保存 URL 清单（每行一个地址），从该清单导出到新的目标目录。重试时复用同一清单、顺序、目录和分组参数。`--skip-existing` 按位置编号跳过已有图片；收藏顺序变化时应使用新目录。

只要 URL 时交付清单路径；用户明确要查看地址时可用 `wxkit emoji urls --print`。下载后读取 JSON 中的 `out_dir`、`downloaded`、`skipped`、`failed`。有失败时汇报已完成和待重试的数量。分组导入请求交付本地分组目录，由用户在目标应用中选择图片导入。
