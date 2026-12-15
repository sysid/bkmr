#!/usr/bin/env bats
# bkmr-render: show a bookmark's content (e.g. a _mem_ memory) as rendered markdown.
# bkmr is stubbed: `show` replays a canned JSON answer, `open --file` records the file it got.
# No browser and no real bkmr database needed.

bats_require_minimum_version 1.5.0   # run --separate-stderr

SCRIPT="$(cd "$BATS_TEST_DIRNAME/.." && pwd)/bkmr-render"

setup() {
    export TMPDIR="$BATS_TEST_TMPDIR/tmp"
    mkdir -p "$TMPDIR" "$BATS_TEST_TMPDIR/bin"
    export STUB_DIR="$BATS_TEST_TMPDIR"
    PATH="$BATS_TEST_TMPDIR/bin:$PATH"

    # Fake bkmr: `show <id> --json` prints $STUB_DIR/show.json;
    # `open --file <path>` copies the file it was given to $STUB_DIR/opened.md.
    cat > "$BATS_TEST_TMPDIR/bin/bkmr" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$STUB_DIR/calls.log"
case "$1" in
    show) cat "$STUB_DIR/show.json" ;;
    open) [[ "$2" == --file ]] && cp "$3" "$STUB_DIR/opened.md" && printf '%s\n' "$3" > "$STUB_DIR/opened.path" ;;
esac
STUB
    chmod +x "$BATS_TEST_TMPDIR/bin/bkmr"
}

@test "-h prints usage and exits 0" {
    run "$SCRIPT" -h

    [ "$status" -eq 0 ]
    [[ "$output" == *"bkmr-render [-h] [-v] [-e] <id>"* ]]
}

@test "a missing id is a usage error" {
    run --separate-stderr "$SCRIPT"

    [ "$status" -eq 2 ]
    [[ "$stderr" == *"bkmr-render [-h] [-v] [-e] <id>"* ]]
    [ ! -e "$STUB_DIR/calls.log" ]
}

@test "an unknown option is a usage error" {
    run --separate-stderr "$SCRIPT" -q 7

    [ "$status" -eq 2 ]
    [[ "$stderr" == *"invalid option: -q"* ]]
    [ ! -e "$STUB_DIR/calls.log" ]
}

@test "a non-numeric id is a usage error and never reaches bkmr" {
    run --separate-stderr "$SCRIPT" '3842;rm'

    [ "$status" -eq 2 ]
    [[ "$stderr" == *"id must be a single number"* ]]
    [ ! -e "$STUB_DIR/calls.log" ]
}

@test "an unknown id fails without opening anything" {
    printf '[]\n' > "$STUB_DIR/show.json"

    run --separate-stderr "$SCRIPT" 999999

    [ "$status" -eq 1 ]
    [[ "$stderr" == *"bookmark not found: 999999"* ]]
    [ ! -e "$STUB_DIR/opened.md" ]
}

@test "renders the bookmark content as a .md file in the browser" {
    printf '[{"id":3608,"url":"# Title\\n\\n- item"}]\n' > "$STUB_DIR/show.json"

    run "$SCRIPT" 3608

    [ "$status" -eq 0 ]
    [ "$(cat "$STUB_DIR/opened.md")" = "$(printf '# Title\n\n- item')" ]
    [[ "$(cat "$STUB_DIR/opened.path")" == *.md ]]
}

@test "reads content via show, never via open, so no bookmark action runs" {
    printf '[{"id":7,"url":"echo boom"}]\n' > "$STUB_DIR/show.json"

    run "$SCRIPT" 7

    [ "$status" -eq 0 ]
    [ "$(head -1 "$STUB_DIR/calls.log")" = "show 7 --json" ]
    run grep -c '^open 7' "$STUB_DIR/calls.log"
    [ "$output" = "0" ]
}

# shellcheck disable=SC2016  # the backticks and $HOME are the point: they must stay literal
@test "content is passed through verbatim, without shell expansion" {
    printf '[{"id":1,"url":"use `date` and $HOME literally"}]\n' > "$STUB_DIR/show.json"

    run "$SCRIPT" 1

    [ "$status" -eq 0 ]
    [ "$(cat "$STUB_DIR/opened.md")" = 'use `date` and $HOME literally' ]
}

@test "-e opens this script in \$EDITOR and renders nothing" {
    printf '#!/usr/bin/env bash\nprintf "%%s\\n" "$*" > "%s/editor.log"\n' "$BATS_TEST_TMPDIR" > "$BATS_TEST_TMPDIR/editor"
    chmod +x "$BATS_TEST_TMPDIR/editor"
    export EDITOR="$BATS_TEST_TMPDIR/editor"

    run "$SCRIPT" -e

    [ "$status" -eq 0 ]
    [ "$(cat "$BATS_TEST_TMPDIR/editor.log")" = "$SCRIPT" ]
    [ ! -e "$STUB_DIR/calls.log" ]
}

@test "-v traces the script on stderr" {
    printf '[{"id":1,"url":"x"}]\n' > "$STUB_DIR/show.json"

    run --separate-stderr "$SCRIPT" -v 1

    [ "$status" -eq 0 ]
    [[ "$stderr" == *"+ bkmr show 1 --json"* ]]
}
