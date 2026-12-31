# Contributing to bkmr

Bug fixes and improvements are welcome. For a significant change, open an
[issue](https://github.com/sysid/bkmr/issues) first so we can agree on the approach. Please be
respectful to other contributors and users.

## Setup

You need stable Rust. SQLite is bundled.

```bash
git clone https://github.com/<your-account>/bkmr.git   # your fork
cd bkmr
cargo build --manifest-path bkmr/Cargo.toml             # the manifest is in bkmr/, not the root
make test                                               # single-threaded; see TESTING.md
```

## Making a change

1. Branch from `main`, e.g. `feat/<name>` or `fix/<name>`.
2. Write a failing test first, then the code. See [TESTING.md](TESTING.md) for test conventions.
3. Before opening the pull request, run:

   ```bash
   make format
   make lint
   make test
   ```
4. Update the README and [wiki](https://github.com/sysid/bkmr/wiki) if behaviour changes.
5. In the pull request, describe the change and link related issues.

## Where things go

The code uses a layered architecture. Dependencies point inward:

| Directory (`bkmr/src/`) | Holds | May depend on |
|---|---|---|
| `domain` | Entities, business rules, repository traits | nothing |
| `application` | Services and use cases | `domain` |
| `infrastructure` | SQLite, embeddings, clipboard, HTTP | implements `domain` traits |
| `cli`, `lsp` | Command line and editor entry points | `application` services |

The binding rules are under "Architectural Invariants" in [AGENTS.md](AGENTS.md). For errors and
exit codes, see [ERROR_HANDLING.md](ERROR_HANDLING.md). For architecture and build details, see
the wiki's [Development](https://github.com/sysid/bkmr/wiki/Development) page.

## Releases (maintainers)

Versions follow [Semantic Versioning](https://semver.org/). A release takes two commands with a
merge in between:

```text
make bump-patch   # or bump-minor, bump-major: opens the PR release/vX.Y.Z
  (merge the PR, wait for Test on main)
make release      # tags the merge commit and creates the GitHub release
```

- `make bump-*` updates `VERSION`, `pyproject.toml`, `bkmr/Cargo.toml` and `bkmr/Cargo.lock` in one
  commit on top of the current `main`. It creates no tag. The PR description lists the changes that
  the release will contain.
- `make release` is visible to everyone and cannot be taken back: the tag publishes the wheels to
  PyPI and then the crate to crates.io, and Homebrew picks up the GitHub release. It therefore
  refuses unless Test is green on the merge commit. **Never push a `v*` tag by hand.**
- `make upload` publishes the crate by hand, for when the workflow's `Publish crate` job cannot. It
  publishes only the tagged commit. If `main` is already ahead, it says how to get there.

### When Test is not green

GitHub often has no free macOS runner. Test is then red although the code is fine; the run says
"The job was not acquired by Runner". Look at the run that `make release` prints, then either re-run
it or release anyway:

```bash
gh run rerun <run-id> --failed
make release SKIP_CHECK=1
```

Before you skip the check, run what CI could not, on the merge commit and on a Mac: `make test` and
`cargo build --release --locked --manifest-path bkmr/Cargo.toml`. The PyPI upload needs a macOS
runner too; if its workflow fails for the same reason, re-run its failed jobs later.

### Setup

You need `bump-my-version`, `gh` and, for `make upload`, Cargo's keychain login. No token has to be
exported; the Makefile ignores `GITHUB_TOKEN`, `GH_TOKEN` and `CARGO_REGISTRY_TOKEN`.

- GitHub: `gh auth login` stores its token in the system keychain.
- crates.io, once per crate: in the crate's settings, add a GitHub trusted publisher with owner
  `sysid`, repository `bkmr`, workflow `release_wheels.yml` and no environment. The `Publish crate`
  job then needs no stored token.
- `make upload` only: add this to `~/.cargo/config.toml`, then run `cargo login` and paste the
  token at the prompt. On Linux, use `cargo:libsecret`.

  ```toml
  [registry]
  global-credential-providers = ["cargo:macos-keychain"]
  ```

  This applies to all your crates: Cargo then ignores an exported `CARGO_REGISTRY_TOKEN`.

### Release candidates (optional)

To try a version before Homebrew picks it up, release a candidate `X.Y.Z-rc.N` first:

```text
make rc-minor     8.11.3      → 8.12.0-rc.1   or rc-patch, rc-major
  (merge, make release, try it; fix on main)
make bump-rc      8.12.0-rc.1 → 8.12.0-rc.2
  (merge, make release)
make bump-final   8.12.0-rc.2 → 8.12.0        the final version
  (merge, make release)
```

Each step is a release PR followed by `make release`, as above. A version containing `-` is
released as a GitHub pre-release, never as "Latest", so homebrew-core stays on the last final
version. The tag still publishes wheels to PyPI as a pre-release (`8.12.0rc1`), which pip and uv
skip unless asked: `uv tool install --prerelease=allow bkmr==8.12.0rc1`. The workflow skips
the crate for candidates and `make upload` refuses them, so they never reach crates.io.

An RC trials the static-onnxruntime builds (PyPI wheel, `make all`), not Homebrew's build with
`system-ort`. Check that one locally with
`cargo build --release --no-default-features --features system-ort --manifest-path bkmr/Cargo.toml`.

The targets refuse what does not fit the current version: `bump-*` and `rc-*` on a candidate,
`bump-rc` and `bump-final` on a final version. The tests are in `scripts/test/release/release.bats`
(`make test-scripts`).
