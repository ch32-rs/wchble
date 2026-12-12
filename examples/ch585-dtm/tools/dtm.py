#!/usr/bin/env python3
"""Flash CH585 DTM DUT, read STATS, restore smoke on pass.

The peer board is not flashed here. Start the opposite-role image first
(V208 or a second CH585). A missing peer shows up as rx_ok == 0.
"""
import argparse
import hashlib
import importlib.util
import json
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


io = load('ch585_scannable_runner', ROOT / 'examples/ch585-scannable/tools/run.py')
PROBE, NM = io.PROBE, io.NM
EXAMPLE = ROOT / 'examples/ch585-dtm'
DEFAULT_ELF = EXAMPLE / 'target/riscv32imc-unknown-none-elf/release/ch585-dtm'
SMOKE = ROOT / 'examples/ch585-rf-smoke/target/riscv32imc-unknown-none-elf/release/ch585-rf-smoke'

SYMBOLS = ('STATS', 'RUN_SECONDS_SYM')
MAGIC = 0x44544D31
STAGE = 2
RUN_US = 3
RUN_SECONDS = 4
ROLE = 5
PHY = 6
RF_CH = 7
BLE_CH = 8
TX_COUNT = 9
RX_OK = 10
RX_CRC_ERR = 11
ARM_ERRORS = 12
COMMAND_FAIL = 13
TEST_END_COUNT = 14
STOP_FAIL = 15
LAST_STATUS = 16
STATS_WORDS = 24
STAGE_DONE = 3


def nm_symbols(elf, nm):
    out = {}
    text = Path(nm).read_text() if False else None
    import subprocess

    raw = subprocess.check_output([nm, str(elf)], text=True)
    for line in raw.splitlines():
        parts = line.split()
        if len(parts) >= 3 and parts[-1] in SYMBOLS:
            out[parts[-1]] = int(parts[0], 16)
    missing = [s for s in SYMBOLS if s not in out]
    if missing:
        raise RuntimeError(f'missing symbols: {missing}')
    return out


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--elf', type=Path, default=DEFAULT_ELF)
    parser.add_argument('--smoke-elf', type=Path, default=SMOKE)
    parser.add_argument('--nm', default=NM)
    parser.add_argument('--expect-role', type=int, choices=(1, 2), default=1,
                        help='1=RX DUT, 2=TX DUT')
    parser.add_argument('--min-rx', type=int, default=1,
                        help='minimum RX_OK (or TEST_END_COUNT for RX role)')
    parser.add_argument('--settle', type=float, default=1.0)
    parser.add_argument('--seconds', type=float, default=10.0,
                        help='DUT finite-run length (must match firmware RUN_SECONDS)')
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=False)

    if not args.elf.is_file():
        raise SystemExit(f'missing elf: {args.elf}')
    elf_sha = hashlib.sha256(args.elf.read_bytes()).hexdigest()
    metadata = {
        'probe': PROBE,
        'elf': str(args.elf),
        'elf_sha256': elf_sha,
        'expect_role': args.expect_role,
        'errors': [],
    }

    symbols = nm_symbols(args.elf, args.nm)
    (args.out / 'symbols.json').write_text(json.dumps(
        {k: hex(v) for k, v in symbols.items()}, indent=2) + '\n')

    io.flash(args.elf, args.out, 'dut')
    # CH585 BLE can stay idle after download-start; reset so the finite run begins
    # (same class of issue as rf-smoke post-flash). Do not probe-read before the
    # wait — attach halts the core.
    import subprocess
    subprocess.run(
        ['probe-rs', 'reset', *PROBE],
        check=False,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    run_seconds = args.seconds
    time.sleep(args.settle + run_seconds + 1.5)

    stats = io.read32(symbols['STATS'], STATS_WORDS, args.out / 'stats.txt')
    metadata['stats'] = stats
    (args.out / 'stats.json').write_text(json.dumps(stats) + '\n')

    errors = []
    if stats[0] != MAGIC:
        errors.append(f'magic {stats[0]:#x} != {MAGIC:#x}')
    if stats[STAGE] != STAGE_DONE:
        errors.append(f'stage {stats[STAGE]} != done({STAGE_DONE})')
    if stats[COMMAND_FAIL]:
        errors.append(f'command_fail={stats[COMMAND_FAIL]}')
    if stats[STOP_FAIL]:
        errors.append(f'stop_fail={stats[STOP_FAIL]}')
    if stats[ROLE] != args.expect_role:
        errors.append(f'role {stats[ROLE]} != expected {args.expect_role}')
    if args.expect_role == 1:
        if stats[RX_OK] < args.min_rx and stats[TEST_END_COUNT] < args.min_rx:
            errors.append(
                f'rx_ok={stats[RX_OK]} test_end={stats[TEST_END_COUNT]} '
                f'< min_rx={args.min_rx} (peer missing or RF mismatch)')
    else:
        if stats[TX_COUNT] < 1 and stats[TEST_END_COUNT] < 1:
            errors.append('tx produced no packets')

    metadata['errors'] = errors
    if not errors:
        try:
            if not args.smoke_elf.is_file():
                raise RuntimeError(f'missing smoke elf: {args.smoke_elf}')
            io.flash(args.smoke_elf, args.out, 'smoke', check_idle=True)
            metadata['smoke_recovery'] = 'flash verify and debug boot'
        except Exception as error:
            errors.append(f'smoke recovery: {type(error).__name__}: {error}')
            metadata['errors'] = errors

    (args.out / 'metadata.json').write_text(json.dumps(metadata, indent=2) + '\n')
    if errors:
        print('FAIL:', '; '.join(errors))
        print(f"  role={stats[ROLE]} phy={stats[PHY]} rf={stats[RF_CH]} "
              f"tx={stats[TX_COUNT]} rx_ok={stats[RX_OK]} "
              f"crc_err={stats[RX_CRC_ERR]} end={stats[TEST_END_COUNT]}")
        sys.exit(1)
    print('PASS',
          f"role={stats[ROLE]} phy={stats[PHY]} rf={stats[RF_CH]} "
          f"tx={stats[TX_COUNT]} rx_ok={stats[RX_OK]} "
          f"crc_err={stats[RX_CRC_ERR]} end={stats[TEST_END_COUNT]}")


if __name__ == '__main__':
    main()
