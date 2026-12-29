#!/usr/bin/env python3
"""Lists the largest stack frames in the firmware, and fails if a 52 KB screen
buffer sits where it must not.

  python3 tools/stack_frames.py target/riscv32imc-unknown-none-elf/release/fw

A function that owns a screen buffer is marked `#[inline(never)]`. Without
that, whole-program optimisation may merge it into its caller, and two buffers
do not fit on the stack (ADR 035). Needs `rustup component add llvm-tools`.
"""
import pathlib
import re
import subprocess
import sys

BUFFER = 40_000
SHOWN = 4_000

if len(sys.argv) != 2:
    sys.exit(__doc__)
sysroot = subprocess.run(
    ["rustc", "--print", "sysroot"], capture_output=True, text=True, check=True
).stdout.strip()
tool = next(pathlib.Path(sysroot).glob("lib/rustlib/*/bin/llvm-objdump"), None)
if tool is None:
    sys.exit("llvm-objdump not found: rustup component add llvm-tools")
listing = subprocess.run(
    [tool, "-d", "-C", "--no-show-raw-insn", sys.argv[1]],
    capture_output=True,
    text=True,
    check=True,
).stdout

frames, name, registers, line = {}, None, {}, 0
for text in listing.splitlines():
    if start := re.match(r"^[0-9a-f]+ <(.*)>:$", text):
        name, registers, line = start[1], {}, 0
        continue
    line += 1
    # Rust code only (the radio library has its own), and only a function's
    # opening instructions, where the frame is made.
    if name is None or line > 60 or "::" not in name:
        continue
    code = text.split("\t", 1)[-1].replace("\t", " ").strip()
    if m := re.match(r"lui (\w+), (0x[0-9a-f]+|\d+)", code):
        registers[m[1]] = int(m[2], 0) << 12
    elif m := re.match(r"addi (\w+), (\w+), (-?(?:0x)?[0-9a-f]+)$", code):
        value = int(m[3], 0)
        if m[1] == m[2] == "sp" and value < 0:
            frames[name] = frames.get(name, 0) - value
        elif m[2] in registers:
            registers[m[1]] = registers[m[2]] + value
    elif (m := re.match(r"sub sp, sp, (\w+)", code)) and m[1] in registers:
        frames[name] = frames.get(name, 0) + registers[m[1]]

bad = []
for name, size in sorted(frames.items(), key=lambda f: -f[1]):
    if size < SHOWN:
        break
    # An async function's body is a closure. It stays on the stack under
    # everything it calls, so it may never own a buffer.
    wrong = size >= BUFFER and re.search(r"\{closure#\d+\}(::<.*>)?$", name)
    if wrong:
        bad.append(name)
    print(f"{size:>7} {'WRONG ' if wrong else ''}{name[:110]}")
if not frames:
    sys.exit("no frames found: is this the firmware?")
sys.exit(f"{len(bad)} async function(s) own a screen buffer" if bad else 0)
