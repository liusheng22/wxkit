<div align="center">

# wxkit

**Cross-platform local data engine CLI for WeChat 4.x (macOS / Windows / Linux)**

Single-file pure-Rust binary · No Python / SQLCipher dependency · Strictly read-only · Reversible cleanup

[![CI](https://github.com/liusheng22/wxkit/actions/workflows/ci.yml/badge.svg)](https://github.com/liusheng22/wxkit/actions/workflows/ci.yml)
[![Release](https://github.com/liusheng22/wxkit/actions/workflows/release.yml/badge.svg)](https://github.com/liusheng22/wxkit/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

简体中文 · **English**

</div>

---

WeChat silently grows to tens or hundreds of GB on your computer, and nobody can
answer "where did the space go, what is safe to delete, and what breaks if I do".
wxkit answers all three:

| Ability | Commands | Notes |
| --- | --- | --- |
| **Query** | `wxkit chats` / `messages` / `stats` … | Chat history, sessions, statistics, favorites, emoji — local and read-only |
| **Audit** | `wxkit storage summary` / `chats` / `files` | Where every GB lives: per chat, per type, per age, with dedupe and attribution rates |
| **Clean** | `wxkit clean plan` → `apply` | Quarantine-based cleanup: save a plan, review, move to quarantine, restore anytime |

## Quick start

```bash
# Install (macOS / Linux; Windows cmd below)
curl -fsSL https://raw.githubusercontent.com/liusheng22/wxkit/main/scripts/install-wxkit.sh | bash

# List accounts and database status
wxkit accounts --json

# Audit: which chats take the most space (videos and files attributed per chat)
wxkit storage chats --top 20 --json

# Clean: preview the suggested set (regenerable thumbnails/caches), then save & apply
wxkit clean plan --json
wxkit clean plan --save first --json
wxkit clean apply --plan first --execute --yes
```

Other install methods:

```bash
brew tap liusheng22/wxkit && brew install wxkit          # macOS (Homebrew)
# Windows cmd: scripts/install-wxkit.cmd
# From source: cargo build --release (Rust 1.89+)
```

## Safety promises

1. **Strictly read-only**: query and audit never write into the WeChat data directory.
2. **Keys never leave this machine**: database keys live in the local wxkit data directory (mode 0600) and are never printed.
3. **Reversible cleanup**: `clean` only moves files into a quarantine with a signed manifest; `restore` puts them back, `gc --force` is the only destructive step.
4. **Protected zones**: chat databases (`db_storage/**`), `Backup/**`, configuration and keys are never cleanup candidates; WeChat must be quit before executing.

Full threat model: [SECURITY.md](SECURITY.md).

## Documentation

| Topic | Where |
| --- | --- |
| Full command reference (users & agents, JSON contracts) | [liusheng22/skills · wxkit](https://github.com/liusheng22/skills/tree/main/skills/wxkit) |
| Version history | [CHANGELOG.md](CHANGELOG.md) |
| Architecture, data formats, glossary | [docs/architecture.md](docs/architecture.md) |
| Media resource mapping | [docs/media-mapping.md](docs/media-mapping.md) |
| Storage cleanup design (internal notes) | [docs/plan-storage-cleanup.md](docs/plan-storage-cleanup.md) |
| Release process | [docs/release.md](docs/release.md) |
| Contributing | [CONTRIBUTING.md](CONTRIBUTING.md) |
| Security & privacy | [SECURITY.md](SECURITY.md) |

Most documentation is written in Chinese; the command reference linked above
includes English command tables where applicable. Agent users can install the
companion skill:

```bash
npx skills add liusheng22/skills --skill wxkit
```

## License

[MIT](LICENSE)
