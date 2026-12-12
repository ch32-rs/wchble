#!/usr/bin/env python3
"""Run the CH585 extended scanner and check the X2a marker report.

The scanner image is flashed to the fixed CH585 probe and left running for
RUN_SECONDS. It must receive an ADV_EXT_IND from the X2a advertiser
(`ch585-trouble-gatt --features x2-ext-adv[-2m]`) running on another board,
follow the AuxPtr, and report the 128-byte marker byte-for-byte.

The peer board is not flashed here. Start the advertiser first, then run this
script; a missing peer shows up as zero reports, not as a retry.
"""
import argparse
import hashlib
import importlib.util
import json
import subprocess
import sys
import time
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


io = load('ch585_scannable_runner', ROOT / 'examples/ch585-scannable/tools/run.py')
p3 = load('ch585_peripheral_runner', ROOT / 'examples/ch585-peripheral/tools/run.py')
PROBE, NM = io.PROBE, io.NM
EXAMPLE = ROOT / 'examples/ch585-ext-scan'
DEFAULT_ELF = EXAMPLE / 'target/riscv32imc-unknown-none-elf/release/ch585-ext-scan'
SMOKE = ROOT / 'examples/ch585-rf-smoke/target/riscv32imc-unknown-none-elf/release/ch585-rf-smoke'

SYMBOLS = ('STATS', 'EVENT_DATA', 'REPORT_DATA', 'RUN_SECONDS_SYM')
SYNC_SYMBOLS = ('SYNC_DATA',)
MAGIC = 0x45585331
STAGE = 2
RUN_US = 3
RUN_SECONDS = 4
WINDOWS = 5
ARM_ERRORS = 6
TIMEOUTS = 7
COMPLETIONS = 8
CRC_ERR = 9
PRIMARY_SEEN = 10
PRIMARY_EXT = 11
PRIMARY_NO_AUX = 12
AUX_OK = 13
AUX_FAIL = 14
CHAIN_OK = 16
CHAIN_FAIL = 17
REPORTS = 18
REPORTS_DROPPED = 19
LAST_DATA_LEN = 20
LAST_SID = 21
LAST_PRIMARY_PHY = 22
LAST_SECONDARY_PHY = 23
LAST_EVENT_TYPE = 24
LAST_AUX_CHANNEL = 25
LAST_AUX_OFFSET_US = 26
SCAN_ENABLED = 27
SCAN_TIMEOUT = 28
COMMAND_FAIL = 33
SYNC_STATE = 35
SYNC_EVENTS = 36
SYNC_MISSES = 37
SYNC_DATA_LEN = 38
SYNC_SID = 39
SYNC_INTERVAL = 40
SYNC_RSSI = 41
SYNC_CONFIRMED = 42
SYNC_PHY = 43
LAST_PERIODIC_INTERVAL = 48

EVENT_DATA_BYTES = 240
STATS_WORDS = 52


def marker():
    data = bytearray(128)
    data[0] = 127
    data[1] = 0xFF
    data[2] = ord('W')
    data[3] = ord('C')
    for i in range(4, 124):
        data[i] = (i * 7 + 5) & 0xFF
    data[124:128] = zlib.crc32(bytes(data[:124])).to_bytes(4, 'little')
    return bytes(data)


def symbols_from(text, required=SYMBOLS):
    symbols = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) == 3 and parts[2] in SYMBOLS + SYNC_SYMBOLS:
            symbols[parts[2]] = int(parts[0], 16)
    missing = set(required) - set(symbols)
    if missing:
        raise ValueError(f'missing ELF observation symbols: {sorted(missing)}')
    return symbols


def read_bytes(words):
    raw = b''.join(word.to_bytes(4, 'little') for word in words)
    return raw[:EVENT_DATA_BYTES]


