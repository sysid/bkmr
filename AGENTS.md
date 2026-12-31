# bkmr
Rust CLI + built-in LSP server for knowledge management (bookmarks, snippets, shell commands,
markdown, text) with FTS5 + local semantic search; Clean Architecture with explicit dependency
injection.

## Setup
- The Cargo manifest is in `bkmr/`, NOT the repo root. Run cargo from `bkmr/` or pass `--manifest-path bkmr/Cargo.toml`.
- DB-accessing code and tests require `BKMR_DB_URL` to point at a SQLite file (tests use `../db/bkmr.db`).

## Commands
- `make test` — full suite incl. LSP; sets `BKMR_DB_URL` and forces single-threaded. Use this before reporting success.
- Single test: `env RUST_LOG=error BKMR_DB_URL=../db/bkmr.db cargo test --manifest-path bkmr/Cargo.toml <name> -- --test-threads=1 --nocapture`
- `make lint` (clippy --fix + cargo fix), `make format` (cargo fmt).
- `make bump-patch|minor|major`, `make rc-patch|minor|major`, `make bump-rc` and `make bump-final` push a branch and open a release PR; `make release` tags its merge commit, which publishes to PyPI, crates.io (final versions only) and Homebrew; `make upload` is the manual fallback for crates.io — never run them unasked. Never push a `v*` tag by hand.
- `TESTING.md` is the single source for testing (levels, fixtures, scenario suites, manual editor tests); link to it, don't repeat it.
- Helper scripts live in `scripts/` (`tools/` for users, `test/` for developers) and follow `scripts/README.md`: shareable (no personal paths or names), one test file per tool, `make test-scripts`.

## Architectural Invariants
- **Layered dependency direction**: Domain has zero external deps; Application depends only on Domain traits; Infrastructure implements Domain traits; CLI and LSP depend on Application services. Never invert these arrows.
- **Single composition root**: All service wiring happens in `main.rs` / `ServiceContainer`. Services take dependencies as `Arc<dyn Trait>` constructor params. No global state, no factory or service-locator methods.
- **Explicit settings**: Pass `Settings` down as parameters; NEVER call `Settings::default()` inside a service.
- **Single-threaded DB tests**: Tests share one SQLite file, so they MUST run with `--test-threads=1` and `BKMR_DB_URL` set, or they fail with lock errors. `make test` enforces both.
- **Layered error hierarchy**: Errors use `thiserror` enums per layer with `DomainResult<T>` / `ApplicationResult<T>` aliases; do not collapse them into a single catch-all error type. See `ERROR_HANDLING.md` before adding error types.

## Strict Antipatterns
- NEVER use `ServiceContainer::new()` in tests — use `TestServiceContainer::new()`.
- NEVER expose concrete service or repository types across layers — always `Arc<dyn Trait>`.
- NEVER run `cargo test` without `--test-threads=1`.

