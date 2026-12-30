# ch573-trouble-adv

Experimental CH573 P5 bring-up: a `SoftRunner` controller plus Trouble Host
drives legacy advertising, accepts one unencrypted connection, and serves a
minimal GATT service (`0xFFF0` / `0xFFF1` read, write, notify).

The P5 application lives in [the binary](src/bin/ch573-trouble-adv.rs).
The [shared library](src/lib.rs) also runs the controller and Trouble
tasks for the [CH573 keyboard](../ch573-hid-keyboard/README.md). The keyboard
and privacy configurations use compact diagnostics and a 27-octet link.
The [DLE configuration](#bounded-data-length) supports 124 octets.

The Host owns advertising through HCI. The radio task executes the
controller's TX requests, listens for `CONNECT_IND` after each `ADV_IND` (and
answers `SCAN_REQ` with the configured scan response), then serves connection
events. The Trouble `Runner` is `split()` into separate control/rx/tx tasks:
a single `Runner::run` (`select3`) overflowed the CH573 executor stack during
HCI init. Timing uses a direct SysTick clock. `CONNECT_IND_POLL_LAG` defaults
to 0 µs; a Mac A/B on 2026-12-17 held ~8 s with both 0 and 30.
After the advertising window reloads at payload capture, an SRAM loop
timestamps RX_DONE before `rx_poll` collects metadata. This gives
`SCAN_RSP_IFS_OFFSET` its own 120 µs command offset. Recheck both scan
and data-channel timing when changing clocks or code placement.

On the normal CH573 `small-ram` build, `finish_rx` calls `Ch573Radio::stop`
**before** the LL can inspect the packet. The stop now runs in
`.highcode` along with RX polling and `Ch573Radio::tx_window`. Inlining
`link::transmit` frees the SRAM previously used by that wrapper. The
window and miss diagnostic builds keep their previous placement.
The full RF hot set would leave too little stack on this 18 KiB part.

CH573 `small-ram` HCI packets are capped at 128 bytes so the 18 KiB SRAM
still leaves enough system stack for Trouble's `gatt` feature during Host
init. The controller→host ring stays at two slots. Other `small-ram` targets
keep the 255-byte HCI ceiling. `LE Read Buffer Size` advertises at most
`HCI_PACKET_CAPACITY - 4` ACL payload octets (124 on this build, 251
otherwise), because a 4-octet HCI ACL header plus payload must fit one
transport packet. A Host ACL the controller refuses is counted and its
credit returned in Number Of Completed Packets. The default Trouble pool uses 27-byte packets,
so it never reaches that ceiling.
The 2026-12-17 GATT image without the TX `.highcode` carve-out recorded
about 6 KiB of remaining stack; the 2026-12-18 Android GATT image with that
carve-out recorded about 4.1 KiB.

The advertiser uses two disjoint regions in the link TX buffer. The
controller confirms a radio stop before handing that storage to the
connection. The GATT table has ten entries for the three services,
three characteristic declarations, their values and one CCCD. With the
CI dependencies the default build leaves 4,360 bytes between static RAM
and the stack top. The self-test leaves 4,384 bytes. These are linker
budgets. Runtime stack depth depends on the call path. The linker checks
the actual stack top, reserving at least 4,352 bytes when DMA storage is
in BSS. An empty `.dma_buffer` section can have address zero.

## Build and flash

The example is its own workspace with path dependencies on sibling checkouts
(`ch5xx-hal`, `trouble`, `wchble`). Build from this directory:

```sh
cargo build --locked --release
shasum -a 256 target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
```

**Stop the BLE engine before programming.** Halting the hart alone can
leave RX DMA writing into the programmer's SRAM page buffer. Use a
CH573-capable probe-rs build and the repository preflight helper where
available. It halts, stops RF, checks for idle twice and verifies the
download. Set `PROBE` to your probe selector and run from this directory.

```sh
../../tools/ch5xx-preflight/target/release/ch5xx-preflight \
  --chip CH573 --probe "${PROBE:?select the CH573 probe}" --verify \
  target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
```

For a target with RF already idle (for instance, parked after the Host
self-test), the following wlink sequence verifies the full image before
booting. Plain `wlink flash` does not perform the preflight shutdown.
GNU RISC-V objcopy's 0xff fill matches erased bytes between ELF segments.
Zero-filled padding can cause a false mismatch.

