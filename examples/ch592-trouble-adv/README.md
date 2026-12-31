---
created_at: "2026-12-25T13:59:59+08:00"
updated_at: "2027-01-01T02:45:45+08:00"
---

# ch592-trouble-adv

Single-link, unencrypted Trouble GATT peripheral for the 26 KiB CH592.
`BleResources` holds the controller, session and DMA buffers. The shared
`PeripheralRunner` schedules the radio from the free-running SysTick counter.
An `IdleHook` pumps HCI and polls Trouble between events, leaving a 2 ms
guard before radio deadlines. No timer interrupt drives the Host.

The advertising loop sends legacy connectable and scannable `ADV_IND`.
By default Trouble requests the scan-only advertising filter (policy
`0x01`). The controller enables advertising only with an empty Filter Accept List,
so all scan requests are filtered and valid `CONNECT_IND` requests remain
eligible. Put discovery data in `ADV_IND`. In this configuration the
controller rejects policies
`0x00`, `0x02` and `0x03` with HCI status `0x11`. After Reset, configure
policy `0x01` again before enabling advertising. Enabling with another
policy or a nonempty list returns `0x0c`.

With `scan-rsp`, Trouble instead requests unfiltered advertising (policy
`0x00`) and the controller permits scan requests. The flags and name stay
in `ADV_IND`. `SCAN_RSP` contains the complete list of 128-bit service UUIDs
(AD type `0x07`), built from the same vendor UUID as the GATT server.
Both configurations accept connections without an allowlist.

The CH592 RX path selects RX in BB AUTOCFG, clears the TX trigger and
redirects the previous TX DMA pointer before arming RX.
On data channels it installs the staged response after RX, then waits for
LLE completion in the TX phase. After a confirmed stop, any submitted
response is eligible for a CRC-valid peer NESN ACK. A missing hardware
completion keeps the PDU queued unless the peer acknowledges it.

One finite budget covers all connections and advertising. The runner
reserves one supervision timeout plus four intervals for termination.
It sends `LL_TERMINATE_IND` with reason `0x13` and reports `0x16` locally
after the ACK. A pending termination can extend past the budget and expire
with `0x22`. Normal peer disconnects and supervision timeouts return to
1M advertising while time remains. A failed radio stop parks with the
DMA storage intact.

