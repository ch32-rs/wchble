#!/usr/bin/env python3
"""Read the CH573 peripheral STATS array over probe-rs.

The probe is only read after the finite run parks (stage 9). Slots owned by
the shared link loop are decoded with the same names as `src/ll/link.rs`.
"""
import argparse
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
DEFAULT_ELF = (ROOT / 'examples/ch573-peripheral/target'
               / 'riscv32imac-unknown-none-elf/release/ch573-peripheral')
DEFAULT_PROBE = '1a86:8010:5CED8F06E1D2'

FIELDS = [
    ('magic', 0), ('version', 1), ('stage', 2), ('adv_crc_err', 3),
    ('run_seconds', 4), ('adv_tx', 5), ('rx_arm', 6), ('rx_done', 7),
    ('crc_err', 8), ('invalid_pdu', 9), ('adv_tx_err', 10),
    ('adv_listen_windows', 11), ('conn_seen', 12), ('conn_accepted', 13),
    ('conn_rejected', 14), ('first_anchor', 15), ('events', 16),
    ('rx_pdus', 17), ('tx_ok', 18), ('tx_late', 19), ('tx_err', 20),
    ('rx_arm_err', 21), ('stop_max_us', 22), ('empty_events', 23),
    ('duplicate', 24), ('retransmit', 25), ('control_rx', 26),
    ('unknown_rsp', 27), ('terminated_ack', 28), ('supervision', 29),
    ('connect_fail', 30), ('rx_backpressure', 31), ('run_us', 32),
    ('final_cmd', 33), ('final_mode', 34), ('clock_hz', 35),
    ('first_anchor_us', 36), ('close_reason', 37), ('last_control', 38),
    ('arm_max_us', 39), ('tx_to_rx_max_us', 40), ('accepted', 41),
    ('last_header', 42), ('last_len', 43), ('max_connection_us', 44),
    ('capture_reloads', 45), ('last_rx_len', 46), ('last_tx_len', 47),
    ('conn_end_us', 48), ('first_event_start_us', 49), ('chsel', 50),
    ('event_no', 51), ('channel', 52), ('last_interval', 53),
    ('rx_complete_latency', 54), ('rx_handle_latency', 55),
    ('tx_pre_latency', 56), ('tx_post_latency', 57), ('sequence_us', 58),
    ('handled_us', 59), ('termination_expired', 60), ('last_timeout', 61),
    ('last_close_reason', 62), ('bridge_fail', 63),
]


def symbol_info(elf, name, *, required=True):
    out = subprocess.run(['objdump', '-t', str(elf)], capture_output=True,
                         text=True, check=True).stdout
    for line in out.splitlines():
        parts = line.split()
        if len(parts) >= 6 and parts[-1] == name:
            return int(parts[0], 16), int(parts[-2], 16)
        if (len(parts) >= 6 and parts[-1].startswith('_ZN') and
                parts[-1].split('17h')[0].endswith(f'{len(name)}{name}')):
            return int(parts[0], 16), int(parts[-2], 16)
    if required:
        raise SystemExit(f'symbol {name} not found in {elf}')
    return None


def symbol(elf, name, *, required=True):
    info = symbol_info(elf, name, required=required)
    return info[0] if info is not None else None


def read_word(args, address):
    out = subprocess.run(
        ['probe-rs', 'read', '--chip', 'CH573', '--probe', args.probe,
         'b32', hex(address), '1'],
        capture_output=True, text=True, check=True).stdout
    for token in out.replace(',', ' ').split():
        try:
            return int(token, 16)
        except ValueError:
            pass
    raise SystemExit(f'no word at {address:#x}')


def field_value(name, value, arm_available, samples):
    if (name == 'arm_max_us' and not arm_available) or (
            name == 'tx_to_rx_max_us' and samples is None):
        return 'unavailable (window diagnostics disabled)'
    if name == 'tx_to_rx_max_us' and samples == 0:
        return 'unavailable (no paired samples)'
    return f'{value:10} 0x{value:08x}'


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('elf', nargs='?', default=DEFAULT_ELF)
    parser.add_argument('--probe', default=DEFAULT_PROBE)
    parser.add_argument('--diagnostics', action='store_true',
                        help='also read raw optional window and clock traces')
    args = parser.parse_args()

    address = symbol(args.elf, 'STATS')
    out = subprocess.run(
        ['probe-rs', 'read', '--chip', 'CH573', '--probe', args.probe,
         'b32', hex(address), '64'],
        capture_output=True, text=True, check=True).stdout
    words = []
    for token in out.replace(',', ' ').split():
        try:
            words.append(int(token, 16))
        except ValueError:
            pass
    if len(words) < 64:
        raise SystemExit(f'short read: {len(words)}/64\n{out}')

    if words[0] != 0x50343733:
        raise SystemExit(f'bad magic {words[0]:#x}')
    arm_address = symbol(args.elf, 'LINK_ARM_MAX_US', required=False)
    samples_address = symbol(args.elf, 'LINK_TX_RX_SAMPLES', required=False)
    samples = None if samples_address is None else read_word(args, samples_address)
    for name, index in FIELDS:
        value = field_value(name, words[index], arm_address is not None, samples)
        print(f'{name:24} {value}')
    if words[2] != 9:
        print('WARNING: stage is not 9 (run did not park cleanly)')

    for name in ('LINK_ARM_MAX_US', 'LINK_STOP_MAX_US', 'LINK_RELOADS',
                 'LINK_TX_RX_SAMPLES'):
        address = symbol(args.elf, name, required=False)
        if address is None:
            print(f'{name.lower():24} unavailable in this image')
            continue
        value = read_word(args, address)
        print(f'{name.lower():24} {value:10} 0x{value:08x}')
    lag_address = symbol(args.elf, 'LINK_DONE_LAG_TICKS', required=False)
    if lag_address is None:
        print(f'{"rx_poll_done_lag_us":24} unavailable in this image')
    else:
        lag = read_word(args, lag_address)
        hz = words[35] or 1
        if lag == 0:
            print(f'{"rx_poll_done_lag_us":24} unavailable (no nonzero sample)')
        else:
            print(f'{"rx_poll_done_lag_us":24} {lag * 1_000_000 // hz:10} 0x{lag:08x}')
    gate_address = symbol(args.elf, 'GATE_STATS', required=False)
    if gate_address is not None:
        for index, name in enumerate(('gate_packets', 'gate_match', 'gate_any')):
            value = read_word(args, gate_address + 4 * index)
            print(f'{name:24} {value:10} 0x{value:08x}')
    if args.diagnostics:
        for name in ('TX_ARM_US', 'WINDOW_DIAG', 'P4_MISS_SNAPSHOT',
                     'P4_POLL_GAP', 'FIRST_GATE', 'CLOCK_BENCH'):
            info = symbol_info(args.elf, name, required=False)
            if info is None:
                print(f'{name.lower():24} unavailable in this image')
                continue
            address, size = info
            if not size or size % 4:
                raise SystemExit(f'{name}: invalid symbol size {size}')
            out = subprocess.run(
                ['probe-rs', 'read', '--chip', 'CH573', '--probe', args.probe,
                 'b32', hex(address), str(size // 4)],
                capture_output=True, text=True, check=True).stdout
            print(f'{name.lower()}:\n{out.rstrip()}')


if __name__ == '__main__':
    main()
