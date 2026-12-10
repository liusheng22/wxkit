<div align="center">

# wxkit

**Local data engine CLI for WeChat 4.x · single file · macOS / Windows / Linux**

Turn the WeChat data on your computer into something **queryable, measurable and
governable**: chat history, sessions and unread, contacts, favorites, emoji, disk
usage — strictly read-only, fully local, reversible cleanup.

[![CI](https://github.com/liusheng22/wxkit/actions/workflows/ci.yml/badge.svg)](https://github.com/liusheng22/wxkit/actions/workflows/ci.yml)
[![Release](https://github.com/liusheng22/wxkit/actions/workflows/release.yml/badge.svg)](https://github.com/liusheng22/wxkit/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

简体中文 · **English**

</div>

## Ask, and it answers

| You want to know | One command |
| --- | --- |
| What did I discuss with a client last week? Exportable? | `wxkit messages list --chat client --since 2026-11-30` (md/JSON export) |
| How many unread? Which chats are muted? | `wxkit unread --scope muted` |
| Who ate those gigabytes of disk? | `wxkit storage chats` |
| How much did WeChat grow this week, and where? | `wxkit storage snapshot` → `diff` |
| What can be cleaned safely? | `wxkit clean plan` → `apply` (preview first, fully restorable) |
| Grab files or emoji from favorites in bulk? | `wxkit favorites search` / `wxkit emoji export` |
| Who talks the most in a group? When is it active? | `wxkit stats --chat group` |

## Capabilities

| Area | What it does | Command |
| --- | --- | --- |
| **Chat history** | Query, keyword search, time ranges, export to Markdown / JSONL | `messages` |
| **Sessions & unread** | Session list, unread digest (mute/aggregated-entry scopes), incremental new messages | `sessions` / `unread` / `new-messages` |
| **Contacts & groups** | Contact search, labels, group members, group announcements | `contacts` |
| **Statistics** | Sender rankings, hourly distribution, message types | `stats` |
| **Favorites & emoji** | Favorite search and export, emoji URL extraction and batch download | `favorites` / `emoji` |
| **Official Account articles** | Query local pushes, archive selected articles, and search and export offline copies | `articles` |
| **Disk audit** | Totals, per-chat ranking, file details, snapshots and diffs | `storage` |
| **Quarantined cleanup** | Plan → review → execute → restore; nothing is unrecoverable before `gc --force` | `clean` |

Every command supports `--json`. Full parameter and JSON contract:
[skill repo command reference](https://github.com/liusheng22/skills/tree/main/skills/wxkit).

## Quick start

```bash
# Install (macOS / Linux)
curl -fsSL https://raw.githubusercontent.com/liusheng22/wxkit/main/scripts/install-wxkit.sh | bash
# Windows (cmd): scripts/install-wxkit.cmd
# Homebrew: brew tap liusheng22/wxkit && brew install wxkit
# From source: cargo build --release (Rust 1.89+)

wxkit accounts --json        # list accounts
wxkit storage chats --top 20 --json   # disk usage ranking
wxkit clean plan --json      # preview the suggested cleanup set
```

## Find and archive Official Account articles

```bash
wxkit articles status --json
wxkit articles accounts --json
wxkit articles list --keyword keyword --json
wxkit articles new --peek --json
wxkit articles fetch --url 'https://mp.weixin.qq.com/s/ARTICLE_ID' --json
wxkit articles search 'phrase in the article' --json
wxkit articles export-archive --id ARCHIVE_ID --out archived-articles --json
wxkit articles usage --json
```

Local queries report the coverage of locally available push records. `fetch` accepts selected public links or a UTF-8 `--urls-file` with one link per line. Each archive includes Markdown, HTML, metadata, and any downloaded images. Use `--no-images` for text-only archives. Videos link back to the original. Exported directories keep their images alongside the documents for offline use.

If push shards are missing keys, run `wxkit keys sync --scope articles --reuse-local`. It checks already validated keys from the same account against each shard and saves the matches locally.

If an article requires access verification, open the original in a regular browser and save it as a complete webpage once the article is visible. Keep the companion `_files` folder next to the HTML. Import with `wxkit articles import-html --file article.html --url ORIGINAL_URL`. The import reads locally saved JPEG, PNG, GIF, and WebP files. Remote-only images are marked as missing.

Both `fetch` and `import-html` accept `--max-html-mib`, `--max-images`, `--max-image-mib`, and `--max-total-image-mib`. Their defaults are 8 MiB, 48 images, 5 MiB, and 24 MiB respectively. These limits apply to each article in a single attempt. A partial archive with saved retry data can fetch missing images directly from their saved URLs. Older archives without retry data need to fetch the original page first.

## Search multiple chats and inspect a message

```bash
wxkit messages search 'meeting notes' --chat 'Team A' --chat 'Team B' --type file --limit 50 --json
wxkit messages search 'I will' --chat 'Team A' --sender 'Alice' --since 2026-12-08 --until 2026-12-08 --tz +08:00 --json
wxkit messages context --chat 'Team A' --server-id 123456 --before 3 --after 3 --json
wxkit messages attachments --chat 'Team A' --server-id 123456 --json
wxkit messages attachments --chat 'Team A' --server-id 123456 --file 'msg/file/2026-12/budget.pdf' --out './export/budget.pdf' --json
wxkit clean export-files --chat 'Team A' --out './export' --preview --json
wxkit contacts detail 'contact name or WeChat ID' --json
wxkit messages export --chat 'Team A' --format txt --out chat.txt --json
```

Repeat `--chat`, `--sender`, and `--type` to include multiple values. Use `--sender @me` to find your own messages. The keyword is optional when filtering by sender or type. `--tz` applies a fixed offset to dates and times without an explicit offset. Continue with `next_cursor` and the same filters. `skipped_shards` reports gaps in the query.

Context and attachment lookups also accept `--local-id`. Review any `candidate` identified by filename and size. Supply the reported `relative_path` as `--file` to copy a selected attachment to a new output file. A bulk `--preview` reports attribution and planned copies before exporting. Chat-filtered bulk copies require ownership in the file path.

## Three promises

1. **Read-only queries**: querying and auditing never write into the WeChat data directory.
2. **Runs locally.** Queries, search, and export run offline. Explicit emoji downloads and article fetches request the selected links and media. Database keys stay on your machine (mode 0600 on Unix).
3. **Reversible cleanup**: files are moved into a quarantine with a manifest first;
   `restore` puts them back and `gc --force` is the only destructive step — chat
   databases and backups are never touched.

Full threat model: [SECURITY.md](SECURITY.md).

## Use it with an agent

**MCP server** — add one entry to your client's MCP config (Claude Desktop, Cursor, OpenCode, etc.):

MCP Registry name: `mcp-name: io.github.liusheng22/wxkit`

```json
{
  "mcpServers": {
    "wxkit": { "command": "wxkit", "args": ["mcp"] }
  }
}
```

Multiple accounts? Set `"args": ["mcp", "--wxid", "wxid_xxx"]`.

On startup the MCP server pre-builds plaintext snapshots of your message databases in the background, so the first query is fast instead of waiting for a full decrypt pass. Disable with `WXKIT_MCP_WARMUP=0`; tune per-call timeout with `WXKIT_MCP_TIMEOUT_SECS`.

The client then gets 15 read-only tools (sessions, message search, contacts, disk usage, cleanup preview) — ask in plain language and the agent picks the tool. Cleanup tools expose read-only preview only; no destructive operation is reachable through MCP.

> Only need emoji export? The same author's [export-wechat-emoji](https://github.com/liusheng22/export-wechat-emoji) offers a one-click GUI (macOS / Linux / Windows) for importing into Feishu, WeCom and DingTalk.

**Agent skill** — standard workflows with confirm-and-rollback protocol:

```bash
npx skills add liusheng22/skills --skill wxkit
```

Then just talk: “check how much space WeChat takes and clean some of it safely”.

## Documentation

| Topic | Where |
| --- | --- |
| Full command reference | [liusheng22/skills · wxkit](https://github.com/liusheng22/skills/tree/main/skills/wxkit) |
| Changelog | [CHANGELOG.md](CHANGELOG.md) |
| Architecture, formats, glossary | [docs/architecture.md](docs/architecture.md) |
| Media resource mapping | [docs/media-mapping.md](docs/media-mapping.md) |
| Storage cleanup design (internal) | [docs/plan-storage-cleanup.md](docs/plan-storage-cleanup.md) |
| Release process | [docs/release.md](docs/release.md) |
| Contributing | [CONTRIBUTING.md](CONTRIBUTING.md) |
| Security & privacy | [SECURITY.md](SECURITY.md) |

Most documentation is in Chinese.

## License

[MIT](LICENSE)