```sh
set -eu
elf=target/riscv32imac-unknown-none-elf/release/ch573-trouble-adv
wlink -d "${PROBE:?select the CH573 probe}" status 2>&1 | grep -F '[CH573]'
riscv64-elf-objcopy -O binary --gap-fill 0xff "$elf" "$elf.bin"
len=$(wc -c < "$elf.bin")
wlink -d "$PROBE" flash --no-run "$elf"
wlink -d "$PROBE" dump 0 "$len" -o "$elf.readback"
cmp -n "$len" "$elf.bin" "$elf.readback"
wlink -d "$PROBE" reset quit
```

The dump rounds up to words and can halt the hart. Use the soft reset
(`reset quit`) for a fresh boot. Some wlink versions implement `reset run`
as resume only, which can leave the previous program's SRAM intact.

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
- The example resumes advertising after a confirmed disconnect.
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
  needs a reset. The self-test below exercises notification and parking
  on the board with an injected controller decision.
- The per-connection budget defaults to 30 minutes. Build with
  `P5_BUDGET_SECS=<1..1860>` for a diagnostic deadline image; the value in µs
  is readable from the `CONNECTION_BUDGET_US` symbol. A budget shorter than
  one T_terminate (supervision timeout plus four intervals) is stretched to
  it (`link::budget_schedule`). Even then `link::step_budget` holds the cap off
  a T_terminate that is already running until it gets its ACK or expires, so
  a late queue or a longer timeout after a connection update cannot cut it
  short. Plain `link::step` keeps its `finish` as a hard RF slot boundary
  (schedulers pass the ticket end), so a T_terminate never carries an event
  into the next RF user's slot. A Reset accepted just as the link closes is answered when the close
  lands (Command Complete `0x00`), not dropped.
  The budget limits a healthy connection too. Receiving packets refreshes
  supervision while the budget continues to count down.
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
  PDU was queued closes locally with `0x16`. Some older images below sent `0x16` on air. On the 20 s image of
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

Use `nm -S` on the exact flashed ELF to locate the 32-bit counters. Read
SRAM via a CH573-aware DMI reader after the run and reset afterwards.
A live debugger halt disrupts link timing. Some versions of `wlink dump`
alias SRAM addresses to code flash on CH573. Check that `P5STATS[0]`
reaches 7 and the panic marker in slot 17 stays zero.

Useful `P5STATS` slots include 16 (Host state, 2 advertising, 3 connected,
6 disconnected), 31
(close reason), 32/33 (CONNECT_IND count/parse), 37/39 (controller/advertise
spawn failures), 46/47 (session loop / continue), 48 (events served), 52–56
(interval/win offset/AA/CRC init/hop), 60/61 (event-0 arm offsets, signed µs),
64–66 (host control/rx/tx spawn failures), 67–69 (host task state), 70/71
(SCAN_REQ validate fail / SCAN_RSP build miss).

`GATTSTATS` records reads (0), writes (1), notifications queued for a
subscribed peer (2), other ATT events (3), last written u32 (4), actual
disconnect events (5), successful GATT attaches (6), and the last four
Host disconnect reasons (7, newest in the low byte). A queued notification
still needs confirmation at the peer.

`LINKSTATS` records skipped events (0), CRC errors (8), TX completions
and late responses (18/19), empty events (23), duplicates (24),
retransmissions (25), termination ACKs (28),
supervision timeouts (29), failed establishment (30) and RX backpressure
(31). Counters accumulate across connections until reset.

The example uses five slots for diagnosing lost connections. Slots
3–5 are cleared at the next connection. Read them before reconnecting.

| `LINKSTATS` | Contents |
| --- | --- |
| 1 | Maximum successful stop time in µs since boot, sampled at close or park |
| 2 | Last pending CMD bits on stop timeout, BUSY in bits 0–1 and FORCE_STOP in bit 3 |
| 3 | Last post-response trace, with event counter in bits 0–15, channel in 16–23 and RX header in 24–31 |
| 4 | Last eight traced exchanges, newest nibble low. Bits 0–3 of each nibble are RX NESN, RX SN, TX NESN and TX SN respectively |
| 5 | Event counter at confirmed close |

