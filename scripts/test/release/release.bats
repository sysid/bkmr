#!/usr/bin/env bats
# Release targets of the root Makefile: bump-*, rc-*, bump-rc, release, create-release, upload.
# Each test runs make in a throwaway repo built from the working-tree copies of the release files.
# Its origin is a local bare repo, and gh and cargo are fakes first on PATH, so nothing is pushed,
# released or published for real.
# Requires bump-my-version (uv tool install bump-my-version) and perl.

bats_require_minimum_version 1.5.0   # run --separate-stderr

ROOT="$(cd "$BATS_TEST_DIRNAME/../../.." && pwd)"

setup() {
    command -v bump-my-version >/dev/null || skip "bump-my-version not installed: uv tool install bump-my-version"

    # The Makefile's app_root follows PROJ_DIR (set by direnv): it must not point at the real repo.
    unset PROJ_DIR
    export GITHUB_TOKEN=dummy CARGO_REGISTRY_TOKEN=dummy
    export FAKE_LOG="$BATS_TEST_TMPDIR/fake.log"
    : > "$FAKE_LOG"

    # Fakes for gh and cargo: record "<tool> <args>" and succeed.
    mkdir -p "$BATS_TEST_TMPDIR/bin"
    local tool
    for tool in gh cargo; do
        cat > "$BATS_TEST_TMPDIR/bin/$tool" <<'STUB'
#!/usr/bin/env bash
printf '%s %s\n' "$(basename "$0")" "$*" >> "$FAKE_LOG"
STUB
        chmod +x "$BATS_TEST_TMPDIR/bin/$tool"
    done
    PATH="$BATS_TEST_TMPDIR/bin:$PATH"

    REPO="$BATS_TEST_TMPDIR/repo"
    ORIGIN="$BATS_TEST_TMPDIR/origin.git"
}

# start_repo <version>: REPO with the release files at <version>, one commit, pushed to ORIGIN.
start_repo() {
    local version=$1 current seed="$BATS_TEST_TMPDIR/seed"
    current=$(cat "$ROOT/VERSION")

    mkdir -p "$seed/bkmr"
    cp "$ROOT/Makefile" "$ROOT/pyproject.toml" "$seed/"
    cp "$ROOT/bkmr/Cargo.toml" "$ROOT/bkmr/Cargo.lock" "$seed/bkmr/"
    printf '%s\n' "$version" > "$seed/VERSION"
    CUR="$current" NEW="$version" perl -pi -e \
        's/^(version|current_version) = "\Q$ENV{CUR}\E"/$1 = "$ENV{NEW}"/' \
        "$seed/pyproject.toml" "$seed/bkmr/Cargo.toml"
    CUR="$current" NEW="$version" perl -0pi -e \
        's/name = "bkmr"\nversion = "\Q$ENV{CUR}\E"/name = "bkmr"\nversion = "$ENV{NEW}"/' \
        "$seed/bkmr/Cargo.lock"

    git -C "$seed" init -q -b main
    git_identity "$seed"
    git -C "$seed" add .
    git -C "$seed" commit -q -m "start at $version"
    git clone -q --bare "$seed" "$ORIGIN"
    git clone -q "$ORIGIN" "$REPO"
    git_identity "$REPO"
}

# Local identity, no signing, no hooks: the user's global git config must not leak into the test.
git_identity() {
    git -C "$1" config user.name test
    git -C "$1" config user.email test@example.invalid
    git -C "$1" config commit.gpgsign false
    git -C "$1" config tag.gpgsign false
    git -C "$1" config core.hooksPath /dev/null
}

# The version as each of the four version files states it, one line each.
versions_in_files() {
    cat "$REPO/VERSION"
    sed -n 's/^current_version = "\(.*\)"/\1/p; s/^version = "\([0-9][^"]*\)"/\1/p' "$REPO/pyproject.toml"
    sed -n 's/^version = "\(.*\)"/\1/p' "$REPO/bkmr/Cargo.toml"
    grep -A1 '^name = "bkmr"$' "$REPO/bkmr/Cargo.lock" | sed -n 's/^version = "\(.*\)"/\1/p'
}

expect_version_everywhere() {
    local expected=$1 line
    while IFS= read -r line; do
        [ "$line" = "$expected" ] || { echo "expected $expected, found $line" >&2; return 1; }
    done < <(versions_in_files)
    [ "$(versions_in_files | wc -l)" -eq 5 ]
}

commits() { git -C "$REPO" rev-list --count HEAD; }
origin_tags() { git -C "$ORIGIN" tag -l; }
origin_head() { git -C "$ORIGIN" rev-parse main; }

# ---------------------------------------------------------------------------------------------
# Harness safety

@test "harness: gh and cargo are the fakes, origin is the local bare repo" {
    start_repo 8.11.3

    [ "$(command -v gh)" = "$BATS_TEST_TMPDIR/bin/gh" ]
    [ "$(command -v cargo)" = "$BATS_TEST_TMPDIR/bin/cargo" ]
    [ "$(git -C "$REPO" remote get-url origin)" = "$ORIGIN" ]
    [ -z "${PROJ_DIR:-}" ]
    expect_version_everywhere 8.11.3
}