Use the [pinned HAL and data revisions](../../FAMILIES.md#ch592-builds).
[ch5xx-hal #22](https://github.com/ch32-rs/ch5xx-hal/pull/22) selects
`qingke-rt/v4c` for CH592. The runtime writes `0x1f` to `CORECFGR` (CSR
`0xbc0`) before entry. Earlier builds with the V3C runtime needed an
application override because its `0x25` setting left `mstatus.MIE` set
after masking interrupts through CSR `0x800`.

## Build and exercise

Build from this directory for `riscv32imac-unknown-none-elf`. The default
budget is 120 s. Select one duration per build.

| Features | Budget | Purpose |
| --- | ---: | --- |
| `scan-rsp,phy-peer` | 120 s | Active scan responses and four-byte GATT checks with peer-selected PHY |
| `short-run` | 30 s | Quick check of the original four-byte value |
| `short-run,dle` | 30 s | Check fixed-length writes and notifications |
| `short-run,dle,phy-peer` | 30 s | Long GATT values, peer selects the PHY |
| `long-run,dle` | 360 s | Initial connection and ten reconnects |
| `long-run-1800,dle` | 1,800 s | Fixed Host budget including advertising |
| `hold-1800,dle` | 1,830 s | Adds 30 s to the long budget for setup and shutdown around a full 1,800 s connected hold |

The controller advertises LE 2M, DLE and CSA #2 in every build. The Host
requests 2M unless `phy-peer` is selected. The default characteristic starts
at `0x2a` (little-endian u32). `dle` changes it to 244 zero bytes. With ATT
MTU 247, a Write Request or notification then occupies 251 LL payload
octets including the L2CAP and ATT headers. A Read Response occupies 249.
The controller reserves four additional octets for a possible MIC.

The characteristic supports whole-value Write Requests (4 bytes by
default, 244 with `dle`). Only an exact-length request updates the
attribute, successful write count and last value or length. It queues
a notification if subscribed. Use ATT MTU 247 for the 244-byte value.

| Incoming ATT operation | Result |
| --- | --- |
| Write Command (`0x52`) | Ignored silently. The characteristic does not offer Write Without Response. |
| Short Write Request (`0x12`) | Application error `0x80` for an incomplete value |
| Write Request exceeding attribute capacity | Invalid Attribute Value Length (`0x0D`) |
| Prepare Write (`0x16`) | Request Not Supported (`0x06`). Queued writes are disabled. |

For Linux BlueZ, install Bleak and set `ADDRESS` to the example random-static
address. `RAND_ADDR` stores the six bytes in little-endian order. Reverse
the array and format each byte as two hex digits separated by colons for
BlueZ. The script only normalizes letter case. Start each test
after a fresh reset of the matching firmware. For example, build with
`cargo build --locked --release --features long-run,dle`, flash it and run
the first command. Use `hold-1800,dle` for the second. Use `short-run` and
`short-run,dle` respectively for the two length checks. They require
Bleak 3.0 or newer and BlueZ with `AcquireNotify` to keep read responses
out of the notification callback.

```sh
python3 tools/reconnect.py --address "$ADDRESS" --dle --cycles 11
python3 tools/reconnect.py --address "$ADDRESS" --dle --hold 1800 --wait-close 45
python3 tools/reconnect.py --address "$ADDRESS" --check-lengths --wait-close 40
python3 tools/reconnect.py --address "$ADDRESS" --dle --check-lengths --wait-close 40
```

The client verifies the previous value on each connection, subscribes,
writes a new pattern, checks the notification and reads the value back.
During a hold it checks the value every 30 s. Use an nRF Sniffer to verify
PHY, LL lengths and inter-frame spacing independently of ATT. Check CSA #2
against the access address, event counter and channel map at each instant.

With `--check-lengths`, the client inverts the stored bytes and attempts
a 3-byte command, a 3-byte request and a write one byte over capacity.
After each attempt it checks for unexpected notifications and reads back
the entire previous value. It then performs the normal successful write.
At MTU 247, BlueZ sends 5 bytes as a Write Request and 245 bytes as a
Prepare Write. Only the 5-byte test exercises ordinary request overflow.

Check the capture as well. A client sending a command does not wait for
an ATT response. After `0x52` the next ATT exchange should be the client's
read (`0x0A`) and its response (`0x0B`). Require no intervening Error
Response (`0x01`), Write Response (`0x13`) or notification (`0x1B`).
For one cycle without a hold, expect five reads, one successful write and
one notification in the firmware counters.

## Active scanning and reconnects

Build once with `cargo build --release --locked --features scan-rsp,phy-peer`.
Flash the release image and reset before each of the following independent
runs. Begin the client after the advertiser appears. All runs start with
the four-byte value 42. Leave the sniffer following the random advertiser.

```sh
python3 tools/reconnect.py --address "$ADDRESS" --scan-rsp --cycles 11 --wait-close 125
python3 tools/att.py "$ADDRESS"
python3 tools/reconnect.py --address "$ADDRESS" --scan-rsp --hold 90 --wait-close 40
```

The Bleak client checks the service and read/write/notify properties on
every connection. `--scan-rsp` also requires the service UUID in the scan
result. BlueZ may cache scan data or services. Confirm the scan response
on air. With multiple cycles, the client disconnects between cycles and
`--wait-close` applies only to the final link.

The second command uses Linux Python with Bluetooth socket support.
It connects by address on fixed ATT CID 4 and discovers the primary
service, characteristic and CCCD on each socket. It uses the discovered
handles, checks retention, subscribes and verifies the Write Response,
notification and read-back. It closes the first two sockets eight seconds
before opening the next and waits for disconnect on the third. Linux can
keep the ACL alive across sockets. Count reconnects only if the board
recorded distinct accepts and disconnects. To check recovery after losing
a link that wrote 1, run the following without resetting. Both clients
need the parked counters to identify a local deadline close.

```sh
python3 tools/att.py "$ADDRESS" --previous 1 --cycles 1
```

## Reading a completed run

Do not read SWD during radio activity. Reset, wait out the full budget and
any pending termination, take one SRAM snapshot, then reset. Resolve symbols
from the exact ELF. Require `P5STATS[0] == 3` before accepting counters
(`2` running, `4` scan response build failure, `5` radio fault).

| Symbol | Word indices |
| --- | --- |
| `P5STATS` | 7 last HCI failure, 40 allowed scan requests, 41 completed responses, 42 unconfirmed responses, 43 late responses, 44 other response errors, 64 accepts, 65 skipped events, 66 CSA algorithm, 67/68 TX/RX PHY, 69/70 effective TX/RX on-air limits, 71/72 largest LL payloads, 73 elapsed µs. Words 66–72 describe the last link. |
| `GATTSTATS` | 0 reads, 1 writes, 2 notifications queued, 3 other ATT, 4 last value or length, 5 disconnects, 6 errors, 7 last four reason codes (newest in low byte) |
| `LINKSTATS` | 16 events, 19 late TX, 20 TX errors, 24 duplicates, 25 retransmissions, 28 termination ACKs, 29 supervision timeouts, 31 RX backpressure, 37 last close reason, 62 unconfirmed TX, 63 bridge failures |

`--wait-close` only waits for the disconnect callback. For a single-link
hold, also require a local Host reason of `0x16` (low byte of
`GATTSTATS[7]`), one termination ACK (`LINKSTATS[28]`) and zero supervision
timeouts (`LINKSTATS[29]`).

## Hardware fault checks

Build with `--release --locked --features scan-rsp,dle,stop-sweep` and
repeat with `,phy-peer` appended. Start the sniffer before reset. Run
`python3 tools/load.py "$ADDRESS"` once per boot with Bleak and BlueZ
`AcquireNotify`. The client numbers each 244-byte write, waits for its
notification and reads back all bytes for 90 s. To resume after a loss,
use `--previous N` with the last written number and shorten `--seconds`
to leave time for the deadline close. Check the initial value against N.
A client disconnect alone gives no evidence of a hardware fault.

`radio-audit` records the existing register polls. `stop-sweep` adds
8,192 RX windows per PHY (2M then 1M) on channels 37–39 before the
120 s GATT budget. It varies the requested delay from 0 to 319 µs around
a 256 µs RX window and calls the normal bounded stop. Allow for this
startup time before taking the single parked snapshot. The test does
not mask a completion, override a radio result or shorten a deadline.

| Symbol | Words | Meaning |
| --- | --- | --- |
| `P5STATS` | 45–47 | Completed sweep stops, pre-stop CMD busy samples, maximum stop call time in µs |
| `P5STATS` | 48–51 | First unconfirmed data response event, channel, post-response latency in µs, admission number |
| `CH592_RADIO_AUDIT` | 0–1 | Completion bit still set after RX clear, data / advertising |
| | 2–3 | TX completion deadline expired, data / advertising |
| | 4–7 | First data expiry IRQSTAT, µs from RX end, access address and packed bytes (LL header, length, channel, PHY from low to high) |
| | 8 | All confirmed LinkRadio stops, including the sweep |
| | 9–11 | Failed stop CMD sample, poll elapsed µs and channel |

To verify **lost TX completion with peer receipt**, require a data expiry
(word 2), IRQSTAT bit 0 clear at expiry, zero stale data completions
(word 0) and a matching `LINKSTATS[62]` count. Match the first expiry to
one CRC-valid data response by access address, event, channel, header,
length and PHY. In a continuous capture require the preceding Central
NESN to equal the response SN and the next CRC-valid Central NESN to
advance before any retransmission. Exclude ambiguous matches, gaps,
late starts and scan responses.

For a **physical stop timeout**, require the parked radio fault marker
(`P5STATS[0] = 5`), pending CMD bits (`word 9 & 3 != 0`) and at least
100 µs in word 10. Keep the radio and DMA buffers in place. Reset before
the next attempt and require fresh discovery, write, notification and
read-back on the same image. A busy sample before shutdown or a
supervision timeout does not meet this condition.

### Board observations

Two Linux BlueZ runs on 2026-12-31 reached stage 3. Each sweep completed
16,384 stops with CMD busy before every call. The totals below include
the sweep, advertising and connection stops. Peak stop time covers only
the sweep and includes the polling and instrumentation overhead.

| Last PHY | ELF SHA-256 prefix | Confirmed stops | Peak stop (µs) | Completed data responses | Retransmissions |
| --- | --- | ---: | ---: | ---: | ---: |
| 2M requested | `485210db3f63` | 21,272 | 13 | 2,310 | 425 |
| 1M, `phy-peer` | `1333078361be` | 21,392 | 14 | 2,511 | 105 |

- On the 2M build the first client saw a read error at write 4. The Host
  recorded a supervision timeout (`0x08`). After re-advertising the next
  client read back write 4 and verified 174 further exchanges through
  write 178 without reset. The board counted 180 reads, 178 writes and
  178 queued notifications across both links. The last close was local
  `0x16`. The sniffer saw termination and ACK at events 2083 and 2084.
- With peer-selected 1M the client completed 299 exchanges on one link.
  The board counted 300 reads, 299 writes and 299 notifications. The
  sniffer saw termination and ACK at events 2377 and 2378. The Host
  reported `0x16` with no supervision timeout.
- Captures on both PHYs contained CRC-valid 251-byte LL writes and
  notifications and 249-byte LL read responses. Both runs had zero
  stale flags, expired TX waits, unconfirmed responses, late TX and
  stop timeouts. Neither target hardware fault reproduced. The cause
  of the interrupted 2M exchange is unknown.

Both releases used `_ebss = 0x20003a80`, a gap of 11,648 B above the
11,264 B linker floor, a painted peak of 9,072 B and 2,576 B unused.
Separate `-Zemit-stack-sizes` builds gave 9,552 B on the sampled dispatch
path. Disassembly gave 9,568 B including the copy helper. The two radio
sections were 2,528 and 1,312 B, with `respond` in SRAM.

## Peripheral measurements

CH592 board and Linux BlueZ unless specified, unencrypted.

### Active scan response and reconnect checks

The 2026-12-31 `scan-rsp,phy-peer` checks used a single release binary
(SHA-256 `688d7a57c602bf6e66374f39afdfd8db2046aedaf097db614db9f6b014a53534`).
Each 120 s run began with a reset and ended at stage 3. Both clients in
this section shared one Linux controller. The macOS runs follow separately.

- Bleak completed an initial connection and 10/10 reconnects without a
  reset. It checked the service and characteristic, previous value, write,
  notification and read-back each time. The board recorded 11 accepts,
  11 disconnects, 22 reads, 11 writes, 11 queued notifications and no
  supervision timeout. The last reason was `0x16`. The sniffer captured
  notifications on eight links.
- In that run the board completed 44 responses to 44 allowed scan
  requests. The sniffer saw 35 CRC-valid addressed requests and 34
  immediately adjacent, CRC-valid responses on the same channel. Each
  carried the vendor service UUID. The gaps were 149 µs (10) and 150 µs
  (24), with 14, 8 and 12 pairs on channels 37, 38 and 39 respectively.
- The initial direct ATT check used a two-second socket gap. The board
  counted two CONNECT_IND indications, one admission and one Host accept.
  All three discoveries and value exchanges ran on that one link. It
  closed locally with `0x16`, one termination ACK and no supervision loss.
  The sniffer missed the successful connection.
- With eight seconds between sockets, the direct ATT client completed
  three discovery and value exchanges on three distinct links. The board
  counted three Host accepts, six reads, three writes, three notifications
  and disconnects `0x13`, `0x13`, `0x16` with no supervision loss. The
  sniffer followed two links through discovery and notification. On the
  last link it saw termination at event 2025 and the ACK at event 2026.
- A separate Bleak hold ended before the first scheduled read. The board
  reported three successive supervision timeouts (`0x08`) with no fault
  injection. After each of the first two it resumed advertising. Direct
  ATT read back 1 and wrote 2, then Bleak read back 2 and wrote 3. All
  three links delivered notifications. The third timeout ended that
  attempt. See the [poll analysis](#interrupted-linux-hold). This run
  demonstrates recovery only and is excluded from the deadline check.
- A fresh single-link Bleak run passed reads at 30.08, 60.11 and 90.10 s
  after the initial exchange. The board counted 2,401 events, five reads,
  one write, one notification, 88 duplicates and 90 retransmissions.
  The sniffer saw the Peripheral send `LL_TERMINATE_IND` (reason `0x13`,
  SN 1) at event 2399. The Central advanced NESN from 1 to 0 at event
  2400. Both packets passed CRC. The parked snapshot showed local
  `0x16` in both Host and link counters, one termination ACK, no
  supervision timeout and zero late TX, TX errors or bridge failures.

### Interrupted Linux hold

The three natural losses above share a failure pattern on LE 1M. After
a visible ACK, the Central repeated **both SN and NESN for eight empty
polls** at 48.75 ms intervals. It stopped polling in the capture. All
three CONNECT_IND packets specified a 420 ms supervision timeout. The
board reported three `0x08` closes, 417 duplicates, 422 retransmissions
and zero late, failed or unconfirmed responses.

| Last poll events | CRC-valid replies | Unchanged NESN on next poll / observable replies in tail | Time to next ADV_IND (ms) |
| --- | ---: | ---: | ---: |
| 371–378 | 8 | 7/7 | 522.8 |
| 418–425 | 7 | 6/6 | 522.8 |
| 357–364 | 8 | 7/7 | 474.0 |

All 23 replies had the expected SN, acknowledged the poll and started
149–150 µs after it. The sniffer saw no reply at event 422 of link two.
There is no next poll to assess the last reply of each link. Times to
advertising start at the last observed data packet. A valid CRC at the
sniffer does not imply successful reception at the Central.

Run [polls.py](tools/polls.py) with Python 3.10+ and TShark (tested with 4.7.4)
on an unfiltered single-sniffer capture. Start before CONNECT_IND and
continue through re-advertising or the deadline. Capture LE connection complete
and disconnection complete HCI events concurrently. Match the target and
connection handle locally, then compare the reason with the parked snapshot.

```sh
python3 tools/polls.py --address "$ADDRESS" capture.pcap
```

For fixed-interval, unencrypted 1M holds the tool counts adjacent empty
poll/reply pairs followed by a single empty poll in the next event (which
can itself have a reply). It requires valid CRCs, matching sequence bits
on the reply, continuous frame and sniffer counters, and a poll interval
within 100 µs of nominal. It groups unchanged NESN by **reply** channel.
The terminal pattern also requires a preceding ACK transition and allows
missing replies. A truncated trace alone cannot establish timeout.

| Same release | Unchanged NESN / eligible pairs | On channels 21–23 |
| --- | ---: | ---: |
| Three interrupted links | 369/955 | 296/302 |
| Original successful deadline check | 72/2,229 | 41/731 |
| Repeat with simultaneous Linux HCI | 35/2,150 | 9/734 |

In all three samples each unchanged NESN also had unchanged Central SN.
The repeat recorded a Peripheral termination at event 2386, ACK at 2387,
Central HCI reason `0x13`, local `0x16` and no supervision loss. Two other
repeat attempts lack full air coverage. One had Central `0x13` but **local
`0x22`** (termination timer expired, no ACK recorded, sniffer lost tracking
at event 1399). The other closed locally with `0x16` and one ACK while
the sniffer was unavailable. Neither had `0x08`.

#### Controlled reply loss

A separate 30 s diagnostic on `c6e3d66` used
`short-run,scan-rsp,phy-peer`. For reproduction in a disposable build,
insert this delay just before the Peripheral's good-CRC `transmit` call
in `src/ll/link.rs`, after computing `tx_end`. It deliberately misses
the radio deadline while leaving RX, sequence processing and both
supervision timers running. No delay is present in the release.

```rust
if matches!(event, 100..=106 | 200..=207) {
    while !reached(clock.now_us(), tx_end.wrapping_add(160)) {}
}
```

Use `reconnect.py --address "$ADDRESS" --scan-rsp --wait-close 35`.
In two resets the sniffer saw no replies at events 100–106, a reply at
107 and an ACK at 108. The eighth opportunity is 390 ms after the last
successful exchange. Both links then showed eight polls at events
200–207 with unchanged SN and NESN and no captured reply.
The ninth opportunity would fall at 438.75 ms, beyond 420 ms. Linux
reported HCI reason `0x08` about 53 ms after the last observed poll in
both runs. This includes delivery of the event to the host. The board also reported one `0x08` each time
and resumed advertising. It counted 14 and 15 late TX attempts
respectively (15 selected events per run). The first run cannot establish that
all 15 polls reached the transmit path.

The diagnostic ELF (`a78e12072b45`) had `_ebss = 0x200037dc`, a 12,324 B
gap (11,264 B minimum), 8,832 B painted peak and 3,492 B left in both
parked snapshots. On the sampled dispatch path `-Zemit-stack-sizes`
gave 9,312 B and disassembly gave 9,328 B.

#### TX power controls

Use a separate, empty Cargo target directory for each diagnostic build.
Keep the 30 s features and client above. With the delay removed, call
`radio.set_tx_power(code)` just before `radio.init` in the example.
The default code is `0x15`. No calibrated power measurement was made.

- At `0x05` (ELF `2b8a749f2d3c`) the connection failed during feature
  exchange. In events 2–10, starting immediately after a visible ACK,
  the Central sent LL control opcode `0x08` nine times with SN/NESN 1/1.
  The sniffer saw eight CRC-valid replies (opcode `0x0e`, SN/NESN 1/0,
  149–150 µs) and none at event 3. The last observed reply
  preceded the Central HCI disconnect reason `0x08` by about 53 ms.
  The board reported 12 received PDUs, 12 completed responses, ten
  retransmissions, no late, failed or unconfirmed TX and one `0x08`.
- At `0x0b` (ELF `433527f2f745`) discovery, read, write and notification
  passed. The sniffer captured termination at event 546 and the ACK at
  547. Linux reported `0x13`. The board counted 570 completed responses,
  one termination ACK, local `0x16` and no supervision timeout. The next
  poll repeated NESN in 19/462 eligible exchanges.

Both fresh builds had the same stack figures as the delay diagnostic.
Each setting was tested once. This reproduces stalled ACK progress with
normal software timing under reduced transmit power. It does not establish
a power threshold. In the original three losses, Central per-packet RX/CRC
status and simultaneous HCI are unavailable. Check reception at the Central
on the affected channels before attributing a physical cause or extending
the result to LE 2M or macOS.

An earlier sweep reused a cached library with the event delay when source
files were restored with old timestamps. Exclude it from the power-only
comparison. At `0x01` the client failed to discover the target. Two runs at
`0x0b` recorded late responses and timed out after events 206 and 207.
The `0x05` run (ELF `3afa069aa6f6`) ended **before** the first programmed
delay, during discovery. It provides a separate example of unacknowledged
on-air data with simultaneous HCI and board observations.

The board counted 35 completed responses, 25 retransmissions and zero
late, failed or unconfirmed TX. The sniffer captured 35 CRC-valid polls
and 35 CRC-valid replies. After acknowledging an empty response in event
17, the Central sent 14 empty polls through event 25 with SN/NESN 1/1.
Each elicited an 18-byte LL payload carrying an ATT Read By Group Type
Response (`0x11`), with SN/NESN 1/0 and a 149–150 µs gap. All 13 follow-up
polls still requested SN 1. Linux reported HCI `0x08` about 53 ms after
the last reply. The board reported `0x08` and advertising was visible
again after 523 ms. Inspect `btatt.opcode`, the sequence bits and the
nRF event counter directly in TShark for this case. The empty-poll tool
excludes nonempty replies and multiple exchanges in an event.

### CoreBluetooth on the same release

The macOS runs used the exact `scan-rsp,phy-peer` binary above (ELF
`e5c502fe1171`), separate from the DLE radio audit. Build the existing
[CoreBluetooth client](../ch585-trouble-gatt/tools/central.swift) as an
app with `NSBluetoothAlwaysUsageDescription`, grant Bluetooth access and
launch with `--name ch592-host --cycles 3 --timeout 45`. The standalone
command first reported unauthorized before scanning. The app subsequently
reported authorized and powered on. It matches the local name, locks the
peripheral identifier for its cycles, requests service and characteristic
discovery, checks properties and waits for both a Write Response and a
notification for each subscribed write. No read is pending while subscribed.
Check the initial values separately in the client log.

- The first app run connected once, read four times and wrote four times.
  The board queued a notification but the client received none before
  the supervision timeout.
- In a fresh 120 s run, the first connection again timed out waiting for
  the notification for write 101. Restarting the client **without a board
  reset** found the same peripheral. It completed three consecutive cycles,
  each with five reads, 13 acknowledged writes and ten received notifications
  (101 through 110). The initial reads were 101, 110 and 110. The board
  counted four accepts, 19 reads, 43 writes, 31 queued notifications, zero
  GATT errors and disconnect reasons `0x08`, `0x13`, `0x13`, `0x13`.
  The last link used LE 2M. The sniffer missed a valid CONNECT_IND, so
  the delivery and retention evidence here comes from the two endpoints.
- A further boot had eight supervision timeouts on ten Host accepts.
  With the sniffer fixed to channel 37, another boot had nine on nine.
  With the sniffer fixed to channel 38 the board counted eight accepts
  and six timeouts. After five failed attempts the client completed
  three cycles and received all 30 notifications. Its initial reads were
  1, 110 and 110. The board recorded only two termination ACKs for the
  entire run, so three successful client disconnects cannot establish
  three clean link terminations.
- The channel 39 repeat had six accepts, five timeouts and 20 received
  notifications. The sniffer channel settings refer to advertising only.
  None of the six captures followed a CRC-valid CONNECT_IND for the
  target into GATT. The repeated losses remain unexplained. Keep the
  cross-peer gate open pending air confirmation and a reliable repeat.
- A further reset during the hold investigation produced six unexpected
  client disconnects. The seventh app invocation completed all three
  discovery cycles, 15 reads, 39 acknowledged writes and 30 notifications
  without another reset. It initially read 105, 110 and 110. The board
  counted 11 accepts, eight supervision timeouts and three termination
  ACKs. The last three closes were `0x13`. The nine client connection
  callbacks cannot account for every board admission. Again no CRC-valid
  target CONNECT_IND was captured. The last link used LE 2M, a 30 ms
  interval and a 720 ms timeout. The Linux 1M poll counts do not apply.
- In the final repeat with the sniffer fixed to advertising channel 39,
  the first invocation timed out connecting and the second scanning.
  The sniffer saw 1,089 CRC-valid target ADV_IND packets over 119.95 s.
  Neither the sniffer nor the board recorded a target CONNECT_IND.

All six snapshots reached stage 3 with the same 8,832 B painted peak
and 3,492 B remaining as the Linux runs.

### Short DLE time limits

For [#107](https://github.com/ch32-rs/wchble/issues/107), a diagnostic
`short-run,dle` build (ELF SHA-256 prefix `607114fb5946`) set both
`local_tx_time` and `local_rx_time` in `DataLength::new` to 1,064 µs.
The normal build still offers 2,120 µs. To repeat, log the effective
`tx_time`, `rx_time`, `tx_octets` and `rx_octets` from the link snapshot
after the length exchange on 1M and again on 2M. Preserve the 1M sample
before the PHY switch.

The controller reported 1,064 µs in each direction. Both limits started at
123 octets on 1M and reached 251 on 2M. At 1M, `80 + 8 × 123 = 1,064 µs`.
At 2M, `44 + 4 × 255 = 1,064 µs` leaves room for 251 data octets plus a
four-octet MIC if encrypted. A 244-byte write and notification
each fit in one LL PDU. The last link recorded 251 octets as the largest
payload in each direction. These measurements come from BlueZ and parked
SRAM counters without an independent sniffer capture.

- Two runs with `--dle --check-lengths --wait-close 40` each passed the
  invalid-write checks, five reads, one write and one notification. Each
  ended with local reason `0x16` and one termination ACK.
- A separate `--dle --cycles 4` run passed the initial connection and
  three reconnects. All four writes, notifications and read-backs matched.

An earlier diagnostic build hit one supervision timeout during the
invalid-write checks. The cause is unknown. All three runs on the image
above reached stage 3 with zero supervision timeouts, late TX, TX errors
or Host errors. The 2M → 1M, asymmetric PHY and encrypted retry cases
are covered by Host tests.

### V4C startup regression

On 2026-12-31 the `short-run,dle` image (ELF SHA-256 prefix `c8c9bc0c395c`)
ran twice with Linux BlueZ after removing the application override.
Disassembly showed a single `CORECFGR` write of `0x1f` in the runtime.
Each 30 s run started from reset and reached `P5STATS[0] = 3`.

- With `--dle --check-lengths --wait-close 40`, the three invalid writes
  preserved the value. The 3-byte and 245-byte requests returned `0x80`
  and `0x06`. The board counted five reads, one successful 244-byte write
  and one notification. It closed locally with `0x16` and one termination ACK.
- With `--dle --cycles 4`, the initial connection and three reconnects
  passed read, write, notification and read-back checks. The board counted
  four peer disconnects and four termination ACKs.

Both runs recorded zero late TX, TX errors, supervision timeouts, bridge
failures and Host errors. Duplicate and retransmission counts were 111 each
in the first run and 22 each in the second. The board reported LE 2M and
251 octets in each direction on the last link of each run. These checks
used BlueZ and parked SRAM counters without a sniffer.

### Write Command and Write Request checks

In a 30 s default-value run, the sniffer saw the 3-byte command followed
by a read, with no intervening ATT response or notification. The 3-byte
and 5-byte Write Requests returned `0x80` and `0x0D` respectively. All
three read-backs retained the initial value. The subsequent 4-byte write,
notification and read-back succeeded. The firmware counted five reads,
one write, one notification and a local close (`0x16`).

The `short-run,dle` image requested LE 2M and completed two rounds.
The board counted ten reads, two writes and two notifications. The sniffer
confirmed LE 2M on the second connection only. The command was silent, the short request
returned `0x80` and the 245-byte write used Prepare Write (`0x06`). The
previous 244-byte pattern survived all three attempts. The next successful
write and notification each occupied 251 LL payload octets.

With `short-run,dle,phy-peer` on LE 1M, the same command and request
checks passed. The board counted five reads, one write, one notification
and one local close. The sniffer saw no response to the command. All
three runs parked at stage 3 with zero late TX, supervision timeouts,
bridge failures or Host errors.

### Earlier fixed-length builds at `1ca34f9`

These images still returned `0x0D` for short requests. The default build
(`64b9b588c699`) also sent an Error Response to a 3-byte Write Command.

With the first fixed-length check, the `4d45e8a7050b` image of
`short-run,dle` accepted a 244-byte write and sent one matching notification.
BlueZ received `0x0D` for a 3-byte Write Request and `0x06` for the Prepare
Write used for 245 bytes. Both read-backs retained the full pattern. At
stage 3 the board reported four reads, one write, one notification, last
length 244 and zero Host errors. The Host saw `0x16` with one termination
ACK and no supervision timeout.

In a separate two-connection run of the same image, the sniffer captured
two 251-byte Write Requests, two 251-byte notifications and eight 249-byte
Read Responses on LE 2M. The board counted two writes and two notifications.
CSA #2 matched 207/207 captured events. Peripheral replies measured 149–151 µs.

With `phy-peer` (`5856886dc088`) on LE 1M, the same check produced four
reads, one write and one notification, followed by a local close with one
termination ACK. The sniffer recorded one 251-byte notification and 579 replies at
149–150 µs. CSA #2 matched 534/534 captured events. The default four-byte
build also passed two cycles after the change.

### Earlier peripheral measurements

The following runs used the images before the length check.
The captured DLE exchanges used 2,120 µs in both directions.

The four-byte image passed two
connect/read/write/notify/read-back/disconnect cycles. A 360 s DLE run
completed its initial connection and **10/10 reconnects** without resetting
the board. The Host counted 11 accepts, 11 disconnects, 22 reads, 11 writes,
11 notifications and zero errors. There were 933 connection events, 10
duplicates and 11 retransmissions. Late TX, TX errors, RX backpressure,
supervision timeouts and bridge failures were all zero.

An nRF Sniffer followed eight of those eleven links. The table counts
CRC-good peripheral replies with direction metadata. The channel check
counts distinct captured nonzero connection events, using the access
address and applying each captured channel-map update at its instant.

| Capture | Replies | T_IFS | LL payloads on air | CSA #2 matches |
| --- | ---: | ---: | --- | ---: |
| 1M, `phy-peer`, 30 s | 560 | 149–150 µs | 251 B write and notification, 249 B read responses | 527/527 |
| 1M before switch, 360 s run | 133 | 149–150 µs | Feature, length and PHY procedures | 680/680 across both PHYs |
| 2M after switch, 360 s run | 644 | 149–151 µs | Eight 251 B writes, eight 251 B notifications, sixteen 249 B read responses | included above |

The 1M capture shows the peripheral's termination at event 531. The Host
reported `0x16` and the run parked at 30 s. This run had zero late TX.
A separate 1M run with the same image recorded one late TX and completed
GATT and termination. No matching connection capture was available for it.

A separate diagnostic image suppressed data-channel RX after the first
GATT cycle until the link closed. The board counted one supervision
timeout (`0x08`), resumed advertising, completed another GATT cycle and
closed locally at the budget (`0x16`). The Host reported four reads, two
writes, two notifications and no errors. The fault injector is local only.

With `hold-1800,dle`, BlueZ completed all 60 scheduled reads, the last
at 1,800.11 s after the initial GATT cycle. The board counted 62 reads
in total and 37,466 events in one connection (1,826.53 s). It terminated
locally with `0x16` and parked at 1,830.00 s. There were 198 duplicates,
208 retransmissions and zero late TX, TX errors, supervision timeouts,
RX backpressure, bridge failures or Host errors. The first 110 s of
capture matched CSA #2 on 2,210/2,210 events. Peripheral replies measured
148–151 µs, including 150 µs for the 251-byte notification.

### SRAM and stack

The RAM limit is `0x20006800`. The linker enforces an 11 KiB minimum gap.
The peak is the distance from the top of RAM to the first changed word
above the untouched `0x5aa55aa5` paint. The table reports bytes and
identifies each measured ELF by its SHA-256 prefix.

| Image | ELF | `_ebss` | Gap | Peak | Remaining |
| --- | --- | --- | ---: | ---: | ---: |
| `scan-rsp,phy-peer` | `e5c502fe1171` | `0x200037dc` | 12,324 | 8,832 | 3,492 |
| `short-run,dle` V4C startup, both runs | `c8c9bc0c395c` | `0x200038cc` | 12,084 | 9,040 | 3,044 |
| `short-run` command and request checks | `853f51ab7971` | `0x200037fc` | 12,292 | 8,816 | 3,476 |
| `short-run,dle` command and request checks | `3a50d01e2610` | `0x200038ec` | 12,052 | 9,040 | 3,012 |
| `short-run,dle,phy-peer` command and request checks | `eaf4dc9b636e` | `0x200038ec` | 12,052 | 9,040 | 3,012 |
| `short-run` fixed-length check | `64b9b588c699` | `0x200037fc` | 12,292 | 8,816 | 3,476 |
| `short-run,dle` fixed-length check | `4d45e8a7050b` | `0x200038ec` | 12,052 | 9,040 | 3,012 |
| `short-run,dle,phy-peer` fixed-length check | `5856886dc088` | `0x200038ec` | 12,052 | 9,104 | 2,948 |
| `short-run` | `e11d02efa0fc` | `0x200037fc` | 12,292 | 8,816 | 3,476 |
| `short-run,dle,phy-peer` | `44b505c34ff9` | `0x200038ec` | 12,052 | 9,056 | 2,996 |
| `long-run,dle` stack audit build | `3b16a08766ae` | `0x200038ac` | 12,116 | 9,056 | 3,060 |
| RX loss diagnostic | `5a70a9bcbcaf` | `0x200038ec` | 12,052 | 9,040 | 3,012 |
| `hold-1800,dle` | `64280ca36546` | `0x200038ec` | 12,052 | 9,040 | 3,012 |

The 360 s image used `-Zemit-stack-sizes` with a rebuilt core. Its
`.highcode` and `.highcode_mem` were 2,452 and 1,240 bytes. The V4C
regression and active scan response images used 2,420 and 1,312 bytes.
The remaining release images in the table used the prebuilt core and 2,452 and 1,312 bytes. The
ELF places `transmit`, `respond`, `queue_next_host_fragment`, `memcpy`
and `memset` in RAM.

For the static audit, inspect `llvm-readelf --stack-sizes --demangle` on
a build with `-Zemit-stack-sizes` and check call edges and SP adjustments
in each measured ELF with `llvm-objdump -d -C`. The 360 s image's sampled
nested dispatch path totals 9,536 B including `main` (5,520),
`run_connection` (160), idle hook (32), controller pump (1,680),
dispatch (608), reset helpers (48), bridge retirement (1,152) and channel
send (336). The corresponding prebuilt-core path totals 9,520 B. The earlier
1M image's Host poll path reaches 9,760 B including the 2,192 B joined future
poll and 880 B RX poll.

For `scan-rsp,phy-peer`, a separate `-Zemit-stack-sizes` build gave
9,312 B through HCI dispatch and bridge retirement. Disassembly of both
that build and the measured release gave 9,328 B on the channel send
path including a 16 B copy helper. Both include a 5,312 B main frame.

For the command and request checks, `-Zemit-stack-sizes` with the prebuilt
core and the disassembled prologues agree on a 9,296 B dispatch path for
the default value and 9,520 B for both DLE images. The earlier fixed-length
builds at `1ca34f9` had the same sampled sums for `short-run` and
`short-run,dle`. The earlier `phy-peer` Host poll path totaled 9,808 B
including the 2,240 B joined future poll. These sums describe individual
call paths. The watermark measures the actual run.

## Board result for the register fixes through 591ef5e

A CH592 board connected to an Android central on LE 1M. The six attempts
produced five accepted links, all with the
requested parameters (48.75 ms interval, latency 0, 5 s supervision timeout).
All five connected and completed service discovery. The phone and board
each recorded five successful GATT reads and five writes.
The board recorded 39/40 RX hits in the first eight events and 787/804
across the five links. An RX hit required a clock capture and CRC-good RX.

The board image used the same AUTOCFG and RFEND clear masks as the register
fixes. Its diagnostic ELF SHA-256 was
`58e4d4cacd13e966fe53640954ec0aad5a1e4ffbf4430c4cb03ce93c252b89c2`.
Each link recorded a local `0x16` close at the five-second diagnostic cap.
The production ELF for these register fixes was built separately.

## Board results for response handling and scan filtering

A CH585 central connected to the production CH592 image for `a6522f0` on
LE 1M and completed three GATT cycles. CH592 recorded six reads and three
writes. The production ELF SHA-256 was
`239f22e41d7fd3fb30be0af820ca1c0ccd4393ceb3ef8268f99252d66687ae69`.

A separate diagnostic image missed the same response deadline on three
connections. The CH585 receiver observed no clock capture or response in
those windows and retransmitted with the same NESN. The next response
matched the staged PDU and advanced the central's NESN. With a five-second
budget in a diagnostic build, two links closed locally with `0x16` after a
peer ACK and one closed with `0x22` when the central withheld the ACK.

The production image for `cc49cc7` completed three LE 1M connections with
the CH585 central, with six GATT reads and three writes. Its ELF SHA-256
was `78704ef5d60a220d4bb3528d2ba709ab00bcdf5e1247236e69cee5cc9a3abed3`.
In a separate run of the same scan-filter logic before the final review,
CH585 sent 70 addressed `SCAN_REQ` frames and detected no matching
`SCAN_RSP` in 70 receive windows. The CH592 counted 369 advertisements
and zero HCI command failures. The scanner cannot show whether each
request reached the CH592.

## Board regression for failed responses and reconnects

A CH585 central ran five trials per group on LE 1M. In each group, five
connected on the first attempt and five connected within the allowance of
two retries. No connection retries were needed. Each group completed ten
GATT reads and five writes.

The groups used the `cc49cc7` production image and three diagnostic
variants for the following cases:

- Late response. On each link the central saw no response sync in the
  affected event. Its NESN stayed unchanged until it received the
  CRC-good retransmission in the next event.
- Missing completion as seen by the link layer. The diagnostic variant
  replaced the backend's `Completed` result for an ATT Read Response with
  `Unconfirmed` at the link-layer boundary. The central received the
  response with good CRC in all five trials, advanced NESN, and saw no
  repeat of that response in the next event.
- Supervision timeout. After the first GATT cycle the central stopped
  transmitting for about two seconds. Both ends recorded `0x08`. Four
  fresh connections then completed GATT and normal central termination.

## Historical result, 2026-12-25

An earlier image accepted `CONNECT_IND` from a CH585 central and then
closed with supervision timeout `0x08`. The board counted 25 RX packets
over 133 events and zero GATT reads and writes. ELF SHA-256
`15ca3ba99032b0459e9a5a1f49e1cbb1d322a65edcae7e8e9485bab23be169a7`.

## Limits

CI runs Host and LL tests and links the default and selected acceptance
images. RF results require hardware. Natural loss of a TX completion with
peer receipt and a physical stop failure remain unverified. The diagnostic
variants above injected faults. Security, privacy and Central operation
are outside this example.
