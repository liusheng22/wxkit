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

## Three promises

1. **Read-only queries**: querying and auditing never write into the WeChat data directory.
2. **Runs locally**: no network, nothing uploaded; database keys stay on your machine (mode 0600).
3. **Reversible cleanup**: files are moved into a quarantine with a manifest first;
   `restore` puts them back and `gc --force` is the only destructive step — chat
   databases and backups are never touched.

Full threat model: [SECURITY.md](SECURITY.md).

## Use it with an agent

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