## Gotchas
- File-import content is stored in the `url` column, not `description`.
- Embeddings live in the sqlite-vec `vec_bookmarks` virtual table, NOT `bookmarks.embedding`. Regenerate with `bkmr backfill --force`; remove stale vectors without re-embedding with `bkmr backfill --prune`.
- `build.rs` links clang's compiler-rt into macOS builds with the static onnxruntime (default features). Its CoreML provider needs `___isPlatformVersionAtLeast`, which LTO strips from std, so without it `cargo build --release` fails to link while debug builds and `system-ort` (Homebrew) builds work.
- `FastEmbedEmbedding::init_options` pins ONNX Runtime to `AutoDevicePolicy::PreferCPU`. Without it, ort's default `MaxEfficiency` registers CoreML on macOS, and every CLI call that embeds pays its startup cost (semantic search ~0.4s → ~4.5s since fastembed 7.8 / ort rc.15). Results are identical on CPU.
- Two SQLite connections hit the same file: a Diesel r2d2 pool (CRUD) and one mutex-guarded rusqlite connection (sqlite-vec). WAL is set once in `init_pool()`; `busy_timeout` is per-connection. Keep pragmas consistent when adding connections.
- DB-independent commands (`--generate-config`, `completion`, `create-db`) are routed before `ServiceContainer` creation in `main.rs` and must not require a database.
- Tag filter flags are easy to misread: `-t` must have ALL, `-T` exclude if has ALL, `-n` must have ANY, `-N` exclude if has ANY.
- Test function naming convention: `given_X_when_Y_then_Z()`.
- Bookmark IDs are never given out twice (`AUTOINCREMENT`), because `bookmark_history` refers to them. `restore` of a deleted memory inserts it again under its old ID, the only write with an explicit ID.
- Only `mark_verified` sets `verified_at`: `DbBookmarkChanges` and `NewBookmark` leave it out on purpose, so no update or import can claim a check. The trigger `bookmarks_verified_au` clears it when `URL` or `metadata` (title) changes, so a stamp always refers to the current text; tag and description writes keep it. A restored deleted memory has no stamp, and its age counts from the restore, because `created_ts` starts anew.
- Plain single-statement writes (`update`, `record_access`, `mark_verified`) honour `busy_timeout`. Use `immediate_transaction` as soon as a write runs inside a transaction: a deferred one holds the read snapshot left by connecting the FTS5 vtab and fails at once with `database is locked`.
- Images (`blobs` table) are referenced from content as `bkmr-blob:<sha256>`, only in the `URL` column. `SqliteBookmarkRepository` checks the references on every content write (`add`, `update`, `reinsert`) and deletes unreferenced blobs in the same transaction wherever a bookmark or saved state is removed. Services only check up front where a command writes many bookmarks (`import-files`, `load-json`, `restore --from`), so it fails before the first write. Saved states keep their images alive, so undo works. Collection deletes at once what the removed rows referenced; a blob no row has referenced yet (`blob put` before its note) survives a day (`created_at`). Stored file-backed `_md_` bookmarks do not resolve references, since only the `URL` column keeps a blob alive; `open --file` (a bookmark without ID, never stored) does.
- A purge must end in `BookmarkRepository::scrub`, which is safe to rerun: deleted text stays in FTS segments, freed pages and the WAL until then.
- Migration `2026-11-07-100000_add_bookmark_history` recreates `bookmarks_fts` with `id UNINDEXED`. A numeric full-text query no longer matches a bookmark ID; an indexed `id` left stale entries that made such a search fail with "database disk image is malformed".
- Exit codes are a tested contract: `CliError::exit_code()` decides them, and `ERROR_HANDLING.md` has the table. Use `InvalidInput` only for errors the user fixes by changing arguments.
- An unreadable or invalid config file is fatal in `main.rs` (exit 64), since falling back to defaults would open another database. Only `--generate-config` bypasses this.
- Print fatal errors with `print_error` in `main.rs`, not `.red()`: crossterm's opt-out still writes an empty escape sequence, which ends up in LSP client logs.
- `embeddable` is decided by `[embeddings.policy]` in `BookmarkServiceImpl`: pass `None` to `add_bookmark` and friends unless the user made an explicit request, never a hardcoded `true`. A policy change does not touch existing rows, except that `always` applies on their next write.

## Domain glossary
- `_snip_`, `_shell_`, `_md_`, `_env_`, `_imported_`, `_mem_` — known system tags marking content type; a bookmark has at most one, validated in the domain setters, `BookmarkBuilder` and the repository's `add`/`update`. `record_access` skips the check so existing violating rows stay openable. Unknown `_x_` tags are allowed and don't count toward that limit.
- `hsearch` — hybrid search fusing FTS5 and semantic vectors via Reciprocal Rank Fusion.
- access — recorded when one explicitly chosen bookmark's content starts being delivered (open, execute, copy, print, show details), via `ActionService::record_access`. Listing results and changing data are not accesses. See the wiki's Basic-Usage for the table.

## Other Instructions
- Follow TDD, and keep README and the GitHub wiki in sync with behavior changes.
