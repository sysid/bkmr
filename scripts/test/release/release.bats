#!/usr/bin/env bats
# Release targets of the root Makefile: bump-*, rc-*, bump-rc and bump-final open a release PR,
# release tags its merge commit, upload publishes the tagged commit to crates.io.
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
    # SKIP_CHECK would leak into make from the caller's environment.
    unset SKIP_CHECK
    export GITHUB_TOKEN=exported GH_TOKEN=exported CARGO_REGISTRY_TOKEN=exported
    export FAKE_LOG="$BATS_TEST_TMPDIR/fake.log"
    export FAKE_TOKENS="$BATS_TEST_TMPDIR/tokens.log"
    export FAKE_MERGE_COMMIT="$BATS_TEST_TMPDIR/merge-commit" FAKE_TEST_RUN="$BATS_TEST_TMPDIR/test-run"
    : > "$FAKE_LOG"
    : > "$FAKE_TOKENS"
    : > "$FAKE_MERGE_COMMIT"
    : > "$FAKE_TEST_RUN"

    # Fakes for gh and cargo: record "<tool> <args>" and any token they were handed, then succeed.
    # The two gh queries of `make release` answer with what the test put into the files.
    # gh api stands for GitHub's generated release notes, which become the PR description.
    mkdir -p "$BATS_TEST_TMPDIR/bin"
    local tool
    for tool in gh cargo; do
        cat > "$BATS_TEST_TMPDIR/bin/$tool" <<'STUB'
#!/usr/bin/env bash
tool=$(basename "$0")
printf '%s %s\n' "$tool" "$*" >> "$FAKE_LOG"
printf '%s' "${GITHUB_TOKEN-}${GH_TOKEN-}${CARGO_REGISTRY_TOKEN-}" >> "$FAKE_TOKENS"
case "$tool $1 ${2-}" in
    "gh pr view") cat "$FAKE_MERGE_COMMIT" ;;
    "gh run list") cat "$FAKE_TEST_RUN" ;;
    "gh api "*) printf '## Changes\n* `blob list` costs $5 by "sysid"\n' ;;
esac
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
origin_version() { git -C "$ORIGIN" show "$1:VERSION"; }
last_call() { tail -n 1 "$FAKE_LOG"; }

# A second clone plays GitHub and other people: it merges PRs and pushes to main.
github_clone() {
    GITHUB="$BATS_TEST_TMPDIR/github"
    [ -d "$GITHUB" ] || { git clone -q "$ORIGIN" "$GITHUB"; git_identity "$GITHUB"; }
    git -C "$GITHUB" pull -q --ff-only
}

# merge_pr <branch>: merge it into main at origin; gh pr view then reports the merge commit.
merge_pr() {
    github_clone
    git -C "$GITHUB" merge -q --no-ff -m "Merge $1" "origin/$1"
    git -C "$GITHUB" push -q origin main
    git -C "$GITHUB" rev-parse HEAD > "$FAKE_MERGE_COMMIT"
}

push_later_commit_to_main() {
    github_clone
    echo later > "$GITHUB/later.txt"
    git -C "$GITHUB" add later.txt
    git -C "$GITHUB" commit -q -m "later"
    git -C "$GITHUB" push -q origin main
}

# test_run <state>: what GitHub reports for the Test run on the merge commit.
test_run() { echo "$1 https://github.example/run/1" > "$FAKE_TEST_RUN"; }

# A release PR for <version> is open: pushed as release/v<version>, main unchanged, nothing tagged.
expect_release_pr() {
    expect_version_everywhere "$1"
    [ "$(origin_version "release/v$1")" = "$1" ]
    [ "$(commits)" -eq 2 ]
    [ "$(origin_head)" = "$(git -C "$REPO" rev-parse main)" ]
    [ "$(git -C "$REPO" rev-list --count main)" -eq 1 ]
    [ -z "$(origin_tags)" ]
    [ -z "$(git -C "$REPO" tag -l)" ]
    [ "$(cat "$FAKE_LOG")" = "$(release_pr_calls "$1")" ]
}

