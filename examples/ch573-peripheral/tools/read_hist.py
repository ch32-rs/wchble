#!/usr/bin/env python3
"""Read the rx-probe channel histogram after the finite run parks."""
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
ELF = (ROOT / 'examples/ch573-peripheral/target'
       / 'riscv32imac-unknown-none-elf/release/ch573-peripheral')
PROBE = '1a86:8010:5CED8F06E1D2'


def symbol(name):
    out = subprocess.run(['objdump', '-t', str(ELF)], capture_output=True,
                         text=True, check=True).stdout
    for line in out.splitlines():
        parts = line.split()
        if len(parts) >= 6 and parts[-1] == name:
            return int(parts[0], 16)
    raise SystemExit(f'symbol {name} not found')


def words(address, count):
    out = subprocess.run(
        ['probe-rs', 'read', '--chip', 'CH573', '--probe', PROBE,
         'b32', hex(address), str(count)],
        capture_output=True, text=True, check=True).stdout
    values = []
    for token in out.replace(',', ' ').split():
        try:
            values.append(int(token, 16))
        except ValueError:
            pass
    if len(values) != count:
        raise SystemExit(f'short read at {address:#x}: {len(values)}/{count}\n{out}')
    return values


def main():
    att = words(symbol('PROBE_CH_ATT'), 37)
    hits = words(symbol('PROBE_CH_HITS'), 37)
    first = words(symbol('PROBE_CH_FIRST'), 37)
    cfg = words(symbol('PROBE_CFG'), 6)
    print(f'cfg hop={cfg[0]} wo={cfg[1]} interval={cfg[2]} '
          f'map={cfg[3]:08x}/{cfg[4]:02x} last_ch={cfg[5]}')
    total = 0
    for ch in range(37):
        if att[ch]:
            delay = 'never' if first[ch] == 0xFFFFFFFF else f'{first[ch]} us'
            print(f'ch{ch:02} att={att[ch]:5} hits={hits[ch]:5} first={delay}')
            total += hits[ch]
    print(f'total hits={total} attempts={sum(att)}')


if __name__ == '__main__':
    main()
