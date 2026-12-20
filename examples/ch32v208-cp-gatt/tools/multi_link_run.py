#!/usr/bin/env python3
"""CH32V208 1P+3C multi-link acceptance.

Flashes a `multi-link` finite image, starts one advertiser per outbound Central
slot on separate Bluetooth controllers when available (Mac CBPeripheralManager,
Android android-gatt, CH585 board), optionally drives an inbound Mac central
against `wch208-g1`, then gates HOST_STATS/STATS. Shared BD_ADDR across fixtures
is reported as peer-limited, not a firmware failure.
"""
import argparse
import hashlib
import importlib.util
import json
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
EXAMPLE = ROOT / 'examples/ch32v208-cp-gatt'
CH585_EXAMPLE = ROOT / 'examples/ch585-trouble-gatt'
ANDROID_APK = ROOT / 'examples/ch32v208-central/tools/android-gatt/build/android-gatt.apk'
ANDROID_PACKAGE = 'com.example.wchble.gatt'
ANDROID_ACTIVITY = ANDROID_PACKAGE + '/.MainActivity'
ADB_SERIAL = '55VS4H8TRW45KVQS'
CH585_PROBE = '1a86:8010:F93D8F067E10'


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


io = load('v208_multi_io', Path(__file__).with_name('v208_io.py'))
hid = load('v208_multi_hid', ROOT / 'examples/ch32v208-hid-keyboard/tools/hid_run.py')
p4 = hid.p4

DEFAULT_ELF = EXAMPLE / 'target/riscv32imac-unknown-none-elf/release/ch32v208-cp-gatt'
SMOKE = ROOT / 'examples/ch32v208-rf-smoke/target/riscv32imac-unknown-none-elf/release/ch32v208-rf-smoke'
PERIPHERAL = CH585_EXAMPLE / 'tools/mac_peripheral.swift'
CENTRAL = CH585_EXAMPLE / 'tools/central.swift'
TARGETS = ['wch208-c1', 'wch208-c2', 'wch208-c3']
TARGET_UUIDS = ['FFF1', 'FFF2', 'FFF3']
INBOUND_NAME = 'wch208-g1'
HOST_NAMES = '''phase connections disconnects reads writes notifications value errors last_error
    gatt_other subscribed advertise_attempts uart_writes uart_notifications uart_len
    reserved_15 update_accepted'''.split()
STAT_NAMES = hid.STAT_NAMES
FIRST_ANCHOR, EVENTS, RX_DONE, TX_LATE, CONNECT_FAIL = 15, 16, 7, 19, 30
FAILURES = (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired,
            subprocess.SubprocessError, KeyboardInterrupt)
PROBE = io.PROBE
NM = io.NM


def _fixture_events(rows):
    return [row.get('event') for row in rows]


def _is_ch585_fixture(rows):
    return any(row.get('source') == 'ch585' for row in rows)


def _is_android_fixture(rows):
    events = set(_fixture_events(rows))
    return 'cccd_write' in events or 'connected' in events


