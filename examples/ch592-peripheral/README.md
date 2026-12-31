---
created_at: "2026-12-22T11:30:43+08:00"
updated_at: "2026-12-31T20:45:06+08:00"
---

# CH592 connect-only peripheral

Finite LE 1M peripheral for the CH592. It is a port of
[`examples/ch585-peripheral`](../ch585-peripheral/README.md): legacy `ADV_IND`
on channels 37/38/39, `CONNECT_IND`, and the shared link engine
(`src/ll/link.rs`) through `Ch592Radio`. There is no HCI Host, GATT database,
pairing, or encryption. ATT requests other than Exchange MTU get Request Not
Supported. The advertised name is `wch592-p3`. Use the example's random-static
`own_addr` in reverse byte order for Linux BlueZ.

The default image runs for 60 seconds, then stops the radio and parks.
`--features long-run` runs for 360 seconds. `main` stays in flash. The
advertising loop, `run_connection`, and the shared link hot paths stay in
RAM. A flash-resident advertising loop missed `CONNECT_IND`. `memcpy` and
`memset` are placed in RAM by `ram-mem.x`.

The release profile uses `opt-level = "s"` to limit SRAM use. In the
2026-12-22 build, `opt-level = 3` overflowed SRAM by 6536 bytes of `.bss`.
The linker requires at least 6 KiB between `_ebss` and `_stack_start`.

## Build and run

