#!/usr/bin/env python3
"""Read the exchange-trace ring and print the on-air scan intervals.

Only valid after the finite run parks (stage == 3): probe-rs read halts the
core. Usage:
    python3 tools/read_trace.py <elf> [probe]
"""
import argparse
import collections
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
DEFAULT_ELF = (ROOT / 'examples/ch585-observer/target'
               / 'riscv32imc-unknown-none-elf/release/ch585-observer')
DEFAULT_PROBE = '1a86:8010:F93D8F067E10'
ROWS, WORDS = 96, 7


def symbol(elf, name):
    out = subprocess.run(['objdump', '-t', str(elf)], capture_output=True,
                         text=True, check=True).stdout
    for line in out.splitlines():
        parts = line.split()
        if len(parts) >= 6 and parts[-1] == name:
            return int(parts[0], 16)
    raise SystemExit(f'symbol {name} not found in {elf}')


def read(probe, address, count):
    out = subprocess.run(
        ['probe-rs', 'read', '--chip', 'CH585', '--probe', probe,
         'b32', hex(address), str(count)],
        capture_output=True, text=True, check=True).stdout
    words = []
    for line in out.splitlines():
        if ':' in line:
            for token in line.split(':', 1)[1].split():
                words.append(int(token, 16))
    if len(words) < count:
        raise SystemExit(f'short read: {len(words)}/{count}')
    return words


def airtime(length):
    # preamble + AA + header + length + payload + CRC, at 1 Mbps.
    return (1 + 4 + 2 + length + 3) * 8


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('elf', nargs='?', default=DEFAULT_ELF)
    parser.add_argument('probe', nargs='?', default=DEFAULT_PROBE)
    args = parser.parse_args()

    words = read(args.probe, symbol(args.elf, 'TRACE'), ROWS * WORDS)
    stats = read(args.probe, symbol(args.elf, 'STATS'), 48)
    count = stats[46]
    print(f'trace rows written={count} exchanges={stats[47]} stage={stats[2]}')

    rows = []
    first = (count - ROWS) if count > ROWS else 0
    for k in range(first, count):
        base = (k % ROWS) * WORDS
        seq, end_us, meta = words[base], words[base + 1], words[base + 2]
        if not meta & (1 << 24):
            continue
        pdu = b''.join(words[base + 3 + i].to_bytes(4, 'little')
                       for i in range(4))
        rows.append((seq, end_us, meta & 0xff, (meta >> 16) & 0xf,
                     (meta >> 8) & 0xff, pdu))

    groups = collections.defaultdict(list)
    for row in rows:
        groups[row[0]].append(row)

    adv_req, req_rsp, triples = [], [], 0
    for seq in sorted(groups):
        group = groups[seq]
        if len(group) < 3:
            continue
        adv, req, rsp = group[0], group[1], group[2]
        if adv[3] not in (0, 6) or req[3] != 3 or rsp[3] != 4:
            continue
        if not adv[2] == req[2] == rsp[2]:
            continue
        adv_a = adv[5][2:8]
        if req[5][8:14] != adv_a or rsp[5][2:8] != adv_a:
            continue
        triples += 1
        adv_req.append((req[1] - adv[1]) - airtime(req[4]))
        req_rsp.append((rsp[1] - req[1]) - airtime(rsp[4]))

    def report(name, values):
        if not values:
            print(f'{name}: no samples')
            return
        values = sorted(values)
        print(f'{name}: min={values[0]} med={values[len(values) // 2]} '
              f'max={values[-1]} n={len(values)}')
        print('  samples:', values)

    print(f'clean triples={triples}')
    report('ADV end -> SCAN_REQ start (us)', adv_req)
    report('SCAN_REQ end -> SCAN_RSP start (us)', req_rsp)


if __name__ == '__main__':
    main()