Slot 4 describes the headers handed to the LL. Compare one TX SN to
the next RX NESN for an ACK. This history cannot establish the actual
transmit time or replace a capture. An unconfirmed stop skips the normal
close trace.

## Reconnect checks

### On-board Host self-test

Build with `cargo build --locked --release --features host-self-test`.
Flash and verify that ELF as above. This image substitutes a synthetic
central at the HCI bridge before the first radio transmission. It exercises
the real executor, Host queues, ATT server and disconnect handlers. Four
connections reuse the same handle. Each reads the previous value, writes
before subscribing, enables notifications, then writes again and checks the
notification bytes. The final link uses the unconfirmed-stop queue and park
path. This simulates the controller decision without inducing a hardware
fault. The test does not exercise RF, LL deadlines or discovery.

After a few seconds, expect `GATTSTATS` to contain
`[4, 8, 4, 4, 4, 4, 4, 0x0813161f]`. Check `P5STATS[17] == 0`,
`[31] == 0xfffc` and `[38] == 1`. A panic records its source line in slot 18.
Rebuild without the feature before testing with a real central.

### Over the air

Use the default firmware and a fresh boot per invocation. With Python 3
and Bleak installed on Linux, run the following from the example directory.

```sh
python3 tools/reconnect.py --cycles 5 --hold 2
```

Each cycle scans for the example, checks the service and characteristic,
reads the previous cycle's value, subscribes, writes a new value, checks
the notification and reads back before disconnecting. For a separate
deadline run, rebuild with `P5_BUDGET_SECS=12 cargo build --locked --release`,
flash and run `python3 tools/reconnect.py --cycles 3 --wait-close 18`.
The script only observes that the link ended. Match the board's local
`0x16` and the peer's `0x13` against a trace to verify the deadline path.
A supervision timeout also ends the link. Measure from the sniffer's
`CONNECT_IND` to the first peripheral `LL_TERMINATE_IND`. The Bleak timer
also includes connection setup on the central.

For a 30-minute hold, build with one extra minute of connection budget.
The budget starts before service discovery and the LL starts termination
before expiry. Flash the resulting ELF, start the sniffer before connecting
and run the client from a fresh boot.

```sh
P5_BUDGET_SECS=1860 cargo build --locked --release
# After flashing and resetting the board
python3 tools/reconnect.py --cycles 1 --hold 1800 --check-every 60
```

The hold starts after the notification and immediate read-back. Expect
30 more reads including one at the end, 32 total. Without `--check-every`
the client only reads at the end of the hold. The example's default
budget stays at 1,800 seconds.

## Bench results, 2026-12-30 to 2026-12-31

- Five fresh boots of the CH573 self-test each passed four synthetic
  connections with the expected disconnect history `0x0813161f` and a
  drained queue. The snapshots were taken five seconds after reset. Five resets of
  the final self-test image (`32fac139`) also passed all 20 connections.
  Slot 2 was zero for the synthetic stop.
- Before the timing change, four nRF sniffer captures contained 838
  CRC-valid `ADV_IND` packets on channels 38 and 39. In 163 complete
  exchanges the `SCAN_REQ` end to `SCAN_RSP` start gap was 148–150 µs
  (median 149 µs). The sniffer saw almost no traffic from any source on
  channel 37. That channel remains unconfirmed in this round.

### Linux BlueZ verification before the RX stop change

- The default image (flash SHA-256 prefix `23be0adb`) passed five
  GATT cycles in one boot with `--hold 2`. BlueZ checked the prior
  value, write response, notification, immediate read-back and another
  read after the hold. The board recorded 15 reads, five writes, five
  subscribed notifications, five attaches and five disconnects. It
  acknowledged five peer terminations and resumed advertising.
- The 12 s image (`b6041baa`) differed only in `CONNECTION_BUDGET_US`.
  All three cycles completed GATT and waited for the peripheral to close.
  With a 420 ms supervision timeout and 48.75 ms interval, termination
  becomes due at 11.385 s. The sniffer captured peripheral
  `LL_TERMINATE_IND` with reason `0x13` at 11.434, 11.434 and 11.421 s
  after `CONNECT_IND`, each followed by an ACK in the next event.
  Trouble recorded `0x161616`. The board counted 780 completed sends
  and 57 retransmissions.