Use the [pinned siblings](../../FAMILIES.md#ch592-builds). In this directory
build one profile at a time and retain its exact ELF for the audit.

```sh
cargo build --locked --release
cargo build --locked --release --features long-run
```

Flash the selected image on a confirmed CH592 board. Start an nRF
Sniffer before reset and follow the random advertiser. With a Linux
Bluetooth controller and Python 3 with Bluetooth socket support, start
the matching client as soon as the sniffer follows the advertiser.
Set `ADDRESS` to the example's address in BlueZ byte order.

```sh
python3 tools/hold.py "$ADDRESS"
python3 tools/hold.py "$ADDRESS" --long-run
```

The client uses fixed ATT CID 4. It checks the MTU response and
periodically reads handle 1, expecting Request Not Supported. Leave
the link open until the Peripheral terminates. A disconnect at the
client cannot establish the reason. The separate macOS
[connect-only client](tools/central.swift) does no ATT exchanges.

## Reading a parked image

After reset wait the full 60 or 360 s plus startup and shutdown margin.
Never halt or inspect a live radio. Read SRAM once after parking, then
reset. Use `llvm-nm` on the exact ELF to locate `STATS`, `TRACE`, `_ebss`
and `_stack_start`. In schema 2, require `STATS[1] = 2` and `STATS[2] = 3`
with the elapsed time in slot 32 at least the budget in microseconds and
the low two command bits in slot 33 clear. Stage 4 means connected.
Legacy schema 1 used stage 3 while connected and 9 after parking.

For a single run-limit close require one accepted CONNECT_IND (14), one
owner termination request (61), one termination ACK (28), local reason
`0x16` (37), and no supervision (29), establishment (30), termination
expiry (60) or stop (22) failures. Check TX and RX errors, late responses
and empty events separately. Verify the on-air `LL_TERMINATE_IND`
reason `0x13` and the peer NESN change. Measure T_IFS only on adjacent,
CRC-valid Central and Peripheral packets in the same connection event
and channel.

The entry code paints from aligned `_ebss` up to the current stack
pointer. Count contiguous `0x5aa55aa5` words from that lower boundary.
Subtract their byte count from the link gap to estimate peak use.
Startup before painting and untouched frame space can escape detection.

`STATS` is a 65-word counter block. Slots 0–63 follow the CH585 peripheral
runner except where this example assigns its own counters. Slot 10 counts
valid `SCAN_REQ` frames. Slot 61 counts run-limit terminate requests. Slot
62 counts connection responses without completion evidence. Slot 64 counts
connection responses rejected as late when entry to `transmit` was more than
150 µs after the RX end. Slot 47 is the channel map and slot 63 is
`STAT_BRIDGE_FAIL`.

`TRACE` keeps the first 16 rows and the latest 16 subsequent rows. Each row
still holds eight 32-bit words. `STATS[39]` counts rows written and
`STATS[40]` counts tail overwrites.

## Static stack audit

With Rust 1.95.0 and the CI pins, both 32-row profiles placed `_ebss`
at `0x20004df8`, leaving 6,664 B up to `0x20006800`. The advertising
loop, connection pump and copy helpers linked in SRAM. The
`-Zemit-stack-sizes` audit gave a 3,984 B direct path through pending
control processing. Disassembly of the normal release and the separate
audit build gave 4,000 B including a 16 B compiler copy helper.
The two builds differ in code layout. These estimates exclude indirect
calls and interrupts and do not bound runtime stack use.

## Response path

The legacy `ADV_IND` uses a fixed scan-only advertising filter
(Core 5.4 Vol 6 Part B §4.3.2) with an empty Filter Accept List. The
example ignores scan requests and accepts valid `CONNECT_IND` requests.
Include discovery data in the advertisement itself.
Before an RX arm, the CH592 backend selects RX in BB AUTOCFG, clears the TX
trigger and redirects the previous TX DMA pointer to cleared SRAM.
On data channels, the backend installs the staged response after RX
completes. The link treats a fresh LLE completion in the TX phase as a
local TX result and uses a CRC-valid peer NESN for acknowledgement.
Natural loss of a completion after peer receipt remains unverified.

## BlueZ deadline checks

The 2026-12-31 runs used schema 2 release images on a CH592 board
with the [CI dependencies at `bf124f6`](https://github.com/ch32-rs/wchble/blob/bf124f624a059a6ba4b4e5a9def65ee04ca17d75/.github/workflows/ci.yml).
Each reset started one unencrypted LE 1M connection with Linux BlueZ.
The budget includes advertising and shutdown. The connection duration
comes from slot 44 and the elapsed time from slot 32.

| Profile | ELF SHA-256 prefix | Elapsed µs | Connected µs | Events | Empty events | RX PDUs | Completed responses |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Default | `35c514cc36c0` | 60,000,008 | 58,663,755 | 1,204 | 7 | 1,231 | 1,231 |
| `long-run` | `2734f6f1b8b3` | 360,000,008 | 357,502,268 | 7,334 | 31 | 7,549 | 7,557 |

Both runs parked at stage 3 with LLE CMD zero, one run-limit request,
one termination ACK and local reason `0x16`. Neither recorded a late,
failed or unconfirmed response, stop failure, supervision timeout or
termination expiry. The default and long runs recorded 20 / 204
duplicates, 20 / 212 retransmissions and 2 / 10 CRC errors respectively.
CRC counts include advertising windows. Multiple packets can share
one event. Both images measured a painted peak of 3,964 B with 2,700 B
remaining. The default capture missed the connection.

On the 360 s image, BlueZ exchanged MTU 23 and completed 24 negative
reads before observing disconnect after 357.41 s. The sniffer followed
one link at a 48.75 ms interval. Of the captured Peripheral replies,
7,453 had a preceding Central packet with consecutive frame and sniffer
packet numbers, matching access address, channel and event counter, and
valid CRCs in both directions. The table counts sniffer end-to-start gaps.

| Peripheral reply | 149 µs | 150 µs |
| --- | ---: | ---: |
| Empty | 3,006 | 4,417 |
| LL_FEATURE_RSP | 1 | 0 |
| Exchange MTU Response | 1 | 0 |
| ATT Error Response (`0x06`) | 16 | 11 |
| LL_TERMINATE_IND | 1 | 0 |

The 27 captured ATT errors include repeats. The client counted each
completed request once. In event 7,332 the Central poll carried NESN 0.
The Peripheral sent `LL_TERMINATE_IND` with reason `0x13` and SN 0.
The next event began with a CRC-valid Central empty PDU with NESN 1,
acknowledging termination. The trace records local close at 359,961,870 µs
on the board clock. Raw captures and parked snapshots remain local.

## Earlier 32-row trace

The default 60-second image was built from `cc49cc7` with the trace change
later committed as `480e8e6`. Its ELF SHA-256 was
`bc5eb886182c119192eb92bf23f48446d241f110d49aac862e21c5a8b9cd1611`.
Five CH585 LE 1M connection trials succeeded on the first attempt. Each
returned a CRC-good ATT Exchange MTU Response with MTU 23 and closed on
central termination. The peripheral parked at 60 seconds with LLE CMD 0.
The trace retained its opening rows and rolling tail after 28 overwrites.
This run did not measure peak stack use.

The historical results below describe earlier images that preloaded responses.

## Board result, 2026-12-22

Raw logs and captures are local-only.

### Peripheral T_IFS (SCAN_REQ end to SCAN_RSP start)

Image: 60 s ELF sha256
`903df8d24d7076c08f620ba3137a6be14cba704be5970cf5c1c092322e5ed73e`, flash
verified. Wide capture, four runs.

- 8 samples: 147, 147, 148, 148, 148, 148, 148, 148 us. All were `SCAN_RSP`
  headers `0x44`, length 17, CRC good, on the request channel.
- 19 board-addressed requests were captured and 8 have a same-channel
  `SCAN_RSP`. The sniffer left the channel for the other 11. Firmware
  counters recorded 28 accepted requests and 28 completed response waits.

## Board result, 2026-12-25

The CH585 initiator used a local Central image.

Earlier image `cd362b60`: several runs connected, held, and closed with
reason 8. Those are firmware counters. Connection-event T_IFS has two on-air
samples, both 148 us, from follow capture run207 on an earlier image. Later
follow captures decoded 0 connection data packets. Most connection events
were empty on the board counters. The cause is not located.

Review image, 60 s ELF sha256
`b33cf35591916014016c590271504a0bda3f470a55ec4dedade8db88faa722a4`. A local
note records that hash and the symbols `_ebss` `0x20004f90`, `_stack_start`
`0x20006800`, gap 6256 bytes. The saved run265 flash log is empty, and that
note is timestamped before commit `6795ea6`. Those files do not show a
rebuild or a flash verify after that commit. The gap is a link-time value.
The local notes attribute run265 to this earlier image.

The image after that stop change rebuilt as ELF sha256
`c3dc88e18b5352bc1d553180f4525c667239fde202a2f38f3c3f0516f51301fe`.
`_ebss` and `_stack_start` are unchanged, and the 6 KiB link assert passed.
That image was not flashed.

In run265, CH592 counted 1 connection, 128 events, 15 received
PDUs, 15 connection response waits, 0 late, 8 accepted scan requests, 8
finished scan response waits, slot 62 = 23, slot 64 = 0, slot 61 = 0,
close reason 8, duration 3836271 µs, and stage 9. Slot 62 equals the 15
connection response waits plus the 8 scan response waits. The CH585 counted
1 connection and 1 disconnect. Close
reason 8 is the supervision timeout. The run-limit terminate did not run.
These are firmware counters, not an air capture.

The earlier review image `abd2b303` is run263. Its slot 62 counted only
connection waits.

## Limits

- No GATT, no Android run, no 2M, no DLE.
- The two historical 148 µs connection-event samples are excluded from
  the [BlueZ measurements](#bluez-deadline-checks).
- advDelay was not measured as a distribution.
- The 360 s budget applies to the entire run. The link starts after advertising.
- The package and LED pins of this board are still unrecorded.
