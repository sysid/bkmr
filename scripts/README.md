# scripts/

Helper scripts around bkmr that are not part of the binary. One Makefile, one set of
conventions, grouped by purpose.

```
scripts/
├── Makefile        make -C scripts test | lint | help
├── ruff.toml       lint settings for every Python script here
├── tools/          for bkmr users: put on PATH, call by name
│   ├── bkmr-image-note    clipboard screenshot -> markdown note, image stored in the DB (macOS)
│   ├── ocr-image.swift    OCR helper of bkmr-image-note (macOS Vision), compiled on first use
│   ├── bkmr-render        show a bookmark's content (e.g. a _mem_ memory) as rendered markdown
│   └── tests/             one test file per tool
└── test/           for bkmr developers: test data and manual test support (see TESTING.md)
    ├── lib/seed.sh        fresh database with a named dataset
    ├── lib/bkmr-dev       bkmr against a throwaway DB, debug log to a file (editor testing)
    ├── lib/tty_run.py     run a command on a pseudo-terminal and answer its prompt
    ├── lsp_probe.py       ad-hoc LSP client
    ├── hsearch/           L2 scenario suite: setup.sh, verify.sh, cleanup.sh
    └── release/           tests of the root Makefile's release targets (fake gh, local origin)
```

Not here: `bkmr/skills/bkmr-memory/scripts/due-report.py`. It ships inside the binary with the
skill (`bkmr skill install`), so it lives with the skill.

## Using the tools

```bash
export PATH="$PATH:/path/to/bkmr/scripts/tools"       # or symlink single tools into ~/bin

bkmr-image-note 'ALB 404: listener rules evaluate twice' aws,alb
bkmr-render 3608
```

Each tool prints its usage with `-h`. Dependencies are listed in each script's header.

## Conventions

Every script in this directory follows these rules; `make lint` and `make test` enforce what can
be enforced.

| Rule | Detail |
|---|---|
| Shareable | No personal names, paths, hosts or private config. Defaults come from bkmr itself (`BKMR_DB_URL`, `config.toml`) or from standard variables (`XDG_CACHE_HOME`, `TMPDIR`, `EDITOR`). |
| Self-contained | No dependency on a personal shell library or environment variable. External tools are named in the header and checked before use, with an install hint. |
| Language | Python for anything with logic (branches, parsing, JSON): a PEP 723 script with the shebang `#!/usr/bin/env -S uv run --script`, stdlib only where possible. Bash for thin wrappers: `#!/usr/bin/env bash` and `set -euo pipefail`. |
| Names | Tools: `bkmr-<what>`, no extension, executable. Developer scripts may keep an extension. |
| Header | What it does, why it exists if that is not obvious, usage examples, requirements. |
| Interface (tools) | `-h` usage, exit 0. `-v` trace/debug output on stderr. `-e` open the script in `$EDITOR`. Tools that write to bkmr take `--db` and pass it to every bkmr call. |
| Exit codes | 0 success, 1 failure (message on stderr says what to do), 2 usage error. |
| Output | Results on stdout, messages on stderr, so `$(…)` captures only the result. |
| bkmr access | Read with `--json` (`show`, `search`), never with `open`: open runs the bookmark's action. |
| Tests | Every tool has a test file in `tools/tests/`: `test_<name with _ for ->.py` (pytest) for Python, `<name>.bats` for bash. Black-box: run the script as a process with fakes for bkmr and anything that needs a person (clipboard, browser) first on `PATH`. |
| Make | A new script is added to the variables at the top of the Makefile (`bash_scripts` or `py_scripts`); tests are picked up by wildcard. |

## Development

```bash
make -C scripts test    # bats + pytest
make -C scripts lint    # shellcheck, ruff (check + format), ty
```

Requires `bats`, `shellcheck` and `uv`. The `bkmr-image-note` tests run the real image tools
and are skipped, with the reason, where they are missing: macOS with `pngquant` and `webp`
(`brew install pngquant webp`).