- Both runs had zero `TX_LATE`, TX errors, supervision timeouts, missed
  establishments, skipped events and panics. The sniffer captured 53
  complete scan exchanges on the 12 s image at 149–152 µs.

### Linux BlueZ timing diagnosis

The earlier `70ed723` runs closed with supervision timeout (`0x08`).
One had 15 late responses. On `4f7ecb9` the failure repeated with 16.
The sniffer saw CRC-valid replies to repeated ATT reads, but the central
kept its NESN unchanged. For consecutive exchanges with valid CRC and a
matching access address, the next central NESN acknowledged 23/23 replies
at 150–152 µs, 14/20 at 153 µs and 0/47 at 154–156 µs. These are
observations for one central. A local TX completion cannot establish
reception by the central.

`TX_LATE` counts a separate failure before transmission. Advancing the
command by 4 µs allowed three GATT cycles but left 45 late responses.
In a diagnostic build, empty central packets with new Host data waiting
reached TX preparation at 204–222 µs after RX completion. Staging a
Host ACL copies the full 268-byte `TxAcl` even for a short ATT reply.
Moving `memcpy` into SRAM at the same offset gave 0 late responses in
352 transmissions. The example supplies this routine only in its own ELF.

The P5 build keeps the shared 120 µs data command offset and the
existing late rejection threshold. It timestamps RX completion with the
poll loop and SysTick clock in SRAM. This reduces polling jitter without
moving the entire receive path into RAM.

In the first five-cycle BlueZ run on the updated default image, all
five notifications arrived at the central. The sniffer captured four of
them and 79 complete scan exchanges at 149–152 µs on channels 38 and 39.
Of 561 data responses at 149–152 µs with a comparable following central
packet, all were acknowledged. At 153–155 µs only 8/60 were acknowledged.
The controller counted 68 retransmissions in 785 completed sends. A zero
`TX_LATE` counter does not rule out a late over-the-air response.

### RX stop timing and long hold

The earlier five-cycle run had 60 comparable responses at 153–155 µs.
A breakdown by LL packet type pointed to new data and control traffic.
Moving the 204-byte stop into SRAM and inlining the 180-byte transmit
wrapper cost 24 bytes of static RAM in the timing-only image. With the
timeout diagnostics, static RAM grew by 40 bytes total. The 120 µs
command offset and late rejection threshold stayed unchanged.

For the timing-only build, BlueZ completed five more two-second holds.
Retransmissions fell from 68 in 785 completed sends to 2 in 750.
The sniffer followed four connections. All 551 comparable responses
were at 149–152 µs and all were acknowledged. Compare CRC-valid
central, peripheral and central packets on the same access address.
Require the response in the same event with the expected SN and the
following central packet in that event or the next. Its NESN shows
whether the central acknowledged the response. Missing packets limit
this sample. Controller counts cover the whole run.

Two 30-minute holds passed on Linux BlueZ. The nRF Sniffer followed
only part of each run. Both passes used one connection with 32 reads,
one write and one notification. Each ended with a central disconnect
(`0x13`), a termination ACK and a return to advertising. Neither had
late TX, skipped events, supervision timeouts or panics.

| Image with 1,860 s budget | Last read | Retransmissions / completed TX | CRC errors | Sniffer coverage from CONNECT_IND |
| --- | ---: | ---: | ---: | --- |
| Timing only | 1,800.21 s | 143 / 38,777 | 62 | First 436 s |
| With stack fix and diagnostics (`fd20286e`) | 1,800.16 s | 120 / 39,035 | 11 | First six central packets only |

In the first capture, all 9,134 comparable responses were at 149–152 µs
and 9,128 were acknowledged. On the final image, the last eight header
pairs in slot 4 were `0xb4b4b4b4`. Both the last traced response and
close were in event 37,001. Board counters and BlueZ read-backs cover the full duration.

Two intermediate runs with the HCI stack fix ended early. One stopped
at 983 s with an unaligned load in the executor during a bench
configuration change. The cause of the bad task pointer is unknown.
A repeat with the same verified flash image closed after 916.81 s with
`0x08`, 1,303 retransmissions in 19,957 sends, 1,274 duplicates and
zero `TX_LATE`. The probe was first opened after disconnect. The sniffer
lost tracking at setup, leaving the final exchanges unknown.