# ---------------------------------------------------------------------------------------------
# bump-patch|minor|major on a final version: unchanged from before RCs (FR-002)

@test "bump-patch on 8.11.3 releases 8.11.4 as latest" {
    start_repo 8.11.3

    run make -C "$REPO" bump-patch

    [ "$status" -eq 0 ]
    expect_version_everywhere 8.11.4
    [ "$(commits)" -eq 2 ]
    [ "$(origin_tags)" = "v8.11.4" ]
    [ "$(origin_head)" = "$(git -C "$REPO" rev-parse HEAD)" ]
    [ "$(cat "$FAKE_LOG")" = "gh release create v8.11.4 --generate-notes --latest" ]
}

@test "bump-minor on 8.11.3 releases 8.12.0 as latest" {
    start_repo 8.11.3

    run make -C "$REPO" bump-minor

    [ "$status" -eq 0 ]
    expect_version_everywhere 8.12.0
    [ "$(commits)" -eq 2 ]
    [ "$(origin_tags)" = "v8.12.0" ]
    [ "$(cat "$FAKE_LOG")" = "gh release create v8.12.0 --generate-notes --latest" ]
}

@test "bump-major on 8.11.3 releases 9.0.0 as latest" {
    start_repo 8.11.3

    run make -C "$REPO" bump-major

    [ "$status" -eq 0 ]
    expect_version_everywhere 9.0.0
    [ "$(commits)" -eq 2 ]
    [ "$(origin_tags)" = "v9.0.0" ]
    [ "$(cat "$FAKE_LOG")" = "gh release create v9.0.0 --generate-notes --latest" ]
}

# ---------------------------------------------------------------------------------------------
# create-release: pre-release exactly when VERSION contains "-" (FR-008)

@test "create-release on 8.12.0-rc.1 creates a pre-release, never latest" {
    start_repo 8.12.0-rc.1

    run make -C "$REPO" create-release

    [ "$status" -eq 0 ]
    [ "$(cat "$FAKE_LOG")" = "gh release create v8.12.0-rc.1 --generate-notes --prerelease" ]
}

@test "create-release on 8.12.0 creates the latest release, no pre-release" {
    start_repo 8.12.0

    run make -C "$REPO" create-release

    [ "$status" -eq 0 ]
    [ "$(cat "$FAKE_LOG")" = "gh release create v8.12.0 --generate-notes --latest" ]
}

# ---------------------------------------------------------------------------------------------
# Release candidates: enter with rc-*, iterate with bump-rc, leave with release (FR-003..FR-005)

@test "rc-patch on 8.11.3 releases 8.11.4-rc.1 as pre-release" {
    start_repo 8.11.3

    run make -C "$REPO" rc-patch

    [ "$status" -eq 0 ]
    expect_version_everywhere 8.11.4-rc.1
    [ "$(commits)" -eq 2 ]
    [ "$(origin_tags)" = "v8.11.4-rc.1" ]
    [ "$(origin_head)" = "$(git -C "$REPO" rev-parse HEAD)" ]
    [ "$(cat "$FAKE_LOG")" = "gh release create v8.11.4-rc.1 --generate-notes --prerelease" ]
}

@test "rc-minor on 8.11.3 releases 8.12.0-rc.1 as pre-release" {
    start_repo 8.11.3

    run make -C "$REPO" rc-minor

    [ "$status" -eq 0 ]
    expect_version_everywhere 8.12.0-rc.1
    [ "$(commits)" -eq 2 ]
    [ "$(origin_tags)" = "v8.12.0-rc.1" ]
    [ "$(cat "$FAKE_LOG")" = "gh release create v8.12.0-rc.1 --generate-notes --prerelease" ]
}

@test "rc-major on 8.11.3 releases 9.0.0-rc.1 as pre-release" {
    start_repo 8.11.3

    run make -C "$REPO" rc-major

    [ "$status" -eq 0 ]
    expect_version_everywhere 9.0.0-rc.1
    [ "$(commits)" -eq 2 ]
    [ "$(origin_tags)" = "v9.0.0-rc.1" ]
    [ "$(cat "$FAKE_LOG")" = "gh release create v9.0.0-rc.1 --generate-notes --prerelease" ]
}

@test "bump-rc on 8.12.0-rc.1 releases 8.12.0-rc.2 as pre-release" {
    start_repo 8.12.0-rc.1

    run make -C "$REPO" bump-rc

    [ "$status" -eq 0 ]
    expect_version_everywhere 8.12.0-rc.2
    [ "$(commits)" -eq 2 ]
    [ "$(origin_tags)" = "v8.12.0-rc.2" ]
    [ "$(cat "$FAKE_LOG")" = "gh release create v8.12.0-rc.2 --generate-notes --prerelease" ]
}

