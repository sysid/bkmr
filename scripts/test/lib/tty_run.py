#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.9"
# ///
"""Run a command on a pseudo-terminal, type one line into it and print what the terminal shows.

bkmr only prompts on a terminal, so a pipe cannot reach the interactive code.

Usage: tty_run.py <line to type> <command> [args...]
Example: tty_run.py "p 1" bkmr hsearch kubernetes

Colour is off (NO_COLOR). Exits with the command's exit code, or 1 if it runs for over 60 s.
Requirements: macOS or Linux.
"""

import os
import pty
import select
import subprocess
import sys
import time

TIMEOUT_SECONDS = 60


def main() -> int:
    if len(sys.argv) < 3:
        print(__doc__, file=sys.stderr)
        return 2
    line, command = sys.argv[1], sys.argv[2:]

    terminal, child_side = pty.openpty()
    process = subprocess.Popen(
        command,
        stdin=child_side,
        stdout=child_side,
        stderr=child_side,
        env={**os.environ, "NO_COLOR": "1"},
        start_new_session=True,
    )
    os.close(child_side)
    # The terminal buffers the line until the command reads it
    os.write(terminal, line.encode() + b"\n")

    shown = bytearray()
    deadline = time.monotonic() + TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        if not select.select([terminal], [], [], 0.1)[0]:
            if process.poll() is not None:
                break
            continue
        try:
            chunk = os.read(terminal, 4096)
        except OSError:  # Linux reports a closed terminal as EIO
            break
        if not chunk:
            break
        shown += chunk

    sys.stdout.write(shown.decode(errors="replace").replace("\r\n", "\n"))
    try:
        return process.wait(timeout=max(0.1, deadline - time.monotonic()))
    except subprocess.TimeoutExpired:
        process.kill()
        print(f"timed out after {TIMEOUT_SECONDS} s", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