In the next five short cycles the board counted 30 retransmissions
in 725 sends. All 417 comparable responses were at 149–152 µs, including
18 without an ACK at 150–151 µs. A +4 dBm trial recorded 37 retries
in 744 sends. These runs give no reason to increase the default 0 dBm
setting. RF conditions varied between trials.

The final default image (`2324553d`) passed five GATT cycles in one
boot, with 15 reads, five writes, five notifications, five termination
ACKs and two retransmissions in 703 completed sends. The sniffer
followed four connections. All 560 comparable responses were at
149–151 µs and all were acknowledged. There were 49 complete scan
exchanges at 149–152 µs on channels 38 and 39.

The final 12 s image (`9f6274c6`) passed three deadline cycles. Trouble
recorded `0x161616` and the controller counted three termination ACKs
and two retransmissions in 752 sends. The sniffer captured two of the
three links. The peripheral sent `LL_TERMINATE_IND` with reason `0x13`
at 11.402 s and 11.426 s after `CONNECT_IND`.

### Historical disconnect panic

The December 5 no-server failures pointed to the first mutable borrow in
Trouble's disconnect handlers. The Host tests on a desktop could not
explain why. A reconstruction used `e30fc68`, Trouble `3aa6fd2`, the
255-byte HCI packets and the original unsplit Host task, waiting on
`Connection::next()`. The BSS end and controller stack pointer matched
the two channel-manager failures. The exact diagnostic ELF was unavailable.

In RV32 emulation with modeled timers and peripherals, **the initial HCI
Reset** called `ConnectionBridge::retire` with only 1,560 bytes above
BSS. Its own stack frame needed 2,544 bytes. Copying the retained packet
array into the consuming iterator wrote the value 2 over the channel
table's `RefCell` borrow flag. Calling `ChannelManager::disconnected`
after startup reproduced the panic at line 226, column 38. Clearing just
that flag in the emulator allowed the same call to return. The instrumented
run failed on a different table. Its recorded stack offset is compatible
with another overwrite during close, but that build remains unconfirmed.

Rewriting packets in place and iterating the retained prefix by reference
reduced the reconstructed frame to 1,152 bytes. The same startup no
longer wrote into the Host resources from the stack and disconnect
returned normally. On the current split-task, 128-byte P5 build the frame
fell from 1,440 to 656 bytes. The lowest stack pointer sampled on memory
writes during modeled startup went from 80 to 416 bytes above BSS.
That measurement excludes other paths and real interrupt nesting.

A separate board diagnostic omitted Trouble's `gatt` feature, the
attribute table and server attachment. It waited on `Connection::next()`
with the current split runner, smaller transport frames and a 6 s budget.
Three BlueZ Device1 connections in one boot delivered three local
disconnects (`0x161616`), three termination ACKs and no panic. The board
returned to advertising. This checks event delivery without a server.

### Testing an unconfirmed stop

`Ch573Radio::stop` clears the direction, requests FORCE_STOP and polls
BUSY and FORCE_STOP for up to 100 µs. The driver saves pending bits from
the poll that timed out. A register read after halting can miss them.
Both long holds measured a 2 µs maximum successful stop.

For a fault-injection run on an established BlueZ link, a diagnostic
build kept the **observed** stop condition pending after two GATT reads
and twelve more stop calls. The normal hardware stop request still ran.
At 100 µs the hardware bits read zero. The resulting LL `StopTimeout`
delivered `0x1f` to Trouble and the controller parked with
`P5STATS[31] == 0xfffc` and `P5STATS[38] == 1`. A second diagnostic
forced only the observed FORCE_STOP bit after 80 TX completions. The
pending read failed as the link stopped. Slot 2 latched `0x08` (CMD bit
3), the Host again got `0x1f`, and the queue drained. This CMD mask and
the HCI reason `0x08` (supervision timeout) are independent. Neither
injection is included in the example.

For a physical result, use an unmodified radio build. Require a nonzero
slot 2 at the park marker. On an established link also verify the Host
reason, drained queue, no radio re-arm or buffer reuse and recovery
after reset. Save the snapshot before resetting. A lost central, an
overdue GATT read or `0x08` alone does not show a stop timeout.

## DLE and privacy on 18 KiB

