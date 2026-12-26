# Testing bkmr

Single source for everything test-related: automated suites, scenario suites and manual
procedures. Other documents link here instead of repeating commands.

```
 L1 AUTOMATED               L2 SCENARIO                  L3 MANUAL
 make test                  make test-scenarios          make test-env + this document
 fast, hermetic, CI         slow, needs embedding model  human judgement
 ─────────────────────      ────────────────────────     ─────────────────────────
 unit tests (src/**)        hsearch: 17 pass/fail checks editors: nvim, IntelliJ
 integration (tests/**)                                  hsearch: TC-01 … TC-14
 LSP over stdio                                          image notes: IMG-01 … IMG-32
   (tests/lsp)

 shared fixtures: bkmr/tests/resources/datasets/*.json (datasets), loaded by
                  scripts/test/lib/seed.sh and tests/lsp; scripts/test/lib/bkmr-dev (wrapper)
```

| Command | Level | What it runs |
|---|---|---|
| `make test` | L1 | all Rust unit + integration tests, single-threaded, `--locked` (fails if `Cargo.lock` is stale); runs in CI, where macOS also builds the release profile to catch link errors before a tag |
| `make test-scenarios` | L2 | builds, seeds `/tmp/bkmr_hsearch_test.db`, runs `scripts/test/hsearch/verify.sh` |
| `make test-all` | L1 + L2 | both |
| `make test-env` | L3 | builds, seeds `/tmp/bkmr-dev`, prints editor launch lines |
| `make test-scripts` | — | tests and lint of the helper scripts in `scripts/` (conventions: `scripts/README.md`), and the tests of the release targets (`scripts/test/release/`) |

## L1 — Automated tests

```bash
make test

# Single test with output (from repo root)
env RUST_LOG=error BKMR_DB_URL=../db/bkmr.db \
  cargo test --manifest-path bkmr/Cargo.toml <name> -- --test-threads=1 --nocapture
```

