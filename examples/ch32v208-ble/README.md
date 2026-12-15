# CH32V208 BLE peripheral (shared link engine)

A connectable, scannable advertiser on `wchble` for the CH32V208. It brings up
the same init chain as [`ch32v208-trouble-adv`](../ch32v208-trouble-adv/README.md)
and drives the shared link engine (`src/ll/link.rs`) through the `LinkRadio`
backend of `Ch32v208Radio`.

A minimal GATT server exposes the Nordic UART Service (write → notify echo);
no central role, one connection at a time. The default build is unencrypted;
`--features secure` adds LE Secure Connections Just Works, bonding and a
two-page bond store. The verified legacy-ADV slice remains
`ch32v208-trouble-adv`.

## What it does

1. 96 MHz SYSCLK from the 32 MHz HSE (`/4 × 12`)
2. BLE AHB clock + HSE load trim
3. `Ch32v208Radio::new` + `init`, 1M PHY
4. `SoftRunner` + Trouble Host with static random address `c1:ff:ee:00:00:42`
5. Three joined tasks: controller pump, Host runner, advertiser
6. On accept, `with_attribute_server` runs the Host's per-connection GATT loop:
   GAP (`ch32v208-gatt`), GATT and NUS services; a write to NUS RX
   (`6e400002…`) is echoed as a notification on NUS TX (`6e400003…`)
7. With `--features secure`: ADC-noise entropy, trouble-host security (SMP
   AES-CMAC/P-256 from RustCrypto over embassy-crypto), the in-tree software
   AES-CCM controller engine, LESC Just Works and the persisted bond list

Each advertising event sends `ADV_IND` on 37/38/39 and then opens a 600 µs
listen window for `SCAN_REQ` / `CONNECT_IND`. `SCAN_RSP` goes out one T_IFS
after a valid request. On `CONNECT_IND` the controller switches to connection
events through `link::step`, and advertises again when the link ends.

A connection runs for at most 30 minutes. Before that cap the controller asks
the engine to send `LL_TERMINATE_IND`, so the peer sees the link end instead of
waiting for its supervision timeout; the cap closes locally only if that
handshake has not finished. Any stop that does not confirm idle parks the
controller (stage 8, site in slot 65) until reset: the session and the static
DMA buffers are left untouched and nothing re-arms the radio.

SDI markers: `wchble ch32v208 ble framework`, `chip CH32V208WBU6`,
`hclk=…`, `rf init ok`, `hci host up`.

## Board counters

`V208STATS`, `LINKSTATS`, `GATTSTATS`, `SECSTATS`, `BONDSTATS` and
`SCAN_RSP_TX` are `#[no_mangle]` statics. `BONDSTATS` exists only with
`--features secure`; `SECSTATS` is always linked but only the secure build
drives its slots. Get their addresses with `llvm-nm`
on the ELF, then read them with `wlink -d <probe> dump <addr> <len>`. The
secure image (2026-12-09) puts them at `0x200000d0` (BOND), `0x20000110`
(GATT), `0x20000130` (LINK), `0x20000234` (SEC) and `0x20000274` (V208);
addresses move with the build, so always take them from the ELF you flashed.

`V208STATS`:

| Slot | Meaning | Slot | Meaning |
| --- | --- | --- | --- |
| 0 | init stage (7 = running, 8 = parked) | 26 | lowest controller stack pointer |
| 1 | controller poll iterations | 27 / 28 | stop failures / stopped receives |
| 2 | advertising enabled | 29 | stack pointer at panic |
| 3 | ADV PDU length | 30 | session active |
| 4 / 5 | ADV TX ok / errors | 31 | close reason |
| 6 | advertising bursts | 32 / 33 / 34 | CONNECT_IND seen / parsed / parse errors |
| 7 | last HCI command failure | 35 | other advertising-channel PDUs |
| 8–15 | newest HCI command opcodes | 36 | listen misses |
| 16 | Host state | 37 / 22 / 25 / 23 | SCAN_RSP TX busy / late / timeout / other |
| 17 | panic marker (`0xdead0001`) | 38 / 39 / 50 | ADV TX busy / timeout / late |
| 18 / 19 | panic line / column | 40 / 41 | stage in an advertising event / its timestamp |
| 20–23 | panic file name, 4 bytes per slot | 42 / 43 | event-0 arm / post-arm offset |
| 24 | heartbeat, µs | 44–49, 51–59 | channel, interval, steps, Continue, events served, channel map, CONNECT_IND facts |
| 60 / 61 | listen arm after ADV end / TX-to-stop, µs | 62 / 63 | executor wake lateness / miss offset, µs |
| 64 | budget terminate requested | 65 | park site (1 link, 2–6 advertising, 7 budget close) |
| 66 / 67 / 68 | spawn failure: controller / host / advertiser | | |
| 69 / 70 / 71 | `PhyUpdated` events / PHY request or `PhyUpdateFailed` events / `DataLengthUpdated` events | | |
| 72 / 73 / 74 | Last negotiated TX PHY / RX PHY code (1 = 1M, 2 = 2M) / DLE request failures | | |
| 75 | Last `PhyUpdateFailed` HCI status | | |

`LINKSTATS` (shared engine):

| Slot | Meaning | Slot | Meaning |
| --- | --- | --- | --- |
| 5 | received control-opcode mask | 24 / 25 | duplicates / retransmits |
| 6 / 7 | RX armed / RX done | 26 | control PDUs received |
| 8 | CRC errors | 28 | terminate acknowledged |
| 15 | first anchors | 37 | close reason |
| 16 | connection events | 41 | accepted PDUs |
| 17 / 18 | RX PDUs / TX ok | 56 / 57 | TX pre / post latency, µs |
| 19 / 20 | TX late / TX error | | |

