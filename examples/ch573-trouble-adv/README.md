# ch573-trouble-adv

Experimental CH573 P5 bring-up: a `SoftRunner` controller plus Trouble Host
drives legacy advertising and attempts to accept a connection. Connection
establishment is unreliable, and the current version has not demonstrated a
successful connection on hardware. There is no GATT service yet.

The Host owns advertising through HCI. The radio task executes the
controller's TX requests, listens for `CONNECT_IND` after each `ADV_IND` (and
answers `SCAN_REQ` with the configured scan response), then serves connection
events. Timing runs on a direct SysTick clock; an earlier experiment observed
late first-window arming with `embassy_time::Instant` as `InstantUs`.

## Build and flash

The example is its own workspace with path dependencies on sibling checkouts
(`ch5xx-hal`, `trouble`, `wchble`). Build from this directory:

```sh
cargo build --release
shasum -a 256 target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
```

From the repository root, flash with the preflight verifier, then reset the board:

```sh
tools/ch5xx-preflight/target/release/ch5xx-preflight --chip CH573 \
  --probe 1a86:8010:5CED8F06E1D2 \
  --verify examples/ch573-trouble-adv/target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
probe-rs reset --chip CH573 --probe 1a86:8010:5CED8F06E1D2
```

## What to expect

- The device advertises as `C2:FF:EE:00:00:75` (static random, complete local
  name `ch573-p5`) on channels 37/38/39. The code attempts to re-advertise
  after a disconnect; this behavior is not yet verified on hardware.
- An earlier image connected to macOS for about 13 s. The current image did
  not connect in 12 macOS attempts; the cause is unknown.

## Board-side diagnostics

`P5STATS` at `0x20003a00` is readable with `probe-rs read`, but a read halts
the core: always run `probe-rs reset` afterwards or the board stops
advertising. Slots 16 (host state), 31 (close reason), 32/33 (CONNECT_IND
count/parse), 48 (events served), 52–56 (interval/win offset/AA/CRC init/hop)
and 60/61 (event-0 arm and post-arm offset from the anchor, signed µs) are the
ones used for acceptance. See
`local-docs/results/ch573-p5-adv-20261205/connection-20261205.md` in a local
checkout for the recorded run.

## Limits

- No GATT service, no SMP/bonding, no 2M, no DLE, no multiple connections.
- Android visibility of this advertisement is still under investigation; see
  the backlog entry. macOS and the nRF sniffer see the advertising stream.
- Some earlier runs panicked after a board-side disconnect; the cause is
  unknown. Reconnection and deadline expiry have not been verified on hardware.
