# CH32V208 extended scanner

Passive extended scanner for `ADV_EXT_IND` + `AUX_ADV_IND` on CH32V208. It
drives `SoftRunner` through raw HCI (`LE Set Extended Scan Parameters` 0x2041
and `LE Set Extended Scan Enable` 0x2042), follows `AuxPtr` to the secondary
channel and PHY, and queues `LE Extended Advertising Report` events (subevent
0x0d). With `--features sync` it creates periodic sync from `SyncInfo` and
receives `AUX_SYNC_IND` reports.

Source code is the same scanner structure as `examples/ch585-ext-scan`, ported
to the V208 RF backend and a raw SysTick microsecond clock (`CLOCK`).

## Build and run

```sh
cd examples/ch32v208-ext-scan
cargo build --release
# or: cargo build --release --features sync

# Peer: CH585 raw-HCI extended advertiser (probe 1a86:8010:F93D8F067E10)
cd ../ch585-ext-adv
cargo build --release [--features periodic[,phy-2m]]
../../../tools/ch5xx-preflight/target/release/ch5xx-preflight \
  --probe 1a86:8010:F93D8F067E10 --chip CH585 --protocol jtag --verify \
  target/riscv32imc-unknown-none-elf/release/ch585-ext-adv

# Scanner on V208 (probe 1a86:8010:7E238F0602BE):
cd ../ch32v208-ext-scan
wlink -d 1a86:8010:7E238F0602BE --chip CH32V20X flash \
  target/riscv32imac-unknown-none-elf/release/ch32v208-ext-scan
```

The scanner runs for 30 s, parks, and exposes `STATS` and data symbols for
`wlink dump` (`llvm-nm` gives the addresses; the layout follows
`examples/ch585-ext-scan/README.md`):

```sh
llvm-nm target/riscv32imac-unknown-none-elf/release/ch32v208-ext-scan | \
  grep -E ' (STATS|EVENT_DATA|REPORT_DATA|SYNC_DATA|RUN_SECONDS_SYM)$'
wlink -d 1a86:8010:7E238F0602BE --chip CH32V20X dump <STATS> 208 -o stats.bin
```

The peer source is `examples/ch585-ext-adv` (plain or `--features periodic`,
`phy-2m` optional). The V208 beacon fixtures in `examples/ch32v208-ble` remain
direct-state signal generators, not HCI roles.

## Board verification (2026-12-16)

Probe `1a86:8010:7E238F0602BE`, CH32V208WBU6. CH585 source probe
`1a86:8010:F93D8F067E10`. All four runs finished with `stage=3`,
`command_fail=0`, `arm_errors=0`, and no dropped reports; the HCI 0x0d
event `Data` matched the 128-byte X2a marker byte-for-byte.

| Mode | V208 scanner image | CH585 source image | Result |
| --- | --- | --- | --- |
| Plain 1M | `203e181e…` | plain `b169d6d5…` | 30 reports, 30/32 AUX followed, `secondary_phy=1` |
| Plain 2M | `203e181e…` | `phy-2m` `b7e25e56…` | 58 reports, 58/61 AUX followed, `secondary_phy=2` |
| Sync 1M | `7ac7d43b…` | `periodic` `d6ec6240…` | `sync_state=2`, `confirmed=1`, 186 reports / 0 misses, interval 128, PHY 1; last 0x0f payload matched |
| Sync 2M | `7ac7d43b…` | `periodic,phy-2m` `2a7c8602…` | `sync_state=2`, `confirmed=1`, 181 reports / 1 miss, interval 128, PHY 2; last 0x0f payload matched |

Plain runs: 30.00 s / 30.02 s, 1038 / 1070 RX windows; sync runs: 30.10 s /
30.09 s, `Periodic_Advertising_Interval=128` in both the 0x0d and 0x0e events.
Evidence is stored locally under
`local-docs/results/ch32v208-parity-20261216/ext-scan/`.

## Non-claims

- Passive 1M primary only; no active scan / `AUX_SCAN_REQ`, no
  connectable/scannable extended sets.
- Single fixed-600 µs AUX packet; long AuxPtr offsets, ACAD, `AUX_CHAIN_IND`
  chains and directed/anonymous on-air paths are code-only.
- Receive-only sync: no PAwR, no periodic advertiser list on air, no
  connection coexistence, no calibrated RSSI/duty/loss claim.
