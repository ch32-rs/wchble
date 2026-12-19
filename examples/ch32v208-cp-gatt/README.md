# CH32V208 Trouble GATT dual-role (CP)

A dual-role (1 Peripheral + 1 Central) GATT example on the real Trouble Host,
ported from `examples/ch585-trouble-gatt` to the CH32V208 backend. The
Peripheral side hosts the same vendor / NUS table as the CH585 CP image; the
Central side drives a HOGP host client when built with `--features hogp`.
The single-link peripheral lives in `examples/ch32v208-trouble-gatt`.

The RF/Host plumbing uses the V208 HAL/clock/radio (`hot-low.x`, SysTick µs,
software `Aes128`). `SoftRunner` lives in static RAM via `new_in_place`. The
example is built **without** `small-ram` because dual-role needs ≥2 link slots.

## Build

```sh
cd examples/ch32v208-cp-gatt
cargo build --release                              # 1P+1C dual-role
cargo build --release --features secure,privacy    # CP + LESC/privacy
cargo build --release --features multi-link        # 1P+3C (SRAM-limited)
cargo build --release --features hogp              # links; board not re-run
cargo build --release --features acceptance        # 360 s, storage-fault
```

Central initiate on V208 uses scheduled `tx_basic` at `RX_DONE + 120 µs`
(`CONNECT_OFFSET_US`), matching `ch32v208-central`. Passive-only matching is
not enough against macOS fixtures: plain CP also matches 16-bit ADV UUID
`FFF1`; multi-link matches `FFF1`–`FFF3`. HOGP matches the HID advertiser by
name, like CH585.

`hogp` and `multi-link` are mutually exclusive.

## Board status (2026-12-16)

These rounds ran on the former combined crate
`examples/ch32v208-trouble-gatt --features cp|multi-link`. The 2026-12-19
split has not been re-flashed.

| Feature | Status |
| --- | --- |
| default (1P+1C) | **board-verified** outbound GATT vs Mac `wch208-c1`/`FFF1` (read/subscribe/write/notify). Probe `1a86:8010:7E238F0602BE`. |
| `hogp` | **links** after the 2026-12-19 split (`codegen-units = 1`; flash ends `0x6C4A8`, 15,192 B free). Board HOGP is still open. |
| `multi-link` (1P+3C) | **SRAM-limited**. SoftRunner (4 bridges) ~32 KiB BSS; `LinkTable<CpLink,4>` ~10.8 KiB; stack free ~26 KiB after a shorter TRACE. Dual-role Host stays at phase ADVERTISING with `hci_log_len=1` (Set Random Address only) and `rx_arm=0`. Peers (Mac+Android+CH585) advertised; failure is firmware budget, not peer-limited. Evidence under `local-docs/results/ch32v208-parity-20261216/multi-link/`. |

## Tools

- `tools/multi_link_run.py` — flash multi-link, start Mac/Android/CH585
  advertisers, gate HOST_STATS/STATS. Offline: `tools/test_multi_link_run.py`.
- Probe: `1a86:8010:7E238F0602BE` (re-check each session).

## SRAM / flash budgets

| Build | Flash end / free before `0x70000` (2026-12-19 split) | BSS |
| --- | --- | --- |
| default (1P+1C) | `0x3D5C0` / 207,424 B | 28,064 B |
| `secure,privacy` | `0x6A35C` / 23,716 B | 29,444 B |
| `multi-link` | `0x3F25C` / 200,100 B | 39,168 B — Host/RF did not come up on the 2026-12-16 board round |
| `hogp` | `0x6C4A8` / 15,192 B; board not re-run | 29,572 B |

Release builds use `codegen-units = 1`. Default 16 CGUs left the split
privacy image 16 B over the bond store after the unused peripheral
`host::run` path left this crate.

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