These are separate, single-link LE 1M builds. Use the sibling revisions
pinned in CI. Flash and reset the matching ELF before each test. Run
the verifier on Linux with BlueZ and Bleak, with just the test board
advertising this name nearby.

| Build from this directory | Test after reset |
| --- | --- |
| `cargo build --locked --release --no-default-features --features dle` | `python3 tools/reconnect.py --dle --cycles 2` |
| `cargo build --locked --release --features privacy` | `python3 tools/reconnect.py --privacy --cycles 1` |
| `cargo build --locked --release --features fal-filter` | Try the privacy test with an unlisted central. Expect no connection and an increase in `PRIVACY_REJECTS`. |

### Bounded data length

The `dle` image replaces the default pool with two 128-byte buffers
and the four-byte value with a fixed 117-byte value. Its controller
feature `ch573-dle` limits each direction to 124 plaintext octets.
A 128-byte HCI packet has a four-byte ACL header. Each link buffer
also has room for a four-byte MIC. The GATT test uses a four-byte
L2CAP header and a three-byte ATT Write Request or notification header.
The default and `ch573-legacy-ll` buffer sizes are unchanged.

On 2026-12-31 Linux BlueZ passed two read, subscribe, write, notify and
read-back cycles on one boot. nRF Sniffer saw the following on both links.

- CH573 sent `LL_LENGTH_REQ` with 124 RX and TX octets. The peer returned
  251 in each direction. Both used 2,120 µs. ATT MTU negotiated to 124.
- A 117-byte read result occupied a 122-byte LL payload. The write and
  notification each occupied one 124-byte LL payload. BlueZ checked the
  bytes and the retained value on reconnect. Both links ended with `0x13`.
- The board recorded no TX errors or supervision timeouts. This initial run
  recorded six late replies and six local retransmissions. Sustained
  throughput and ATT queued writes remain untested.

A long application value can also pass via 27-byte fragmentation. Check
the actual LL lengths. The feature bitmap must reach both SoftRunner and
the new session. After enabling that exchange, a fixed 500 µs wait for
TX completion cut off a 122-byte LL payload (1,056 µs on LE 1M).
Seven bad-CRC responses coincided with seven TX errors and a supervision
timeout. The CH573 driver now allows another 8 µs per octet above 37.

### DLE response timing

With firmware built from `038a7f1`, two BlueZ cycles reproduced six
`TX_LATE` events. In both the original capture and the repeat, nRF
Sniffer saw the Central repeat an empty poll with unchanged SN and
NESN before each of four 122-byte read responses and two 124-byte
notifications. The first attempt missed the radio start deadline.
The link counts another attempt at the outstanding PDU as a retry
even when the first attempt never went on air.

Previously the response window included both staging the Host ACL
and copying the long LL fragment. The `ch573-dle` Peripheral now stages
one queued ACL into the existing pending slot before RX when TX length
exceeds 27 and more than 100 µs remain before preparation and expiry.
The normal post-RX path chooses control traffic, fragments and sequence
numbers and retains the HCI credit until ACK. Sessions advertising
encryption skip this optimization. The radio start deadline, late
tolerance and TX completion timeout are unchanged.

Two runs of six BlueZ cycles with a reset between runs passed all 12
read, subscribe, write, notification, read-back and disconnect checks.
Each run recorded zero late starts, TX errors and supervision timeouts,
six termination ACKs and two local retries. The captures do not
establish a cause for every retry. The sniffer followed five links in
the first run and all six in the second. In the second run all 12 long
read responses and six notifications followed their polls by 150–152 µs
without a repeated poll. All six writes used one 124-octet LL payload.
The DLE stack watermark stayed at 3,396 bytes in both runs.

### Volatile privacy and filtering

The ADC temperature variation check runs before the controller uses
LE Rand. It rejects a stuck source and provides no cryptographic entropy
guarantee. Each boot generates a temporary local IRK. The controller
uses the resolving list with a zero peer IRK, rotates at advertising
event boundaries with a ten-second test timeout and refuses to transmit
a fallback identity advertisement. The local name remains visible.

BlueZ and nRF Sniffer observed two different resolvable-format addresses
10.02 s apart. BlueZ completed a GATT cycle on the second address with
normal termination. The verifier checks the address tag and change.
No peer IRK was provisioned, so this test cannot establish bonded peer
resolution or persistent privacy.