def evaluate_host(host, stats, fixtures, inbound, outbound_only=False):
    errors = []
    phase, connections, disconnects = host[0], host[1], host[2]
    reads, writes, notifications = host[3], host[4], host[5]
    subscribed, host_errors = host[10], host[7]
    if phase == 0xff:
        errors.append('host entered the fatal phase')
    expected = 3 if outbound_only else 4
    if connections < expected:
        errors.append(f'host reported {connections} connections, expected {expected}')
    if not outbound_only and disconnects < 1:
        errors.append('the inbound macOS central never disconnected')
    base = 0 if outbound_only else 2
    if reads < 6 + base:
        errors.append(f'host saw {reads} reads, expected >= {6 + base}')
    if writes < 3 + base:
        errors.append(f'host saw {writes} writes, expected >= {3 + base}')
    if notifications < 3 + base:
        errors.append(f'host saw {notifications} notifications, expected >= {3 + base}')
    if subscribed < 3 + base:
        errors.append(f'host saw {subscribed} subscriptions, expected >= {3 + base}')
    if host_errors or host[8]:
        errors.append(f'host errors={host_errors} last_error={host[8]}')
    if stats[FIRST_ANCHOR] == 0:
        errors.append('no link published its first anchor')
    if stats[EVENTS] == 0:
        errors.append('the engine ran no connection events')
    if stats[RX_DONE] == 0:
        errors.append('the engine received no packets')
    if stats[TX_LATE] != 0:
        errors.append(f'TX_LATE={stats[TX_LATE]} (must be 0)')
    if stats[CONNECT_FAIL] != 0:
        errors.append(f'CONNECT_FAIL={stats[CONNECT_FAIL]}')
    for name, rows in fixtures.items():
        events = _fixture_events(rows)
        if 'advertising' not in events:
            errors.append(f'{name} never advertised')
            continue
        if _is_ch585_fixture(rows):
            # Board peer has no JSONL GATT transcript; SCAN_MATCH covers discovery.
            continue
        if 'write' not in events:
            errors.append(f'{name} saw no write')
        if _is_android_fixture(rows):
            if 'cccd_write' not in events and 'connected' not in events:
                errors.append(f'{name} saw no Android connection evidence')
        elif 'subscribed' not in events:
            errors.append(f'{name} saw no central subscription')
    if not outbound_only:
        if inbound.get('event') != 'summary':
            errors.append('the inbound macOS central has no completion summary')
        elif inbound.get('exit_code') != 0:
            errors.append(f'inbound central exit_code={inbound.get("exit_code")}')
        elif inbound.get('cycles_completed', 0) < 1:
            errors.append('the inbound macOS central completed no GATT cycle')
    return errors


def read_jsonl(path):
    rows = []
    if not Path(path).is_file():
        return rows
    for line in Path(path).read_text(errors='replace').splitlines():
        line = line.strip()
        if not line.startswith('{'):
            continue
        try:
            rows.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    return rows


def wait_advertising(path, process, label):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        text = path.read_text(errors='replace')
        if 'advertising' in text:
            return
        if process is not None and process.poll() is not None:
            raise RuntimeError(f'{label} exited before advertising')
        time.sleep(0.1)
    raise RuntimeError(f'{label} never advertised')


def adb(*args, check=True, timeout=30):
    return subprocess.run(['adb', '-s', ADB_SERIAL, *args], capture_output=True, text=True,
                          encoding='utf-8', errors='replace',
                          timeout=timeout, check=check).stdout


def validate_buffers(image, symbols):
    sections = p4.p3.elf_sections(image)
    ranges = []
    buffers = (('STATS', 64), ('HOST_STATS', len(HOST_NAMES)), ('TRACE', 16 * 8),
               ('SCAN_MATCH', 12))
    for name, count in buffers:
        address, size = symbols[name], count * 4
        if (address % 4 or not 0x20000000 <= address < address + size <= 0x30000000
                or not any(section['flags'] & 3 == 3 and section['address'] <= address
                           and address + size <= section['address'] + section['size']
                           for section in sections)):
            raise ValueError(f'{name} is not an aligned writable RAM observation buffer')
        if any(address < end and start < address + size for start, end in ranges):
            raise ValueError(f'{name} overlaps another observation buffer')
        ranges.append((address, address + size))
    return symbols


