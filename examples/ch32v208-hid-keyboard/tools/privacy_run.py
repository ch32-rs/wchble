#!/usr/bin/env python3
"""CH32V208 HID privacy / FAL acceptance.

Flashes a privacy (or fal-filter) finite image, drives the shared android-pair
APK against target `wch208-hid` over the encrypted `1000`/`1001` fixture, gates
PRIVACY_STATS the same way as CH585 `secure_run.py --mode privacy|fal`, and
restores smoke. FAL adds one Mac connect-probe from an unbonded central first.
"""
import argparse
import hashlib
import importlib.util
import json
import math
from pathlib import Path
import shutil
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[3]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


hid = load('v208_privacy_hid_run', Path(__file__).with_name('hid_run.py'))
secure = hid.secure
p4 = hid.p4
io = hid.io

EXAMPLE = ROOT / 'examples/ch32v208-hid-keyboard'
DEFAULT_ELF = EXAMPLE / 'target/riscv32imac-unknown-none-elf/release/ch32v208-hid-keyboard'
SMOKE = ROOT / 'examples/ch32v208-rf-smoke/target/riscv32imac-unknown-none-elf/release/ch32v208-rf-smoke'
APK = ROOT / 'examples/ch585-trouble-gatt/tools/android-pair/build/android-pair.apk'
CENTRAL = ROOT / 'examples/ch585-trouble-gatt/tools/central.swift'
PACKAGE = 'com.example.wchble.pair'
ACTIVITY = PACKAGE + '/.MainActivity'
SERIAL = '55VS4H8TRW45KVQS'
TARGET = 'wch208-hid'
STATS_MAGIC = hid.STATS_MAGIC
SECURITY_ENCRYPTED = 3
FAILURES = (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired,
            subprocess.SubprocessError, KeyboardInterrupt)
BASE_SYMBOLS = ('STATS', 'HOST_STATS', 'HID_STATS', 'SECURE_STATS', 'SEC_DIAG',
                'SEC_OPCODES', 'HOST_ERROR', 'BOND_STATS', 'BOND_ECHO',
                'CATT_STATS', 'PERIPHERAL_ADDRESS', 'TRACE', 'X1_STATS',
                'PRIVACY_STATS', 'RUN_SECONDS')


def adb(*args, check=True, timeout=30):
    return subprocess.run(['adb', '-s', SERIAL, *args], capture_output=True, text=True,
                          encoding='utf-8', errors='replace',
                          timeout=timeout, check=check).stdout


def validate_privacy_buffers(image, symbols):
    """Observation buffers for the V208 HID privacy image.

    CH585 `validate_observation_buffers` sizes HOST_STATS from the trouble-gatt
    table (17 words). V208 HID keeps 16 words and packs SECURE_STATS next to
    it, so that shared check falsely reports an overlap.
    """
    sections = p4.p3.elf_sections(image)
    ranges = []
    buffers = (('STATS', 64), ('HOST_STATS', 16), ('SECURE_STATS', 16),
               ('SEC_DIAG', 64), ('SEC_OPCODES', 96), ('HOST_ERROR', 32),
               ('BOND_STATS', 32), ('BOND_ECHO', 16), ('CATT_STATS', 16),
               ('PERIPHERAL_ADDRESS', 2), ('TRACE', 128 * 8),
               ('HID_STATS', 16), ('X1_STATS', 24), ('PRIVACY_STATS', 24))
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


def evaluate_security(sec, host, stats, run_seconds, encryptions=1):
    """V208 HID HOST_STATS layout: security is index 3, not CH585's index 15."""
    errors = []
    if len(sec) != 16:
        return ['invalid SECURE_STATS size']
    if sec[0] != secure.SEC_MAGIC or sec[1] & 0xff != 1:
        return [f'SECURE_STATS magic/version wrong: {sec[:2]}']
    flags = sec[1]
    if not flags & (1 << 8):
        errors.append('firmware did not pass the ADC entropy health check')
    if not flags & (1 << 9):
        errors.append('Host crypto RNG was not seeded')
    if not flags & (1 << 10):
        errors.append('controller DRBG was not seeded')
    minimum = {2: 1, 3: 1, 4: 1, 5: 1, 6: 1, 7: 1, 8: 2, 9: 2}
    for index, count in minimum.items():
        if sec[index] < count:
            errors.append(f'{secure.SEC_NAMES[index]}={sec[index]} < {count}')
    if sec[10] != encryptions:
        errors.append(f'encryption became active {sec[10]} times, expected {encryptions}')
    if sec[11]:
        errors.append(f'MIC failures: {sec[11]}')
    if sec[12]:
        errors.append(f'encryption errors: {sec[12]} (last 0x{sec[15]:02x})')
    if sec[14]:
        errors.append(f'plaintext START_ENC_REQ retransmissions: {sec[14]}')
    if len(host) != len(hid.HOST_NAMES):
        errors.append('invalid HOST_STATS size')
    elif host[hid.HOST_NAMES.index('security')] != SECURITY_ENCRYPTED:
        errors.append(f'Host security state={host[hid.HOST_NAMES.index("security")]}, '
                      f'expected encrypted ({SECURITY_ENCRYPTED})')
    errors.extend(evaluate_finite_run(stats, run_seconds, encryptions))
    return errors