def common_errors(stats, run_seconds):
    errors = []
    if stats[0] != MAGIC or stats[1] != 1:
        errors.append('unexpected statistics magic or version')
    if stats[STAGE] != 3:
        errors.append(f'firmware did not finish cleanly (stage={stats[STAGE]})')
    if stats[COMMAND_FAIL]:
        errors.append('an HCI setup command failed')
    if not run_seconds * 1_000_000 - 50_000 <= stats[RUN_US] <= run_seconds * 1_000_000 + 300_000:
        errors.append(f'run duration {stats[RUN_US]} us is outside the expected window')
    if stats[ARM_ERRORS]:
        errors.append(f'{stats[ARM_ERRORS]} RX arm/channel errors')
    return errors


def evaluate(stats, event_data, expected_secondary, run_seconds):
    errors = common_errors(stats, run_seconds)
    if stats[WINDOWS] == 0:
        errors.append('no RX window was armed')
    if stats[SCAN_TIMEOUT]:
        errors.append('scan duration expired unexpectedly')
    if stats[PRIMARY_SEEN] == 0:
        errors.append('no advertising PDU was received')
    if stats[PRIMARY_EXT] == 0:
        errors.append('no ADV_EXT_IND was received')
    if stats[AUX_OK] == 0:
        errors.append('no auxiliary packet was followed')
    if stats[REPORTS] == 0:
        errors.append('no extended report was queued')
    if stats[REPORTS_DROPPED]:
        errors.append(f'{stats[REPORTS_DROPPED]} extended reports were dropped')
    if stats[LAST_DATA_LEN] != 128:
        errors.append(f'report data length {stats[LAST_DATA_LEN]} != 128')
    if stats[LAST_SECONDARY_PHY] != expected_secondary:
        errors.append(
            f'secondary PHY {stats[LAST_SECONDARY_PHY]} != {expected_secondary}')
    if stats[LAST_EVENT_TYPE] & 0x60:
        errors.append(f'report data status is incomplete ({stats[LAST_EVENT_TYPE]:#x})')
    if stats[LAST_SID] != 0:
        errors.append(f'ADI SID {stats[LAST_SID]} != 0')
    expected = marker()
    if event_data[:128] != expected:
        errors.append('reported AdvData does not match the X2a marker')
    return errors


