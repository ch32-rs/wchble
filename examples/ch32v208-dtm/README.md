# CH32V208 Direct Test Mode (SoftRunner)

Phase 4 example: HCI LE Direct Test Mode over SoftRunner on CH32V208, with
probe-readable `STATS`. Link parameters match WCH EVT `Direct_Test_Mode` and
`examples/ch585-dtm` (AA `0x71764129`, CRC init `0x555555`, **whitening OFF**).

## Features

| Feature | Meaning |
| --- | --- |
| `role-rx` (default) | `LE Receiver Test` then count CRC-OK |
| `role-tx` | `LE Transmitter Test` continuous TX |
| `phy-1m` (default) | Classic `0x201d` / `0x201e` |
| `phy-2m` | Enhanced V2 `0x2033` / `0x2034` |
| `fixture` | Keep the older continuous TX/RX signal fixture |

Build and flash one board in the opposite role first (probe
`1a86:8010:7E238F0602BE` in this project; re-check with `wlink list`):

```sh
cargo build --release --no-default-features --features role-rx,phy-1m
wlink -d 1a86:8010:7E238F0602BE --chip CH32V20X flash --enable-sdi-print \
  target/riscv32imac-unknown-none-elf/release/ch32v208-dtm
```

Then run `examples/ch585-dtm/tools/dtm.py` on the CH585 DUT, or read the V208
`STATS` symbol after its 10 s run with `wlink dump <STATS> 96`.

## Board verification (2026-12-16)

Probe `1a86:8010:7E238F0602BE`, CH32V208WBU6. Each direction used a 10 s V208
image against a temporary 60 s CH585 peer so the flash interval did not consume
the test window.

| Direction | V208 image | CH585 image | Result |
| --- | --- | --- | --- |
| V208 RX 1M | `c2d95bb8…` | TX `b95279fe…` | `rx_ok=15131`, `crc_err=99`, Test End `15131` |
| V208 TX 1M | `b31e49dc…` | RX `eb3bd47e…` | CH585 `rx_ok=17339`, `crc_err=59`, Test End `17339` |
| V208 RX 2M | `bb968d10…` | TX `1228a46e…` | `rx_ok=20997`, `crc_err=87`, Test End `20997` |
| V208 TX 2M | `aeabfb74…` | RX `13e74a86…` | CH585 `rx_ok=25467`, `crc_err=134`, Test End `25467` |

All four V208 runs finished with `COMMAND_FAIL=0`, `STOP_FAIL=0`,
`ARM_ERRORS=0`, and `STAGE_DONE`.

## STATS

`STATS` is a `u32[24]` block: magic `0x44544d31`, stage, run_us, role, phy,
rf/ble channel, tx_count, rx_ok, rx_crc_err, arm_errors, command_fail,
test_end_count, stop_fail, last_status. The CH585 `tools/dtm.py` layout applies.

## Non-claims

- No UART/USB H4 HCI transport yet.
- No vendor `0xFFxx` power / PA / LNA / single-carrier.
- No Coded PHY DTM.
- `fixture` keeps the old direct-drive signal source; it is not the HCI path.