`fal-filter` permits connection requests from the synthetic static
identity in `ch582-central` and leaves scanning open. With an unlisted
BlueZ central, the sniffer saw repeated connection requests. The board
rejected six and opened zero links. A static allowlist does not
authenticate a central.

For the positive control, a CH582 central using the listed identity
completed three GATT cycles in each of two runs. Each run recorded
three connections, six reads, three writes and three disconnects on
the central and three acknowledged terminations on CH573. A third run
recorded two completed cycles and one connection error. These results
come from counters on both boards. The sniffer missed the admitted
CH582 links. This used a bench adaptation of `ch582-central`.
To repeat, target `ch573-p5`,
select short UUIDs `0xFFF0` and `0xFFF1`, expect initial value zero,
set the controller random address to the Host example identity and
call `finish_rx` before inspecting each completed scan or data buffer.
The CH582 radio copies DMA data to the caller in that step.

### Memory measurements

Release builds used the CI sibling revisions. Sizes below are in bytes.
Static includes code in SRAM. The linker gap is `_stack_start - _stack_end`.
The example paints unused words with `0xa55a69c3` before HAL setup,
stopping 128 bytes below SP. After the run, count untouched words from
`_stack_end` up and subtract their byte count from the gap. The result
estimates the deepest stack write since marking. It excludes earlier boot,
may miss unwritten frame space and supplies no worst-case bound.

| Configuration | Static | Gap | Observed stack | Untouched |
| --- | ---: | ---: | ---: | ---: |
| Default P5, two BlueZ GATT cycles | 14,072 | 4,360 | 3,988 | 372 |
| Bounded DLE | 13,832 | 4,600 | 3,396 | 1,204 |
| Local RPA | 13,048 | 5,384 | 3,092 | 2,292 |
| RPA and FAL, listed and unlisted peers | 13,048 | 5,384 | 3,092 | 2,292 |

Check `RX_DMA`, `SCRATCH` and `TX_BUF` in the ELF as well. Their entire
ranges fell within the high 16 KiB DMA window in all five P5 builds
(`0x20004000..0x20008000`). The linker enforces a 4,352-byte minimum
stack gap for the normal BSS layout. In the DLE and privacy configurations
only `P5STATS[0..32]` and the usual 32 `LINKSTATS` words are retained.
`GATTSTATS[4]` reports the last successful write length in the DLE build.

### Link-only limits

The following sizing experiments were separate local builds with the
minimum gap check relaxed for inspection. None were flashed. There are no
runtime watermarks for them. The shipped linker check stays enabled.

| Experimental configuration | Static | Gap |
| --- | ---: | ---: |
| 251 plaintext octets, 255-byte HCI, LL and pool buffers, 244-byte value | 17,080 | 1,352 |
| LESC, one bond slot | 14,320 | 4,112 |
| LESC with Legacy Pairing enabled, one slot | 14,368 | 4,064 |
| LESC plus DataFlash storage probe | 16,144 | 2,288 |
| Legacy enabled plus DataFlash storage probe | 16,192 | 2,240 |

The full-size trial widened LL storage to include the MIC. Its
`init_soft` frame alone required 2,400 bytes. The ordinary library
profile reserves the MIC within its 251-byte air ceiling, limiting
plaintext to 247 even with a large HCI transport.

The security probes used Trouble security, two 72-byte pool buffers,
compact diagnostics, legacy LL buffers, software AES, the RNG driver
and `p256-min`. The pinned Trouble Legacy feature also enables security.
It retains the Secure Connections path. With size optimization and fat
LTO the disassembled `Pairing::handle_input` prologue alone reserved
5,568 bytes for LESC and 5,680 with Legacy enabled, before callers,
callees or interrupts. Reducing the default ten bond slots to one
improved the gaps from 3,680 and 3,560 bytes respectively. Changing
Trouble to size optimization level `z` did not remove the frame issue.

The storage probe linked the HAL Flash driver, `DualCopyStore` and
a 76-byte single-record payload buffer. The Flash driver increased
`.highcode` by 1,708 bytes. No persistent data was written. These
configurations are `SRAM-limited`. Encrypted RF, Just Works pairing,
bond save/reload and encrypted reconnect remain unverified. The
measurements do not rule out a different SMP implementation.

