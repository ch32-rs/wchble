# CH32V208 DTM peer fixture (Phase 4)

Continuous TX (default) or RX using the same AA/CRC/whitening-OFF PDU layout as
`examples/ch585-dtm`. Intended as the dual-DUT signal source for the CH585
SoftRunner board gate — **not** a claim that V208 HCI DTM is board-verified.

## Features

| Feature | Meaning |
| --- | --- |
| `role-tx` (default) | Continuous TX at ~150 µs gap |
| `role-rx` | RX windows + `set_dtm(true)` |
| `phy-1m` (default) | LE 1M |
| `phy-2m` | LE 2M |

```sh
cargo build --release --no-default-features --features role-tx,phy-1m
wlink flash --chip CH32V20X --device 1a86:8010:7E238F0602BE \
  target/riscv32imac-unknown-none-elf/release/ch32v208-dtm
```

Then flash/run the CH585 DUT with `examples/ch585-dtm/tools/dtm.py`.

## Non-claims

- No SoftRunner / HCI Command Complete path on this image.
- No UART H4, vendor `0xFFxx`, or Coded PHY.
- Board-verified Phase 4 evidence is CH585 RX counts vs this TX fixture only.