Example-side slots in the same array: 0–3 entropy sample min/max/distinct/count
(secure build), 10 advertising `ChSel` (CSA#2), 11/12
Host runner started / exit status, 13 plaintext ACL fragments, 14 store error
code, 22/45–50/53 SMP opcode counts and masks, 32 CP-request queued
(`cp-trigger`), 39 last raw flash error, 61/62 Host ACL fragments moved /
queued in the controller.

`GATTSTATS`:

| Slot | Meaning |
| --- | --- |
| 0 | connections accepted by the GATT loop |
| 1 | accepted NUS RX reads |
| 2 / 3 | NUS RX writes / TX notifications sent |
| 4 | writes while TX was not subscribed |
| 5 | last write length |
| 6 | last ATT MTU (23 = no exchange) |
| 7 | notification errors |

`SECSTATS` (secure builds; shared engine slots):

| Slot | Meaning | Slot | Meaning |
| --- | --- | --- | --- |
| 2 / 3 | `LL_ENC_REQ` / `LL_ENC_RSP` | 10 | encryption active |
| 4 / 5 | LTK requested / replied | 11 | MIC failures |
| 6 / 7 | `LL_START_ENC_REQ` / `_RSP` | 12 | security errors |
| 8 / 9 | encrypted TX / RX PDUs | 13 | start response prepared |
| | | 15 | last security error (HCI code) |

`BONDSTATS` (secure builds):

| Slot | Meaning | Slot | Meaning |
| --- | --- | --- | --- |
| 0 / 1 | RNG seeded / entropy check passed | 8 | `PairingFailed` |
| 2 | load outcome (0 empty, 1 valid, 2 untrusted, 3 error) | 9 | `RequestConnectionParams` seen |
| 3 | loaded bond records | 10 / 11 | parameter request accepted / rejected |
| 4 / 5 | store save ok / failed | 12 / 15 | loaded bond added to the Host / rejected |
| 6 / 7 | `PairingComplete` / security level | 13 / 14 | security request queued / failed |

Reading counters halts the core and breaks the radio until the next reset, so
the order is: reset → run → one dump at the end → reset. Do not leave SDI
print enabled during a run (`wlink sdi-print disable`).

## Timing

`tx_basic` triggers a scheduled response `TX_AIR_LEAD_US` (5 µs) before the
engine's deadline. This radio needs 35 µs from trigger to first bit where the
engine assumes 30 µs; without the lead an nRF sniffer measured a 155 µs T_IFS
and an Android peer treated 37% of the responses as lost. With the lead the
T_IFS is 150.2–150.4 µs (149–152). The lead is a per-board calibration; re-measure
after changing the board or the PHY.

The hot path runs from the low end of flash: `hot-low.x` places `.highcode`
right after the vector table, because the default script appends it after
`.text`. Code above the 128K flash boundary runs about 20x slower per loop
iteration on this board: the same 10k-iteration loop took 626 µs at `0x0f9f4`
and 12.7 ms at `0x21bb4`. The GATT image is 172K, so the default placement put
`connection_event` and `write_tx_pdu` past that boundary.

## Verified on 2026-12-06

Image SHA256 `be97be67e06bd37e7b1a3e19cf5ff2d136f6fac345fcaabf70b5d05fe4f482a9`
built from the branch `ch32v208-link-radio` (base `99e9afe`). T_IFS is from
the nRF sniffer; the rest are board counters plus the peer log. "CRC errors"
is the board's count of received frames with a bad CRC.

| Run | Peer | Connections | Events | RX / TX PDUs | Duplicates | CRC errors | T_IFS |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Android, 10 s hold | `dev.wchble.probe` | 1 | 234 | 242 / 242 | 0 | 0 | 150.4 µs (149–151) |
| macOS, 10 s hold | CoreBluetooth | 1 | 355 | 354 / 354 | 0 | — | 150.3 µs (149–152) |
| 20 s, no peer | — | 0 | — | 576 ADV, 47 SCAN_RSP, 0 errors | — | 3 | — |

All links closed with reason `0x13` (remote user terminated) after the peer
disconnected, with 0 TX errors. The macOS row's capture had 0 connection
frames with a bad CRC; a separate macOS run without the sniffer also connected
and served 355 events.

Repeated connects (2026-12-06, same image): ten Android cycles and ten macOS
cycles, one board run each and no resets between cycles, passed 10/10 each and
re-advertised after every link. In the Android series the board served 892
events and 909 PDUs across ten connections (`TERMINATED_ACK` 10).

The park path was fault-injected (diagnostic image `7b0952…`, not shipped): a
`LinkRadio` stop that fails on its third call parked the controller at site 6;
the counters stayed frozen for 8 s with no reset and no re-arm.

Three macOS attempts in a row did not connect: CoreBluetooth never reported the
advertiser (`attempts=0` in all three), and one of those captures shows the
board advertising normally throughout. The same board connected from macOS
immediately in the two runs after that, and from Android before. This is the
peer-miss family of project pitfalls #24, now seen on macOS; unresolved. It did
not reproduce in 15 further controlled attempts (five macOS scans and ten
macOS connect cycles), nor in the ten Android cycles.

A diagnostic image with the budget shortened to 8 s (SHA256 `1ee8936e…`, not
the shipped constant) ended an Android link 2.9 s after acceptance: the board
logged the request (slot 64) and close reason `0x16`, the capture shows the
2-byte peripheral-to-central terminate PDU, and the phone reported status 22
at 3.2 s.

A second diagnostic build with the budget at 20 s (SHA256 `85e48050…`, not the
shipped constant) ended a macOS link from the board side: `budget_terminate`
1, close reason `0x16`, `MAX_CONNECTION_US` 19.20 s, and CoreBluetooth raised
`CBErrorDomain` code 7 (remote disconnect) without its own hold timer firing.
Both peers drop an ATT-idle link at about 30 s (Android status 22; CoreBluetooth
at 30.0 s after acceptance and 1008 link events), so the shipped 30-minute
duration cannot be exercised end to end with these peers.

On 2026-12-06 one run started right after `wlink flash` left the board silent:
an 80 s sniffer capture held no ADV frames and the macOS peer never reported
it over 120 s; re-flashing restored advertising. The WCH-Link debug path is the common
factor, and post-hoc counters cannot identify the cause: under that condition
a debug attach resets the core and the counters read a 27.6 ms-old boot.

Not verified on this image: the 30-minute duration itself, the local close at
the cap, supervision-timeout recovery, connection parameter or PHY updates,
CSA #2, encryption, and links longer than 30 s. The 2026-12-09 section covers
the security build.

Earlier images with the same radio logic: `b232d421…` (before the second
review's fixes) passed one Android hold, one macOS cycle and a 20 s soak;
`c0ff8dda…` (before the first review's fixes) passed one Android hold, one
macOS cycle and a 20 s soak; `60db3d63…` (before comments and counter slots
were tidied) passed two Android holds and three macOS cycles with a 150.4 µs
T_IFS.

### Changes after the Codex review of PR #51

- A stop that does not confirm idle no longer clears the session or re-arms
  the radio; it parks the controller.
- The 30-minute budget terminates through the engine (`LL_TERMINATE_IND`)
  before the cap instead of closing locally only.
- `LINKSTATS` and `SCAN_RSP_TX` are exported like `V208STATS`.
- `V208STATS` has 72 slots; the spawn-failure markers moved off slots 37–39,
  which the advertising counters use.

### Changes after the third review (2026-12-06)

- The ADV, SCAN_RSP and connection TX buffers are `static` cells, so a stop
  that cannot confirm idle never frees a frame the LLE may still read. The
  `Radio::tx_basic` contract now states that on a timeout `frame` must stay
  valid until `stop` confirms idle.
- The `LISTEN_US` comment spells out the 98 µs margin; slot 60 notes that an
  arm timestamp of exactly 0 is indistinguishable from "not armed".
- Image `00993c3a…` smoke: macOS 10/10 connect cycles, Android 10 s hold
  (0.5 s scan), 20 s no-peer soak with 857 ADV, 80 SCAN_RSP and 0 TX errors.

### Shared-interface hardening (2026-12-06)

- The shared DMA entries are now `unsafe fn` with explicit storage,
  radio-lifetime and truthful-`stop` obligations: `link::{receive, transmit,
  connection_event, step}`, `central::{step, connection_event}` and
  `CpLink::step`. Every shared-engine caller was audited.
- The central TX-error and terminate-ACK paths now return `EventEnd::Stopped`
  when `stop` fails, instead of reporting a close while the DMA may still run.
- Direct-DMA paths in the touched CH573/CH585 examples now use a bounded
  `stop` and park if idle cannot be confirmed: the CH573 advertising loop,
  peer-spy preamble, blind-tx and tx-sweep, plus the CH585 CP background scan.
  The blind-tx/tx-sweep frames use `.dma_buffer` static cells so the DMA source
  outlives an unconfirmed stop. Older diagnostic examples that call
  `tx_basic`/`rx_basic` directly were not re-audited in this change.
- Final image `4f24b6c2…`: `cargo test --features ch32v208,controller --lib`
  passed 523 tests; host harnesses passed (hid 2, trouble 6, secure 9 with
  features). One macOS CoreBluetooth cycle connected on the first attempt
  (1009 events served, close `0x13` when CoreBluetooth dropped the ATT-idle
  link, 0 stop failures).

### Changes after the second review (2026-12-06)

- The advertising interval is clamped to the HCI range (20 ms–10.24 s) instead
  of 200 ms, which silently overrode a Host interval above 200 ms.
- The advertising PDU is rebuilt when `adv_len` is 0 even if advertising was
  already enabled, so a Host enable that raced a failed build cannot leave the
  loop idle.
- Slot 5 counts every failed ADV transmit once (the unclassified-error branch
  added it a second time).
- Slot 60 is left untouched when the listen window was never armed instead of
  recording a wrapped "0 − tx_end" value.

## GATT milestone (2026-12-06)

Current image SHA256 `1416c17a2d4c922ebd2bfa94379e6e696ac8b68e3f6a4931934365d856909a3c`
(430848-byte ELF; adds a readable NUS RX on top of the terminate fix below).
`dev.wchble.probe` on the OnePlus CPH2411 connected, discovered GAP (name
`ch32v208-gatt`), GATT and NUS, enabled TX notifications, wrote `68656c6c6f`
to RX and received the same bytes back as a notification.

The first acceptance image `e200ea65…` passed two Android runs but closed with
`0x08` after the peer's terminate. `LINKSTATS[38]` (last control) was 2, so the
board had received `LL_TERMINATE_IND`; the cause was the peripheral engine
keeping the remote terminate in an event-local and dropping it when that
event's ACK transmit returned `NotSent`. A retransmitted terminate was then a
duplicate and no close was scheduled, so the link waited for supervision.
`Session::remote_terminate` now survives the late TX, suppresses further
traffic while pending, and closes after the ACK is sent. Regression test
`a_remote_terminate_survives_a_late_ack` fails without the fix.

Terminate-fix image runs (`4fee955c…`): GATT echo `GATTSTATS (1,0,1,1,0,5,23,0)`, `LINKSTATS` close
`0x13` (19), `TERMINATED_ACK` 1, `SUPERVISION` 0, 295 events, 0 stop failures,
park site 0; a connection-only control run also closes `0x13` (298 events).
The pre-fix capture contains `CONNECT_IND`, the GAP/GATT/NUS discovery, the
CCCD write `0100`, the Write Request/Response and the notification, then the
terminate and re-advertising on the same boot.

macOS cross-check: `tools/nus_central.swift` (`swiftc -O nus_central.swift`)
connects by name, discovers NUS, subscribes to TX, writes a 5-byte payload
(`--length 1...64`), reads RX back, then waits for the echo. Two write/notify runs passed;
CoreBluetooth requested ATT MTU 185 and the board reported
`last_att_mtu=185`; both links closed `0x13` with `TERMINATED_ACK` 1 and
`SUPERVISION` 0, and the board re-advertised 0.8 s after the terminate.
CoreBluetooth did not return the GAP service when asked for it together with
NUS, so the device-name read was skipped; reads are exercised through the NUS
RX characteristic instead.

Read image `1416c17a…`: NUS RX is Read+Write (no new attribute), so
`AttributeTable` stays at 12 entries. The `mac-read` run did 1 read, 1 write,
1 notification and 1 subscription at MTU 185; an Android regression (`gatt5`)
still did 1 write and 1 notification at MTU 23. Both closed `0x13` with
`TERMINATED_ACK` 1 and `SUPERVISION` 0. A DIS service does not fit this
table: adding it panicked in Trouble's `attributes.push(...).unwrap()`, and
that attempt was reverted.

Limits: one connection, MTU 185 on macOS / 23 on Android, no security, and no
service beyond GAP/GATT/NUS. Raw logs, pcap, counters and the ELF are
local-only under `local-docs/results/ch32v208-gatt-20261206/`.

## Optional LL features

`--features dle` reports `LE Data Length Extension` and calls
`update_data_length(251, 2120)` on accept; `--features 2m` reports
`LE 2M PHY` and requests `set_phy(Le2M)`. Both are off by default.

## Test fixture: X2a extended beacon (2026-12-12)

`--features x2-ext-adv-beacon` (or `x2-ext-adv-beacon-2m`) replaces the Host
and link path with the X2a extended advertising beacon: `ADV_EXT_IND` on
37/38/39 and an `AUX_ADV_IND` 600 µs later on a rotating data channel, every
160 ms, carrying the 128-byte marker used by
[`ch585-ext-scan`](../ch585-ext-scan/README.md). It builds the PDUs through
the shared `wchble::ll::adv::ExtAdvState` and schedules both packets with
`tx_basic`, so the AUX gap is the AuxPtr offset the scanner expects.

`--features x2-periodic-beacon` (or `x2-periodic-beacon-2m`) additionally
builds a periodic train: the `AUX_ADV_IND` of the last primary channel
carries `SyncInfo`, and one `AUX_SYNC_IND` (128-slot / 160 ms interval,
announced AA/CRC/channel) follows it 4.98 ms later. The train sends exactly
one packet per 160 ms round, which is what a syncing receiver expects.

This exists only to give the CH585 scanner a second radio; it is not a
CH32V208 Host/role claim and has no HCI surface. `X2STATS` (`llvm-nm` on the
ELF) is 12 words: 0 stage (1 = running), 1 rounds, 2 primary TX ok, 3 AUX TX
ok, 4 primary errors, 5 AUX errors, 6 last AUX channel, 7 last AUX PHY,
8 periodic TX ok, 9 last periodic channel, 10 last periodic event counter,
11 last periodic TX error code (0 none, 1 busy, 2 late, 3 timeout). Do not
`wlink dump` the running board: WCH-Link activity disturbs this radio.

The 2026-12-12 final plain-beacon round flashed image `cc81f78c…` (1M) /
`6e001e1e…` (2M); the periodic-sync rounds used `050d31af…` / `625296d7…`
initially and `799e93e9…` / `b1638fb9…` after the Codex fixes. The CH585
scanner reported the marker byte-for-byte and established periodic sync on
both PHYs. The default image (`d45396ed…`) was restored afterwards.
Every primary PDU is retransmitted at LE 1M explicitly: an AUX at 2M leaves
the radio on the secondary PHY, and the next primary would otherwise go out at
2M. That defect existed from the first 2M beacon and was fixed on 2026-12-12
after the per-channel counters showed zero extended primaries on 38/39.

## DLE milestone (2026-12-07)

Image SHA256 `325a911a299fdb6818a00b43deb155a9bd6e5fb407074f420604cdb1a56a2406`
(`cargo build --release --features dle`). The board accepts the 64-byte
payload that used to fail the T-IFS window, and it starts the DLE procedure
itself when the Host asks for it.

| Run | Peer | Payload | Result |
| --- | --- | --- | --- |
| 1 run on the image above | CoreBluetooth | 64 B | 1 write, 1 notification, 1 read, 1 subscription, `nus_round_trip_ok` |
| 3 connections on the image above | Android `dev.wchble.probe` | 5 B | each ends with `DataLengthUpdated` 1, close `0x13`, `SUPERVISION` 0 |
| 2 runs on `40cea365…`, the same source before the DLE gate fix | CoreBluetooth | 64 B | 2/2 `nus_round_trip_ok` |
| 1 run on `da5d2e68…`, before rustfmt | CoreBluetooth | 64 B | `nus_round_trip_ok`; the next two attempts timed out scanning, see below |
| 9 runs on the earlier build `0a028846…` of the same path | CoreBluetooth | 64 B | 9/9 `nus_round_trip_ok`, four with a kept client log; the sniffer capture is from this build |
| Control, same path | CoreBluetooth | 5 B | 1 write, 1 notification, 1 read, `nus_round_trip_ok` |

On the pre-fix builds the board's own `LL_LENGTH_REQ` was never sent: the
Host request waited for a link with no outstanding response, which a
continuously polled link never has between events. `DataLengthUpdated`
therefore only appeared when the central started the procedure (macOS does;
Android does not), so `--features dle` was inert on Android. `service_dle`
now queues the request the way the PHY request does; the TX selector still
only emits it after the peer acknowledges the previous PDU. Host test
`a_host_data_length_request_starts_on_a_polled_link`.

On `da5d2e68…` the run after the passing one timed out scanning twice in a
row while the board was advertising on air; the previous client binary
connected, and the same binary passed on the later images.

Board counters after a single 64-byte macOS connection: `GATTSTATS
(1,0,1,1,0,64,247,0)` — ATT MTU 247, last write length 64, no notification
errors; 37–38 events, 33 RX PDUs, 27 TX ok, 6 TX late, `TERMINATED_ACK` 1,
close `0x13`, `SUPERVISION` 0 and `DataLengthUpdated` 1. The Android runs
keep ATT MTU 23 (`(1,0,1,1,0,5,23,0)`), 184–186 events, and also end with
`DataLengthUpdated` 1 and close `0x13`. A reset zeroes the counters, so a
dump taken later in the overnight session, `(5,0,5,5,0,64,247,0)`, counts
five connections since the last reset; four of them have no kept client log.

nRF sniffer capture (`local-docs/results/ch32v208-dle-20261207/dle-mac.pcap`):
the board sent a 71-byte LL data PDU (the 64-byte notification) and a 69-byte
PDU (the 64-byte read response). Measured from the sniffer's packet deltas,
T-IFS is 150–151 µs after every packet length, against 155 µs without the air
lead.

The 6 late transmits per connection are not the long-PDU path: the 5-byte
control run on the same image gives the same 6 late out of 27 transmits, and
the pre-DLE images recorded 21–27 late per ~300 events.

A `wlink dump` leaves the core halted: reset the board before the next run.

## 2M PHY milestone (2026-12-07)

Image SHA256 `bdd1dc3f98b09811e16878003e32a1300db211fa168a4f0960f900e298df5c9c`
(`cargo build --release --features 2m`). The negotiated PHY codes are in
counters 72/73; every run on a build with those counters ended at 2M/2M.

| Peer | Runs | Result |
| --- | --- | --- |
| Android `dev.wchble.probe`, hold 3–5 s, 5-byte write | 5 on `3086fcdb…`, 3 on `cc28b1b0…`, 5 on `8d9e0294…`, 3 on `234775b9…`, 2 on the image above | 18/18 GATT round trip, close `0x13`, `SUPERVISION` 0 |
| macOS `nus_central`, 64-byte write | 3 on `8d9e0294…`, 1 on `234775b9…`, 1 on the image above | 5/5 `nus_round_trip_ok`, ATT MTU 247 |
| macOS `nus_central`, 5-byte write | 1 on `3086fcdb…`, 1 on `cc28b1b0…` | 2/2 `nus_round_trip_ok` |

`8d9e0294…` and `234775b9…` are earlier builds of the same source; the
on-air measurement below was taken on `8d9e0294…`. The first build
(`3086fcdb…`) had no PHY code counters, so those runs are known to have
completed a PHY update, not to have ended at 2M/2M.

On air (nRF sniffer), the first 2M images answered an empty PDU at
155–156 µs T-IFS (26 samples) and a data PDU at 149–150 µs (11 samples),
while 1M was 150–151 µs throughout. `LinkRadio::rx_done_lag_us` pulls the
empty-PDU case back 5 µs at 2M: on `8d9e0294…` the same measurement gives
150–153 µs after an empty PDU (78 samples) and 148–152 µs after a data PDU.
Android duplicates and retransmits fell from 96–176 per connection to 17–18.

The same holds on Android: one 2M connection was followed for 5 s
(`2m-android-sniff1.pcap`, image `234775b9…`) and after 15 central empty
PDUs the board answered at 150–152 µs; central data PDUs were answered at
149 µs (9 samples).

`--features dle,2m` (image `a35ca596…`) passes 3 Android connections and 1
macOS 64-byte run at 2M/2M, both with `DataLengthUpdated` 1; the macOS run
reports one `PhyUpdateFailed` with status `0x2a`, a collision with the
central's own PHY request. `eb60a7b7…` (before the DLE gate fix) passes the
same way on macOS.

## Review fixes (2026-12-07)

PR #52 review fixes: `0d65075` (shared engine), `bf251d8` (NUS write echo),
`689c7f6` (macOS client). These images supersede the ones above; the
measurements above were taken on the earlier builds.

| Build | Image | Board-verified in this round |
| --- | --- | --- |
| default | `6eda19d7…` | macOS 5-byte and Android 5-byte round trips |
| `dle` | `a6911c17…` | macOS 64-byte round trip, `DataLengthUpdated` 1 |
| `2m` | `e6f764c6…` | macOS 5-byte round trip at PHY 2M/2M |
| `dle,2m` | `437e87e7…` | macOS 64-byte and Android 5-byte, both at 2M/2M with `DataLengthUpdated` |

- An accepted `LL_ENC_REQ` now blocks a new DLE/PHY procedure until
  `LL_ENC_RSP` is queued; an unsent control PDU is held in
  `deferred_control_tx` instead of being overwritten. Host tests:
  `a_data_length_request_waits_for_an_accepted_encryption_start`,
  `an_encryption_start_holds_an_unsent_control_pdu`.
- A Host DLE request waits for the outstanding response, and a second queued
  `LE Set Data Length` is rejected (`0x0c`).
- A remote terminate acknowledged by a retransmission after a CRC-error
  packet closes on that ACK instead of waiting for supervision.
- The NUS example validates the write length. A 65-byte Write Request gets
  ATT error `0x0d`, no notification and is not counted:
  `GATTSTATS (1,0,0,0,0,0,247,0)`.
- `nus_central --cycles 2` makes two connections; `--hold-ms 2000` still
  exits normally after the hold.
- Counters after the two `dle,2m` connections: `GATTSTATS (2,0,2,2,0,5,23,0)`;
  V208STATS 69/70/71/72/73/74 = 2/1/2/2/2/0, 75 = `0x2a`; LINKSTATS 28 = 2
  (terminate ACKs) and close `0x13`.
- Single-feature checks: `2m` V208STATS 69/71/72/73 = 1/0/2/2; `dle`
  71 = 1 with 69 = 0.
- Stability repeat on `dle,2m` `437e87e7…` (2026-12-08): macOS `--cycles 3`
  64-byte plus 3 Android 5-byte connections, 6/6 passed. That batch recorded
  1399 CRC errors; a control pair right afterwards recorded 10, and no protocol
  failure occurred, so the cause is not attributed to the image.
- Host tests: `cargo test --features controller` 529 passed;
  `--features controller,small-ram` 493 passed.
- The encryption-start path (`LL_ENC_REQ` → `LL_ENC_RSP` → start) is
  board-verified on CH585 with the same shared engine
  (`local-docs/results/ch585-secure-smoke-20261208.md`); the control-PDU
  collision and the CRC-error terminate branch remain host-test only, because
  this example injects neither.

## Security and bonding (2026-12-09)

`--features secure` turns on trouble-host security with RustCrypto AES-128
CMAC and P-256 ECDH, and uses LE Secure Connections with
`IoCapabilities::NoInputNoOutput` (Just Works). It adds:

- `main.rs` seeds the controller from ADC temperature samples and the
  free-running SysTick counter before start-up. The board halts with
  `entropy err` unless the ADC set yields four distinct values with a spread
  of two counts; that check rejects a stuck channel, not a predictable one,
  so treat the seed as health-gated noise rather than a quantified entropy
  source. `rng.rs` installs the Host DRBG; the Host seed is a fresh block
  from the seeded controller DRBG, so the two streams share the input pool
  (`BONDSTATS` 0/1).
- `bond_store.rs`: up to four bonds are stored in two 256-byte code pages
  after the image (`0x70000`, `0x70100`, asserted by `hot-low.x`) through
  `wchble::storage::DualCopyStore` (24-byte header with magic, version,
  sequence and CRC32, alternating pages). A load picks the newest valid copy,
  an interrupted save falls back to the older copy, and a record written by
  another advertised identity is ignored. `save` skips an empty table so a
  connection that ends before pairing cannot shadow a live bond; there is no
  bond-delete command yet, so a deliberate empty table is not a tombstone.
  It also skips a payload identical to the last write; `BONDSTATS` 4 counts
  both real saves and those no-ops.

Two board-specific constraints:

- **Flash operations must run below 128K.** `V208Flash::erase`/`program` are
  `#[inline(never)]` in `.highcode`. Issued from the >128K region, an erase
  that stalls instruction fetch resumes the core at a corrupted PC
  (`mcause=2`, `mepc` two bytes into a `jalr`), and the pairing dies with the
  link. The same ch32-hal calls are fine when the caller lives below the
  boundary, which is why the standalone security spike never hit it. Both
  functions also run under a critical section.
- **The bond pages sit outside the image.** The link-time `ASSERT` in
  `hot-low.x` fails if the loadable image would reach `0x70000`; reflashing
  without `-e` keeps the stored bond. `wlink flash -e` does not erase those
  pages either; they come back `untrusted` (`BONDSTATS` 2) rather than blank.
  The same applies right after a full `wlink erase`: the erased cells read back
  as `0xE339E339` until a power cycle or another flash, so the first load
  reports `untrusted` with zero records.

### Board evidence

Image SHA256 `4e27d3a866c514f4ed354359b0c96f16d0a68be14cc894920bb583179aea8f12`
(`cargo build --release --features secure`). Phone OnePlus CPH2411, probe
`1a86:8010:7E238F0602BE` (`Attached chip: CH32V208WBU6`). One counter dump at
the end of each run; every run starts with a board reset, and the runs without
`-e` keep the stored bond. The table was measured on `d9e03f75…`; the final
image `4e27d3a8…` re-ran the stored-bond reconnect with the same SEC and close
counters, and `9f4888ee…` re-ran the default smoke.

| Run | Phone log | Board counters |
| --- | --- | --- |
| Fresh Just Works (one tap on Pair) | 1 write, 1 notification, MTU 23, disconnect 0 | BOND `(1,1,2,0,2,0,1,1,…)`; SEC `enc_req/rsp 1/1, ltk 1/1, start 1/1, enc_tx 8, enc_rx 11, active 1`, error 0; GATT `(1,0,1,1,0,5,23,0)`; LINK close `0x13`, `TERMINATED_ACK` 1, `[5]=0x1307`; `V208[31]=0x13` |
| Reconnect with the stored bond (reset only) | `onConnectionUpdated interval=12→6→12 status=0`; 1 write, 1 notification | BOND load 1 (valid), 1 record, added to Host, `PairingComplete` 0; SEC `enc_tx 16, enc_rx 22`, `active` 1; close `0x13`, `TERMINATED_ACK` 1 |
| Bluetooth stack killed (`am force-stop com.android.bluetooth`) | link drops | LINK 29 (`SUPERVISION`) 1, close `0x08`, `TERMINATED_ACK` 0; `V208[31]=0x08` |
| Board erased, phone still bonded | `HCI_ERR_KEY_MISSING`, `BTM_ERR_KEY_MISSING`, disconnect 8 | BOND load 2 (untrusted, no records); SEC `ENC_REQ`/`ENC_RSP` 1/1, `LTK_REQUEST` 1, `LTK_REPLY` 0, security error 1, `LAST_ERROR 0x06`; close `0x06`, `TERMINATED_ACK` 1; GATT 0 writes |
| Same board, next run | Pair dialog again, 1 write, 1 notification | `PairingComplete` 1, save 2, SEC `start 1/1`, `enc_tx 8, enc_rx 14`, close `0x13`, `TERMINATED_ACK` 1 |

The stale-key row is the recovery contract: Android drops its own bond after
`HCI_ERR_KEY_MISSING` (`bt_btm_sec`), and the next connection pairs from
scratch. The board closes the rejected link with `0x06`.

The default (unencrypted) build applies the same phone-initiated update:
`9f4888ee…` (`cargo build --release`, no security) got
`onConnectionUpdated interval=12→6→12 status=0`, the NUS write/notify passed
(`GATTSTATS (1,0,1,1,0,5,23,0)`), and the link closed `0x13` with
`TERMINATED_ACK` 1. Its counter addresses differ: GATT `0x200000d0`, LINK
`0x200000f0`, V208 `0x20000234`.

Encrypted terminate: the deferred (encrypted) control path used to answer a
peer's `LL_TERMINATE_IND` with its own terminate, which the peer no longer
waits for, so the link closed by supervision (`0x08`) with `TERMINATED_ACK`
0. `finish_deferred` now closes as soon as the event's response carried the
ACK (`an_encrypted_remote_terminate_closes_once_its_ack_is_sent`); a late TX
still waits for the peer's retransmission, and `prefetch_encrypted` stages no
queued traffic until that ACK leaves
(`an_encrypted_remote_terminate_waits_for_a_late_ack`). The `0x13` closes
above are the board check. The Central transmits before it receives, so its
deferred terminate closes after the next fresh TX instead of running its own
terminate handshake; that close now happens immediately after the fresh TX
without waiting for another peer packet
(`central_encrypted_terminate_closes_on_the_next_ack`, updated to a missed-RX
next event). A Central Host update whose completion the HCI queue refuses is
retained and retried (`central_retries_a_refused_update_completion`), not
dropped.

Connection parameters: only the Central sends `LL_CONNECTION_UPDATE_IND`
(Core 5.4 Vol 6 Part B 5.1.1). A Host `LE Connection Update` on the
Peripheral now runs the Connection Parameters Request procedure instead
(`service_update` queues `LL_CONNECTION_PARAM_REQ`, 0x0F) once the Central's
feature bit is known, and handles the Central's RSP, reject, unknown response
and the 30 s bound through `update_report`. The Peripheral advertises feature
bit 1 for it and answers an incoming 0x0F with an echoed RSP. The Host does
not issue the command, so normal board runs only show the Central's own
`LL_CONNECTION_UPDATE_IND` (LINK opcode-mask bit 0). The opt-in
`cp-trigger` diagnostic queues one update request and puts 0x0F on air; see
the closeout section for what the available centrals do with it.
The shared `CentralLink` now answers a Peripheral-initiated 0x0F per Core 5.4
Vol 6 Part B 5.1.7.2: it validates the request fields/offsets, chooses an
interval with `PreferredPeriodicity`, and sends `LL_CONNECTION_UPDATE_IND`
(or `LL_REJECT_EXT_IND` with 0x1E/0x23, or `LL_UNKNOWN_RSP` without feature
bit 1), never `LL_CONNECTION_PARAM_RSP`. Plaintext and encrypted host tests
cover these paths. The Central roles here are host-tested only; there is no
Central board role in this example.

Not verified: the Central-side paths on hardware (no encrypted Central board
role here). Android encrypted GATT reads are now board-verified; see
"Encrypted read and Central-path follow-up (2026-12-15)" below.

## Closeout round (2026-12-09/10)

Baseline `97de7e4`, branch `ch32v208-closeout`. Every run resets the board
first and reads the counters once at the end. Flashes keep the stored bond
unless they say `-e`.

| Build | SHA256 | Used for |
| --- | --- | --- |
| default | `28ee2a99…` | erase-flash boot checks |
| `secure` | `4e27d3a8…` | 30-minute cap |
| `secure,cp-trigger` | `e33e1ebe…` / `113f3095…` | earlier CP trigger runs (HCI-injected) |
| `cp-trigger` | `9ee6eb84…` / `d6e06604…` | CP trigger via the controller entry (final / first run) |
| `secure,entropy-raw` | `c3fa3c30…` | raw entropy samples |
| `secure,dle,2m` | `45a5e1d8…` | secure + DLE + 2M |

**30-minute cap.** An encrypted link from `dev.wchble.probe` was held for
1794.7 s and disconnected with phone status 22 (`0x16`). The board set
`V208[64]` (budget terminate requested), closed with `0x16`, and
`LINK[28]` (`TERMINATED_ACK`) is 1; `SEC` active 1, MIC failures 0. GATT
counters are 2622 writes and 2622 notifications with 0 errors. The terminate
handshake finished 5.2 s before the cap, so this exercises the early
budget-terminate path and a link well past 30 s; the local hard-cap fallback
(`Control::Finish`) was not reached.

**CSA #2 on air.** A follow capture (`csa-hop-23m.pcap`, AA `0x97cb420b`)
covers connection events 0–5025 (about 4 minutes at the 48.75 ms interval)
and has 1180 captured events; the observed channel matches CSA#2
with the full 37-channel map 1180/1180. CSA#1 matches 34/1180 and a 13-channel
sub-map 4/1180. Firmware sees `V208[57]` (CONNECT_IND `ChSel`) 1 and the
central's full map. The sniffer's own `ChSel` bit and channel map for the
CONNECT_IND disagree with the firmware and cannot be used here (see
`local-docs/pitfalls.md` #49).

**Secure + DLE + 2M.** One Android run on `45a5e1d8…`: 3 writes and 3
notifications, MTU 23, `GATTSTATS (1,0,3,3,0,5,23,0)`; SEC
`ENC_REQ/RSP` 1/1, `LTK_REQUEST/REPLY` 1/1, `START_ENC` 1/1, encrypted
TX/RX 8/8, active 1, MIC 0. `V208[69]` (`PhyUpdated`) 1, `[71]`
(`DataLengthUpdated`) 1, `[72]`/`[73]` (TX/RX PHY) 2/2, `[74]` (DLE request
failures) 0. Close `0x13`, `TERMINATED_ACK` 1, TX errors 0. The link shows
the same high duplicate/retransmit counts as other secure runs (below), and
21 CRC errors alongside 360 RX PDUs.

**Board-initiated Connection Parameters Request.** `--features cp-trigger`
queues one connection update at least 6 s after acceptance, once a handle
exists and the update queue is free; this is diagnostic-only. It calls the
same controller entry the HCI runner uses, so it bypasses the command
transport instead of injecting an unowned HCI command; the bridge applies
the same interval/latency/timeout bounds as the HCI command. A successful
completion is a normal `LE Connection Update Complete` event, so the Host
refreshes its cached parameters; a failure event leaves them unchanged. Against the macOS central (which advertises feature bit
1) the final `cp-trigger` image (`9ee6eb84…`) sent
`LL_CONNECTION_PARAM_REQ` (0x0F, 24 bytes) at event 201 with interval
min/max 20 (25 ms), latency 0 and timeout 400 (4 s); the capture is
`cp-req-mac-current.pcap`. The firmware receive mask records opcode 0x00
(`LINK[5]` = `0x1307`) and no 0x10/0x11/0x07; the mask has no parameters, so
it does not by itself prove which values were applied. The previous build's
capture (`cp-req-mac-direct.pcap`) recorded a 0x00 at event 203, window size
3 and the requested values; two later captures did not record part of the
control exchange, so the firmware mask and the capture are reported
separately. The earlier HCI-injected capture (`cp-req-mac.pcap`, event 202)
recorded the 0x0F and no reply in the capture. Against Android the earlier
HCI-injected image saw the phone's `LL_FEATURE_REQ` with feature bit 1 clear
(`0xfd` first octet), so the controller finishes the request with `0x1A`
without sending anything. The HCI command path was exercised on board by
those earlier images; the RSP, reject and unknown-response handling with the
30 s bound remain host-tested only.

**Entropy.** Six boots of the `entropy-raw` image keep the 128 ADC values and
their co-sampled SysTick ticks. ADC samples span 11–14 counts with 5–7
distinct values of 128; Shannon 1.7–1.9 bits and min-entropy 1.0–1.25 bits
per sample. Tick low bytes give 5.2–6.5 bits Shannon and 4.0–5.4 bits
min-entropy; tick deltas are 83–90 counts with 1.5–1.7 bits min-entropy.
All boots pass the `range ≥ 2 && distinct ≥ 4` gate. This quantifies the
health-gated noise, not a CSPRNG-grade source; the part has no TRNG.

**Stop failure.** No stop failure was observed: `V208[27]` (a failed
advertising stop) is 0 and the park sites stayed 0 across the long link, the
CP run, the secure+DLE+2M run and the erase boots. That is an observation,
not proof of unreachability: the engine also stops at event deadlines before
the RX completes, and a persistent LLE busy state would return false. The
real-failure case stays open, covered only by the fault-injected image
described above.

**Erase-boot anomalies.** The default image was erase-flashed twice,
followed by four boots (3–10 s of advertising each): stage 7,
advertising enabled, 87/87/144/285 ADV TX with 0 errors and 0 stop failures.
Neither the stage-2 stall nor the earlier 80 s silent start reproduced; the
2026-12-06 silent case still points at the WCH-Link debug path.

**Open observation (2026-12-10, resolved 2026-12-15).** Encrypted links
reported many duplicates/retransmits and late TXs while GATT, MIC and
supervision stayed clean: the 30-minute run had dup = retx = 21178, TX ok
34358, late 8009, TX error 0 (42367 attempts); the secure+DLE+2M run had
174/174 with TX ok 188, late 172 (360 attempts). The root cause and the
fixed images are in "Late-TX root cause and fix (2026-12-15)" below; those
two runs remain the historical observation for the old images.

## Late-TX root cause and fix (2026-12-15)

Baseline: branch `docs/audit-20261213` at `228a45d` with the working-tree
shared-engine and V208 changes described below (not yet committed when these
images were built). Phone OnePlus CPH2411 (`dev.wchble.probe`), probe
`1a86:8010:7E238F0602BE`, CH32V208WBU6. Every run resets the board first and
dumps the counters once at the end; stored bonds remain unless noted.

Root cause: the secure image grew past `0x20000` and pushed more hot code
into the slow flash region than the earlier `connection_event` /
`write_tx_pdu` fix covered. Measured before the fix, `RunnerHost` ACL
wrappers sat above `0x20000` (for example `take_tx_acl` at `0x20084`,
`can_receive_acl` at `0x20152`, `ack_tx` at `0x202e6`), as did LL helpers
called from them (`supervision_expired`, `next_event`,
`ChannelSelection::next_channel`) and `SoftRunner::bridge_slot_mut`.
Separately, the encrypted event path ran slow-flash `memset(0xfb)` and
`memcpy(0xfb)` to zero and move `DeferredRx`'s 251-byte array, moved a
268-byte `EncTx` out of `pending_enc_control` / `pending_enc_acl` with
`take()`, and copied `DeferredControl`'s 27-byte array through a temporary.

Fix:
- Put the hot `RunnerHost` ACL/link wrappers, LL connection/control/DLE/enc
  timing helpers, `SoftRunner` bridge/slot accessors and V208 PHY-bit helpers
  in `.highcode` (`src/hci/link.rs`, `src/hci/runner.rs`, `src/ll/conn.rs`,
  `src/ll/ctrl.rs`, `src/ll/dle.rs`, `src/ll/enc.rs`,
  `src/rf/family/ch32v208.rs`). The shared attributes skip CH573
  (`not(feature = "ch573")`): its 18 KiB SRAM leaves no room to copy more
  code to `.highcode`, and its peripheral example stopped linking without
  the gate.
- Keep `DeferredRx`, `DeferredControl` and the prepared encrypted transmit
  slot in place: copy only the received bytes and read `EncTx` by reference
  instead of moving its 251-byte buffer (`src/ll/link.rs`,
  `src/ll/link/central.rs`). The shared host suite passes 590 tests.
- With the earlier highcode-only image (`2e581728…`) a 12 s secure link had
  10 late / 10 dup / 10 retx over 297 events (357 RX), and a ~23 s run had
  16/16/16 over 611 events (644 RX); the in-place copies removed the
  remainder.

| Build | SHA256 | Board run (Android, hold) | Counters |
| --- | --- | --- | --- |
| default | `7da8c339…` | 16 s | 350 events, 350 RX, 346 TX ok, 4 late, 5 dup, 5 retx, 0 TX error, GATT `(1,0,1,1,0,5,23,0)`, close `0x13` |
| `secure` | `bf87a893…` | 23 s | 454 events, 549 RX, 549 TX ok, 0 late, 0 dup, 0 retx, 0 TX error, SEC `enc_tx/rx 4/7, active 1, MIC 0`, close `0x13`, `TERMINATED_ACK` 1 |
| `secure,dle,2m` | `e287e547…` | 24 s | 458 events, 554 RX, 553 TX ok, 1 late, 2 dup, 2 retx, 0 TX error, SEC active 1, MIC 0, `V208[69/71/72/73/74]` = 1/1/2/2/0, close `0x13`, `TERMINATED_ACK` 1 |

Raw logs, counter dumps and ELF copies: `local-docs/results/ch32v208-late-20261215/`.
The default build still shows 4 late in 350 events, the same residual scale as
the earlier plaintext/DLE observations (`6` per short connection in the DLE
milestone); the encrypted path no longer adds a large late/retransmit tail.

## Encrypted read and Central-path follow-up (2026-12-15)

Baseline: branch `docs/audit-20261213` at `228a45d` with the working-tree
changes above. Board/probe/phone as in the late-TX section; every run resets
first and reads counters once at the end.

- **Android encrypted GATT read.** `examples/ch32v208-ble/src/main.rs` counts
  accepted `GattEvent::Read` on the NUS RX handle in `GATTSTATS[1]`. A copy
  of the probe app (`local-docs/research/android-probe-read`, original left
  untouched) adds the `read` extra and logs `read_requested`/`read_callback`.
  Image `9d51da92…` (`secure`, 15 s): Android got status 0, hex
  `4142434445`, `matches:true`; `GATTSTATS (1,1,1,1,0,5,23,0)`, SEC
  encrypted TX/RX 5/10, active 1, MIC failures 0, `LINKSTATS` 357 events /
  487 RX / 487 TX ok, late/dup/retx 0, close `0x13`, `TERMINATED_ACK` 1.
  Raw logs, stats, probe copy and ELF:
  `local-docs/results/ch32v208-followup-20261215/`.
- **Central completes a Peripheral-initiated Connection Parameters Request.**
  `ControlState::on_central_pdu` and `CentralLink::on_peer_control` now follow
  Core 5.4 Vol 6 Part B 5.1.7.2. A valid 0x0F schedules
  `LL_CONNECTION_UPDATE_IND`; out-of-range fields/offsets return
  `LL_REJECT_EXT_IND` 0x1E; an update collision returns 0x23; missing feature
  bit 1 returns `LL_UNKNOWN_RSP`. Host tests cover plaintext and encrypted
  requests. Board result: unverified (no suitable Central board fixture).
- **Central-side encrypted terminate.** Fixed the deferred close so a missed
  next RX (`RxResult::Missed`) no longer skips it: close on the first fresh TX
  after the decrypted peer terminate, even when the peer sends no packet.
  Updated host test uses a missed-RX next event. Host suite: 598 passed;
  board result: unverified (no encrypted Central board role).
- The read counter changed `main.rs` for every build, so the default
  (`5f560608…`) and `secure,dle,2m` (`788e108e…`) images rebuilt from the
  formatted tree have not been run on the board. Formatting the shared source
  shifted panic-location line numbers: the `secure` rebuild is `c2f81124…`,
  whose `.text` and `.highcode_low` are byte-identical to the board-tested
  `9d51da92…` (its `.rodata` differs only in those 60 line-number bytes).
- Host tests: `cargo test --features ch585,controller` 598 passed;
  `--features ch585,controller,multi-link` 600 passed;
  `--features ch585,controller,small-ram` 504 passed (the 54 two-slot
  scheduler tests and two two-slot link tests are gated under small-ram);
  `cargo fmt --check` is clean.

## Build / flash

```bash
cd examples/ch32v208-ble
cargo build --release
cargo build --release --features secure   # security, bonding, bond store
# With several WCH-Links attached, pin the V208 probe by serial:
wlink -d 1a86:8010:<SERIAL> flash \
  target/riscv32imac-unknown-none-elf/release/ch32v208-ble
```

`secure` pulls `trouble-host/security` and the RustCrypto backends (AES-128
ECB/CMAC, P-256 ECDH) from the same pinned Embassy revision as the local
Trouble checkout. `dle`, `2m` and `secure` can be combined; the combined
`secure,dle,2m` build was board-verified on 2026-12-10 and again on
2026-12-15 (see above), while long-duration and the other open items remain.

Requires sibling checkouts of [`ch32-hal`](https://github.com/ch32-rs/ch32-hal)
at `../../../ch32-hal` and [`embassy-rs/trouble`](https://github.com/embassy-rs/trouble)
at `../../../trouble` (crates.io `trouble-host` 0.8 still pins `bt-hci` 0.10;
the example needs the sibling `main` with 0.11).
