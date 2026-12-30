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
After the advertising window reloads at payload capture, an SRAM loop
timestamps RX_DONE before `rx_poll` collects metadata. This gives
`SCAN_RSP_IFS_OFFSET` its own 120 µs command offset. Recheck both scan
and data-channel timing when changing clocks or code placement. Under `small-ram`,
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

The advertiser uses two disjoint regions in the link TX buffer. The
controller confirms a radio stop before handing that storage to the
connection. The GATT table has ten entries for the three services,
three characteristic declarations, their values and one CCCD. With the
CI dependencies the default build leaves 4,424 bytes between static RAM
and the stack top. The self-test leaves 4,352 bytes. These are linker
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
and late responses (18/19), retransmissions (25), termination ACKs (28),
supervision timeouts (29), failed establishment (30) and RX backpressure
(31). Counters accumulate across connections until reset.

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

## 2026-12-30 bench results

- Five fresh boots of the CH573 self-test each passed four synthetic
  connections with the expected disconnect history `0x0813161f` and a
  drained queue. The snapshots were taken five seconds after reset.
- Before the timing change, four nRF sniffer captures contained 838
  CRC-valid `ADV_IND` packets on channels 38 and 39. In 163 complete
  exchanges the `SCAN_REQ` end to `SCAN_RSP` start gap was 148–150 µs
  (median 149 µs). The sniffer saw almost no traffic from any source on
  channel 37. That channel remains unconfirmed in this round.

### Linux BlueZ verification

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
  macOS passes in one boot. A physical `StopTimeout` is still unverified.
- Some earlier runs panicked after a board-side disconnect when consuming
  `Connection::next()` without an attribute server. The cause is still
  unconfirmed; `BACKLOG.md` and local pitfalls notes keep that attribution
  open. The BlueZ runs exercised `GattConnection::next()` only.
