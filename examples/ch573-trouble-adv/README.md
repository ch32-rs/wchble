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
- An earlier image, SHA256 `ccdcf816b7f3dd3339a421d2fa015956273993da1c48bbb05aa739821c139453`,
  connected to macOS for about 13 s on 2026-12-05. The board reported 480
  serviced events before supervision close 0x08. That result predates the
  current version and does not validate it.
- The current polling image, SHA256
  `0bcc093379574eb1e7ef1dea57a359b2550645ba766307f57a548e32c9cd2c7c`,
  did not establish a connection in 12 macOS attempts. The final board close
  reason was 0x3e; the cause is not established.
- GATT is not implemented and service discovery is not validated.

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
- The task polls `is_connected()` instead of consuming `Connection::next()`.
  In three runs that consumed `next()`, the Host panicked after a board-side
  disconnect with reason 0x08. The panic site is the first `borrow_mut()` in
  `ChannelManager::disconnected` (twice) or in `ConnectionManager::disconnected`
  (once). macOS reported `connected` in only one of the three. The two images
  that held the connection without `next()` had two such disconnects and no
  panic marker. Cause, borrow holder and caller chain are not established, and
  those images differ in more than `next()`. The polling variant has not had a
  real disconnect yet, so it is unverified.
- Reconnect is unverified on hardware. In a 12-attempt run of the polling
  variant the board counted 123 CONNECT_IND, the Host accepted none, and
  macOS stayed in `connecting` in all 12 attempts.
