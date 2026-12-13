# CH585 Direct Test Mode (SoftRunner)

Phase 4 example: HCI LE Direct Test Mode over SoftRunner with probe-readable
`STATS`. Matches WCH EVT `Direct_Test_Mode` link params (AA `0x71764129`, CRC
init `0x555555`, **whitening OFF**). Core Vol 6 Part F leaves whitening on;
this image follows EVT for dual-DUT parity.

## Features

| Feature | Meaning |
| --- | --- |
| `role-rx` (default) | `LE Receiver Test` then count CRC-OK |
| `role-tx` | `LE Transmitter Test` continuous TX |
| `phy-1m` (default) | Classic `0x201d` / `0x201e` |
| `phy-2m` | Enhanced V2 `0x2033` / `0x2034` |

Build the peer with the opposite role first, then the DUT:

```sh
cargo build --release --no-default-features --features role-tx,phy-1m
# flash peer, then:
cargo build --release --no-default-features --features role-rx,phy-1m
python3 tools/dtm.py --out /tmp/ch585-dtm-run \
  --elf target/riscv32imc-unknown-none-elf/release/ch585-dtm
```

`--out` is required and must be a new directory (the script refuses to reuse one).


## Non-claims

- No UART/USB H4 HCI transport yet.
- No vendor `0xFFxx` power / PA / LNA / single-carrier.
- No Coded PHY DTM.
- TX_FINISH alone is not an air pass; the RX board's CRC-OK / Test End count is.
- `Test End` outside a running test returns `Command Disallowed` (Core
  §7.8.30); WCH EVT returns success with 0.
- TX tests return `Test End = 0x0000` (Core §7.8.30). WCH EVT returns its TX
  count instead; this image keeps the TX count in `STATS.TX_COUNT`.

## STATS

`STATS` is a `u32[24]` block: magic `0x44544d31`, stage, run_us, role, phy,
rf/ble channel, tx_count, rx_ok, rx_crc_err, command_fail, test_end_count, …
See `tools/dtm.py` for indices.
