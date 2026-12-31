---
created_at: "2026-12-31T17:58:41+08:00"
updated_at: "2026-12-31T23:24:17+08:00"
---

# CH592 Central

By default a Trouble GATT client passively scans for a [CH582M GATT peripheral](../ch582-trouble-gatt/README.md),
then passes a single target through Trouble. The controller initiates
by peer address. This does not exercise controller filter accept list
initiation. The client discovers the service
and characteristic by UUID, reads the little-endian counter, writes the next
value with a response, reads it back and requests disconnection. Three
connections must advance the counter from 0 to 1, 2 and 3.

Use an isolated pair. The identities are fixed test values and the
controller draws connection parameters from a deterministic boot seed.
The fixture uses unencrypted LE 1M, CSA #1, a 30 ms interval and a 2 s
supervision timeout. It advertises no optional LL features. The peer's
PHY request gets an unknown response and the peer logs a PHY update
failure (Host error stage 20) on each link. For LE 1M pairing and encrypted Report mode see
the separate [keyboard client](../ch592-hogp/README.md).
Neither example verifies a 2M Central link.

## Reproduce the run

Use the sibling revisions pinned in [CI](../../.github/workflows/ci.yml).
From the repository root, build both images in their own directories.

```sh
(cd examples/ch582-trouble-gatt && cargo build --locked --release --no-default-features --features short-run)
(cd examples/ch592-central && cargo build --locked --release)
```

Save the peer firmware before flashing. Start nRF Sniffer, reset the
peripheral, follow its test identity, then reset the Central. Reset both
boards for each run. Allow the 30 s peer budget and 60 s Central budget
plus shutdown margin to elapse. A pending initiation has a 6 s limit
and an active termination keeps its LL deadline. Keep probes idle while
the radios run. Read each parked result once and reset. Restore the
peer firmware and verify by read-back.

The [shared controller](../ch58x-common/central.rs) and
[client](../ch58x-common/central_host.rs) also serve the CH573.
The CH592 wrapper uses an up-counter and keeps RX primed until
`respond` transmits the prepared CONNECT_IND. Every packet path,
including ignored advertisements, stops the engine before DMA reuse.

After a submitted CONNECT_IND without observed completion, allow the
frame to finish before stopping. Use ADV_IND end plus 150 µs and 352 µs
of LE 1M airtime as the estimated end. On confirmed idle, consume the
pending request and start the normal connection establishment window.
The first peer response establishes the link. Six misses close it with
`0x3e`. A late, unsubmitted request can retry. A failed stop parks.
The host tests exercise these outcomes with a simulated clock and radio.

## Acceptance

