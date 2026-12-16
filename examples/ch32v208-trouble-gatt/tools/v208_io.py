#!/usr/bin/env python3
"""Probe, flash, and RAM-read helpers for CH32V208 HID acceptance.

The V208 image is downloaded with `wlink --chip CH32V20X`; `wlink dump` reads
bytes only after the finite firmware run and its cleanup margin have elapsed.
"""
import json
from pathlib import Path
import struct
import subprocess
import time

ROOT = Path(__file__).resolve().parents[3]
PROBE = '1a86:8010:7E238F0602BE'
CHIP = 'CH32V20X'
NM = '/opt/homebrew/opt/llvm/bin/llvm-nm'
WLINK = 'wlink'
FAILURES = (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired, KeyboardInterrupt)


def command(args, path, timeout=180):
    path = Path(path)
    path.with_suffix('.command.json').write_text(json.dumps(args) + '\n')
    with path.open('w') as log:
        result = subprocess.run(args, stdout=log, stderr=subprocess.STDOUT, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f'command failed ({result.returncode}): {path}')
    return path.read_text()


# Bond and client-ATT stores occupy four pages above the image (0x70000..0x70400).
BOND_BASE = 0x08070000
BOND_BYTES = 0x400


def dump_bond_pages(out, prefix):
    """Read the four store pages before a chip erase clears them."""
    out = Path(out)
    path = out / f'{prefix}-bond.bin'
    command([WLINK, '-q', '-d', PROBE, '--chip', CHIP, 'dump',
             hex(BOND_BASE), str(BOND_BYTES), '-o', str(path)],
            out / f'{prefix}-bond.log', timeout=45)
    data = path.read_bytes()
    if len(data) != BOND_BYTES:
        raise RuntimeError(f'bond dump length {len(data)} != {BOND_BYTES}: {path}')
    return path


def flash(elf, out, prefix, timeout=180, preserve_bond=False):
    """Erase, download, and verify one V208 image through its fixed probe.

    With `preserve_bond`, the four store pages are dumped before the chip
    erase and written back before the firmware starts: V208 keeps bonds in
    code flash, so the Android app round needs them across a reflash.
    """
    elf, out = Path(elf), Path(out)
    saved = dump_bond_pages(out, prefix) if preserve_bond else None
    command([WLINK, '-d', PROBE, '--chip', CHIP, 'erase'],
            out / f'{prefix}-erase.log', timeout=60)
    run = ['--no-run'] if preserve_bond else []
    command([WLINK, '-d', PROBE, '--chip', CHIP, 'flash', *run, str(elf)],
            out / f'{prefix}-flash.log', timeout=timeout)
    if saved is not None:
        command([WLINK, '-d', PROBE, '--chip', CHIP, 'flash', '--no-run',
                 '--address', hex(BOND_BASE), str(saved)],
                out / f'{prefix}-bond-restore.log', timeout=60)
        command([WLINK, '-d', PROBE, '--chip', CHIP, 'reset'],
                out / f'{prefix}-reset.log', timeout=30)


def read32(address, count, path):
    """Dump `count` words after RF is idle; wlink takes a byte length."""
    path = Path(path)
    raw = path.with_suffix('.bin')
    command([WLINK, '-q', '-d', PROBE, '--chip', CHIP, 'dump',
             hex(address), str(count * 4), '-o', str(raw)],
            path.with_suffix('.log'), timeout=45)
    data = raw.read_bytes()
    if len(data) != count * 4:
        raise RuntimeError(f'dump length {len(data)} != {count * 4}: {path}')
    return list(struct.unpack(f'<{count}I', data))


def wait_until(deadline):
    # Never probe while RF may still run; the finite firmware budget must end.
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return
        time.sleep(remaining)


def symbols_from(text):
    symbols = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) == 3 and parts[1] in 'TtDdBbRr':
            symbols[parts[2]] = int(parts[0], 16)
    return symbols
