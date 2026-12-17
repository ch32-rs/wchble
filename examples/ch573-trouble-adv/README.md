# ch573-trouble-adv

Experimental CH573 P5 bring-up: a `SoftRunner` controller plus Trouble Host
drives legacy advertising, accepts one unencrypted connection, and serves a
minimal GATT service (`0xFFF0` / `0xFFF1` read, write, notify).

The Host owns advertising through HCI. The radio task executes the
controller's TX requests, listens for `CONNECT_IND` after each `ADV_IND` (and
answers `SCAN_REQ` with the configured scan response), then serves connection
events. The Trouble `Runner` is `split()` into separate control/rx/tx tasks:
a single `Runner::run` (`select3`) overflowed the CH573 executor stack during
HCI init. Timing uses a direct SysTick clock. `CONNECT_IND_POLL_LAG` defaults
to 0 µs; a Mac A/B on 2026-12-17 held ~8 s with both 0 and 30.
`SCAN_RSP_IFS_OFFSET` is separate (110 µs): Android's LE scan reassembler
often waits for a T_IFS SCAN_RSP on `ADV_IND`, and a 16-byte response
buffer silently dropped any non-empty scan data. Under `small-ram`,
`link::transmit` and `Ch573Radio::tx_window` still go in `.highcode` (same
carve-out pattern as CH32V208): without them Android CPH2411 repeatedly hit
HCI `0x3E` / `FAILED_ESTABLISHMENT` while the board accepted the link. Do not
pull the full RF hot set into `.highcode` on this 18 KiB part — stack collapses
and advertising stops.

`small-ram` HCI packets are capped at 128 bytes (and the controller→host ring
at one slot) so the 18 KiB SRAM still leaves enough system stack for Trouble's
`gatt` feature during Host init.

## Build and flash

The example is its own workspace with path dependencies on sibling checkouts
(`ch5xx-hal`, `trouble`, `wchble`). Build from this directory:

```sh
cargo build --release
shasum -a 256 target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
```

Prefer `wlink` to program this board (`probe-rs download` has left images
silent / not advertising in 2026-12-18 sessions):

```sh
wlink -d 1a86:8010:5CED8F06E1D2 --chip CH57X \
  flash target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
```

Preflight verify + `probe-rs reset` remain available when that path is healthy.

## What to expect

- The device advertises as `C2:FF:EE:00:00:75` (static random, complete local
  name `ch573-p5` in both ADV and SCAN_RSP) at 50 ms on channels 37/38/39.
- macOS CoreBluetooth can connect, discover `0xFFF0` / `0xFFF1`, read, write,
  subscribe, and receive a notification of the written value. A 2026-12-17
  image (`34f658a5…`) completed that path; board `GATTSTATS` showed read=1,
  write=1, notify=1, last value `0x44332211`, close reason 0x13.
- Android `dev.wchble.probe` on CPH2411 (Android 15) matched the advertisement
  after the SCAN_RSP buffer/T_IFS fix (2026-12-18 image `095798d7…`, two
  `scan_match` runs). With TX `.highcode` image `d4c838c2…`, the same phone
  completed discover / read / write / notify (`GATTSTATS` 1/1/1, last
  `0x44332211`, close 0x13).
- Re-advertise after disconnect is coded but not yet a formal acceptance gate.

## Board-side diagnostics

`P5STATS` and `GATTSTATS` are readable with `probe-rs read` (addresses from
`nm`), but a read halts the core: always run `probe-rs reset` afterwards or
the board stops advertising. Useful `P5STATS` slots: 16 (host state), 31
(close reason), 32/33 (CONNECT_IND count/parse), 48 (events served), 52–56
(interval/win offset/AA/CRC init/hop), 60/61 (event-0 arm offsets, signed µs).
`GATTSTATS`: 0 reads, 1 writes, 2 notifies, 3 other ATT, 4 last written u32,
5 GATT disconnects.

## Limits

- No SMP/bonding, no 2M, no DLE, no multiple connections.
- Android advertisement visibility and the minimal unencrypted GATT path above
  are board-verified on CPH2411; reconnection and deadline expiry remain open.
- Some earlier runs panicked after a board-side disconnect when consuming
  `Connection::next()` without an attribute server; the GATT path uses
  `GattConnection::next()` instead. Reconnection and deadline expiry have not
  been verified on hardware.
