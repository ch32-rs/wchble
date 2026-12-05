# ch573-trouble-adv

Minimal CH573 P5 slice: a `SoftRunner` controller plus the Trouble Host drives
legacy advertising, accepts one connection and runs the shared link engine
until the peer disconnects. There is no GATT service yet; this image exists to
prove the Host-controlled advertising and connection path on CH573.

The Host owns advertising through HCI. The radio task executes the
controller's TX requests, listens for `CONNECT_IND` after each `ADV_IND` (and
answers `SCAN_REQ` with the configured scan response), then serves connection
events until supervision close. Timing runs on a direct SysTick clock: the
shared engine's arm deadlines are sub-millisecond, so the example must not use
`embassy_time::Instant` as its `InstantUs`.

## Build and flash

The example is its own workspace with path dependencies on sibling checkouts
(`ch5xx-hal`, `trouble`, `wchble`). Build from this directory:

```sh
cargo build --release
shasum -a 256 target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
```

Flash with the preflight verifier, then reset the board:

```sh
tools/ch5xx-preflight/target/release/ch5xx-preflight --chip CH573 \
  --probe 1a86:8010:5CED8F06E1D2 \
  --verify target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
probe-rs reset --chip CH573 --probe 1a86:8010:5CED8F06E1D2
```

## What to expect

- The device advertises as `C2:FF:EE:00:00:75` (static random, complete local
  name `ch573-p5`) on channels 37/38/39 and accepts one connection.
- A macOS peer connects and holds the link; a 2026-12-05 run held about 13 s
  and the board served 480 connection events (30 ms interval) before the peer
  stopped responding and supervision closed with reason 0x08.
- The Host completes `advertiser.accept()`; GATT discovery returns an empty
  service list because no service is registered yet.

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
