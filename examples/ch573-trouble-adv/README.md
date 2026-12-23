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

CH573 `small-ram` HCI packets are capped at 128 bytes so the 18 KiB SRAM
still leaves enough system stack for Trouble's `gatt` feature during Host
init. The controller→host ring stays at two slots. Other `small-ram` targets
keep the 255-byte HCI ceiling. `LE Read Buffer Size` advertises at most
`HCI_PACKET_CAPACITY - 4` ACL payload octets (124 on this build, 251
otherwise), because a 4-octet HCI ACL header plus payload must fit one
transport packet. A Host ACL the controller refuses is counted and its
credit returned in Number Of Completed Packets. The example uses Trouble
MTU 27, so that ceiling is unused here.
The 2026-12-17 GATT image without the TX `.highcode` carve-out recorded
about 6 KiB of remaining stack; the 2026-12-18 Android GATT image with that
carve-out recorded about 4.1 KiB.

## Build and flash

The example is its own workspace with path dependencies on sibling checkouts
(`ch5xx-hal`, `trouble`, `wchble`). Build from this directory:

```sh
cargo build --release
shasum -a 256 target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
```

Prefer `wlink` to program this board (`probe-rs download` has left images
silent / not advertising in 2026-12-18 sessions). `wlink flash` programs
flash and does not verify the image:

```sh
wlink -d 1a86:8010:5CED8F06E1D2 --chip CH57X \
  flash target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
```

After a `wlink` program, convert the ELF and compare a flash read-back.
`rust-objcopy` ships with the Rust toolchain
(`$(rustc --print sysroot)/lib/rustlib/<host>/bin/rust-objcopy`).
`wlink dump` halts the core and rounds the length up to a multiple of four
bytes, so compare only the image length and reset afterwards; the board does
not advertise again until it runs:

```sh
rust-objcopy -O binary \
  target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv \
  /tmp/ch573-trouble-adv.bin
LEN=$(wc -c < /tmp/ch573-trouble-adv.bin | tr -d ' ')
wlink -d 1a86:8010:5CED8F06E1D2 --chip CH57X dump 0x0 "$LEN" \
  -o /tmp/ch573-trouble-adv.readback.bin
cmp -n "$LEN" /tmp/ch573-trouble-adv.bin /tmp/ch573-trouble-adv.readback.bin
wlink -d 1a86:8010:5CED8F06E1D2 reset run
```

When the preflight path is healthy, it remains the verify gate. Run this
from the repository root after the example build:

```sh
tools/ch5xx-preflight/target/release/ch5xx-preflight --chip CH573 \
  --probe 1a86:8010:5CED8F06E1D2 \
  --verify examples/ch573-trouble-adv/target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
probe-rs reset --chip CH573 --probe 1a86:8010:5CED8F06E1D2
```

## What to expect

- The device advertises as `C2:FF:EE:00:00:75` (static random, complete local
  name `ch573-p5` in both ADV and SCAN_RSP) at a 50 ms requested interval
  plus 0–10 ms advertising delay (about 50–60 ms) on channels 37/38/39.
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
  On the 2026-12-22 `23fd1c5` image (`06eb5a5b…`), one macOS and one Android
  pass each completed discover / read / write / notify and the board returned
  to advertising (`P5STATS[16]=2`). On the `c74c3a1` default image
  (`883e0dfb…`), two Android passes in one boot both completed the same path
  (board `GATTSTATS` 2/2/2, close `0x13`, no panic); one boot, one run.
- An unconfirmed radio stop (`StopTimeout`, also from the deadline close)
  makes the controller tell the Host the link ended (Disconnection Complete,
  reason `0x1f`) and then park with `P5STATS[31]=0xfffc`. A pending HCI_Reset
  is first answered with Command Complete status `0x03` (the bridge would
  otherwise swallow the disconnect event and wait for RF confirmation
  forever). The loop keeps pumping until the Host queue has taken every event
  (`SoftRunner::host_event_pending`); only then does `P5STATS[38]` become 1.
  It becomes 2 if that has not happened after about 2 s, and pumping goes on.
  Until the radio is confirmed idle, any later HCI_Reset is refused with
  `0x03` too (`SoftRunner::unconfirmed_stop`), so a Disconnection Complete
  still waiting in a full Host queue is never dropped by a Reset that
  reports success. The shared close rule is unchanged: no disconnect is published by
  `close_session` itself, and the radio and DMA buffers stay untouched. The
  parked controller no longer advertises or serves commands, so recovery
  needs a reset. Not yet observed on hardware.