# The gh calls that open the release PR for <version>. The notes hold quotes, backticks and $ to
# show that they reach the description unchanged.
release_pr_calls() {
    cat <<CALLS
gh api repos/{owner}/{repo}/releases/generate-notes -f tag_name=v$1 -f target_commitish=main --jq .body
gh pr create --base main --fill --body ## Changes
* \`blob list\` costs \$5 by "sysid"
CALLS
}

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
# bump-*, rc-*, bump-rc, bump-final: open a release PR, never tag. The tag starts the PyPI upload.

@test "bump-patch on 8.11.3 opens a release PR for 8.11.4" {
    start_repo 8.11.3

    run make -C "$REPO" bump-patch

    [ "$status" -eq 0 ]
    expect_release_pr 8.11.4
}

@test "bump-minor on 8.11.3 opens a release PR for 8.12.0" {
    start_repo 8.11.3

    run make -C "$REPO" bump-minor

    [ "$status" -eq 0 ]
    expect_release_pr 8.12.0
}

@test "bump-major on 8.11.3 opens a release PR for 9.0.0" {
    start_repo 8.11.3

    run make -C "$REPO" bump-major

    [ "$status" -eq 0 ]
    expect_release_pr 9.0.0
}

@test "rc-patch on 8.11.3 opens a release PR for 8.11.4-rc.1" {
    start_repo 8.11.3

    run make -C "$REPO" rc-patch

    [ "$status" -eq 0 ]
    expect_release_pr 8.11.4-rc.1
}

@test "rc-minor on 8.11.3 opens a release PR for 8.12.0-rc.1" {
    start_repo 8.11.3

    run make -C "$REPO" rc-minor

    [ "$status" -eq 0 ]
    expect_release_pr 8.12.0-rc.1
}

@test "rc-major on 8.11.3 opens a release PR for 9.0.0-rc.1" {
    start_repo 8.11.3

    run make -C "$REPO" rc-major

    [ "$status" -eq 0 ]
    expect_release_pr 9.0.0-rc.1
}

@test "bump-rc on 8.12.0-rc.1 opens a release PR for 8.12.0-rc.2" {
    start_repo 8.12.0-rc.1

    run make -C "$REPO" bump-rc

    [ "$status" -eq 0 ]
    expect_release_pr 8.12.0-rc.2
}

@test "bump-final on 8.12.0-rc.2 opens a release PR for 8.12.0" {
    start_repo 8.12.0-rc.2

    run make -C "$REPO" bump-final

    [ "$status" -eq 0 ]
    expect_release_pr 8.12.0
}

@test "bump-patch on an outdated feature branch counts from the version on origin's main" {
    start_repo 8.11.3
    git -C "$REPO" switch -q -c feature
    github_clone
    (cd "$GITHUB" && bump-my-version bump --commit --no-tag --new-version 8.12.0 && git push -q origin main)

    run make -C "$REPO" bump-patch

    [ "$status" -eq 0 ]
    [ "$(origin_version release/v8.12.1)" = "8.12.1" ]
}

# ---------------------------------------------------------------------------------------------
# release: tag the merge commit of the release PR, once Test is green on it.

@test "release tags the PR's merge commit as latest, not a later commit on main" {
    start_repo 8.11.3
    make -C "$REPO" bump-patch
    merge_pr release/v8.11.4
    push_later_commit_to_main
    test_run success

    run make -C "$REPO" release

    [ "$status" -eq 0 ]
    [ "$(last_call)" = "gh release create v8.11.4 --target $(cat "$FAKE_MERGE_COMMIT") --generate-notes --latest" ]
    [ "$(cat "$FAKE_MERGE_COMMIT")" != "$(origin_head)" ]
}

@test "release publishes a release candidate as pre-release, never latest" {
    start_repo 8.11.3
    make -C "$REPO" rc-minor
    merge_pr release/v8.12.0-rc.1
    test_run success

    run make -C "$REPO" release

    [ "$status" -eq 0 ]
    [ "$(last_call)" = "gh release create v8.12.0-rc.1 --target $(cat "$FAKE_MERGE_COMMIT") --generate-notes --prerelease" ]
}

@test "release asks for the Test run of the merge commit on main, not for the PR's run" {
    start_repo 8.11.3
    make -C "$REPO" bump-patch
    merge_pr release/v8.11.4
    test_run success

    make -C "$REPO" release

    grep -q -- "gh run list --workflow test.yml --commit $(cat "$FAKE_MERGE_COMMIT") --event push" "$FAKE_LOG"
}

@test "release before the PR is merged refuses, also with SKIP_CHECK=1" {
    start_repo 8.11.3
    make -C "$REPO" bump-patch
    local args
    for args in "" SKIP_CHECK=1; do
        # shellcheck disable=SC2086  # empty means no argument
        run --separate-stderr make -C "$REPO" release $args

        [ "$status" -ne 0 ]
        [[ "$stderr" == *"is not merged"* ]]
    done
    run ! grep -q "gh release create" "$FAKE_LOG"
}

@test "release refuses while Test is not green, shows the run and names the override" {
    start_repo 8.11.3
    make -C "$REPO" bump-patch
    merge_pr release/v8.11.4
    local state
    for state in pending failure cancelled; do
        test_run "$state"

        run --separate-stderr make -C "$REPO" release

        [ "$status" -ne 0 ]
        [[ "$stderr" == *"not green: $state https://github.example/run/1"* ]]
        [[ "$stderr" == *"make release SKIP_CHECK=1"* ]]
    done
    run ! grep -q "gh release create" "$FAKE_LOG"
}

@test "release refuses when there is no Test run at all" {
    start_repo 8.11.3
    make -C "$REPO" bump-patch
    merge_pr release/v8.11.4

    run --separate-stderr make -C "$REPO" release

    [ "$status" -ne 0 ]
    [[ "$stderr" == *"no run found"* ]]
    run ! grep -q "gh release create" "$FAKE_LOG"
}

# GitHub is often out of macOS runners: Test is then red although the code is fine.
@test "release SKIP_CHECK=1 releases although Test is red or pending, and says so" {
    start_repo 8.11.3
    make -C "$REPO" bump-patch
    merge_pr release/v8.11.4
    local state
    for state in failure pending; do
        test_run "$state"

        run --separate-stderr make -C "$REPO" release SKIP_CHECK=1

        [ "$status" -eq 0 ]
        [[ "$stderr" == *"not green: $state"* ]]
        [[ "$stderr" == *"releasing v8.11.4 anyway"* ]]
        [ "$(last_call)" = "gh release create v8.11.4 --target $(cat "$FAKE_MERGE_COMMIT") --generate-notes --latest" ]
    done
}

@test "release SKIP_CHECK=0 is not an override" {
    start_repo 8.11.3
    make -C "$REPO" bump-patch
    merge_pr release/v8.11.4
    test_run failure

    run make -C "$REPO" release SKIP_CHECK=0

    [ "$status" -ne 0 ]
    run ! grep -q "gh release create" "$FAKE_LOG"
}

# ---------------------------------------------------------------------------------------------
# Guards: a target that does not fit VERSION refuses before anything changes.
# make exits 2 when a prerequisite fails; the guard's message is on stderr.

# Nothing changed: still the start commit at <version>, no branch, no tag, no call to gh or cargo.
expect_untouched() {
    expect_version_everywhere "$1"
    [ "$(commits)" -eq 1 ]
    [ "$(git -C "$REPO" branch --format='%(refname:short)')" = main ]
    [ -z "$(origin_tags)" ]
    [ -z "$(git -C "$REPO" tag -l)" ]
    [ -z "$(cat "$FAKE_LOG")" ]
}

@test "bump-* and rc-* on a release candidate refuse and point to bump-rc and bump-final" {
    start_repo 8.12.0-rc.1
    local target
    for target in bump-patch bump-minor bump-major rc-patch rc-minor rc-major; do
        run --separate-stderr make -C "$REPO" "$target"

        [ "$status" -ne 0 ] || { echo "$target did not refuse" >&2; return 1; }
        [[ "$stderr" == *"make bump-rc"* ]]
        [[ "$stderr" == *"make bump-final"* ]]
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

@test "bump-final on a final version refuses and points to bump-patch|minor|major" {
    start_repo 8.11.3

    run --separate-stderr make -C "$REPO" bump-final

    [ "$status" -ne 0 ]
    [[ "$stderr" == *"make bump-patch|bump-minor|bump-major"* ]]
    expect_untouched 8.11.3
}

@test "bump-patch with uncommitted changes refuses before it leaves the branch" {
    start_repo 8.11.3
    git -C "$REPO" switch -q -c feature
    echo "# changed" >> "$REPO/bkmr/Cargo.toml"

    run --separate-stderr make -C "$REPO" bump-patch

    [ "$status" -ne 0 ]
    [[ "$stderr" == *"commit or stash"* ]]
    [ "$(git -C "$REPO" branch --show-current)" = feature ]
    [ -z "$(cat "$FAKE_LOG")" ]
}

# A failed step stops the recipe. GNU make >= 3.82 honours .ONESHELL and runs the whole recipe as
# one bash script: only .SHELLFLAGS' -e stops it after a failed line. make 3.81 (macOS) ignores
# .ONESHELL and stops anyway, so this test is red only under GNU make >= 3.82 without -e.
@test "bump-patch whose release branch already exists opens no PR" {
    start_repo 8.11.3
    git -C "$REPO" branch release/v8.11.4

    run make -C "$REPO" bump-patch

    [ "$status" -ne 0 ]
    expect_version_everywhere 8.11.3
    [ -z "$(cat "$FAKE_LOG")" ]
}

# ---------------------------------------------------------------------------------------------
# upload: only the tagged commit of a final version reaches crates.io.

@test "upload on a release candidate refuses before cargo publish runs" {
    start_repo 8.12.0-rc.1

    run --separate-stderr make -C "$REPO" upload

    [ "$status" -ne 0 ]
    [[ "$stderr" == *"not published to crates.io"* ]]
    [[ "$stderr" == *"make bump-final"* ]]
    [ -z "$(cat "$FAKE_LOG")" ]
}

@test "upload on the tagged commit fetches the tag and runs cargo publish" {
    start_repo 8.12.0
    git -C "$ORIGIN" tag v8.12.0 main

    run make -C "$REPO" upload

    [ "$status" -eq 0 ]
    [ "$(cat "$FAKE_LOG")" = "cargo publish --locked" ]
}

@test "upload refuses when main is ahead of the tag" {
    start_repo 8.12.0
    git -C "$ORIGIN" tag v8.12.0 main
    push_later_commit_to_main
    git -C "$REPO" pull -q --ff-only

    run --separate-stderr make -C "$REPO" upload

    [ "$status" -ne 0 ]
    [[ "$stderr" == *"git switch --detach v8.12.0"* ]]
    [ -z "$(cat "$FAKE_LOG")" ]
}

@test "upload refuses when the version is not tagged yet" {
    start_repo 8.12.0

    run make -C "$REPO" upload

    [ "$status" -ne 0 ]
    [ -z "$(cat "$FAKE_LOG")" ]
}

# ---------------------------------------------------------------------------------------------
# Tokens come from the keychain: gh would prefer an exported one.

@test "exported tokens reach neither gh nor cargo" {
    start_repo 8.11.3

    make -C "$REPO" bump-patch
    merge_pr release/v8.11.4
    test_run success
    make -C "$REPO" release
    git -C "$ORIGIN" tag v8.11.4 main
    make -C "$REPO" upload

    [ "$(last_call)" = "cargo publish --locked" ]
    [ -z "$(cat "$FAKE_TOKENS")" ]
}

@test "releasing works without any exported token" {
    unset GITHUB_TOKEN GH_TOKEN CARGO_REGISTRY_TOKEN
    start_repo 8.12.0
    git -C "$ORIGIN" tag v8.12.0 main

    make -C "$REPO" upload
    make -C "$REPO" bump-patch

    [ "$(tail -n 3 "$FAKE_LOG")" = "$(release_pr_calls 8.12.1)" ]
}
