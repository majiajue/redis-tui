"""Terminal assertions shared by the Redis TUI smoke tests."""

import re
import subprocess
import time
import unicodedata

import pexpect

TERMINAL_SIZE = (25, 110)

def run(*args, cwd=None):
    return subprocess.run(args, cwd=cwd, capture_output=True, check=True, text=True).stdout.strip()

def terminal_view(output, dimensions):
    height, width = dimensions
    cells = [[" "] * width for _ in range(height)]
    x, y = 0, 0
    tokens = re.finditer(r"\x1b\[([0-?]*)([ -/]*)([@-~])|\x1b\][^\x07]*\x07|([^\x1b])", output)
    for token in tokens:
        args, _, command, char = token.groups()
        if command in ("H", "f"):
            fields = args.split(";")
            y = int(fields[0] or "1") - 1
            x = int(fields[1] or "1") - 1 if len(fields) > 1 else 0
        elif command == "h" and args == "?1049":
            cells = [[" "] * width for _ in range(height)]
            x, y = 0, 0
        elif char == "\r":
            x = 0
        elif char == "\n":
            y = min(y + 1, height - 1)
        elif char and char >= " " and 0 <= y < height and 0 <= x < width:
            cells[y][x] = char
            if unicodedata.east_asian_width(char) in "WF":
                if x + 1 < width:
                    cells[y][x + 1] = ""
                x += 2
            else:
                x += 1
    return "\n".join("".join(row) for row in cells)

def read_screen(child, *phrases):
    deadline = time.monotonic() + 8
    dimensions = child.getwinsize()
    while time.monotonic() < deadline:
        try:
            child.received += child.read_nonblocking(16384, 0.2)
        except pexpect.TIMEOUT:
            pass
        view = terminal_view(child.received, dimensions)
        normal = re.sub(r"\s+", "", view)
        if all(re.sub(r"\s+", "", phrase) in normal for phrase in phrases):
            return view
    raise AssertionError(f"Missing {phrases} from terminal screen:\n{view}")

def spawn(program, args, env, dimensions=TERMINAL_SIZE):
    child = pexpect.spawn(str(program), list(args), env=env, dimensions=dimensions, encoding="utf-8", timeout=10)
    child.received = ""
    return child

def stop(child, key="q"):
    child.send(key)
    child.expect(pexpect.EOF)
    assert "\x1b[?1049l" in child.before and "\x1b[?2004l" in child.before
    child.close()
    assert child.exitstatus == 0
