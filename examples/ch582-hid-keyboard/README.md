# CH582 HID-over-GATT (HOGP) Keyboard Example

Peripheral BLE HID-over-GATT (HOGP) keyboard on CH582 (`ch583` backend, `small-ram`, `small-ram-highcode-adv`, `hci-packet-128`), ported from `examples/ch585-hid-keyboard` with the `ch582-trouble-gatt` `p256-min` + `Ch583Aes` + `Ch583DataFlash` stack.

## Features
- `default = ["privacy"]`: LE 2M PHY, CSA #2, DLE, LESC Just Works pairing, DataFlash bond & client-ATT (CCCD) persistence (`Ch583DataFlash::BOND_SLOTS` and `CLIENT_ATT_SLOTS`), and RPA privacy.
- `--no-default-features`: Unencrypted HID keyboard (`0x1812` HID service, Report Map `0x2A4B`, Input/Output Reports `0x2A4D`, Boot Keyboard reports `0x2A22`/`0x2A32`, Battery `0x180F`, DIS + PnP ID `0x180A`).

## Link-Time Static Stack Gap (32 KiB SRAM, `_stack_start = 0x20008000`)

The figures below are link-time static stack gaps (`0x20008000 - _ebss`), not measured runtime peak stack usage:

- `--no-default-features`: `_ebss = 0x200036b8` (`18,760 B` link-time static stack gap)
- Default (`privacy`): `_ebss = 0x200046a8` (`14,680 B` link-time static stack gap; `ram-mem.x` asserts `>= 14,500 B`)

## Build
```bash
cargo build --release
cargo build --release --no-default-features
```

## Hardware Verification Notes (Board B `2FC48F06B4A8` vs Linux BlueZ)
- `--no-default-features`: Connected via BlueZ, discovered all GAP/GATT/DIS/Battery/HID services and descriptors (`0x1812`, `0x2A4A`, `0x2A4B`, `0x2A4C`, `0x2A4E`, `0x2A4D`, `0x2A22`, `0x2A32`), `X1_ALGORITHM = 2` (CSA #2), `X1_TX_OCTETS = 247`, `X1_RX_OCTETS = 124`, `HOST_STATS` `connections=1, disconnects=1, errors=0`.
- Default (`privacy`): Advertises with RPA, enforces `HID_BLOCKED_UNENCRYPTED = 1` on unencrypted access. Note: Linux BlueZ's default 420 ms supervision timeout can trip during the single-poll ~476 ms `p256-min` key-agreement step (tracked in `BACKLOG.md`).
