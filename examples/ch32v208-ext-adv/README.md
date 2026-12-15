# CH32V208 raw-HCI extended advertiser

Non-connectable, non-scannable extended advertising beacon on CH32V208. Host
HCI commands configure set 0 through `SoftRunner`: `LE Set Random Address`
(0x2005), `LE Set Extended Advertising Parameters/Data/Enable`
(0x2036/0x2037/0x2039), and with `--features periodic` `LE Set Periodic
Advertising Parameters/Data/Enable` (0x203e/0x203f/0x2040, IncludeADI). The RF
loop sends `ADV_EXT_IND` on channels 37/38/39 with `AUX_ADV_IND` 600 µs later,
plus one `AUX_SYNC_IND` per 160 ms round when periodic is enabled.

Features: `periodic` (SyncInfo + AUX_SYNC_IND), `phy-2m` (secondary PHY 2M;
primaries stay 1M). The run is 90 s and exposes `STATS` (24 words: magic
`0x45584131`, stage, run_us, run_seconds, rounds, primary_tx, aux_tx,
periodic_tx, tx_errors, command_fail, stop_fail, last status/channel/PHY/
event counter).

```sh
cd examples/ch32v208-ext-adv
cargo build --release [--features periodic[,phy-2m]]
wlink -d 1a86:8010:7E238F0602BE --chip CH32V20X flash \
  target/riscv32imac-unknown-none-elf/release/ch32v208-ext-adv
```

Peer: `examples/ch585-ext-scan` (plain) or `--features sync`, using
`examples/ch585-ext-adv` for the reverse direction.

## Board verification (2026-12-16)

Probe `1a86:8010:7E238F0602BE` (source) and `1a86:8010:F93D8F067E10` (CH585
scanner). CH585 scanner images: plain `be0fa2c6…`, sync `6880df83…`.

| V208 source image | CH585 scanner | Result |
| --- | --- | --- |
| plain `87853d14…` | plain, 1M | 36 reports, `secondary_phy=1`, marker matched |
| `phy-2m` `8f763e78…` | plain, 2M | 41 reports, `secondary_phy=2`, marker matched |
| `periodic` `8665eb06…` | sync, 1M | `sync_state=2`, 179 periodic reports / 4 misses, interval 128, marker matched |
| `periodic,phy-2m` `7af9aed0…` | sync, 2M | `sync_state=2`, 171 periodic reports / 6 misses, interval 128, marker matched |

The reverse direction uses the four CH585 `ch585-ext-adv` variants as sources
for `examples/ch32v208-ext-scan`; see that README. Periodic source counters
from the 1M round: 375 rounds, 1125 primary + 1125 AUX + 375 periodic TX, 0
errors over 60 s (earlier RUN_SECONDS=60 build); the final 90 s build was
verified through the CH585 scanner. Evidence is local under
`local-docs/results/ch32v208-parity-20261216/ext-adv/`.

## Non-claims

- One non-connectable, non-scannable set; no connectable/scannable
  advertising, no AUX chain, no scan-response path.
- No connection coexistence, no PAwR, no periodic advertiser list on air, no
  power/PA programming (Tx power is echoed only).