def evaluate_finite_run(stats, run_seconds, connections=1):
    """V208 stop leaves LLE MODE cleared (0), unlike CH585 idle 0x30000."""
    errors = []
    if len(stats) != 64:
        return ['invalid STATS size']
    if stats[:3] != [STATS_MAGIC, 1, 9]:
        errors.append(f'firmware did not finish: magic/version/stage={stats[:3]}')
    if stats[33] & 3 or stats[34] != 0 or stats[22]:
        errors.append('RF stop was not clean (CMD/MODE/stop_err)')
    if not (run_seconds * 1_000_000 <= stats[32] <= (run_seconds + 3) * 1_000_000):
        errors.append('firmware runtime does not match the finite-run budget')
    if stats[14] != connections or stats[15] != connections:
        errors.append(f'expected {connections} connected link(s) with data: {stats[14:16]}')
    return errors


def build_probe(out):
    binary = out / 'central-probe'
    subprocess.run(['swiftc', '-O', '-o', str(binary), str(CENTRAL)],
                   check=True, capture_output=True, text=True, timeout=180)
    return binary


def run_connect_probe(args, out, binary):
    log = out / 'mac-probe.jsonl'
    command = [str(binary), '--mode', 'connect-probe', '--name', TARGET,
               '--timeout', str(args.probe_timeout),
               '--connect-wait', str(args.connect_wait)]
    with log.open('w') as stream:
        try:
            result = subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT,
                                    timeout=args.probe_timeout + 15)
            code = result.returncode
        except subprocess.TimeoutExpired:
            code = None
    rows = []
    for line in log.read_text().splitlines():
        try:
            rows.append(json.loads(line))
        except ValueError:
            continue
    return secure.evaluate_probe(rows, code)


