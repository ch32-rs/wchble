#!/usr/bin/env python3
"""Read the CH573 scanner STATS array over probe-rs.

Addresses come from the ELF symbol table, so a stale build cannot be read by
mistake. The probe is only read after the finite run parks (`stage == 3`).
"""
import argparse
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
DEFAULT_ELF = ROOT / 'examples/ch573-scanner/target/riscv32imac-unknown-none-elf/release/ch573-scanner'
DEFAULT_PROBE = '1a86:8010:5CED8F06E1D2'

FIELDS = [
    ('magic', 0), ('version', 1), ('stage', 2), ('run_us', 3),
    ('rx_window_half_us', 4), ('run_seconds', 5),
    ('windows', 6), ('arm_err', 7), ('completions', 8), ('timeouts', 9),
    ('crc_ok', 10), ('crc_err', 11), ('bad_length', 12), ('parsed', 13),
    ('pdu_adv_ind', 14), ('pdu_adv_scan_ind', 15), ('pdu_adv_nonconn_ind', 16),
    ('pdu_other', 17), ('adv_a_target', 18), ('attempts', 19), ('sent', 20),
    ('late', 21), ('req_err', 22),
    ('rsp_windows', 23), ('rsp_completions', 24), ('rsp_timeouts', 25),
    ('rsp_crc_ok', 26), ('rsp_crc_err', 27), ('rsp_accepted', 28),
    ('rsp_reject_type', 29), ('rsp_reject_adv_a', 30), ('rsp_name_match', 31),
    ('last_adv_len', 32), ('last_rsp_len', 33),
    ('last_adv_rssi', 34), ('last_rsp_rssi', 35),
    ('last_tx_entry_us', 36), ('last_tx_return_us', 37),
    ('last_margin_us', 38), ('min_margin_us', 39),
    ('last_done_after_arm_us', 40), ('last_rsp_latency_us', 41),
    ('max_rsp_latency_us', 42), ('ch_adv_mask', 43), ('ch_rsp_mask', 44),
    ('rsp_watchdog', 45), ('final_cmd', 46), ('final_mode', 47),
    ('clock_hz', 48), ('scan_req_offset_us', 49), ('target_lo', 50),
    ('target_hi', 51), ('last_channel', 52), ('last_arm_us', 53),
    ('max_arm_us', 54), ('rsp_window_half_us', 55),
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
        if name == 'clock_hz':
            extra = f'  ({value / 1e6:.3f} MHz)'
        elif name.endswith('_rssi'):
            print(f'{name:24s} {(value & 0xff) - 0x100 if value & 0x80 else value & 0xff:12d}')
            continue
        print(f'{name:24s} {value:12d} 0x{value:08x}{extra}')


if __name__ == '__main__':
    main()
