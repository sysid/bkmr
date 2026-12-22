<img src="docs/bkmr-logo.png" alt="bkmr logo" width="240">

![Crates.io](https://img.shields.io/crates/v/bkmr)
![Crates.io](https://img.shields.io/crates/d/bkmr)
[![Docs.rs](https://docs.rs/bkmr/badge.svg)](https://docs.rs/bkmr)
[![Build Status][build-image]][build-url]

> Store anything, find it by meaning, act on it instantly.

# Knowledge Management for Humans and Agents

`bkmr` - [crate of the week 482](https://this-week-in-rust.org/blog/2023/02/15/this-week-in-rust-482/) - memories, bookmarks, snippets, text - search it, invoke it!

**Organize**, **find**, and **apply** various content types:

- Web URLs with automatic metadata extraction
- Code snippets for quick access and reuse
- Shell commands with immediate execution capabilities
- Markdown documents with live rendering, incl. TOC and bookmark metadata footer
- Plain text with Jinja template interpolation
- Local files and directories integration

## Why bkmr?

- **Developer- and agent-focused**: Integrates seamlessly with workflow and toolchain
- **Agent-friendly**: JSON output, non-interactive mode, and `_mem_` system tag for AI agent memory
- **Multifunctional**: Handles many content types with context-aware actions
- **Intelligent**: Full-text and semantic search capabilities
- **Privacy-focused**: Fully local — database, embeddings, and search all run offline
- **Fast**: 20x faster than similar Python tools
- **Automation-ready**: Programmatic CLI with `--json`, `--np`, `--stdout` for pipelines and integrations
- **[Editor Integration](https://github.com/sysid/bkmr/wiki/Editor-Integration)**: Built-in LSP server
- **Direct**: Clean CLI for agents and humans, no unnecessary MCP, etc.

## Agent Memory and Skill

Persistent long-term memory for AI agents. The `_mem_` system tag and `hsearch` (hybrid FTS + semantic search) create a complete read/write memory interface:

```bash
# Agent stores memory:
bkmr add 'Prod DB is PostgreSQL 15 on port 5433' fact,database \
  --title 'Production database config' -t mem --no-web

# Agent queries memories with natural language (hybrid search)
bkmr hsearch "database configuration" -t _mem_ --json --np

# All output is structured JSON — designed for programmatic consumption
```

Install the [`bkmr-memory`](bkmr/skills/bkmr-memory/SKILL.md) skill into your agent's skills directory. It defines a comprehensive memory protocol with taxonomy, deduplication, and session workflows. The copy embedded in the binary matches its CLI flags:

```bash
bkmr skill install ~/.claude/skills    # or ~/.agents/skills, or any agent's skills dir
# alternative, tracks the latest release:
gh skill install sysid/bkmr bkmr-memory --agent claude-code --scope user
```

See **[Agent Integration](https://github.com/sysid/bkmr/wiki/Agent-Integration)**.

## Quick Examples

```bash
# Quick fuzzy search with interactive selection
bkmr search --fzf

# Add URL with automatic metadata extraction
bkmr add https://example.com tag1,tag2

# Store code snippet
bkmr add "SELECT * FROM users" sql,_snip_ --title "User Query"

# Shell script with interactive execution
bkmr add "#!/bin/bash\necho 'Hello'" utils,_shell_ --title "Greeting"

# Render markdown in browser with TOC
bkmr add "# Notes\n## Section 1" docs,_md_ --title "Project Notes"

# Image note: store a screenshot in the database, reference it from markdown
ref=$(bkmr blob put shot.webp)
bkmr add "![screenshot]($ref)" screenshot,_md_ --title "ALB 404"
# ...or straight from the clipboard, with OCR text (macOS helper in scripts/tools)
bkmr-image-note 'ALB 404: listener rules evaluate twice' aws,alb

# Import files with frontmatter
bkmr import-files ~/scripts/ --base-path SCRIPTS_HOME

# Local semantic search (no API keys needed)
bkmr hsearch --mode semantic "containerized application security"
```

### Screenshots

**General Usage: Store anything, find it, act on it (humans)**

![bkmr demo](docs/demo.gif)

**Fuzzy Search with FZF: Interactive Picker**

![fzf demo](docs/fzf-demo.gif)

**Agent Memory: Memory an agent can trust**

![agent demo](docs/agent-demo.gif)

> Detailed walkthroughs: [Overview](https://asciinema.org/a/VTsHuw1Ugsbo10EP0tZ3PdpoG?autoplay=1&speed=2&t=3) | [Getting Started](https://asciinema.org/a/wpnsTw3Cl7DK2R7jK7WVpp9OR?autoplay=1&speed=2&t=3) | [Search and Filter](https://asciinema.org/a/M97UJMKxw1nxnzO4SaowGZAmb?autoplay=1&speed=2&t=3) | [Edit and Update](https://asciinema.org/a/uCuNPSlqRemlcXiVQ3CIqq8uV?autoplay=1&speed=2&t=3) | [Tag Management](https://asciinema.org/a/jNOLfhc6aFV3wPGTgOzgrM7Kc?autoplay=1&speed=2&t=3)

## Getting Started

### Installation

```bash
# Via cargo
cargo install bkmr

# Via pip/pipx/uv
pip install bkmr

# Via brew
brew install bkmr
export ORT_DYLIB_PATH=/opt/homebrew/lib/libonnxruntime.dylib
```

See **[Getting Started](https://github.com/sysid/bkmr/wiki/Getting-Started#installation)** for details and **[Troubleshooting](https://github.com/sysid/bkmr/wiki/Troubleshooting#installation-issues)** if it fails.

### Initial Setup

```bash
# Generate configuration
bkmr --generate-config > ~/.config/bkmr/config.toml

# Create database
bkmr create-db ~/.config/bkmr/bkmr.db

# Optional: Configure location
export BKMR_DB_URL=~/path/to/db
```

### First Use

```bash
# Add your first bookmark
bkmr add https://github.com/yourusername/yourrepo github,project

# Search and find
bkmr search github

# Interactive fuzzy search
bkmr search --fzf
```

**5-minute tutorial**: **[Getting Started](https://github.com/sysid/bkmr/wiki/Getting-Started)**.

## Command Reference

| Command | Description |
|---------|-------------|
| `search` | Full-text search with tag filtering, FZF, JSON output |
| `hsearch` | Hybrid search: FTS + semantic with RRF fusion; `--mode exact`: keywords only; `--mode semantic`: meaning only, using local embeddings (offline, no API keys). Each hit reports its cosine `similarity` and whether it was a `keyword_match`. Same tag filters (incl. `--*-prefix`) and FZF picker as `search`; the picker keeps the ranking while you type |
| `add` | Add bookmarks (URLs, snippets, scripts, markdown, env vars) |
| `open` | Smart action dispatch based on content type |
| `edit` | Edit bookmarks (smart: opens source file for imports) |
| `update` | Change tags, title, description, content, opener or embedding, non-interactively |
| `delete` | Delete bookmarks by ID (`--yes`: no prompt; `--force`: also purge history, permanently) |
| `history` | Show saved old states of bookmarks of every type, deleted ones included; `--type`: one type only; `-p`: each change as a unified diff |
| `restore` | Bring back a saved state from `history`, also of a deleted bookmark; `--from FILE`: changed and deleted bookmarks of any type from a `search --json` backup; `--dry-run`: show the diff only |
| `verify` | Record that bookmarks were checked against reality (`verified_at`) |
| `show` | Display bookmark details |
| `import-files` | Import files/directories with frontmatter parsing |
| `load-json` | Add bookmarks in bulk from a JSON array; skips entries whose URL/content exists, leaves existing bookmarks as they are |
| `tags` | View tag taxonomy with usage counts |
| `info` | Show configuration, database path, embedding, history and image status |
| `create-db` | Initialize a bookmark database |
| `backfill` | Generate missing embeddings; `--force`: recompute all; `--prune`: remove vectors of non-embeddable bookmarks; `--clear`: delete all embeddings and content hashes, without re-embedding |
| `blob` | Images for markdown notes: `put <file\|->` stores one and prints its reference `bkmr-blob:<sha256>`, `get` writes it back; PNG, JPEG, GIF, WebP up to `[blobs] max_size` |
| `skill install` | Install the bkmr-memory agent skill into an agent's skills directory |
| `lsp` | Start LSP server for editor snippet completion |
| `completion` | Generate shell completions (bash, zsh, fish, nushell) |
| `surprise` | Open random web links (plain http/https, no custom opener) |

**Complete command documentation**: See **[Basic Usage](https://github.com/sysid/bkmr/wiki/Basic-Usage)** for detailed examples.

### Backup and Restore

A backup is the JSON export of `search`; `--blobs` adds the images of markdown notes. `restore --from` brings back every bookmark that changed or was deleted since, whatever its type, under its own ID:

```bash
bkmr search --json --blobs > ~/backup/bkmr.json    # write a backup, images included
bkmr restore --from ~/backup/bkmr.json             # show the plan, then [y]es [n]o [s]elect [d]iff
bkmr restore --from ~/backup/bkmr.json --ids 12,40 # only these bookmarks
bkmr restore --from ~/backup/bkmr.json --dry-run   # unified diffs, nothing written
```

Entries are matched by ID, so a bookmark whose URL/content changed is still recognized. Bookmarks the backup does not contain are never touched. See **[Restoring from a JSON Backup](https://github.com/sysid/bkmr/wiki/Basic-Usage#restoring-from-a-json-backup)**.

## Smart Content Actions

bkmr intelligently handles different content types with appropriate actions:

| Content Type          | Default Action                | System Tag   |
|-----------------------|-------------------------------|--------------|
| URLs                  | Open in browser               | (none)       |
| Snippets              | Copy to clipboard             | `_snip_`     |
| Shell Scripts         | Interactive edit + execute    | `_shell_`    |
| Markdown              | Render in browser with TOC    | `_md_`       |
| Environment Variables | Print for `eval`/`source`     | `_env_`      |
| Text Documents        | Copy to clipboard             | `_imported_` |
| Agent Memory          | Display to stdout             | `_mem_`      |

> **Rule:** A bookmark can have at most **one** system tag. Local files without a system tag open with the default application.

> **URL/content:** every bookmark keeps its payload in one field, named URL for historical reasons. For a web bookmark it is a web address; for every other type it is the content itself: the snippet, script, markdown, env vars or memory text. Help texts and docs therefore say *URL/content*; in JSON the field is `url`.

Learn more: **[Content Types](https://github.com/sysid/bkmr/wiki/Content-Types)** | **[Core Concepts](https://github.com/sysid/bkmr/wiki/Core-Concepts)**

## Documentation

Comprehensive documentation is available in the **[bkmr Wiki](https://github.com/sysid/bkmr/wiki)**:

- **[Getting Started](https://github.com/sysid/bkmr/wiki/Getting-Started)** and **[Core Concepts](https://github.com/sysid/bkmr/wiki/Core-Concepts)**
- **[Basic Usage](https://github.com/sysid/bkmr/wiki/Basic-Usage)**, **[Content Types](https://github.com/sysid/bkmr/wiki/Content-Types)**, **[Search and Discovery](https://github.com/sysid/bkmr/wiki/Search-and-Discovery)**
- **[Configuration](https://github.com/sysid/bkmr/wiki/Configuration)**, **[Template Interpolation](https://github.com/sysid/bkmr/wiki/Template-Interpolation)**, **[Advanced Workflows](https://github.com/sysid/bkmr/wiki/Advanced-Workflows)**
- **[Agent Integration](https://github.com/sysid/bkmr/wiki/Agent-Integration)**, **[Editor Integration](https://github.com/sysid/bkmr/wiki/Editor-Integration)**
- **[Troubleshooting](https://github.com/sysid/bkmr/wiki/Troubleshooting)**, **[Development](https://github.com/sysid/bkmr/wiki/Development)**

## Editor Integrations

Access your snippets directly within your editor without context switching.

### Neovim Plugin (Recommended)

**[bkmr-nvim](https://github.com/sysid/bkmr-nvim)** provides visual interface with zero configuration.

```lua
{
  "sysid/bkmr-nvim",
  dependencies = { "nvim-lua/plenary.nvim" },
  config = function()
    require("bkmr").setup() -- Zero config required!
  end,
}
```

**Features**: Visual snippet browser, in-editor editing, automatic LSP setup, custom commands

### Built-in LSP Server

The LSP server does one job: Putting `_snip_` bookmarks into the editor's completion list.
Compatible with VS Code, Vim, Emacs, Sublime, and any LSP-compatible editor.

```bash
# Start LSP server
bkmr lsp

# Disable template interpolation if needed
bkmr lsp --no-interpolation
```

**Features**: Automatic completion, language-aware filtering, universal snippets, template interpolation

### IntelliJ Platform Plugin

**[bkmr-intellij-plugin](https://github.com/sysid/bkmr-intellij-plugin)** for all JetBrains IDEs.

**Features**: Seamless LSP integration, Tab navigation, works in IntelliJ IDEA, PyCharm, WebStorm, CLion, RustRover, and all JetBrains IDEs

**Complete documentation**: **[Editor Integration](https://github.com/sysid/bkmr/wiki/Editor-Integration)**

## Platform Compatibility

**Linux Clipboard**: Uses external tools for reliable clipboard persistence.
- **Wayland**: Uses `wl-copy` from `wl-clipboard` package
- **X11**: Uses `xclip` (preferred) or `xsel` as fallback
- **Auto-detection**: Detects display server via `WAYLAND_DISPLAY` environment variable

## Development

### Building from Source

```bash
git clone https://github.com/sysid/bkmr.git
cd bkmr
cargo build --release
```

### Running Tests

```bash
make test
```

See **[TESTING.md](TESTING.md)** for everything test-related: automated, scenario and manual editor tests.

See **[Development](https://github.com/sysid/bkmr/wiki/Development)** for architecture and build details.

## Community and Contributions

We welcome contributions! Please check our [Contributing Guidelines](./CONTRIBUTING.md) to get started.

**Resources:**
- GitHub: https://github.com/sysid/bkmr
- Issues: https://github.com/sysid/bkmr/issues
- Wiki: https://github.com/sysid/bkmr/wiki
- Discussions: https://github.com/sysid/bkmr/discussions

<!-- Badges -->
[build-image]: https://github.com/sysid/bkmr/actions/workflows/release_wheels.yml/badge.svg
[build-url]: https://github.com/sysid/bkmr/actions/workflows/release_wheels.yml