@test "release on 8.12.0-rc.2 releases 8.12.0 as latest" {
    start_repo 8.12.0-rc.2

    run make -C "$REPO" release

    [ "$status" -eq 0 ]
    expect_version_everywhere 8.12.0
    [ "$(commits)" -eq 2 ]
    [ "$(origin_tags)" = "v8.12.0" ]
    [ "$(origin_head)" = "$(git -C "$REPO" rev-parse HEAD)" ]
    [ "$(cat "$FAKE_LOG")" = "gh release create v8.12.0 --generate-notes --latest" ]
}

@test "a full RC cycle: rc-minor, bump-rc, release" {
    start_repo 8.11.3

    make -C "$REPO" rc-minor
    make -C "$REPO" bump-rc
    make -C "$REPO" release

    expect_version_everywhere 8.12.0
    [ "$(commits)" -eq 4 ]
    [ "$(origin_tags | sort)" = "$(printf '%s\n' v8.12.0 v8.12.0-rc.1 v8.12.0-rc.2 | sort)" ]
    [ "$(sed -n 3p "$FAKE_LOG")" = "gh release create v8.12.0 --generate-notes --latest" ]
}

# ---------------------------------------------------------------------------------------------
# Guards: a target that does not fit VERSION refuses before anything changes (FR-006, FR-007).
# make exits 2 when a prerequisite fails; the guard's message is on stderr.

# Nothing changed: still the start commit at <version>, no tag, no release.
expect_untouched() {
    expect_version_everywhere "$1"
    [ "$(commits)" -eq 1 ]
    [ -z "$(origin_tags)" ]
    [ -z "$(git -C "$REPO" tag -l)" ]
    [ -z "$(cat "$FAKE_LOG")" ]
}

@test "bump-patch on a release candidate refuses and points to bump-rc and release" {
    start_repo 8.12.0-rc.1

    run --separate-stderr make -C "$REPO" bump-patch

    [ "$status" -ne 0 ]
    [[ "$stderr" == *"make bump-rc"* ]]
    [[ "$stderr" == *"make release"* ]]
    expect_untouched 8.12.0-rc.1
}

@test "bump-minor, bump-major and rc-patch|minor|major also refuse on a release candidate" {
    local target
    for target in bump-minor bump-major rc-patch rc-minor rc-major; do
        rm -rf "$REPO" "$ORIGIN" "$BATS_TEST_TMPDIR/seed"
        start_repo 8.12.0-rc.1

        run --separate-stderr make -C "$REPO" "$target"

        [ "$status" -ne 0 ] || { echo "$target did not refuse" >&2; return 1; }
        [[ "$stderr" == *"make bump-rc"* ]]
        expect_untouched 8.12.0-rc.1
    done
}

@test "bump-rc on a final version refuses and points to rc-patch|minor|major" {
    start_repo 8.11.3

    run --separate-stderr make -C "$REPO" bump-rc

    [ "$status" -ne 0 ]
    [[ "$stderr" == *"make rc-patch|rc-minor|rc-major"* ]]
    expect_untouched 8.11.3
}

@test "release on a final version refuses and points to bump-patch|minor|major" {
    start_repo 8.11.3

    run --separate-stderr make -C "$REPO" release

    [ "$status" -ne 0 ]
    [[ "$stderr" == *"make bump-patch|bump-minor|bump-major"* ]]
    expect_untouched 8.11.3
}

# ---------------------------------------------------------------------------------------------
# A failed step stops the recipe. GNU make >= 3.82 honours .ONESHELL and runs the whole recipe as
# one bash script: only .SHELLFLAGS' -e stops it after a failed line. make 3.81 (macOS) ignores
# .ONESHELL and stops anyway, so this test is red only under GNU make >= 3.82 without -e.

@test "bump-rc refused by bump-my-version on a dirty tree pushes and releases nothing" {
    start_repo 8.12.0-rc.1
    # An unpushed commit, so a push that should not happen is visible at origin.
    echo one > "$REPO/notes.txt"
    git -C "$REPO" add notes.txt
    git -C "$REPO" commit -q -m "unpushed"
    echo two > "$REPO/notes.txt"
    local origin_before
    origin_before=$(origin_head)

    run make -C "$REPO" bump-rc

    [ "$status" -ne 0 ]
    expect_version_everywhere 8.12.0-rc.1
    [ "$(origin_head)" = "$origin_before" ]
    [ -z "$(origin_tags)" ]
    [ -z "$(cat "$FAKE_LOG")" ]
}

# ---------------------------------------------------------------------------------------------
# upload: release candidates never reach crates.io (FR-010)

@test "upload on a release candidate refuses before cargo publish runs" {
    start_repo 8.12.0-rc.1

    run --separate-stderr make -C "$REPO" upload

    [ "$status" -ne 0 ]
    [[ "$stderr" == *"not published to crates.io"* ]]
    [ -z "$(cat "$FAKE_LOG")" ]
}

@test "upload on a final version runs cargo publish" {
    start_repo 8.12.0

    run make -C "$REPO" upload

    [ "$status" -eq 0 ]
    [ "$(cat "$FAKE_LOG")" = "cargo publish" ]
}