def evaluate_sync(stats, sync_data, expected_secondary, run_seconds):
    errors = common_errors(stats, run_seconds)
    if not stats[SYNC_CONFIRMED]:
        errors.append('periodic sync was never established')
    if stats[SYNC_STATE] != 2:
        errors.append(f'firmware did not stay synced (sync state={stats[SYNC_STATE]})')
    if stats[SYNC_EVENTS] == 0:
        errors.append('no periodic advertising report was queued')
    # Fixture interval is 128 slots (160 ms); require the announced value.
    if stats[SYNC_INTERVAL] != 128:
        errors.append(f'periodic interval {stats[SYNC_INTERVAL]} != 128')
    # 0x0d must also surface SyncInfo's interval when the AUX carried it.
    if stats[LAST_PERIODIC_INTERVAL] not in (0, 128):
        errors.append(
            f'extended report periodic interval {stats[LAST_PERIODIC_INTERVAL]} unexpected')
    if stats[LAST_PERIODIC_INTERVAL] == 0 and stats[SYNC_EVENTS]:
        errors.append('HCI 0x0d Periodic_Advertising_Interval stayed 0 despite SyncInfo')
    # Allow a small number of misses on a 30 s run; large miss counts fail.
    if stats[SYNC_MISSES] > max(3, stats[SYNC_EVENTS] // 20):
        errors.append(
            f'too many periodic misses ({stats[SYNC_MISSES]} vs {stats[SYNC_EVENTS]} reports)')
    if stats[REPORTS_DROPPED]:
        errors.append(f'{stats[REPORTS_DROPPED]} reports were dropped under backpressure')
    if stats[SYNC_DATA_LEN] != 128:
        errors.append(f'periodic data length {stats[SYNC_DATA_LEN]} != 128')
    if stats[SYNC_SID] != 0:
        errors.append(f'periodic SID {stats[SYNC_SID]} != 0')
    if stats[SYNC_PHY] != expected_secondary:
        errors.append(f'periodic PHY {stats[SYNC_PHY]} != {expected_secondary}')
    # Last HCI 0x0f payload only: earlier reports are overwritten in SYNC_DATA.
    if sync_data[:128] != marker():
        errors.append('last periodic AdvData does not match the X2a marker')
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--elf', type=Path, default=DEFAULT_ELF)
    parser.add_argument('--smoke-elf', type=Path, default=SMOKE)
    parser.add_argument('--nm', default=NM)
    parser.add_argument('--run-seconds', type=int, default=30)
    parser.add_argument('--secondary-phy', choices=('1m', '2m'), default='1m')
    parser.add_argument('--sync', action='store_true',
                        help='ELF was built with --features sync; expect periodic reports')
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=False)
    elf = args.elf.resolve()
    expected_secondary = 1 if args.secondary_phy == '1m' else 2
    metadata = {
        'probe': PROBE,
        'round': 'periodic sync' if args.sync else 'extended scan',
        'secondary_phy': expected_secondary,
        'peer': 'X2a advertiser on a separate board; not flashed by this runner',
    }
    errors = []
    try:
        image = elf.read_bytes()
        metadata['elf_sha256'] = hashlib.sha256(image).hexdigest()
        (args.out / 'firmware.elf').write_bytes(image)
        nm_text = subprocess.check_output([args.nm, str(elf)], text=True)
        required = SYMBOLS + (SYNC_SYMBOLS if args.sync else ())
        symbols = symbols_from(nm_text, required)
        metadata['symbols'] = symbols
        # RUN_SECONDS_SYM lives in flash; read it through the ELF view.
        run_seconds = p3.embedded_u32(image, symbols['RUN_SECONDS_SYM'])
        metadata['embedded_run_seconds'] = run_seconds
        if run_seconds != args.run_seconds:
            raise ValueError(
                f'ELF RUN_SECONDS={run_seconds}, but --run-seconds={args.run_seconds}')

        io.flash(elf, args.out, 'test', check_idle=False)
        wait = time.monotonic() + run_seconds + 3
        while time.monotonic() < wait:
            time.sleep(max(0, wait - time.monotonic()))

        stats = io.read32(symbols['STATS'], STATS_WORDS, args.out / 'stats.txt')
        last = io.read32(symbols['EVENT_DATA'], EVENT_DATA_BYTES // 4,
                         args.out / 'event_data.txt')
        report_data = io.read32(symbols['REPORT_DATA'], 128,
                                args.out / 'report_data.txt')
        metadata['stats'] = stats
        metadata['event_data'] = read_bytes(last).hex()
        metadata['report_data'] = read_bytes(report_data).hex()
        (args.out / 'stats.json').write_text(json.dumps(stats, indent=2) + '\n')
        if args.sync:
            sync_data = read_bytes(io.read32(symbols['SYNC_DATA'], 60,
                                             args.out / 'sync_data.txt'))
            metadata['sync_data'] = sync_data[:128].hex()
            errors += evaluate_sync(stats, sync_data, expected_secondary, run_seconds)
        else:
            errors += evaluate(stats, read_bytes(last), expected_secondary, run_seconds)
        metadata['errors'] = errors
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        errors.append(f'{type(error).__name__}: {error}')
        metadata['errors'] = errors

    if not errors:
        try:
            io.flash(args.smoke_elf, args.out, 'smoke', check_idle=True)
            metadata['smoke_recovery'] = 'flash verify and debug boot'
        except (OSError, RuntimeError, subprocess.SubprocessError) as error:
            errors.append(f'smoke recovery: {type(error).__name__}: {error}')
            metadata['errors'] = errors

    (args.out / 'metadata.json').write_text(json.dumps(metadata, indent=2) + '\n')
    for error in errors:
        print(f'FAIL: {error}', file=sys.stderr)
    print(json.dumps({'errors': errors, 'out': str(args.out)}))
    return 1 if errors else 0


if __name__ == '__main__':
    sys.exit(main())
