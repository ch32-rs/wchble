# CH585 raw-HCI extended advertiser

Non-connectable, non-scannable extended advertising beacon on CH585, used as
the periodic/extended peer for the CH32V208 extended scanner. It mirrors
`examples/ch32v208-ext-adv`: raw HCI 0x2005/0x2036/0x2037/0x2039 and, with
`--features periodic`, 0x203e/0x203f/0x2040 (IncludeADI); the RF loop sends
`ADV_EXT_IND` on 37/38/39 with `AUX_ADV_IND` at 600 µs and one `AUX_SYNC_IND`
per 160 ms round.

Features: `periodic`, `phy-2m`. Run time is 90 s; `STATS` has the same
24-word layout as `examples/ch32v208-ext-adv/README.md`.

```sh
cd examples/ch585-ext-adv
cargo build --release [--features periodic[,phy-2m]]
../../../tools/ch5xx-preflight/target/release/ch5xx-preflight \
  --probe 1a86:8010:F93D8F067E10 --chip CH585 --protocol jtag --verify \
  target/riscv32imc-unknown-none-elf/release/ch585-ext-adv
```

## Board verification (2026-12-16)

Probe `1a86:8010:F93D8F067E10` (source), V208 scanner probe
`1a86:8010:7E238F0602BE`. Used as source for the V208 scanner matrix:

| Mode | Source image | Result on V208 scanner |
| --- | --- | --- |
| Plain 1M | `b169d6d5…` | 30 reports, `secondary_phy=1`, marker matched |
| Plain 2M | `b7e25e56…` | 58 reports, `secondary_phy=2`, marker matched |
| Periodic 1M | `d6ec6240…` | `sync_state=2`, 186 reports / 0 misses, interval 128 |
| Periodic 2M | `2a7c8602…` | `sync_state=2`, 181 reports / 1 miss, interval 128 |

See `examples/ch32v208-ext-scan/README.md` for the full table and local
evidence under `local-docs/results/ch32v208-parity-20261216/ext-scan/`.

## Non-claims

- Same scope as the V208 example: non-connectable/non-scannable set, no AUX
  chain, no connection coexistence, no PAwR, no power programming.