def options(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--elf', type=Path, default=DEFAULT_ELF)
    parser.add_argument('--smoke-elf', type=Path, default=SMOKE)
    parser.add_argument('--nm', default=io.NM)
    parser.add_argument('--serial', default=SERIAL)
    parser.add_argument('--run-seconds', type=int, choices=(60, 360), default=60)
    parser.add_argument('--timeout', type=float, default=50)
    parser.add_argument('--mode', choices=('privacy', 'fal'), default='privacy')
    parser.add_argument('--fal-settle', type=float, default=5.0)
    parser.add_argument('--probe-timeout', type=float, default=30.0)
    parser.add_argument('--connect-wait', type=float, default=25.0)
    parser.add_argument('--pair-tap', default=None,
                        help='fast Pair-button coordinates X,Y (CPH2411: 786,2121)')
    parser.add_argument('--preserve-bond', action='store_true',
                        help='keep 0x70000 store pages across reflash')
    parser.add_argument('--expect-irk-fingerprint', default=None,
                        help='compare local IRK fingerprint with an earlier boot')
    parser.add_argument('--build-apk', action='store_true')
    args = parser.parse_args(argv)
    if not (math.isfinite(args.timeout) and 0 < args.timeout <= args.run_seconds):
        parser.error('require finite timeout <= run-seconds')
    if args.mode == 'fal':
        if not (math.isfinite(args.connect_wait) and 0 < args.connect_wait <= 60):
            parser.error('require a finite --connect-wait in (0, 60]')
        if not (math.isfinite(args.probe_timeout) and 0 < args.probe_timeout <= 120):
            parser.error('require a finite --probe-timeout in (0, 120]')
        if not (math.isfinite(args.fal_settle) and 0 <= args.fal_settle <= 60):
            parser.error('require a finite --fal-settle in [0, 60]')
        if args.connect_wait > args.probe_timeout:
            parser.error('--connect-wait cannot exceed --probe-timeout')
        if args.fal_settle + args.probe_timeout + 10 > args.run_seconds:
            parser.error('fal settle + probe budget leaves under ten seconds '
                         'for the phone inside the firmware run')
    return args


def execute(args):
    global SERIAL
    SERIAL = args.serial
    args.out.mkdir(parents=True, exist_ok=False)
    errors, metadata = [], {
        'probe': io.PROBE,
        'scope': 'CH32V208 HID privacy/FAL via android-pair 1000/1001',
        'target': TARGET,
        'mode': args.mode,
        'run_seconds': args.run_seconds,
        'timeout': args.timeout,
        'air_ifs': 'UNMEASURED',
        'mitm': 'not protected (Just Works)',
    }
    touched, safe_read_at, symbols = False, 0.0, None
    try:
        archived, smoke = args.out / 'firmware.elf', args.out / 'smoke.elf'
        shutil.copyfile(args.elf, archived)
        shutil.copyfile(args.smoke_elf, smoke)
        image = archived.read_bytes()
        metadata['elf_sha256'] = hashlib.sha256(image).hexdigest()
        metadata['smoke_sha256'] = hashlib.sha256(smoke.read_bytes()).hexdigest()
        nm_text = io.command([args.nm, str(archived)], args.out / 'symbols.txt')
        symbols = io.symbols_from(nm_text)
        wanted = list(BASE_SYMBOLS)
        if args.mode == 'fal':
            wanted.append('FAL_FILTER_BUILD')
        named = {}
        for line in nm_text.splitlines():
            parts = line.split()
            if len(parts) == 3:
                named.setdefault(parts[2], []).append(int(parts[0], 16))
        for name in wanted:
            if len(named.get(name, [])) != 1:
                raise ValueError(f'missing or ambiguous {name} symbol')
            symbols[name] = named[name][0]
        symbols = validate_privacy_buffers(image, symbols)
        metadata['ram_layout'] = hid.validate_v208_layout(image, symbols)
        if '_embassy_crypto_aes128ecb_encrypt_blocks' not in nm_text:
            raise ValueError('ELF was not built with --features secure (no crypto backend)')
        if args.mode == 'fal' and p4.embedded_u32(image, symbols['FAL_FILTER_BUILD']) != 1:
            raise ValueError('ELF was not built with --features fal-filter')
        embedded = p4.embedded_u32(image, symbols['RUN_SECONDS'])
        metadata['embedded_run_seconds'] = embedded
        if embedded != args.run_seconds:
            raise ValueError(f'ELF RUN_SECONDS={embedded}, requested {args.run_seconds}')
        metadata['symbols'] = {name: symbols[name] for name in wanted}

        probe_binary = None
        if args.mode == 'fal':
            mac_state = secure.mac_bluetooth_state(args.out)
            if TARGET in mac_state:
                raise ValueError(f'the Mac already knows {TARGET}; remove it in '
                                 'System Settings > Bluetooth before the fal run')
            probe_binary = build_probe(args.out)

        if args.build_apk:
            io.command([str(APK.parent.parent / 'build.sh')],
                       args.out / 'apk-build.log', timeout=180)
        if not APK.is_file():
            raise ValueError(f'missing APK: {APK}')
        metadata['apk_sha256'] = hashlib.sha256(APK.read_bytes()).hexdigest()
        adb('get-state')
        adb('install', '-g', '-r', str(APK), timeout=120)

        touched = True
        try:
            io.flash(archived, args.out, 'test', preserve_bond=args.preserve_bond)
        finally:
            safe_read_at = time.monotonic() + embedded + 3

        adb('logcat', '-c')
        adb('shell', 'input', 'keyevent', 'KEYCODE_WAKEUP')
        adb('shell', 'wm', 'dismiss-keyguard')
        adb('shell', 'svc', 'power', 'stayon', 'true')
        adb('shell', 'am', 'force-stop', PACKAGE)
        if args.mode == 'fal':
            time.sleep(args.fal_settle)
            report, probe_errors = run_connect_probe(args, args.out, probe_binary)
            metadata['mac_probe'] = report
            errors.extend(probe_errors)
            print('PROBE', json.dumps(report, sort_keys=True), flush=True)
        app_mode = 'reconnect' if args.mode == 'fal' else args.mode
        adb('shell', 'am', 'start', '-W', '-n', ACTIVITY,
            '--es', 'mode', app_mode, '--es', 'target_name', TARGET, timeout=60)
        tap = tuple(int(part) for part in args.pair_tap.split(',')) if args.pair_tap else None
        consents = []
        deadline = time.monotonic() + args.timeout
        while time.monotonic() < deadline:
            if not adb('shell', 'pidof', PACKAGE, check=False).strip():
                break
            if tap is not None:
                focus = adb('shell', 'dumpsys', 'window', timeout=20)
                if 'BluetoothPairingDialog' in focus:
                    adb('shell', 'input', 'tap', str(tap[0]), str(tap[1]), timeout=20)
                    consents.append({'action': 'confirm_fast', 'tap': list(tap)})
                    print('CONSENT fast tap', flush=True)
            else:
                consent = secure.confirm_pairing_dialog(SERIAL)
                if consent is not None:
                    consents.append(consent)
                    print('CONSENT', json.dumps(consent), flush=True)
            time.sleep(0.15 if tap is not None else 0.5)
        else:
            errors.append('phone app did not finish within its timeout')
        log_path = args.out / 'logcat.txt'
        log_path.write_text(adb('logcat', '-d', '-s', 'WCHBLE:I', timeout=60))
        rows = secure.read_log(log_path.read_text().splitlines())
        (args.out / 'transcript.jsonl').write_text(
            '\n'.join(json.dumps(row, sort_keys=True) for row in rows) + '\n')
        metadata['client_summary'] = next(
            (row for row in reversed(rows) if row.get('event') == 'summary'), None)
        metadata['pairing_consent'] = consents
        errors.extend(secure.evaluate_transcript(rows, app_mode))

        io.wait_until(safe_read_at)
        observations = {}
        for name, count, names in (('STATS', 64, hid.STAT_NAMES),
                                   ('HOST_STATS', 16, hid.HOST_NAMES),
                                   ('SECURE_STATS', 16, secure.SEC_NAMES),
                                   ('BOND_STATS', 32, secure.BOND_NAMES),
                                   ('CATT_STATS', 16, secure.CATT_NAMES)):
            words = io.read32(symbols[name], count, args.out / f'{name.lower()}.txt')
            observations[name] = words
            metadata[name.lower()] = dict(zip(names, words))
            (args.out / f'{name.lower()}.json').write_text(
                json.dumps(metadata[name.lower()], indent=2) + '\n')
        links = 2 if args.mode == 'privacy' else 1
        errors.extend(evaluate_security(
            observations['SECURE_STATS'], observations['HOST_STATS'],
            observations['STATS'], args.run_seconds, links))
        privacy_words = io.read32(symbols['PRIVACY_STATS'], 24,
                                  args.out / 'privacy_stats.txt')
        metadata['privacy'] = secure.decode_privacy(privacy_words)
        (args.out / 'privacy_stats.json').write_text(
            json.dumps(metadata['privacy'], indent=2) + '\n')
        pairings = (metadata['bond_stats']['pairs_complete']
                    + metadata['bond_stats']['pairs_without_bond'])
        errors.extend(secure.evaluate_privacy(
            metadata['privacy'], args.mode, args.expect_irk_fingerprint, pairings))
        if args.mode == 'fal':
            errors.extend(secure.evaluate_fal(
                metadata['privacy'], metadata['bond_stats'],
                metadata['host_stats'], observations['STATS']))
        echo_words = io.read32(symbols['BOND_ECHO'], 16, args.out / 'bond_echo.txt')
        metadata['bond_echo'] = secure.decode_bond_echo(echo_words)
        (args.out / 'bond_stats.json').write_text(
            json.dumps({'stats': metadata['bond_stats'], 'echo': metadata['bond_echo']},
                       indent=2) + '\n')
        error_words = io.read32(symbols['HOST_ERROR'], 32, args.out / 'host_error.txt')
        length = min(error_words[0], (len(error_words) - 1) * 4)
        metadata['host_error'] = bytes(
            byte for word in error_words[1:] for byte in word.to_bytes(4, 'little')
        )[:length].decode('utf-8', 'replace')
        if metadata['host_error']:
            errors.append(f'Host runner stopped: {metadata["host_error"]}')

        try:
            io.flash(smoke, args.out, 'restore', preserve_bond=args.preserve_bond)
            metadata['smoke_recovery'] = 'wlink erase and flash PASS'
        except FAILURES as error:
            errors.append(f'recovery: {error}')
            metadata['smoke_recovery'] = 'NOT VERIFIED'
    except FAILURES as error:
        errors.append(f'{type(error).__name__}: {error}')
    finally:
        metadata['errors'], metadata['passed'] = errors, not errors
        metadata['smoke_recovery'] = metadata.get(
            'smoke_recovery', 'NOT ATTEMPTED' if not touched else 'NOT VERIFIED')
        (args.out / 'result.json').write_text(json.dumps(metadata, indent=2) + '\n')
    for error in errors:
        print(error, file=sys.stderr)
    return 1 if errors else 0


if __name__ == '__main__':
    sys.exit(execute(options()))
