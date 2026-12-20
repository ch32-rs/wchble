# CH32V208 Trouble GATT peripheral

A single-link peripheral GATT example on the real Trouble Host. The vendor /
NUS / DIS table matches the non-HID portion of `ch32v208-hid-keyboard`.
Dual-role CP / HOGP / multi-link live in `examples/ch32v208-cp-gatt`.

The RF/Host plumbing uses the V208 HAL/clock/radio (`hot-low.x` places
`.highcode`, `memcpy`, and `memset` below `0x20000`; SysTick µs; software
`Aes128`). `SoftRunner` lives in static RAM via `new_in_place`.

## Build

```sh
cd examples/ch32v208-trouble-gatt
cargo build --release                              # plain peripheral
cargo build --release --features secure            # LESC / bonding
cargo build --release --features privacy           # RPA
cargo build --release --features acceptance        # 360 s, storage-fault + bond control
cargo build --release --features acceptance,privacy # 5 s RPA + FAL marker
```

`acceptance` is a one-shot lab image: `RUN_SECONDS=360`, `RPA_TIMEOUT_SECS=5`,
`wchble/storage-fault`, and vendor characteristic `00001002` (`DEL!` /
`WIPE` / `FALT`). That GATT layout uses address `c1:ff:ee:00:00:29`.
Production images stay on `secure` / `privacy`.

## Status

This crate is the peripheral half of the former combined example. The
2026-12-16 CP / HOGP / multi-link board notes belong to
`examples/ch32v208-cp-gatt`. This split has not been re-run on the board.

Names: peripheral `wch208-g1`, address `c1:ff:ee:00:00:28`
(`…:29` with `acceptance`).

## Differences from CH585

- **Radio**: `Ch32v208Radio`.
- **AES**: software `Aes128`.
- **Flash**: `V208Flash` at `0x70000`–`0x70400`; erase/program from `.highcode`.
