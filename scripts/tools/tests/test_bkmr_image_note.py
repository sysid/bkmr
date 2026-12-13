"""bkmr-image-note: clipboard screenshot -> small WebP -> bkmr blob -> markdown note.

Black-box: each test runs the script as a process. Stubbed: pngpaste (replays clipboard.png),
the OCR helper (prints ocr.txt) and bkmr (records every call; `blob put` answers with the
reference of the bytes it got). sips, pngquant and cwebp run for real: the tests check the
image that reaches `bkmr blob put`, not the calls that made it.
"""

import hashlib
import json
import os
import shutil
import struct
import subprocess
import sys
import textwrap
import zlib
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parent.parent / "bkmr-image-note"
REAL_TOOLS = ("sips", "pngquant", "cwebp", "dwebp")

pytestmark = pytest.mark.skipif(
    sys.platform != "darwin" or not all(shutil.which(t) for t in REAL_TOOLS),
    reason="needs macOS with sips and Homebrew pngquant + webp (cwebp, dwebp)",
)


# --- fixtures ------------------------------------------------------------------------------------


def write_stub(path: Path, body: str) -> None:
    path.write_text(f"#!{sys.executable}\n" + textwrap.dedent(body))
    path.chmod(0o755)


@pytest.fixture
def env(tmp_path):
    """Environment with stubs first on PATH; the stubs keep their state in tmp_path."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    cache = tmp_path / "cache"
    helper = cache / "bkmr-image-note" / "ocr-image"
    helper.parent.mkdir(parents=True)

    write_stub(
        bin_dir / "pngpaste",
        f"""
        import shutil, sys
        from pathlib import Path
        clip = Path({str(tmp_path)!r}) / "clipboard.png"
        if not clip.exists():
            sys.exit("No PNG data found on the pasteboard!")
        shutil.copy(clip, sys.argv[1])
        """,
    )
    write_stub(
        bin_dir / "bkmr",
        f"""
        import hashlib, json, shutil, sys
        from pathlib import Path
        state = Path({str(tmp_path)!r})
        args = sys.argv[1:]
        with open(state / "bkmr.calls", "a") as calls:
            calls.write(json.dumps(args) + "\\n")
        if args[:2] == ["blob", "put"]:
            shutil.copy(args[-1], state / "put.input")
            if (state / "put.fail").exists():
                sys.exit((state / "put.fail").read_text())
            print("bkmr-blob:" + hashlib.sha256((state / "put.input").read_bytes()).hexdigest())
        elif args[0] == "add":
            if (state / "add.fail").exists():
                sys.exit("Error: Failed to add bookmark: Bookmark already exists: Id 7")
            # bkmr 8.11 prints its result line on stderr; stdout stays empty
            if (state / "add.noid").exists():
                print("Added bookmark", file=sys.stderr)
            else:
                title = args[args.index("--title") + 1]
                print(f"Added bookmark: {{title}} (ID: 42)", file=sys.stderr)
        elif args[0] == "edit":
            if (state / "edit.fail").exists():
                sys.exit("Error: Failed to edit bookmark: Editor 'vi' exited with exit status: 1")
        """,
    )
    # Placed where the script caches the compiled helper, and newer than the Swift source, so
    # the script must use it as is and never compile.
    write_stub(
        helper,
        f"""
        import shutil, sys
        from pathlib import Path
        state = Path({str(tmp_path)!r})
        shutil.copy(sys.argv[1], state / "ocr.input")
        if (state / "ocr.fail").exists():
            sys.exit("Vision failed")
        if (state / "ocr.txt").exists():
            print((state / "ocr.txt").read_text(), end="")
        """,
    )
    future = 4102444800  # 2100-01-01
    os.utime(helper, (future, future))

    return {
        **os.environ,
        "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
        "XDG_CACHE_HOME": str(cache),
        "TMPDIR": str(tmp_path),
    }


def run(env, *args):
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args], check=False, env=env, capture_output=True, text=True
    )


def png(width: int, height: int, dpi: int, pixel) -> bytes:
    """Grayscale PNG; `pixel(x, y)` gives the gray value; dpi goes into the pHYs chunk."""

    def chunk(tag: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))

    rows = b"".join(b"\x00" + bytes(pixel(x, y) for x in range(width)) for y in range(height))
    ppm = round(dpi / 0.0254)  # pHYs counts pixels per metre
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0))
        + chunk(b"pHYs", struct.pack(">IIB", ppm, ppm, 1))
        + chunk(b"IDAT", zlib.compress(rows))
        + chunk(b"IEND", b"")
    )


def put_screenshot_on_clipboard(tmp_path, width, height, dpi=72):
    """A black and white checkerboard: text-like hard edges."""
    data = png(width, height, dpi, lambda x, y: 255 if (x // 8 + y // 8) % 2 else 20)
    (tmp_path / "clipboard.png").write_bytes(data)


def put_gradient_on_clipboard(tmp_path, width=512, height=64):
    """Left-to-right gradient 0..255: far more shades than the palette, every row the same."""
    data = png(width, height, 72, lambda x, y: x * 255 // (width - 1))
    (tmp_path / "clipboard.png").write_bytes(data)


def bkmr_calls(tmp_path) -> list[list[str]]:
    calls = tmp_path / "bkmr.calls"
    return [json.loads(line) for line in calls.read_text().splitlines()] if calls.exists() else []


def add_call(tmp_path) -> list[str]:
    adds = [c for c in bkmr_calls(tmp_path) if c[0] == "add"]
    assert len(adds) == 1, bkmr_calls(tmp_path)
    return adds[0]


def flag_value(args: list[str], flag: str) -> str | None:
    return args[args.index(flag) + 1] if flag in args else None


def stored_image(tmp_path) -> Path:
    return tmp_path / "put.input"


def pixel_width(image: Path) -> int:
    out = subprocess.run(
        ["sips", "-g", "pixelWidth", str(image)], check=True, capture_output=True, text=True
    )
    return int(out.stdout.split("pixelWidth:")[1].split()[0])


def decoded_pixels(webp: Path, tmp_path) -> tuple[int, int, bytes]:
    ppm = tmp_path / "decoded.ppm"
    subprocess.run(["dwebp", "-quiet", str(webp), "-ppm", "-o", str(ppm)], check=True)
    # dwebp writes "P6\n<w> <h>\n255\n": split on lines, as pixel bytes may look like whitespace.
    _, size, _, pixels = ppm.read_bytes().split(b"\n", 3)
    width, height = map(int, size.split())
    return width, height, pixels


def colour_count(webp: Path, tmp_path) -> int:
    width, height, pixels = decoded_pixels(webp, tmp_path)
    return len({pixels[i : i + 3] for i in range(0, width * height * 3, 3)})


def distinct_rows(webp: Path, tmp_path) -> int:
    width, height, pixels = decoded_pixels(webp, tmp_path)
    return len({pixels[y * width * 3 : (y + 1) * width * 3] for y in range(height)})


# --- arguments -----------------------------------------------------------------------------------


def test_without_a_title_it_is_a_usage_error_and_calls_no_bkmr(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    result = run(env)

    assert result.returncode == 2
    assert "title" in result.stderr
    assert bkmr_calls(tmp_path) == []


def test_help_prints_usage_and_exits_0(env):
    result = run(env, "-h")

    assert result.returncode == 0
    assert "usage: bkmr-image-note" in result.stdout


def test_a_colour_count_outside_2_to_256_is_a_usage_error(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    for colours in ("1", "257", "many"):
        result = run(env, "-c", colours, "ALB 404 analysis")

        assert result.returncode == 2, colours
        assert "colours" in result.stderr
    assert bkmr_calls(tmp_path) == []


def test_a_non_numeric_maximum_width_is_a_usage_error(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    result = run(env, "-w", "wide", "ALB 404 analysis")

    assert result.returncode == 2
    assert bkmr_calls(tmp_path) == []


def test_an_unknown_option_is_a_usage_error(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    result = run(env, "-q", "ALB 404 analysis")

    assert result.returncode == 2
    assert bkmr_calls(tmp_path) == []


def test_edit_opens_this_script_in_the_editor_and_notes_nothing(env, tmp_path):
    editor = tmp_path / "editor"
    write_stub(
        editor,
        f"""
        import sys
        open({str(tmp_path / "editor.log")!r}, "w").write(" ".join(sys.argv[1:]))
        """,
    )

    result = run({**env, "EDITOR": str(editor)}, "-e")

    assert result.returncode == 0
    assert (tmp_path / "editor.log").read_text() == str(SCRIPT)
    assert bkmr_calls(tmp_path) == []


# --- preconditions -------------------------------------------------------------------------------


def test_missing_image_tools_are_named_before_anything_runs(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)
    stubs = env["PATH"].split(os.pathsep)[0]

    # /usr/bin has sips but neither pngquant nor cwebp
    result = run({**env, "PATH": f"{stubs}{os.pathsep}/usr/bin{os.pathsep}/bin"}, "ALB 404")

    assert result.returncode == 1
    assert "pngquant" in result.stderr
    assert "cwebp" in result.stderr
    assert bkmr_calls(tmp_path) == []


def test_an_empty_clipboard_fails_and_calls_no_bkmr(env, tmp_path):
    result = run(env, "ALB 404 analysis")

    assert result.returncode == 1
    assert "clipboard holds no image" in result.stderr
    assert bkmr_calls(tmp_path) == []


# --- the note ------------------------------------------------------------------------------------


def test_adds_a_markdown_note_with_title_screenshot_and_note_tags_and_the_given_tags(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)
    (tmp_path / "ocr.txt").write_text("Listener rule 1\n")

    result = run(env, "ALB 404 analysis", "aws,alb")

    assert result.returncode == 0, result.stderr
    add = add_call(tmp_path)
    sha = hashlib.sha256(stored_image(tmp_path).read_bytes()).hexdigest()
    assert add[1] == f"![screenshot](bkmr-blob:{sha})"
    assert add[2] == "screenshot,note,aws,alb"
    assert flag_value(add, "--title") == "ALB 404 analysis"
    assert flag_value(add, "--type") == "md"
    assert "--no-web" in add
    assert "Added bookmark: ALB 404 analysis (ID: 42)" in result.stderr


def test_without_tags_the_note_is_tagged_screenshot_and_note_only(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    result = run(env, "ALB 404 analysis")

    assert result.returncode == 0, result.stderr
    assert add_call(tmp_path)[2] == "screenshot,note"


def test_the_image_is_stored_as_a_blob_before_the_note_is_added(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    result = run(env, "ALB 404 analysis")

    assert result.returncode == 0, result.stderr
    commands = [c[:2] for c in bkmr_calls(tmp_path)]
    assert commands == [["blob", "put"], ["add", commands[1][1]]]
    assert stored_image(tmp_path).read_bytes()[8:12] == b"WEBP"


def test_the_description_is_the_ocr_text_and_nothing_else(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)
    (tmp_path / "ocr.txt").write_text("Default fixed response: 404\nELB 4XX +1\n")

    result = run(env, "ALB 404 analysis")

    assert result.returncode == 0, result.stderr
    assert flag_value(add_call(tmp_path), "--description") == (
        "Default fixed response: 404\nELB 4XX +1"
    )


def test_without_ocr_text_the_note_has_no_description_and_a_warning_is_shown(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)
    (tmp_path / "ocr.txt").write_text("")

    result = run(env, "architecture sketch")

    assert result.returncode == 0, result.stderr
    assert "--description" not in add_call(tmp_path)
    assert "OCR found no text" in result.stderr


def test_db_reaches_every_bkmr_call(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    result = run(env, "--db", "/scratch/test.db", "ALB 404 analysis")

    assert result.returncode == 0, result.stderr
    calls = bkmr_calls(tmp_path)
    assert len(calls) == 2
    assert all(flag_value(c, "--db") == "/scratch/test.db" for c in calls)


# --- failures ------------------------------------------------------------------------------------


def test_a_rejected_blob_fails_with_bkmrs_reason_and_suggests_how_to_shrink(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)
    (tmp_path / "put.fail").write_text("Error: image is 70000 bytes, the limit is 65536")

    result = run(env, "big capture")

    assert result.returncode == 1
    assert "image is 70000 bytes, the limit is 65536" in result.stderr
    for hint in ("smaller region", "-c 8", "-s", "[blobs] max_size"):
        assert hint in result.stderr
    assert [c for c in bkmr_calls(tmp_path) if c[0] == "add"] == []


def test_a_failing_add_fails_the_script_and_shows_bkmrs_reason(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)
    (tmp_path / "add.fail").write_text("")

    result = run(env, "ALB 404 analysis")

    assert result.returncode == 1
    assert "Bookmark already exists" in result.stderr


def test_a_failing_ocr_helper_aborts_before_anything_is_stored(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)
    (tmp_path / "ocr.fail").write_text("")

    result = run(env, "ALB 404 analysis")

    assert result.returncode == 1
    assert "OCR failed" in result.stderr
    assert bkmr_calls(tmp_path) == []


def test_ocr_reads_the_compressed_image_the_one_that_is_stored(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    result = run(env, "ALB 404 analysis")

    assert result.returncode == 0, result.stderr
    assert (tmp_path / "ocr.input").read_bytes() == stored_image(tmp_path).read_bytes()


# --- scaling -------------------------------------------------------------------------------------


def test_a_1x_capture_keeps_its_width(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 856, 300, dpi=72)

    assert run(env, "ALB 404 analysis").returncode == 0
    assert pixel_width(stored_image(tmp_path)) == 856


def test_a_retina_capture_is_halved_to_1x(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 1600, 300, dpi=144)

    assert run(env, "ALB 404 analysis").returncode == 0
    assert pixel_width(stored_image(tmp_path)) == 800


def test_a_wide_1x_capture_keeps_its_width_because_below_1x_text_is_unreadable(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 2400, 300, dpi=72)

    assert run(env, "ultra-wide capture").returncode == 0
    assert pixel_width(stored_image(tmp_path)) == 2400


def test_a_wide_retina_capture_is_halved_to_1x_and_no_further(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 3000, 300, dpi=144)

    assert run(env, "wide Retina capture").returncode == 0
    assert pixel_width(stored_image(tmp_path)) == 1500


def test_an_explicit_maximum_width_scales_a_1x_capture_down(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 2400, 300, dpi=72)

    assert run(env, "-w", "600", "ALB 404 analysis").returncode == 0
    assert pixel_width(stored_image(tmp_path)) == 600


def test_half_halves_a_1x_capture(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 856, 300, dpi=72)

    assert run(env, "-s", "ALB 404 analysis").returncode == 0
    assert pixel_width(stored_image(tmp_path)) == 428


def test_half_halves_a_retina_capture_after_it_is_scaled_to_1x(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 1600, 300, dpi=144)

    assert run(env, "-s", "ALB 404 analysis").returncode == 0
    assert pixel_width(stored_image(tmp_path)) == 400


# --- palette -------------------------------------------------------------------------------------


def test_the_image_is_not_dithered_a_gradient_becomes_flat_bands(env, tmp_path):
    put_gradient_on_clipboard(tmp_path)

    assert run(env, "gradient").returncode == 0
    assert distinct_rows(stored_image(tmp_path), tmp_path) == 1


def test_the_image_has_at_most_16_colours_by_default(env, tmp_path):
    put_gradient_on_clipboard(tmp_path)

    assert run(env, "gradient").returncode == 0
    assert 8 < colour_count(stored_image(tmp_path), tmp_path) <= 16


def test_colours_sets_the_palette_size(env, tmp_path):
    put_gradient_on_clipboard(tmp_path)

    assert run(env, "-c", "4", "gradient").returncode == 0
    assert colour_count(stored_image(tmp_path), tmp_path) <= 4


# --- interactive ---------------------------------------------------------------------------------


def test_without_interactive_the_note_is_not_opened_for_editing(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    result = run(env, "ALB 404 analysis")

    assert result.returncode == 0, result.stderr
    assert [c for c in bkmr_calls(tmp_path) if c[0] == "edit"] == []


@pytest.mark.parametrize("flag", ["-i", "--interactive"])
def test_interactive_opens_the_new_note_in_bkmr_edit_after_it_is_added(env, tmp_path, flag):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    result = run(env, flag, "ALB 404 analysis")

    assert result.returncode == 0, result.stderr
    assert [c[0] for c in bkmr_calls(tmp_path)] == ["blob", "add", "edit"]
    assert bkmr_calls(tmp_path)[2] == ["edit", "42"]
    assert "Added bookmark: ALB 404 analysis (ID: 42)" in result.stderr


def test_interactive_edits_the_note_in_the_same_database(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)

    result = run(env, "-i", "--db", "/scratch/test.db", "ALB 404 analysis")

    assert result.returncode == 0, result.stderr
    assert bkmr_calls(tmp_path)[2] == ["edit", "42", "--db", "/scratch/test.db"]


def test_interactive_with_a_failing_editor_fails_but_says_the_note_is_stored(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)
    (tmp_path / "edit.fail").write_text("")

    result = run(env, "-i", "ALB 404 analysis")

    assert result.returncode == 1
    assert "note 42 is stored" in result.stderr
    assert "bkmr edit 42" in result.stderr


def test_interactive_without_an_id_in_bkmrs_output_fails_and_says_how_to_edit(env, tmp_path):
    put_screenshot_on_clipboard(tmp_path, 400, 200)
    (tmp_path / "add.noid").write_text("")

    result = run(env, "-i", "ALB 404 analysis")

    assert result.returncode == 1
    assert "cannot find the new note's ID" in result.stderr
    assert "bkmr edit" in result.stderr
    assert [c for c in bkmr_calls(tmp_path) if c[0] == "edit"] == []
