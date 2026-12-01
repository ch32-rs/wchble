#!/usr/bin/env python3
"""Read the CH573 scannable STATS array over probe-rs.

Addresses come from the ELF symbol table, so a stale build cannot be read by
mistake. The probe is only read after the finite run parks (`stage == 3`).
"""
import argparse
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
DEFAULT_ELF = ROOT / 'examples/ch573-scannable/target/riscv32imac-unknown-none-elf/release/ch573-scannable'
DEFAULT_PROBE = '1a86:8010:5CED8F06E1D2'

FIELDS = [
    ('magic', 0), ('version', 1), ('stage', 2), ('run_us', 3),
    ('rx_window_half_us', 4), ('run_seconds', 5),
    ('adv_tx_ok', 6), ('adv_tx_err', 7), ('windows', 8), ('arm_err', 9),
    ('completions', 10), ('timeouts', 11), ('crc_ok', 12), ('crc_err', 13),
    ('bad_length', 14), ('req_accepted', 15), ('rsp_sent', 16), ('late', 17),
    ('tx_err', 18), ('req_other', 19), ('ch_req_mask', 20),
    ('last_req_len', 21), ('last_rssi', 22),
    ('last_arm_lat_us', 23), ('max_arm_lat_us', 24),
    ('last_tx_entry_us', 25), ('last_tx_return_us', 26),
    ('last_gate_us', 27), ('max_gate_us', 28),
    ('min_margin_us', 29), ('last_margin_us', 30),
    ('rsp_offset_us', 31), ('clock_hz', 32),
    ('final_cmd', 33), ('final_mode', 34),
    ('adv_len', 35), ('rsp_len', 36), ('rx_slice', 37),
    ('tx_kicks', 38), ('last_req_after_tx_us', 39), ('last_done_after_tx_us', 40),
    ('watchdog_hits', 41),
]


def symbol(elf, name):
    out = subprocess.run(['objdump', '-t', str(elf)], capture_output=True, text=True, check=True)
    for line in out.stdout.splitlines():
        parts = line.split()
        if len(parts) >= 6 and parts[-1] == name:
            return int(parts[0], 16)
    raise SystemExit(f'symbol {name} not found in {elf}')


def read_words(chip, probe, address, count):
    out = subprocess.run(
        ['probe-rs', 'read', '--chip', chip, '--probe', probe,
         'b32', hex(address), str(count)],
        capture_output=True, text=True, check=True)
    words = []
    for token in out.stdout.replace(',', ' ').split():
        try:
            words.append(int(token, 16))
        except ValueError:
            pass
    if len(words) < count:
        raise SystemExit(f'short read: {len(words)}/{count}\n{out.stdout}\n{out.stderr}')
    return words


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--elf', default=str(DEFAULT_ELF))
    ap.add_argument('--probe', default=DEFAULT_PROBE)
    ap.add_argument('--chip', default='CH573')
    args = ap.parse_args()

    address = symbol(args.elf, 'STATS')
    words = read_words(args.chip, args.probe, address, 64)
    for name, index in FIELDS:
        value = words[index]
        extra = ''
        if name in ('clock_hz', 'run_us'):
            extra = f'  ({value / 1e6:.3f} MHz)' if name == 'clock_hz' else ''
        if name.endswith('_mode') or name.endswith('_count') or name.endswith('_lle08') or name.endswith('_bb38'):
            extra = ''
        print(f'{name:24s} {value:12d} 0x{value:08x}{extra}')


if __name__ == '__main__':
    main()