**Always single-threaded, always with `BKMR_DB_URL`.** Tests share one SQLite file
(`db/bkmr.db`, recreated by `make test`) and mutate environment variables; parallel runs
fail with lock errors and races. `RUST_LOG` only works under `cargo test`; see
[Debug logging](#debug-logging).

| Location | Kind | Notes |
|---|---|---|
| `bkmr/src/**` `#[cfg(test)]` | unit | services via `TestServiceContainer` (`src/util/test_service_container.rs`) or `TestContext` |
| `bkmr/tests/{cli,application,infrastructure}` | integration | CLI tests spawn the binary with `assert_cmd` |
| `bkmr/tests/lsp` | LSP black-box | spawns `bkmr lsp` over stdio against a temp DB; checks framing, stdout purity, completion per languageId, commands |
| `bkmr/src/lsp/tests` | LSP in-process | backend and services without a process |

Conventions:

- Names: `given_X_when_Y_then_Z()`; structure Arrange / Act / Assert.
- Tests read like specifications (DAMP over DRY).
- Never `ServiceContainer::new()` in tests — use `TestServiceContainer::new()`.
- Isolate environment changes with `EnvGuard`.

### Test data

Every test starts from an empty database — the migrations insert no rows — and declares
the data it needs:

- **Inline** (most tests): create 1–5 rows in the test through the service or repository
  under test. Use the id it returns, never a literal id.
- **Named dataset** (only where the data *is* the scenario): see [Datasets](#datasets).
- Assert exact result sets. An assertion only inside `for b in &results` (or `<=`/`>=`
  against another query) passes on an empty result and proves nothing.
- Black-box tests use a `TempDir` database seeded with `bkmr add --no-embed --no-web` or
  `TestDb::load_dataset` (offline, no model download).

### Ignored tests

Excluded from `make test` because they open a browser, print for visual inspection, need the
network, or wait for an editor. Run one explicitly:

```bash
env BKMR_DB_URL=../db/bkmr.db cargo test --manifest-path bkmr/Cargo.toml <name> -- --ignored --nocapture --test-threads=1
```

| Test | Why ignored |
|---|---|
| `given_valid_url_when_load_details_then_returns_title` (`infrastructure/http.rs`) | network |
| `given_bookmark_when_edit_with_template_then_returns_modified_bookmark` (`template_service.rs`) | manual editor interaction |
| `given_markdown_*_when_execute_then_renders_*` (3×, `markdown_action.rs`) | opens a browser |
| `given_bookmarks_when_write_as_json_then_creates_valid_file` (`infrastructure/json.rs`) | visual stdout check |

### CI

`.github/workflows/test.yml` runs `make test` on Ubuntu and macOS for pushes to `main` and
for pull requests. Scenario suites are not run in CI (embedding model download).

## Fixtures

| Script | Purpose |
|---|---|
| `scripts/test/lib/seed.sh <lsp\|hsearch> <db>` | fresh database: `bkmr create-db` + `bkmr load-json` of the named dataset; `BKMR_BIN` selects the binary |
| `scripts/test/lib/bkmr-dev` | runs bkmr with `-dd` against `$BKMR_DEV_DIR/test.db` (default `/tmp/bkmr-dev`), stderr → `lsp.log`; `BKMR_BIN` selects the binary |
| `scripts/test/lib/tty_run.py <line> <command…>` | runs a command on a pseudo-terminal and types one line, since bkmr prompts only on a terminal |
| `scripts/test/lsp_probe.py` | ad-hoc LSP client (uv script): `capabilities`, `complete <lang…> [--prefix]`, `list [lang]`, `get <id>` |

### Datasets

One JSON file per dataset in `bkmr/tests/resources/datasets/`, the single source for all
levels: `seed.sh` (L2, L3) and `TestDb::load_dataset` in `bkmr/tests/lsp` (L1). Format is
the `bkmr load-json` format (`url`, `title`, `description`, `tags`); each entry also carries
`group` and `why` documenting its purpose, which the importer ignores. Load one by hand:

```bash
bkmr create-db /tmp/x.db
BKMR_DB_URL=/tmp/x.db bkmr load-json --no-embed bkmr/tests/resources/datasets/lsp.json
```

| Dataset | Content | Used by |
|---|---|---|
| `lsp.json` | 63 bookmarks: 7 exercising language filtering (aliases, exact tag match, non-snippets, universal), a `Render counter` template with a `shell` filter, 55 python fillers exceeding `max_completions` (50); loaded without embeddings | `make test-env`; [Completion sessions](#completion-sessions-isincomplete-and-template-rendering) — its table is asserted by `given_lsp_dataset_when_completing_then_matches_documented_table` |
| `hsearch.json` | 13 bookmarks in 5 groups for hybrid search; descriptions frozen from the pages they link to (no network); embeds (model download on first use) | `make test-scenarios`; [hsearch dataset](#hsearch-dataset) |

All fixtures default to the repo debug build; set `BKMR_BIN` to another binary to compare
against a released version. Check that it really is a release with `ls -l`: an `install-debug`
symlink points at the debug build.

## L2 — Scenario suites

### hsearch

```bash
make test-scenarios                        # setup + 17 automated checks
bash scripts/test/hsearch/cleanup.sh       # remove test databases
```

`setup.sh` (re)creates `/tmp/bkmr_hsearch_test.db`; `verify.sh` checks result presence,
`rrf_score` in JSON, ordering, tag filter, empty filter, exact and semantic mode, limit, piped
output, the list and prompt on a terminal, and `search` regression. For the manual test cases see [hsearch TC catalogue](#hsearch-tc-catalogue).

## L3 — Manual procedures

### Editor integration (LSP)

```bash
make test-env        # build, seed /tmp/bkmr-dev (dataset: lsp), print launch lines
```

`/tmp/bkmr-dev/bin/bkmr` is a symlink to the `bkmr-dev` wrapper: editors started with it use
the local build and the throwaway database, and every server message lands in
`/tmp/bkmr-dev/lsp.log`. Your real database is never touched.

**Expected completion** (empty line, manual invoke):

| Buffer | Expected items | Must NOT appear | Checks |
|---|---|---|---|
| `t.rs` | Rust println, Render counter, Universal TODO | Not a snippet (tag `snip`, no `_snip_`), RA clippy setting (tag `rust-analyzer`) | exact tag matching |
| `t.js` | JS alias log (`js`), JS full-name error (`javascript`), Universal TODO | – | language aliases |
| `t.sh` | Bash echo (`bash`), Universal TODO | – | shell aliases |
| `t.py` | 50 of Py filler 01–55 + Universal TODO (truncated) | – | `max_completions` limit, see [Completion sessions](#completion-sessions-isincomplete-and-template-rendering) |
| `listSnippets javascript` | JS alias log, JS full-name error | Universal TODO | shared alias table |

`scripts/test/lsp_probe.py --bin /tmp/bkmr-dev/bin/bkmr complete rust javascript shellscript python`
prints the same table without an editor.

**Before/after comparison:** run the same steps with `BKMR_BIN` (nvim) or Binary Path (IntelliJ)
pointing to a released binary.

#### Neovim (bkmr-nvim)

1. `cd /tmp/bkmr-dev/proj && PATH=/tmp/bkmr-dev/bin:$PATH nvim t.rs`
   — bkmr-nvim's default `lsp.cmd = {"bkmr","lsp"}` resolves to the wrapper. If your
   `setup{}` sets an absolute `lsp.cmd`, temporarily use `{ "/tmp/bkmr-dev/bin/bkmr", "lsp" }`.
2. `:checkhealth vim.lsp` (or `:LspInfo`) → `bkmr_lsp` attached to the buffer.
3. Insert mode on an empty line: `<C-Space>` (nvim-cmp / blink.cmp) or `<C-x><C-o>` →
   compare with the table. Repeat with `:e t.js` and `:e t.sh`.
4. `:BkmrEdit javascript` → both JS snippets listed.
5. `grep -E "Document opened|Returning .* completion items|ERROR" /tmp/bkmr-dev/lsp.log`
   — `Document opened: … (language: X)` shows the languageId nvim sent.
6. Snippet expansion: accept an item, type into `${1}`, `<Tab>` to the next stop
   (requires snippet engine and select-mode mappings, see wiki Editor-Integration).

A filetype missing from bkmr-nvim's `lsp.filetypes` means the server never attaches; use
`lsp.extra_filetypes` to add one.

#### IntelliJ (bkmr-intellij-plugin)

Use the plugin's sandbox IDE; it keeps its own settings under `build/idea-sandbox/`.

1. `cd bkmr-intellij-plugin && make test-ide`
2. Open `/tmp/bkmr-dev/proj` as a project (scratch files get no completion).
3. Settings → Tools → bkmr: enable LSP Integration; Binary Path = `/tmp/bkmr-dev/bin/bkmr`
   (must be absolute and executable).
4. Close and reopen `t.rs` — the server starts on file open.
5. `Ctrl+Space` on an empty line → compare with the table; repeat for `t.js`, `t.sh`.
6. `grep "Document opened" /tmp/bkmr-dev/lsp.log` — check which languageId the IDE sends.
   If it is not `rust` / `javascript` / `shellscript`-like, only Universal TODO can match:
   that is a plugin-side mapping gap, not a server regression.
7. IDE-side logs: `make log-plugin-raw` in the plugin repo. The plugin's "Debug Logging"
   setting sets `RUST_LOG`, which the bkmr binary ignores; server logs come only from the
   wrapper's `-dd`.

Cleanup: `rm -rf /tmp/bkmr-dev`; reset Binary Path in the sandbox IDE.

#### Completion sessions (isIncomplete and template rendering)

A completion list is marked `isIncomplete` only when it was truncated at `max_completions` (50).

| languageId | Items | `isIncomplete` |
|---|---|---|
| `rust` | Render counter, Rust println, Universal TODO | false |
| `javascript` | JS alias log, JS full-name error, Universal TODO | false |
| `shellscript` | Bash echo, Universal TODO | false |
| `python` | 50 (truncated from 56) | true |

`given_lsp_dataset_when_completing_then_matches_documented_table` asserts this table. To print it
yourself: `scripts/test/lsp_probe.py --bin /tmp/bkmr-dev/bin/bkmr complete rust python javascript shellscript`.

### hsearch TC catalogue

Setup: `bash scripts/test/hsearch/setup.sh && export BKMR_DB_URL=/tmp/bkmr_hsearch_test.db`

#### hsearch dataset

| Group | IDs | Purpose | Tags |
|-------|-----|---------|------|
| A: FTS-only | 1-3 | Exact strings, port numbers — no semantic match | mixed |
| B: Semantic-only | 4-6 | Related concepts, different wording — no exact FTS hit | kubernetes, containers |
| C: Both engines | 7-8 | Match FTS + semantic — boosted via RRF | kubernetes, procedure |
| D: Tag testing | 9-11 | Various tags for filter testing | procedure, _snip_ |
| E: Non-URL content | 12-13 | Shell command / SQL snippet | kubernetes, _shell_, _snip_ |

| TC | Command | Expected |
|---|---|---|
| 01 Basic hybrid | `bkmr hsearch "kubernetes health check" --np` | ordered by RRF score; ID 12 (verbatim "kubernetes health check") first, then group C (IDs 7, 8); group B/E also appear |
| 02 RRF boosting | `bkmr hsearch "kubernetes health check" --json --np \| python3 -c "import json,sys; [print(r['id'], round(r['rrf_score'],6), r['title'][:60]) for r in json.load(sys.stdin)[:5]]"` | top results ~2× the score of single-engine matches |
| 03 FTS boosted by semantic | `bkmr hsearch "port 8443 TLS" --np` | ID 1 first with ~2× score; others lower (semantic-only); `--mode exact` isolates the FTS hit |
| 04 Semantic-only | `bkmr hsearch "container application isolation" --np` | Docker/Kubernetes security entries appear without verbatim match |
| 05 Tag filter (all) | `bkmr hsearch "kubernetes" --tags procedure --json --np` | exactly the 4 entries tagged `procedure` |
| 06 Tag filter (exclude) | `bkmr hsearch "kubernetes" --Tags _snip_ --np` | no `_snip_` results; other kubernetes entries remain |
| 07 Filter excludes all | `bkmr hsearch "kubernetes" --tags nonexistenttag --np` | "No bookmarks found", clean exit |
| 08 Exact mode | `time bkmr hsearch "iptables" --mode exact --np` vs `--mode hybrid` | exact noticeably faster; both return the iptables entry |
| 09 No embeddings | `D=/tmp/bkmr_hsearch_noembeddings.db; rm -f $D; BKMR_DB_URL=$D bkmr create-db $D --pre-fill; BKMR_DB_URL=$D bkmr hsearch "rust" --np` | FTS-only results, no error |
| 10 JSON `rrf_score` | `bkmr hsearch "deployment" --json --np` | every result has float `rrf_score`, sorted descending |
| 11 Piped output | `bkmr hsearch "kubernetes" --np 2>/dev/null \| head -3` | tab-separated `id title url rrf_score`, no color codes |
| 12 Limit | `bkmr hsearch "kubernetes" --limit 2 --json --np` | exactly 2 results |
| 13 `search` regression | `bkmr search kubernetes --np`; `bkmr search --tags procedure --np` | ordered by ID ascending, tag filter works, format unchanged |
| 14 Over-fetching quality | `bkmr hsearch "deployment automation" --limit 3 --json --np` | cross-engine boosted results in top 3 |

`verify.sh` automates TC-05, 07, 10 and 12. It covers three more only in part: TC-08 checks that
exact mode returns results, not its speed; TC-11 checks for tab-separated output, not the columns
or the absence of color; TC-13 checks for an ID list, not ordering or the tag filter.

### Image notes TC catalogue

Images stored with `bkmr blob put` and referenced from markdown notes as `bkmr-blob:<sha256>`
(design: wiki [Images in Notes](https://github.com/sysid/bkmr/wiki/Content-Types#images-in-notes)).
L1 covers each case below except the browser checks (marked 👁); this catalogue walks the whole
feature once by hand, in order: later cases use the shell variables and notes of earlier ones.
macOS (`sips`); needs `jq`, `sqlite3`, `uv`.

Setup, from the repo root, in one shell. The local build comes first on `PATH`, and
`BKMR_DB_URL` points at a throwaway database, so your real one is never touched:

```bash
set +H    # no history expansion: "![x](…)" below fails as "event not found"; zsh: setopt no_bang_hist
cargo build --manifest-path bkmr/Cargo.toml
export PATH="$PWD/bkmr/target/debug:$PATH" T=$(mktemp -d)
export BKMR_DB_URL="$T/img.db"
bkmr create-db "$BKMR_DB_URL"
cp docs/bkmr-logo.png "$T/a.png"                                  # 20 KB PNG
sips -s format jpeg docs/bkmr-logo.png --out "$T/b.jpg" >/dev/null  # 15 KB JPEG, a second image
sips -Z 64 docs/bkmr-logo.png --out "$T/c.png" >/dev/null           # 3 KB PNG, a third image
cp docs/bkmr-info.jpg "$T/big.jpg"                                # 116 KB JPEG: over the default limit
printf '<svg xmlns="http://www.w3.org/2000/svg"/>' > "$T/x.svg"
Z=$(printf '%064d' 0)                                             # a sha that is never stored
nid() { bkmr search --np --json "" | jq -r --arg t "$1" '.[] | select(.title==$t) | .id'; }
```

**Store and read** (FR-001 … FR-005, FR-015, FR-016)

| TC | Command | Expected |
|---|---|---|
| IMG-01 put file | `a=$(bkmr blob put "$T/a.png"); echo "$a"; shasum -a 256 "$T/a.png"` | one line `bkmr-blob:<64 hex>`; the hex equals the `shasum` |
| IMG-02 put stdin, again | `bkmr blob put - < "$T/a.png"; sqlite3 "$BKMR_DB_URL" 'select count(*) from blobs'` | the same reference as IMG-01; count `1` |
| IMG-03 get | `bkmr blob get "$a" \| cmp - "$T/a.png" && bkmr blob get "${a#bkmr-blob:}" \| cmp - "$T/a.png" && echo same` | `same`: bytes unchanged, by reference and by bare sha |
| IMG-04 SVG refused | `bkmr blob put "$T/x.svg"; echo "exit=$?"` | stderr names PNG, JPEG, GIF or WebP; stdout empty; `exit=1`; blob count still `1` |
| IMG-05 over limit | `bkmr blob put "$T/big.jpg"; echo "exit=$?"` | stderr names 116465 bytes and the limit 65536; `exit=1` |
| IMG-06 raised limit | `printf '[blobs]\nmax_size = 131072\n' > "$T/big.toml"; bkmr --config "$T/big.toml" blob put "$T/big.jpg"` | a reference; `--config` replaces your config.toml, `BKMR_DB_URL` still applies |
| IMG-07 mistyped key | `printf '[blobs]\nmax_sise = 1\n' > "$T/bad.toml"; bkmr --config "$T/bad.toml" blob get "$a"; echo "exit=$?"` | error names `max_sise`; `exit=64` |
| IMG-08 unknown sha | `bkmr blob get "$Z"; echo "exit=$?"` | stderr names the sha; stdout empty; `exit=1` |
| IMG-09 not a sha | `bkmr blob get ABC; echo "exit=$?"` | stderr names `'ABC'`; `exit=1` |
| IMG-10 defaults | `bkmr --generate-config \| grep -A1 '^\[blobs\]'; bkmr blob put --help \| tail -4` | `max_size = 65536`; help ends with the exit codes 0, 1, 64 |
| IMG-10a list | `bkmr blob put "$T/c.png" >/dev/null; bkmr blob list; wc -c < "$T/a.png"; bkmr blob list \| head -1 \| cut -f4` | one tab-separated line per image (bytes, MIME type, UTC time, sha), largest first; the bytes of `a` equal `wc -c`; the last command prints one sha and no error |

**Notes and `open`** (FR-006, FR-007)

| TC | Command | Expected |
|---|---|---|
| IMG-11 note with two images and a repeat | `b=$(bkmr blob put "$T/b.jpg"); bkmr add "$(printf '## Logo\n![a](%s)\n## JPEG\n![b](%s)\n\nagain: ![a](%s)' "$a" "$b" "$a")" imgtest --title Two -t md --no-web; bkmr open "$(nid Two)"` | 👁 browser: logo under *Logo*, JPEG under *JPEG*, logo again at the end |
| IMG-12 files beside the page | `ls "$(ls -td "${TMPDIR:-/tmp}"/bkmr-markdown-* \| head -1)"` | `Two.html`, `<sha a>.png`, `<sha b>.jpg`: one file per image, though `a` is referenced twice |
| IMG-13 unknown reference refused | `bkmr add "![x](bkmr-blob:$Z)" imgtest --title Bad -t md --no-web; echo "exit=$?"; nid Bad` | stderr names the sha; `exit=1`; `nid` prints nothing |
| IMG-14 edit refused | `bkmr edit "$(nid Two)"`, replace the sha of `a` by `$Z`'s value (64 zeros), save | the save fails naming the sha; `bkmr show "$(nid Two)"` still has `a` |
| IMG-15 `open --file` | `printf '# File\n![a](%s)\n' "$a" > "$T/n.md"; bkmr open --file "$T/n.md"` | 👁 the logo shows |
| IMG-16 image missing at open | `sqlite3 "$BKMR_DB_URL" "delete from blobs where sha256='${b#bkmr-blob:}'"; bkmr open "$(nid Two)"` | 👁 the page opens; the JPEG's place shows its alt text `b`; stderr warns naming the sha. Repair: `bkmr blob put "$T/b.jpg"` |
| IMG-17 search by sha | `bkmr search --np "${a#bkmr-blob:}"` | finds `Two`: full-text search keeps the sha (embeddings leave it out, L1 only) |

**Lifecycle** (FR-008 … FR-010)

| TC | Command | Expected |
|---|---|---|
| IMG-18 plain delete keeps it | `c=$(bkmr blob put "$T/c.png"); bkmr add "![c]($c)" imgtest --title Cee -t md --no-web; id=$(nid Cee); bkmr delete --yes "$id"; bkmr blob get "$c" \| cmp - "$T/c.png" && echo kept` | `kept`: the saved delete state still references it |
| IMG-19 undo brings it back | `bkmr history "$id"`, then `bkmr restore <history-id from the first column>`; `bkmr open "$id"` | `Cee` is back under its ID; 👁 the image shows |
| IMG-20 purge removes it | `bkmr delete --force "$id"` (answer `y`); `bkmr blob get "$c"; echo "exit=$?"` | `exit=1`: gone with its last reference |
| IMG-21 bytes scrubbed | `uv run --no-project python -c 'import sys,pathlib as p; P=lambda f: (lambda d: d[d.index(b"IDAT")+8:][:32])(p.Path(f).read_bytes()); db=b"".join(f.read_bytes() for f in p.Path(sys.argv[3]).glob("img.db*")); print("purged c:", P(sys.argv[1]) in db, " stored a:", P(sys.argv[2]) in db)' "$T/c.png" "$T/a.png" "$T"` | `purged c: False  stored a: True`: no pixel data of `c` left in the database or its `-wal`; `a` is the control that the probe finds stored images. (Probe inside IDAT: the header bytes are shared metadata that `a` also has) |
| IMG-22 shared image survives | `bkmr add "shared ![a]($a)" imgtest --title Shared -t md --no-web; bkmr delete --force "$(nid Shared)"` (answer `y`); `bkmr blob get "$a" \| cmp - "$T/a.png" && echo kept` | `kept`: `Two` still references `a` |
| IMG-23 edit with no history | `printf '[history.retention]\n_md_ = 0\n' > "$T/ret0.toml"; bkmr add "![c]($(bkmr blob put "$T/c.png"))" imgtest --title Dee -t md --no-web; bkmr --config "$T/ret0.toml" update --url 'no image' "$(nid Dee)"; bkmr blob get "$c"; echo "exit=$?"` | `exit=1`: no saved state keeps it |
| IMG-24 orphan from a bare put | `bkmr blob put "$T/c.png"; bkmr add x imgtest --title Tmp --no-web; bkmr delete --yes "$(nid Tmp)"; bkmr blob get "$c" >/dev/null; echo "exit=$?"`, then age it by two days and delete again: `sqlite3 "$BKMR_DB_URL" "update blobs set created_at = datetime('now','-2 days') where sha256 = '${c#bkmr-blob:}'"; bkmr add y imgtest --title Tmp2 --no-web; bkmr delete --yes "$(nid Tmp2)"; bkmr blob get "$c"; echo "exit=$?"` | first `exit=0`: an image no note uses yet is kept for a day; then `exit=1`: removed by the next write that deletes something |

**Backup and restore** (FR-012 … FR-014, FR-006)

| TC | Command | Expected |
|---|---|---|
| IMG-25 no bytes by default | `bkmr search --json --np "" \| grep -c '"blobs"'` | `0` |
| IMG-26 `--blobs` | `bkmr search --json --blobs --np "" > "$T/full.json"; jq '.[] \| {title, n: (.blobs \| length)}' "$T/full.json"` | `Two` has 2 (each image once), every other entry 0; `jq -r '.[] \| select(.title=="Two") \| .blobs[0].data' "$T/full.json" \| base64 -d \| cmp - "$T/a.png"` is silent |
| IMG-27 `--blobs` alone | `bkmr search --blobs --np ""; echo "exit=$?"` | names the missing `--json`; `exit=64` |
| IMG-28 round trip | `bkmr search --json --np "" > "$T/plain.json"`; `id=$(nid Two); bkmr delete --force "$id"` (answer `y`); `bkmr restore --from "$T/full.json"` (answer `y`) | plan lists `Two` as `deleted`; it returns under its ID; `bkmr blob get "$a" \| cmp - "$T/a.png"` silent; 👁 `bkmr open "$id"` shows both images |
| IMG-29 backup without images | `bkmr delete --force "$id"` (answer `y`); `bkmr restore --from "$T/plain.json" --dry-run`; `bkmr restore --from "$T/plain.json" --dry-run --json \| jq '.[] \| select(.state=="missing-images")'`; `bkmr restore --from "$T/plain.json" --ids "$id" --yes; echo "exit=$?"` | plan: `missing-images` with *made without --blobs?*; JSON names both shas, `"damaged": false`; `exit=1`, `Two` stays deleted |
| IMG-30 damaged backup | `jq '(.[] \| select(.title=="Two") \| .blobs[0].data) \|= "iVBORw0KGgo="' "$T/full.json" > "$T/bad.json"; bkmr restore --from "$T/bad.json" --dry-run` | `Two` is `missing-images` with *the backup was changed*; `bkmr blob get "$a"; echo "exit=$?"` gives `exit=1` (nothing stored) |
| IMG-31 lowered limit (B2) | `printf '[blobs]\nmax_size = 100\n' > "$T/small.toml"; bkmr --config "$T/small.toml" restore --from "$T/full.json" --yes` | `Two` restored though its images exceed 100 bytes; `bkmr blob get "$a" \| cmp - "$T/a.png"` silent |

**Import** (FR-006 through `import-files`)

| TC | Command | Expected |
|---|---|---|
| IMG-32 one bad file | `mkdir "$T/notes"; printf -- '---\nname: ok\ntype: _md_\n---\nfine\n' > "$T/notes/a.md"; printf -- '---\nname: bad\ntype: _md_\n---\n![x](bkmr-blob:%s)\n' "$Z" > "$T/notes/b.md"; bkmr import-files "$T/notes" --dry-run; echo "exit=$?"; bkmr import-files "$T/notes"; echo "exit=$?"; nid ok` | both runs name the sha and give `exit=1`; `nid ok` prints nothing: no file was imported. Control: `mkdir "$T/good"; cp "$T/notes/a.md" "$T/good/"; bkmr import-files "$T/good"; nid ok` prints an ID |

Clean up: `rm -r "$T" "${TMPDIR:-/tmp}"/bkmr-markdown-*`.

## Debug logging

The binary's log level comes only from `-d` (info), `-dd` (debug), `-ddd` (trace) — one
global level, no per-module filter. **The binary ignores `RUST_LOG`**; it is honoured only
under `cargo test`. Logs go to stderr; stdout is reserved for command output and, for
`bkmr lsp`, the LSP protocol (enforced by `tests/lsp`).

```bash
bkmr -dd search "test" 2>/tmp/bkmr-debug.log
bkmr -dd lsp 2>/tmp/bkmr-lsp.log            # or use the bkmr-dev wrapper
```

LSP log lines worth grepping: `Document opened: <uri> (language: <id>)`,
`Returning N completion items`, `Failed to get completions`, `Template interpolation failed`.
