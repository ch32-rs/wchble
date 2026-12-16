# CH32V208 Trouble GATT dual-role (CP)

A dual-role (1 Peripheral + 1 Central) GATT example on the real Trouble Host,
ported from `examples/ch585-trouble-gatt` to the CH32V208 backend. The
Peripheral side hosts the same vendor / NUS / DIS GATT table as
`ch32v208-hid-keyboard`; the Central side drives a HOGP host client when built
with `--features hogp`.

The RF/Host plumbing uses the V208 HAL/clock/radio (`hot-low.x`, SysTick µs,
software `Aes128`). `SoftRunner` lives in static RAM via `new_in_place`. The
example is built **without** `small-ram` because dual-role needs ≥2 link slots.

## Build

```sh
cd examples/ch32v208-trouble-gatt
cargo build --release --features cp                    # 1P+1C dual-role
cargo build --release --features secure,privacy,cp     # CP + LESC/privacy
cargo build --release --features multi-link            # 1P+3C (SRAM-limited)
cargo build --release --features hogp                  # FAILS: flash-blocked
```

Central initiate on V208 uses scheduled `tx_basic` at `RX_DONE + 120 µs`
(`CONNECT_OFFSET_US`), matching `ch32v208-central`. Passive-only matching is
not enough against macOS fixtures: outbound scan also matches 16-bit ADV
UUIDs (`FFF1` for CP / `FFF1`–`FFF3` for multi-link).

## Board status (2026-12-16)

| Feature | Status |
| --- | --- |
| `cp` (1P+1C) | **board-verified** outbound GATT vs Mac `wch208-c1`/`FFF1` (read/subscribe/write/notify). Probe `1a86:8010:7E238F0602BE`. |
| `hogp` | **flash-blocked** at link time (image overlaps bond store at `0x70000`; ~3 KiB free on CP). |
| `multi-link` (1P+3C) | **SRAM-limited**. SoftRunner (4 bridges) ~32 KiB BSS; `LinkTable<CpLink,4>` ~10.8 KiB; stack free ~26 KiB after a shorter TRACE. Dual-role Host stays at phase ADVERTISING with `hci_log_len=1` (Set Random Address only) and `rx_arm=0`. Peers (Mac+Android+CH585) advertised; failure is firmware budget, not peer-limited. Evidence under `local-docs/results/ch32v208-parity-20261216/multi-link/`. |

## Tools

- `tools/multi_link_run.py` — flash multi-link, start Mac/Android/CH585
  advertisers, gate HOST_STATS/STATS. Offline: `tools/test_multi_link_run.py`.
- Probe: `1a86:8010:7E238F0602BE` (re-check each session).

## SRAM / flash budgets

| Build | Flash vs `0x70000` | BSS / stack (approx.) |
| --- | --- | --- |
| `cp` | links with headroom | SoftRunner ~18 KiB; stack free ~37 KiB |
| `secure,privacy,cp` | ~3 KiB free before bond store | BSS ~29 KiB; stack ~35 KiB |
| `multi-link` | links | SoftRunner ~32 KiB; stack ~26 KiB — Host/RF do not come up |
| `hogp` | **does not link** | — |

`LinkTable::new_in_place` exists for placing the 4-slot table without a
full-size stack temporary; V208 still needs more headroom (or a smaller
SoftRunner) before 1P+3C is honest board parity.

## Differences from CH585

- **Radio**: `Ch32v208Radio`; initiate is scheduled (`CONNECT_OFFSET_US=120`),
  not auto-TIFS.
- **AES**: software `Aes128`.
- **Flash**: `V208Flash` at `0x70000`–`0x70400`; erase/program from `.highcode`.
- **No `small-ram`**: CP needs ≥2 link slots.
- Names: peripheral `wch208-g1`; CP target `wch208-c1`; HOGP `wch208-h1`.