Require `STAGE = 3`, `CENTRAL_STATS[0] = 9` and no failure in slot 9.
Slots 3–8 must read 3, 3, 6, 3, 3, 3 for connections, discoveries,
reads, writes, disconnects and completed cycles. Slots 10–11 must read
2 and 3. LL and Host close reasons in slots 19 and 21 must both be
`0x16`. Check `LINKSTATS[28] = 3` and zero in slots 19–21 and 29–30.
Slot 24 of `CENTRAL_STATS` counts submitted initiations without completion
evidence, separately from confirmed sends (15), late attempts (16) and
radio errors (18). Slot 17 measures time until the backend returned.
For a clean run require three confirmed sends and zeros in 16, 18 and 24.
See the [shared counter map](../ch573-central/README.md#reading-the-result).
On the peer require `STATS[2] = 9`, six reads and three writes in
`HOST_STATS[3..=4]`.

## Board results

The revised firmware passed two paired resets, each with three
connections, six reads, three writes, three confirmed CONNECT_IND
transmissions and three termination ACKs. Each run had four retries in
58 events, with zero late TX, radio errors, unconfirmed initiations,
establishment failures and supervision timeouts. The sniffer captured
two connections on the first reset and all three on the second. All
five showed same-channel ADV_IND to CONNECT_IND gaps of 149–150 µs,
counter writes and read-backs, and acknowledged terminations. The
unconfirmed path has simulation coverage only.

### Earlier image at `5d5aeb8`

Three paired resets used this firmware. The first run completed
two GATT exchanges but only one acknowledged termination. The Central
reported supervision timeout (`0x08`, failure 35) on the second link.
The peer recorded two terminations. The sniffer did not follow that
connection, so the cause of the missing acknowledgement is unresolved.

Both subsequent runs passed all three cycles. Each board counted six
reads and three writes per run. The Central saw three termination
acknowledgements per run, 4 and 8 retransmissions in 58 and 62 events
respectively, and zero late TX, establishment failures or supervision
timeouts. nRF Sniffer captured all six same-channel ADV_IND to
CONNECT_IND pairs with valid CRCs. Three gaps measured 149 µs and
three measured 150 µs. All six traces showed the expected counter
transitions, Write Responses, LL_TERMINATE_IND with reason `0x13`
and an adjacent empty acknowledgement with the expected NESN.
These short runs establish interoperability. The first failure remains
a reliability gap.

## Paired termination audit

The optional `termination-audit` images retain the first responses to
each local termination and the peer's final exchange. Use an isolated
pair and preserve the peer firmware as above.

```sh
(cd examples/ch582-trouble-gatt && cargo build --locked --release --no-default-features --features termination-audit)
(cd examples/ch592-central && cargo build --locked --release --features termination-audit)
```

Reset the 30 s peer first, then the 60 s Central. The Central attempts
20 counter cycles. Only an unpublished establishment failure (`0x3e`)
can retry, up to three retries per cycle. Count these separately in
`LINKSTATS[30]`. No established failure is retried as a new connection.
After both budgets and shutdown margin, read each parked image once and
reset. Require Central `STAGE = 3` and peer `STATS[2] = 9`. Check phase
and failure separately. A parked failure has phase 255. Failure 35 is an
unexpected LL close. Slot 21 can still show the preceding successful
Host close because the RF owner parks before the Host consumes the error.

### Reading the two traces

Use zero-based u32 words. Compare the same completed-cycle index on both
boards. Check admission, GATT counter and termination counts first. An
unpublished attempt has no GATT cycle. If the peer advanced without a
corresponding exchange on the Central, do not assume index alignment.
Clock origins are independent.

- Central `TERM_LOG` has 20 rows of 17 words. Word 0 counts terminate
  sends that returned success and reached the RX window. The next four
  groups of four words retain the **first** four such windows. Each
  records TX return time in µs, `event | channel << 16 | tx_header << 24`,
  time from TX return to RX arm return in µs (all ones if unavailable),
  and `status | rx_header << 8 | air_length << 16`. Status 0 means a
  missed window, 1 bad CRC, 2 good CRC and 3 failed stop. A good CRC
  alone does not prove acknowledgement. Check the NESN and slot 28.
- CH582M `TERM_PEER` has 20 rows of five words. Each retains the last
  kind-3 exchange before `STATS[28]` advances. Read trace time in µs,
  `event | 3 << 16`, `rx_length | rx_header << 8 | channel << 16`,
  RX end time and the response header in the low byte of the last word.
  Bits 8 and 9 indicate a good received CRC and local TX completion.
  An unfinished row can hold an ordinary exchange. Require matching
  event, channel and terminate header on a completed row.

### Failure observations

Three paired resets on 2026-12-31 used the same Central and peer release
ELFs (SHA-256 prefixes `2bd996def50b` and `366c23b951ba`). Each run ended
with failure 35, LL reason `0x08` after the last successful read-back.

| Run | GATT cycles | Establishment failures | Central ACKs / peer terminations | Last event / channel | First Central RX status |
| --- | ---: | ---: | ---: | --- | --- |
| A | 19 | 4 | 18 / 19 | 17 / 13 | Missed |
| B | 16 | 2 | 15 / 16 | 18 / 3 | Bad CRC, header bits `0x09`, length 0 |
| C | 19 | 4 | 18 / 19 | 17 / 13 | Missed |

All three final rows match on the two-byte terminate with header
`0x0f` (SN 1). The peer reported `0x309` in the last word, including
response header `0x09` (NESN 0), and closed with `0x13`. The Central
armed RX 37 µs after TX return. In B it rejected a CRC-failed packet
whose observed header and length fit the expected empty ACK. Corrupt
bits cannot authenticate the packet. In A and C it obtained no packet.
CH592 recorded zero late sends, TX errors, RX arm errors and invalid
PDUs in all three runs. The CH582M peer recorded 15, 28 and 19 invalid
PDUs (`STATS[9]`) in runs A, B and C respectively.
The succeeding three recorded windows were misses in all three runs.
The Central counted 66 terminate windows on each failed link.

This explains the timeout at the LL boundary. The peer closes after
sending the ACK. If the Central misses that response, retries encounter
a closed peer. Supervision starts from the last valid RX, earlier than
the terminate timer, so it expires first. In contrast, cycle 8 of B saw
a valid packet with stale NESN, a miss and finally a valid ACK at event
20 on channel 25. The peer's final row matched that third attempt.
Two offline regressions check retry ownership and supervision expiry.

These are paired controller observations. No sniffer was available for
these runs. The cause of RF loss and the exact failure at `5d5aeb8`
remain unknown. The investigation does not establish reliable shutdown.
Before enabling bounded establishment retries, three exploratory boots
stopped on `0x3e` after 0, 7 and 0 completed cycles.

### Audit image memory

| Board | `_ebss` | Gap / floor (B) | Emitted / disassembled (B) | Painted peak / unused (B) |
| --- | --- | --- | --- | --- |
| CH592 | `0x20003f84` | 10,364 / 6,144 | 3,088 / 3,088 | 3,084 / 7,280 |
| CH582M | `0x20003ab8` | 17,736 / 14,500 | 10,400 / 10,400 | 9,936 / 7,800 |

The direct estimates use `-Zemit-stack-sizes` and release prologues.
The CH592 budget totals 3,348 B within the 10,364 B gap. It includes
the 3,088 B task poll, 128 B for executor entry and 132 B for one
timer interrupt. The `TMR0` assembly stub saves the return address in
4 B on the stack before calling the 128 B Rust handler path.
The peer path starts at main. The paint excludes earlier startup frames.

## CH592 stack audit

The earlier single-link release and audit builds had `_ebss = 0x20003a2c` and a gap of
11,732 B to `0x20006800`. The linker requires 6,144 B. With
`-Zemit-stack-sizes`, the longest observed direct path from a task
poll was 3,056 B in the controller. Disassembled prologues gave the
same estimate. Adding 128 B for executor entry and 132 B for one
timer interrupt including the assembly stub gives 3,316 B.
These estimates exclude any unobserved indirect paths. Stack paint
from board initialization inside the Embassy task measured 3,052 B,
leaving 8,680 B. Earlier startup frames precede the paint.

## Concurrent 1P+1C

The opt-in `cp` image fits the **26 KiB static budget** with the existing
6 KiB link assertion. It has no board result or measured watermark.
The [RF task](src/cp.rs) accepts one inbound Peripheral connection first.
The Central then scans in scheduled gaps, connects to the CH582M peer
and waits for a matching inbound GATT write event before running one
counter exchange.
Both links use LE 1M without security. The test covers one connection
order and a three-attribute server. It omits the CH585 UART service,
second inbound acceptor, notification fan-out and trace ring.

[Advertising](src/advertise.rs) draws one 0–10 ms advDelay per event.
All enabled primary channels share the next deadline, measured from
the event start. The host tests exercise this path across timer wrap,
including both delay limits, failed stops and a successful connection
after advertising faults.

### Memory layout

The earlier sizing port of `ch585-trouble-gatt` substituted a clock sample
for CH585 initiation timing. Its 18,244 B static footprint left 8,380 B.
The 15,296 B `main` frame alone exceeded that gap by 6,916 B. With a
6,896 B `cp_loop` frame the direct path reached 28,048 B from metadata
and 28,064 B from disassembly. That image must never be flashed.

The new build uses the [CH592 initiation path](src/initiate.rs) with an
absolute scan deadline. One RF owner reuses the 804 B DMA allocation for
advertising, scanning and both links. Before each initiating RX window it
rebuilds CONNECT_IND in the shared TX buffer, since the last data event
may have overwritten it. A failed stop parks the owner.

- `SoftRunner` and the two-slot `LinkTable` initialize in place in static
  cells. Their allocations including cell overhead are 4,416 and 3,176 B.
  Separate non-inlined functions build the Host and each link.
- Embassy holds the seven futures in static task pools. Control, RX, TX,
  client, server and controller polls each return to the executor.
  The main task initializes the system and then stays pending.
- Trouble shares four 128 B packets (520 B with bookkeeping). Connection
  event and L2CAP RX/TX queues each have depth one. Prepare/Execute Write
  stays enabled with **128 B per connection** instead of 512 B, saving
  768 B across two connections. The test value is four bytes. The one
  shared HCI credit admits up to 124 payload bytes plus the ACL header.

### Reproduce the host audit

Use Rust 1.95.0, the [CI sibling revisions](../../FAMILIES.md#ch592-builds),
Python 3.10+ and LLVM 23 tools on PATH. The metadata build also needs
`rust-src`. Run the library test from the repository root, then build in
the example directory so Cargo reads the target and depth settings.

```sh
cargo test --locked --lib --features ch592,controller,dual-link,small-ram-highcode,ll-packet-128
cd examples/ch592-central
elf=riscv32imac-unknown-none-elf/release/ch592-central
cargo build --locked --release --no-default-features --features cp
python3 tools/stack.py "target/$elf" --release-only
RUSTC_BOOTSTRAP=1 RUSTFLAGS="-Zemit-stack-sizes" cargo build --locked --release \
  --no-default-features --features cp --target-dir target/audit
python3 tools/stack.py "target/audit/$elf"
```

Both builds use size optimization and LTO. The audit build rebuilds
`core` and has 72 B less RAM-resident memory code. The linker places
the initial SP at `0x20006800`. All sizes below are bytes.

| ELF | `_ebss` | Static including RAM code | Gap | Main path | Longest task path | TMR0 | Sum |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Release, disassembly | `0x20004f90` | 20,368 | 6,256 | 128 | 2,736 | 132 | 2,996 |
| Audit, metadata and disassembly | `0x20004f48` | 20,296 | 6,328 | 112 | 2,736 | 116 | 2,964 |

The audit prologues subtract `0x10` for `main`, `0x270` for the main task
poll and `0x3f0` for the controller poll replacing `cp_loop`. The two
initializers use `0x570` (`init_soft`) and `0x4f0` (`init_stack`) in
separate calls. The longest initialization path is 2,512 B. The
controller's 1,008 B frame plus dispatch, reset, address selection,
random generation and copy helpers reaches 2,736 B.

[The audit script](tools/stack.py) follows symbolized calls and tail jumps.
It adds the largest of the seven poll paths to the longest direct path
from main and one timer interrupt, including its 4 B assembly stub.
This conservatively includes some mutually exclusive failure paths.
The sum is an estimate. Other indirect calls, hardware context saves,
nested interrupts and pre-main startup are outside the model.
The release has 3,260 B beyond this estimate and only 112 B beyond the
[linker floor](ram-mem.x). A temporary 6,400 B assertion rejected the
release. Repeat both checks after any toolchain or profile change.

### Deferred board check

1. Once the boards are available, save the existing firmware and use an
   isolated CH592, a plain CH582M GATT peer built as above, and a separate
   Central such as Linux BlueZ. Use the audited revision's ordinary
   `cp` release. Record the ELF hash, symbols and initial peer value zero.
2. Reset the CH592, connect to `wch592p` and discover service `FFF0`
   and characteristic `FFF1`. Keep that link up. Start the CH582M
   advertiser and repeatedly write a four-byte counter with response
   to `FFF1` until the CH592 closes. Capture both links to confirm
   overlap and check ADV_IND to CONNECT_IND timing near 150 µs.
   While the outbound connection is live, require a successful
   write-with-response result from the client on that same inbound
   connection or a captured `ATT_WRITE_REQ` for the four-byte value
   followed by its `ATT_WRITE_RSP`. Align timestamps with the outbound
   connection and termination. Reject runs without this evidence.
3. Allow the 60 s budget to elapse before reading results. Require
   `STAGE = 3`, `CENTRAL_STATS[0] = 9`, `CENTRAL_STATS[9] = 0` and
   `CP_WRITES > 0`. Check all of the following on the same run.

   - `CP_WRITES` counts phase-4 `GattEvent::Write` events for the inbound
     `FFF1` value handle that decode as `u32` and pass through the Host
     reply path. Trouble groups Write Request, Write Command and pending
     Execute Write here. The count alone cannot establish the ATT opcode,
     peer receipt of a response or a monotonically increasing value.
   - For the outbound cycle, require `CENTRAL_STATS[3..=8]` equal to
     1, 1, 2, 1, 1, 1 and slots 10–11 equal to 0, 1. Require one
     confirmed initiation (15), zeros in 16, 18 and 24, and Host close
     reason `0x16` in 21. The server checks its own local close reason.
   - Read `CP_ADV_STATS` as three 32-bit words. Require zero in slot 0
     (late ADV_IND or SCAN_RSP), 1 (other TX errors) and 2 (SCAN_RSP
     submitted without completion evidence). Any nonzero count blocks
     success with failure 60 even after both links close normally.
   - Require `LINKSTATS[28] = 2` for termination ACKs and zeros in
     19–21 (late TX, TX error, RX arm error) and 29–30 (supervision,
     establishment failure). This 40-word array excludes LL slot 62.
     Inspect both traces for missed events and both local terminations.

   Failure 30 indicates a failed stop, 51 early inbound close, 52 reset
   with a live link, 53 initiation timeout, 54 or 57 overrun, 55–56 link
   exit and 58–59 scheduler failure.
4. Read the [stack paint](../ch592-common/startup.rs) from `_ebss`
   upwards. The untouched prefix of `0x5aa55aa5` words is the remaining
   margin. Subtract that margin from the gap for the observed peak.
   Require intact paint at the bottom and a peak below 6,144 B.
   Painting starts in the main task before HAL initialization, so
   earlier startup is excluded. Repeat paired resets and record the
   highest peak, then restore and verify the original firmware.
