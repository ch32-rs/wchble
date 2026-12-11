#!/usr/bin/env python3
"""Run the X3.5b multi-link round: one Peripheral link plus three Centrals.

The DUT image (built with `--features multi-link,long-run`) advertises
`wch585-p4` for a macOS central and simultaneously connects outbound to three
`mac_peripheral` fixtures advertising the 16-bit UUIDs FFF1/FFF2/FFF3 with
plain permissions. Each outbound link runs one discovery/read/write/notify
cycle; the links are then held while the runner reads the counters.

Each outbound link needs an advertiser on a separate Bluetooth controller.
macOS CBPeripheralManager instances on one Mac share the controller address,
so three local processes are not three peers; the runner reports that collapse
as a peer-limited error.

Hardware policy is inherited from the P4 runner: fixed probe, one retained
preflight session before every flash, no probe access while RF may run, and
the full RUN_SECONDS + 3 s wait before any read. Failures are never retried.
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
EXAMPLE = ROOT / 'examples/ch585-trouble-gatt'
sys.path.insert(0, str(EXAMPLE / 'tools'))


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gatt = _load('ch585_gatt_run', EXAMPLE / 'tools/run.py')
cp = _load('ch585_cp_run', EXAMPLE / 'tools/cp_run.py')
io, PROBE, NM = gatt.io, gatt.PROBE, gatt.NM
SMOKE = gatt.SMOKE
wait_until = gatt.wait_until
FAILURES = gatt.FAILURES

DEFAULT_ELF = EXAMPLE / 'target/riscv32imc-unknown-none-elf/release/ch585-trouble-gatt'
STAT_NAMES = gatt.STAT_NAMES
HOST_NAMES = gatt.HOST_NAMES
FIRST_ANCHOR = cp.FIRST_ANCHOR
EVENTS = cp.EVENTS
RX_DONE = cp.RX_DONE
TX_LATE = cp.TX_LATE
CONNECT_FAIL = cp.CONNECT_FAIL
PERIPHERAL = EXAMPLE / 'tools/mac_peripheral.swift'
CENTRAL = EXAMPLE / 'tools/central.swift'
TARGETS = ['wch585-c1', 'wch585-c2', 'wch585-c3']
TARGET_UUIDS = ['FFF1', 'FFF2', 'FFF3']
INBOUND_NAME = 'wch585-p4'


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
    # Three outbound cycles: 2 reads, 1 write, 1 notification, 1 subscribe each;
    # the inbound P4 cycle adds its own reads/writes/notifications.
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
        events = [row.get('event') for row in rows]
        if 'advertising' not in events:
            errors.append(f'{name} never advertised')
        if 'subscribed' not in events:
            errors.append(f'{name} saw no central subscription')
        if 'write' not in events:
            errors.append(f'{name} saw no write')
    if not outbound_only:
        if inbound.get('event') != 'summary':
            errors.append('the inbound macOS central has no completion summary')
        elif inbound.get('exit_code') != 0:
            errors.append(f'inbound central exit_code={inbound.get("exit_code")}')
    return errors


def read_jsonl(path):
    rows = []
    for line in path.read_text(errors='replace').splitlines():
        line = line.strip()
        if not line.startswith('{'):
            continue
        try:
            rows.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    return rows


def wait_advertising(path, process, label):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if 'advertising' in path.read_text(errors='replace'):
            return
        if process.poll() is not None:
            raise RuntimeError(f'{label} exited before advertising')
        time.sleep(0.1)
    raise RuntimeError(f'{label} never advertised')


def execute(args):
    args.out.mkdir(parents=True, exist_ok=False)
    errors = []
    metadata = {
        'probe': PROBE,
        'round': 'X3.5b multi-link',
        'targets': TARGETS,
        'inbound': INBOUND_NAME,
        'run_seconds': args.run_seconds,
        'restart': 'verified idle then debug boot; not a power cycle',
    }
    fixtures = {}
    processes = {}
    client = None
    logs = {}

    try:
        archived, smoke = args.out / 'firmware.elf', args.out / 'smoke.elf'
        shutil.copyfile(args.elf, archived)
        shutil.copyfile(args.smoke_elf, smoke)
        image = archived.read_bytes()
        metadata['elf_sha256'] = hashlib.sha256(image).hexdigest()
        metadata['smoke_sha256'] = hashlib.sha256(smoke.read_bytes()).hexdigest()
        nm_text = io.command([NM, str(archived)], args.out / 'symbols.txt')
        symbols = gatt.observation_symbols(nm_text, image, [('SCAN_MATCH', 12)])
        metadata['symbols'] = symbols
        metadata['ram_layout'] = gatt.validate_ram_layout(image, symbols)
        embedded = gatt.embedded_u32(image, symbols['RUN_SECONDS'])
        metadata['embedded_run_seconds'] = embedded
        if embedded != args.run_seconds:
            raise ValueError(
                f'ELF RUN_SECONDS={embedded}, but --run-seconds={args.run_seconds}')

        # Outbound fixtures must advertise before the DUT boots: its scan
        # budget is bounded and failures are not retried.
        for index, name in enumerate(TARGETS):
            log_path = args.out / f'{name}.jsonl'
            handle = log_path.open('w')
            process = subprocess.Popen(
                ['swift', str(PERIPHERAL), name, 'plain', TARGET_UUIDS[index]],
                stdout=handle, stderr=subprocess.STDOUT, start_new_session=True)
            processes[name] = process
            logs[name] = handle
            wait_advertising(log_path, process, name)
            fixtures[name] = read_jsonl(log_path)
        time.sleep(1.0)

        io.flash(archived, args.out, 'test', check_idle=False)
        safe_read_at = time.monotonic() + embedded + 3

        if not args.no_inbound:
            source = args.out / 'central.swift'
            binary = (args.out / 'central').resolve()
            shutil.copyfile(CENTRAL, source)
            io.command(['swiftc', str(source), '-o', str(binary)],
                       args.out / 'central-build.log', timeout=120)
            # One radio cannot scan densely and advertise at the same time. Let
            # the DUT finish its outbound connects first; advertising is then
            # continuous and the inbound central can land on an adv window.
            time.sleep(args.inbound_delay)
            client_args = [str(binary), '--cycles', '1', '--timeout', str(args.timeout),
                           '--name', INBOUND_NAME]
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

        wait_until(safe_read_at)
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

        host = observations.get('HOST_STATS', [])
        stats = observations.get('STATS', [])
        for name in TARGETS:
            fixtures[name] = read_jsonl(args.out / f'{name}.jsonl')
            metadata[f'{name}_events'] = len(fixtures[name])
        errors += evaluate_host(host, stats, fixtures, metadata.get('client_summary', {}),
                                args.no_inbound)
        metadata['observations'] = observations
        metadata['errors'] = errors
    except FAILURES as error:
        errors.append(f'{type(error).__name__}: {error}')
        metadata['errors'] = errors
    finally:
        if client is not None and client.poll() is None:
            try:
                client.terminate()
                client.wait(timeout=5)
            except FAILURES:
                client.kill()
        for process in processes.values():
            try:
                process.terminate()
                process.wait(timeout=5)
            except FAILURES:
                process.kill()
        for handle in logs.values():
            handle.close()

    if not errors:
        try:
            io.flash(smoke, args.out, 'smoke', check_idle=True)
            metadata['smoke_recovery'] = 'flash verify and debug boot'
        except FAILURES as error:
            errors.append(f'smoke recovery: {type(error).__name__}: {error}')
            metadata['errors'] = errors

    (args.out / 'metadata.json').write_text(json.dumps(metadata, indent=2) + '\n')
    for error in errors:
        print(f'FAIL: {error}', file=sys.stderr)
    print(json.dumps({'errors': errors, 'out': str(args.out)}))
    return 1 if errors else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--elf', type=Path, default=DEFAULT_ELF)
    parser.add_argument('--smoke-elf', type=Path, default=SMOKE)
    parser.add_argument('--run-seconds', type=int, default=360)
    parser.add_argument('--timeout', type=float, default=30.0)
    parser.add_argument('--inbound-delay', type=float, default=15.0,
                        help='seconds after flash before the inbound central starts')
    parser.add_argument('--no-inbound', action='store_true',
                        help='outbound-only diagnostic round; skip the macOS central')
    args = parser.parse_args()
    return execute(args)


if __name__ == '__main__':
    sys.exit(main())