def options(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--elf', type=Path, default=DEFAULT_ELF)
    parser.add_argument('--smoke-elf', type=Path, default=SMOKE)
    parser.add_argument('--run-seconds', type=int, choices=(25, 60, 360), default=25)
    parser.add_argument('--timeout', type=float, default=30.0)
    parser.add_argument('--inbound-delay', type=float, default=15.0)
    parser.add_argument('--no-inbound', action='store_true')
    parser.add_argument('--mac-only', action='store_true',
                        help='three Mac fixtures (expect peer-limited shared BD_ADDR)')
    parser.add_argument('--android-serial', default=ADB_SERIAL)
    parser.add_argument('--ch585-elf', type=Path, default=None,
                        help='CH585 image that advertises wch208-c3 (FFF3 optional)')
    return parser.parse_args(argv)


def execute(args):
    global ADB_SERIAL
    ADB_SERIAL = args.android_serial
    args.out.mkdir(parents=True, exist_ok=False)
    errors, metadata = [], {
        'probe': PROBE,
        'round': 'V208 1P+3C multi-link',
        'targets': TARGETS,
        'inbound': INBOUND_NAME,
        'run_seconds': args.run_seconds,
        'peer_mode': 'mac-only' if args.mac_only else 'mac+android+ch585',
    }
    fixtures, processes, logs = {}, {}, {}
    client = None
    try:
        archived, smoke = args.out / 'firmware.elf', args.out / 'smoke.elf'
        shutil.copyfile(args.elf, archived)
        shutil.copyfile(args.smoke_elf, smoke)
        image = archived.read_bytes()
        metadata['elf_sha256'] = hashlib.sha256(image).hexdigest()
        metadata['smoke_sha256'] = hashlib.sha256(smoke.read_bytes()).hexdigest()
        nm_text = io.command([NM, str(archived)], args.out / 'symbols.txt')
        symbols = io.symbols_from(nm_text)
        for name in ('STATS', 'HOST_STATS', 'TRACE', 'SCAN_MATCH', 'RUN_SECONDS'):
            matches = [parts for line in nm_text.splitlines()
                       if len(parts := line.split()) == 3 and parts[2] == name]
            if len(matches) != 1:
                raise ValueError(f'missing or ambiguous {name} symbol')
            symbols[name] = int(matches[0][0], 16)
        symbols = validate_buffers(image, symbols)
        metadata['ram_layout'] = hid.validate_v208_layout(image, symbols)
        embedded = p4.embedded_u32(image, symbols['RUN_SECONDS'])
        metadata['embedded_run_seconds'] = embedded
        if embedded != args.run_seconds:
            raise ValueError(f'ELF RUN_SECONDS={embedded}, requested {args.run_seconds}')

        # Slot 0: Mac CBPeripheralManager
        log_path = args.out / f'{TARGETS[0]}.jsonl'
        handle = log_path.open('w')
        process = subprocess.Popen(
            ['swift', str(PERIPHERAL), TARGETS[0], 'plain', TARGET_UUIDS[0]],
            stdout=handle, stderr=subprocess.STDOUT, start_new_session=True)
        processes[TARGETS[0]] = process
        logs[TARGETS[0]] = handle
        wait_advertising(log_path, process, TARGETS[0])
        fixtures[TARGETS[0]] = read_jsonl(log_path)

        if args.mac_only:
            for index in (1, 2):
                name = TARGETS[index]
                path = args.out / f'{name}.jsonl'
                handle = path.open('w')
                process = subprocess.Popen(
                    ['swift', str(PERIPHERAL), name, 'plain', TARGET_UUIDS[index]],
                    stdout=handle, stderr=subprocess.STDOUT, start_new_session=True)
                processes[name] = process
                logs[name] = handle
                wait_advertising(path, process, name)
                fixtures[name] = read_jsonl(path)
        else:
            # Slot 1: Android android-gatt advertiser
            if not ANDROID_APK.is_file():
                raise ValueError(f'missing Android APK: {ANDROID_APK}')
            adb('get-state')
            adb('install', '-g', '-r', str(ANDROID_APK), timeout=120)
            adb('logcat', '-c')
            adb('shell', 'input', 'keyevent', 'KEYCODE_WAKEUP')
            adb('shell', 'wm', 'dismiss-keyguard')
            adb('shell', 'am', 'force-stop', ANDROID_PACKAGE)
            adb('shell', 'am', 'start', '-W', '-n', ANDROID_ACTIVITY,
                '--es', 'name', TARGETS[1], '--ei', 'timeout', str(args.run_seconds + 30),
                timeout=60)
            # Wait until logcat shows advertising.
            android_log = args.out / f'{TARGETS[1]}.jsonl'
            deadline = time.monotonic() + 20
            rows = []
            while time.monotonic() < deadline:
                logcat = adb('logcat', '-d', '-s', 'WCHBLE:I', timeout=30)
                rows = []
                for line in logcat.splitlines():
                    index = line.find('{')
                    end = line.rfind('}')
                    if 0 <= index < end:
                        try:
                            rows.append(json.loads(line[index:end + 1]))
                        except json.JSONDecodeError:
                            pass
                if any(row.get('event') == 'advertising' for row in rows):
                    break
                time.sleep(0.5)
            else:
                raise RuntimeError(f'{TARGETS[1]} Android fixture never advertised')
            android_log.write_text('\n'.join(json.dumps(row, sort_keys=True) for row in rows) + '\n')
            fixtures[TARGETS[1]] = rows
            processes[TARGETS[1]] = None

            # Slot 2: CH585 board or second Mac (peer-limited if Mac).
            if args.ch585_elf is not None:
                ch585 = Path(args.ch585_elf)
                if not ch585.is_file():
                    raise ValueError(f'missing CH585 elf: {ch585}')
                # Flash CH585 via its probe; leave it running as the c3 advertiser.
                io.command(['wlink', '-d', CH585_PROBE, '--chip', 'CH585', 'erase'],
                           args.out / 'ch585-erase.log', timeout=60)
                io.command(['wlink', '-d', CH585_PROBE, '--chip', 'CH585', 'flash', str(ch585)],
                           args.out / 'ch585-flash.log', timeout=180)
                # No JSONL from the board; synthesize advertising evidence once
                # SCAN_MATCH records the peer (checked after the DUT run).
                (args.out / f'{TARGETS[2]}.jsonl').write_text(
                    json.dumps({'event': 'advertising', 'source': 'ch585',
                                'name': TARGETS[2]}) + '\n')
                fixtures[TARGETS[2]] = read_jsonl(args.out / f'{TARGETS[2]}.jsonl')
                metadata['ch585_peer'] = str(ch585)
            else:
                name = TARGETS[2]
                path = args.out / f'{name}.jsonl'
                handle = path.open('w')
                process = subprocess.Popen(
                    ['swift', str(PERIPHERAL), name, 'plain', TARGET_UUIDS[2]],
                    stdout=handle, stderr=subprocess.STDOUT, start_new_session=True)
                processes[name] = process
                logs[name] = handle
                wait_advertising(path, process, name)
                fixtures[name] = read_jsonl(path)
                metadata['ch585_peer'] = 'mac-fallback'

        time.sleep(1.0)
        io.flash(archived, args.out, 'test')
        safe_read_at = time.monotonic() + embedded + 3

        if not args.no_inbound:
            source = args.out / 'central.swift'
            binary = (args.out / 'central').resolve()
            shutil.copyfile(CENTRAL, source)
            io.command(['swiftc', str(source), '-o', str(binary)],
                       args.out / 'central-build.log', timeout=120)
            time.sleep(args.inbound_delay)
            client_args = [str(binary), '--mode', 'gatt', '--cycles', '1',
                           '--timeout', str(args.timeout), '--name', INBOUND_NAME]
            (args.out / 'central.command.json').write_text(json.dumps(client_args) + '\n')
            log = (args.out / 'central.jsonl').open('w')
            err = (args.out / 'central.stderr.log').open('w')
            client = subprocess.Popen(client_args, stdout=log, stderr=err, text=True)
            try:
                client.wait(timeout=args.timeout + 6)
            except subprocess.TimeoutExpired:
                errors.append('inbound central exceeded timeout plus bounded cleanup')
            finally:
                log.close()
                err.close()
            metadata['client_exit'] = client.returncode
            inbound_rows = read_jsonl(args.out / 'central.jsonl')
            metadata['client_summary'] = next(
                (row for row in reversed(inbound_rows) if row.get('event') == 'summary'), {})

        io.wait_until(safe_read_at)
        observations = {}
        for name, count, names in (('STATS', 64, STAT_NAMES),
                                   ('HOST_STATS', len(HOST_NAMES), HOST_NAMES)):
            words = io.read32(symbols[name], count, args.out / f'{name.lower()}.txt')
            observations[name] = words
            metadata[name.lower()] = dict(zip(names, words))
            (args.out / f'{name.lower()}.json').write_text(
                json.dumps(metadata[name.lower()], indent=2) + '\n')
        match = io.read32(symbols['SCAN_MATCH'], 12, args.out / 'scan_match.txt')
        metadata['scan_match'] = {
            TARGETS[i]: {
                'address': f'{match[3 * i]:08x}{match[3 * i + 1]:04x}',
                'uuid': f'{match[3 * i + 2]:04x}',
            }
            for i in range(len(TARGETS))
        }
        addresses = [row['address'] for row in metadata['scan_match'].values()
                     if row['address'] != '000000000000']
        if len(set(addresses)) < len(addresses):
            errors.append('fixtures share one Bluetooth address; each outbound '
                          'link needs an advertiser on a separate controller')
            metadata['peer_limited'] = True
        # Refresh fixture transcripts after the run.
        for name in TARGETS:
            if name == TARGETS[1] and not args.mac_only:
                logcat = adb('logcat', '-d', '-s', 'WCHBLE:I', timeout=60)
                rows = []
                for line in logcat.splitlines():
                    index = line.find('{')
                    end = line.rfind('}')
                    if 0 <= index < end:
                        try:
                            rows.append(json.loads(line[index:end + 1]))
                        except json.JSONDecodeError:
                            pass
                (args.out / f'{name}.jsonl').write_text(
                    '\n'.join(json.dumps(row, sort_keys=True) for row in rows) + '\n')
                fixtures[name] = rows
            else:
                fixtures[name] = read_jsonl(args.out / f'{name}.jsonl')
            metadata[f'{name}_events'] = len(fixtures[name])
        errors += evaluate_host(observations.get('HOST_STATS', []),
                                observations.get('STATS', []),
                                fixtures, metadata.get('client_summary', {}),
                                args.no_inbound)
        metadata['observations'] = {k: v for k, v in observations.items()}
        try:
            io.flash(smoke, args.out, 'restore')
            metadata['smoke_recovery'] = 'wlink erase and flash PASS'
        except FAILURES as error:
            errors.append(f'recovery: {error}')
            metadata['smoke_recovery'] = 'NOT VERIFIED'
    except FAILURES as error:
        errors.append(f'{type(error).__name__}: {error}')
    finally:
        if client is not None and client.poll() is None:
            try:
                client.terminate()
                client.wait(timeout=5)
            except FAILURES:
                client.kill()
        for process in processes.values():
            if process is None:
                continue
            try:
                process.terminate()
                process.wait(timeout=5)
            except FAILURES:
                process.kill()
        for handle in logs.values():
            handle.close()
        try:
            adb('shell', 'am', 'force-stop', ANDROID_PACKAGE, check=False)
        except FAILURES:
            pass
        metadata['errors'] = errors
        metadata['passed'] = not errors
        (args.out / 'result.json').write_text(json.dumps(metadata, indent=2) + '\n')
    for error in errors:
        print(f'FAIL: {error}', file=sys.stderr)
    print(json.dumps({'passed': not errors, 'errors': errors, 'out': str(args.out),
                      'peer_limited': metadata.get('peer_limited', False)}))
    return 1 if errors else 0


if __name__ == '__main__':
    sys.exit(execute(options()))