- The per-connection budget defaults to 30 minutes. Build with
  `P5_BUDGET_SECS=<1..1800>` for a diagnostic deadline image; the value in µs
  is readable from the `CONNECTION_BUDGET_US` symbol. A budget shorter than
  one T_terminate (supervision timeout plus four intervals) is stretched to
  it (`link::budget_schedule`). Even then `link::step_budget` holds the cap off
  a T_terminate that is already running until it gets its ACK or expires, so
  a late queue or a longer timeout after a connection update cannot cut it
  short. Plain `link::step` keeps its `finish` as a hard RF slot boundary
  (schedulers pass the ticket end), so a T_terminate never carries an event
  into the next RF user's slot. A Reset accepted just as the link closes is answered when the close
  lands (Command Complete `0x00`), not dropped.
  The budget only matters
  when the peer's supervision timeout outlasts it; macOS and CPH2411 default
  to 5 s, which closes the link with `0x08` first.
- One supervision window (peer timeout plus four connection intervals)
  before the budget ends, the controller requests `LL_TERMINATE_IND` through
  `Session::request_owner_terminate`: `0x13` goes on air and the local Host
  sees `0x16` (Core Vol 4 Part E §7.1.6). An accepted HCI_Disconnect that is
  still waiting for its slot replaces the owner reason on air (the Host still
  sees `0x16`); once the PDU is queued, or built on an encrypted link, its
  reason is final and the Host's HCI_Disconnect is refused with Command
  Disallowed (`0x0c`), so no accepted command loses its reason; that also holds
  when the PDU was fixed in the first event, before the Host had a handle
  (the commit is repeated once the connection is published). T_terminate starts when
  the PDU is queued, not when it is requested (Core Vol 6 Part B §5.1.6).
  `close_session` alone stops the radio without sending that PDU, so the peer
  would only see its supervision timeout. If the handshake has not finished by
  the budget end the link keeps running until its ACK or the T_terminate expiry;
  an expiry without an ACK closes with `0x22` (LMP/LL Response Timeout, the
  code Core Vol 4 Part E §7.1.6 suggests when the peer's receipt of the reason
  is unconfirmed). The table deadline follows suit: the timer that runs out
  first names the close, and a tie goes to T_terminate (Core Vol 1 Part F
  §2.8). A supervision timeout that is strictly earlier keeps `0x08`, so a
  refreshed supervision timer cannot move the close either way. Only a cap reached before the
  PDU was queued closes locally with `0x16`. The runs
  below predate this change and sent `0x16` on air. On the 20 s image of
  `e329d19` (`7c0259e7…`, 2026-12-22 18:15) CPH2411 reported status 19 and
  the board closed with `0x16`; that capture does not contain the PDU, so
  `0x13` on air is inferred from the phone status, not seen. A 20 s diagnostic image
  built before this change was committed gave one run where CPH2411 saw
  status 22 and the capture showed the `LL_TERMINATE_IND`. On the committed
  20 s image (`0c5e8e90…`, 2026-12-22), three runs each ended with the phone
  reporting status 22 and the board closing with `0x16`; one capture shows
  the peripheral's `LL_TERMINATE_IND` `0x16`, the other two stop just before
  the link ends. Of two later repeats, one capture again shows the
  `LL_TERMINATE_IND` `0x16`; the other ended with board close `0x08` and a
  capture that lost the connection, cause unknown. Two further runs with a
  19 s hold closed with `0x16`, but their captures contain no terminate.

## Board-side diagnostics

`P5STATS` and `GATTSTATS` are readable with `probe-rs read` (addresses from
`nm`), but a read halts the core: always run `probe-rs reset` afterwards or
the board stops advertising. Useful `P5STATS` slots: 16 (host state), 31
(close reason), 32/33 (CONNECT_IND count/parse), 37/39 (controller/advertise
spawn failures), 46/47 (session loop / continue), 48 (events served), 52–56
(interval/win offset/AA/CRC init/hop), 60/61 (event-0 arm offsets, signed µs),
64–66 (host control/rx/tx spawn failures), 67–69 (host task state), 70/71
(SCAN_REQ validate fail / SCAN_RSP build miss).
`GATTSTATS`: 0 reads, 1 writes, 2 notifies, 3 other ATT, 4 last written u32,
5 GATT disconnects.

## Limits

- No SMP/bonding, no 2M, no DLE, no multiple connections.
- Android advertisement visibility and the minimal unencrypted GATT path above
  are board-verified on CPH2411, and the PR #62 review-fix image was re-run
  once on macOS and once on CPH2411 (2026-12-22); the `c74c3a1` image also
  served two Android connections in one boot. The deadline close has run on
  the board; on the committed terminate-before-close image, two captures
  show the `LL_TERMINATE_IND` `0x16` (2026-12-22). A later repeat ended with
  board close `0x08` and no usable capture, cause unknown; two later runs
  closed with `0x16`. The `c74c3a1` image also served one macOS pass and two
  macOS passes in one boot. The `StopTimeout` notice cannot be triggered on
  the board: nothing makes the radio stop fail on purpose.
- Some earlier runs panicked after a board-side disconnect when consuming
  `Connection::next()` without an attribute server. The cause is still
  unconfirmed; `BACKLOG.md` and local pitfalls notes keep that attribution
  open. The GATT path uses `GattConnection::next()` instead. Reconnection and
  deadline expiry have not been verified on hardware.