### SMP stack audit

On 2026-12-31 the P5 sizing build used Rust 1.95.0, the CI-pinned
Trouble sources unchanged and the one-slot configuration above. The
release profile already uses fat LTO and separate Host RX, TX and control
tasks. Setting only `codegen-units = 1` at `opt-level = "s"` left the
same gaps. LLVM reported 5,504 and 5,616 bytes for `Pairing::handle_input`
in these builds. The original release prologues subtract
`0x7f0 + 0x800 + 0x5d0` and `0x7f0 + 0x800 + 0x640` from SP.

Setting **global** `opt-level = "z"` with one codegen unit reduced that
frame to `0x790` (1,936 bytes) for both feature sets. It moved substantial
work into callees. The following sizes include only the frames on one
nested Secure Connections path, in bytes.

| Global z, one codegen unit | Static | Stack gap | Nested frames | Shortfall |
| --- | ---: | ---: | ---: | ---: |
| LESC | 14,200 | 4,232 | 6,224 | 1,992 |
| Legacy enabled | 14,248 | 4,184 | 6,448 | 2,264 |
| LESC without GATT | 13,216 | 5,216 | 6,192 | 976 |
| Legacy enabled without GATT | 13,264 | 5,168 | 6,416 | 1,248 |
| LESC without GATT, split RX poll and reduced diagnostics | 13,032 | 5,400 | 6,272 | 872 |
| Legacy enabled with the same reductions | 13,080 | 5,352 | 6,496 | 1,144 |
| LESC plus storage probe | 16,008 | 2,424 | 6,224 | 3,800 |
| Legacy enabled plus storage probe | 16,056 | 2,376 | 6,448 | 4,072 |

The no-GATT builds remove the attribute server and keep a minimal
advertise, accept and connection event loop. The split test puts
`RxRunner::run` polling behind an out-of-line function and keeps six
words each of P5 and link diagnostics. The outer 64-byte poll still
calls a 1,232-byte or 1,440-byte inner poll.

For the frame audit, emit `.stack_sizes` with the diagnostic rustc flag
`-Zemit-stack-sizes`. Inspect `llvm-readelf --stack-sizes --demangle`
and cross-check the non-tail calls with `llvm-objdump -d -C`. The LESC
GATT path contains these frames.

```text
Host RX task poll                  1248
  Pairing::handle_l2cap_command      80
    Pairing::handle_input          1936
      peripheral::handle_dhkey_ea   288
        DHKey::f5                  1408
          f5 closure                464
            Aes128Cmac::finalize     32
              CMAC driver finalize  160
                software AES        192
                  Aes128::new       416
```

The Legacy-enabled binary still accepts Secure Connections and retains
this path, with 1,456 bytes in the poll and 304 in `handle_dhkey_ea`.
A Legacy-only exchange may take a different path. Even excluding
the entire outer poll leaves 4,976 bytes on the LESC GATT path.
The pinned Embassy AES-128 CMAC context reserves 432 bytes on RV32.
A smaller driver state alone cannot shrink that interface.

These are static call-path sums before executor entry and interrupts.
No tested profile provides enough space to run SMP safely. A smaller
upstream pairing or crypto call path is worth investigating before RF
pairing tests. Keep the normal linker guard enabled.

## Limits

- No SMP/bonding, no 2M, no multiple connections. DLE is opt-in.
- Android advertisement visibility and the minimal unencrypted GATT path above
  are board-verified on CPH2411, and the PR #62 review-fix image was re-run
  once on macOS and once on CPH2411 (2026-12-22); the `c74c3a1` image also
  served two Android connections in one boot. The deadline close has run on
  the board; on the committed terminate-before-close image, two captures
  show the `LL_TERMINATE_IND` `0x16` (2026-12-22). A later repeat ended with
  board close `0x08` and no usable capture, cause unknown; two later runs
  closed with `0x16`. The `c74c3a1` image also served one macOS pass and two
  macOS passes in one boot. A physical `StopTimeout` is still unverified.
- The reconstructed stack overwrite explains the channel-manager panic.
  The separate instrumented failure remains open. The normal P5 firmware
  exercises `GattConnection::next()` only.
