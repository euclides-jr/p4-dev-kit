#!/usr/bin/env python3
"""Decode a crash record into function names and source lines.

Input is either log text containing the firmware's "Crash ..." lines (serial or
UDP logs, or pasted text on stdin), or a raw dump of the crashlog partition:

    espflash read-flash --chip esp32p4 0xfff000 1024 /tmp/crashlog.bin
    python3 tools/decode_crash.py --record /tmp/crashlog.bin

The ELF must be the exact build that crashed (compare the build= numbers).
"""
import argparse
import re
import shutil
import struct
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_ELF = ROOT / "target/riscv32imafc-unknown-none-elf/debug/p4-dev-kit"
# Mirrors esp-audio-common/src/crash_record.rs.
RECORD_SIZE = 1024
MAX_FRAMES = 16
TEXT = 32 + 4 * MAX_FRAMES


def fnv1a(data):
    value = 0x811C9DC5
    for byte in data:
        value = ((value ^ byte) * 0x01000193) & 0xFFFFFFFF
    return value


def parse_record(data):
    if len(data) < RECORD_SIZE or data[:4] != b"XCR1":
        raise ValueError("no crash record (erased or never written)")
    data = data[:RECORD_SIZE]
    checksum, build, uptime, frames, text_len = struct.unpack_from("<IQQII", data, 4)
    if checksum != fnv1a(data[8:]) or frames > MAX_FRAMES or text_len > RECORD_SIZE - TEXT:
        raise ValueError("corrupted crash record")
    pcs = list(struct.unpack_from(f"<{frames}I", data, 32))
    message = data[TEXT:TEXT + text_len].decode("utf-8")
    return build, uptime, pcs, message


def parse_log(text):
    """Use the last reported crash in the text."""
    header = backtrace = None
    message = []
    for line in text.splitlines():
        if match := re.search(r"((?:NEW|Stored) crash: .*)", line):
            header, backtrace, message = match.group(1), None, []
        elif match := re.search(r"Crash backtrace:(.*)", line):
            backtrace = [int(pc, 16) for pc in re.findall(r"0x[0-9a-fA-F]+", match.group(1))]
        elif match := re.search(r"Crash message\[\d+\]:([ +])(.*)", line):
            if match.group(1) == "+" and message:
                message[-1] += match.group(2)
            else:
                message.append(match.group(2))
        elif match := re.search(r"^Backtrace:((?: 0x[0-9a-f]+)*)", line):
            # Printed directly by the panic handler on serial.
            backtrace = [int(pc, 16) for pc in match.group(1).split()]
    if backtrace is None:
        raise ValueError("no 'Crash backtrace:' line found")
    return header, backtrace, "\n".join(message)


def addr2line(elf, addresses):
    # GNU binutils' host addr2line reads RISC-V ELFs too.
    tool = shutil.which("riscv32-esp-elf-addr2line") or shutil.which("addr2line")
    if tool is None:
        raise RuntimeError("addr2line not found; install binutils")
    result = subprocess.run(
        [tool, "-pfiaC", "-e", str(elf), *(f"0x{a:08x}" for a in addresses)],
        check=True, capture_output=True, text=True,
    )
    return result.stdout.rstrip()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("log", nargs="?", type=Path, help="Log file (default: stdin)")
    parser.add_argument("--record", type=Path, help="Raw crashlog partition dump instead of a log")
    parser.add_argument("--elf", type=Path, default=DEFAULT_ELF)
    args = parser.parse_args()
    try:
        if args.record:
            build, uptime, pcs, message = parse_record(args.record.read_bytes())
            print(f"Crash: build={build} uptime_us={uptime}")
        else:
            text = args.log.read_text(errors="replace") if args.log else sys.stdin.read()
            header, pcs, message = parse_log(text)
            if header:
                print(header)
        if message:
            print("Message:\n  " + message.replace("\n", "\n  "))
        # RISC-V exceptions, stack-guard hits and watchdog stalls name the
        # faulting PC (mepc) and often the return address in the message.
        registers = [int(value, 16) for value in re.findall(
            r"(?:mepc=|pc=|at |called by )(0x[0-9a-fA-F]+)", message)]
        registers += [int(value) for value in re.findall(r"\bra: (\d+)", message)]
        registers = [value for value in dict.fromkeys(registers) if value >= 0x40000000]
        if registers:
            print("\nAddresses named in the message (faulting PC first):")
            print(addr2line(args.elf, registers))
        print("\nBacktrace (innermost first):")
        print(addr2line(args.elf, pcs) if pcs else "(empty)")
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"decode_crash: {error}\n")


if __name__ == "__main__":
    main()
