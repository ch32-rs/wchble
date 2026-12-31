---
created_at: "2026-12-31T17:58:41+08:00"
updated_at: "2027-01-01T00:04:35+08:00"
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
PDUs in all three runs. The CH582M peer's shared `STATS[9]` counter was
15, 28 and 19 in runs A, B and C. It combines ignored advertising
receptions, connection-request parse errors and invalid PDUs. The
snapshots cannot separate them.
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

The opt-in `cp` release served Linux BlueZ while acting as a GATT client
of a CH582M counter. Both links acknowledged local termination in the
[paired resets](#paired-resets). Scheduling skips and retries occurred.
The [RF task](src/cp.rs) accepts one inbound Peripheral connection first.
After accepting the first valid four-byte inbound write, the Central
scans in scheduled gaps, connects to the CH582M peer
and waits for a second matching inbound write while connected before
running one counter exchange.
Both links use LE 1M without security. The test covers one connection
order and a three-attribute server. It omits the CH585 UART service,
second inbound acceptor, notification fan-out and trace ring.

[Advertising](src/advertise.rs) draws one 0–10 ms advDelay per event.
All enabled primary channels share the next deadline, measured from
the event start. The host tests exercise this path across timer wrap,
including both delay limits, failed stops and a successful connection
after advertising faults.

### Dispatch and handover

The earlier board trial lost the inbound link during discovery. Another
attempt reached both links and stopped at failure 54. In two diagnostic
builds the outbound event finished 61 and 67 µs past the ticket bound.
The table detected the overrun after the engine returned. The RF owner
parks on that error. These samples establish a missed scheduler budget.
They do not isolate the RF cause of every lost packet.

The server now handles discovery before starting the scan. On the first
matching write it spawns the client once, then continues polling the same
inbound connection. In the CH592 dual-link [role wrapper](../../src/ll/link/cp.rs),
the inbound reservation opens 500 µs before the widened RX start. This
allows channel and access address setup before the 100 µs RX arming lead.
The extra 1,800 µs at the end allows more than one exchange in an event.
Both roles require 300 µs of preparation time at dispatch. The RF task
passes a finish time 300 µs before the link ticket ends so teardown and
Host processing can finish. The scheduler still checks the actual idle
time against the original deadline. The 500, 300 and 1,800 µs values
are fixture margins. They do not set the on-air interframe space.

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
| Release, disassembly | `0x20004f98` | 20,376 | 6,248 | 128 | 2,736 | 132 | 2,996 |
| Audit, metadata and disassembly | `0x20004f50` | 20,304 | 6,320 | 112 | 2,736 | 116 | 2,964 |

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
The release has 3,252 B beyond this estimate and only 104 B beyond the
[linker floor](ram-mem.x). An earlier release with a 6,256 B gap failed
a temporary 6,400 B assertion. Repeat both checks after any toolchain or profile change.

### Paired resets

Build the ordinary release and the CH582M `short-run` peer as above.
Use an isolated pair and back up the peer first. The SHA-256 prefixes of
the programmed release ELFs were `3f9bd8add6d8` (CH592) and
`cd0c49cc0268` (CH582M). Record the parked symbols with `llvm-nm -S`.
The CH592 image placed `CP_WRITES`, `STAGE`, `CP_ADV_STATS`,
`CENTRAL_STATS` and `LINKSTATS` at `0x20003b64`, `0x20003b68`,
`0x20003b6c`, `0x20003bdc` and `0x20003d58` respectively.

1. Start a Linux Bluetooth monitor capture before reset. Reset CH592
   with the plain CH582M GATT fixture parked. Use a separate
   Linux BlueZ Central to connect to `wch592p`, discover service `FFF0`
   and find its writable `FFF1`. Keep this connection open.
2. Send a four-byte little-endian counter starting at one using ATT
   Write Request. Start the CH582M advertiser after the first response.
   Increment and repeat on the same connection, with one outstanding
   request and 115 ms between a response and the next write. Keep the
   peer's initial value zero. A final in-flight write can lose its reply
   when the board closes. Count only matched request/response pairs.
3. Let both finite runs park before a single read per board. The peer
   runs for 30 s and CH592 has a 60 s budget. Require CH592 `STAGE=3`,
   `CENTRAL_STATS[0]=9` and failure slot 9 zero. Require the CH582M
   `STATS[2]=9` and verify its original code after restoration.

The Linux HCI monitor followed the same inbound connection from service
discovery through remote close. Decode the ATT handle from discovery
each time. Check successive `0x12` requests and `0x13` responses on
that connection. Keep captures and unfiltered snapshots local.

| Reset | Inbound responses | Phase-4 writes | Responses proved during overlap (at least) | ACKs | Late TX | Skipped slots | Peak / free (B) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| A | 37 | 8 | 7 | 2 | 1 | 30 | 2,692 / 3,556 |
| B | 40 | 8 | 7 | 2 | 1 | 32 | 2,692 / 3,556 |
| C | 38 | 9 | 8 | 2 | 1 | 41 | 2,692 / 3,556 |
| D | 16 | 5 | 4 | 2 | 0 | 24 | 2,692 / 3,556 |
| E | 20 | 5 | 4 | 2 | 1 | 27 | 2,692 / 3,556 |
| F | 20 | 3 | 2 | 2 | 0 | 12 | 2,692 / 3,556 |

A–C waited 15 ms after each response. D–F waited 115 ms. The six resets used one
release. All reached phase 9. **D and F passed the zero-late gate.**
The other four runs each recorded one late TX in the shared counter.
The snapshots do not identify the role or packet that was late.
Even the two passing runs had retransmissions (36 and 18) and skipped
slots. Both had zero advertising errors, one confirmed CONNECT_IND,
zero initiation errors and zero LL errors in slots 19–21 and 29–30.
This is a finite functional check. Sustained service and other link
orders remain open.

#### Overlap and termination evidence

The client issued only Write Requests on the discovered value handle.
The HCI monitor showed successive four-byte
values. On D it captured complete pairs
1–16 with responses to 12–15 at 12.073–12.804 s relative to capture
start. Request 17 was still outstanding at disconnect. On F it captured
complete pairs 1–20, including responses to 18 and 19.

The [server](src/cp.rs) counts a matching inbound write only when
`CENTRAL_STATS[0]` was 4 before the reply and the Host reply path ran.
That phase starts after the outbound connection reaches the Host.
The [client](../ch58x-common/central_host.rs) cannot progress to discovery
until the first such write. It then discovers, reads zero, writes one,
reads one and closes the outbound link. The server sees phase 6 only
after the outbound close and its own inbound local close. Trouble also
delivers Write Commands and queued writes here. The board count alone
does not identify the opcode or prove a response reached Linux.

With one request in flight and a continuous run of responses, the next
request proves receipt of the previous response. Thus the first four
of the last five matching writes on D and the first two of the last
three on F have independent response evidence even if the very last
reply raced termination. The lower bound uses the ordering on this
one link and the outbound read-back. It does not require synchronized
host and controller clocks.

For both D and F, `CENTRAL_STATS[3..=8]` read 1, 1, 2, 1, 1, 1 and
slots 10–11 read 0, 1. CH582M confirmed one connection, two reads,
one write, final value one and one disconnect. Its optional PHY update
failed at Host stage 20, as in the single-link test. The fixture uses LE 1M.
After accepting an outbound Host close of `0x16` (slot 21),
the server checks its own local `0x16`. The CP error slot 19 stays
zero on success. The table removes each locally closed link once.
`LINKSTATS[28]=2` confirms both LL termination ACKs on CH592. Linux
recorded remote close `0x13` and CH582M recorded one ACK completion
and remote close `0x13`. Both boards recorded zero supervision losses.

Require three zero words in `CP_ADV_STATS` on CH592. Require `CENTRAL_STATS[15]=1` and
zeros at 16, 18 and 24. Require zero LL slots 19–21 and 29–30.
A late send on either CH592 role disqualifies a clean sample.
The shared counters cover both links and slot 62 lies beyond this array.

These captures combine Linux HCI/ATT and paired controller snapshots.
Independent air captures of the two terminations and the ADV_IND to
CONNECT_IND spacing remain open. The measured 504 µs initiation return
latency on D and F includes CONNECT_IND transmission.

#### Stack paint

Each CH592 reset parked at stage 3 with the same 3,556 B untouched
prefix of `0x5aa55aa5` from `_ebss`, giving a peak of 2,692 B in
the 6,248 B gap. This is 3,452 B below the 6,144 B floor. The
[paint loop](../ch592-common/startup.rs) runs before HAL initialization
and excludes preceding startup. CH582M peaked at 9,936 B in its
18,136 B gap, leaving 8,200 B. Repeat the paired check after changing
the task layout, packet pool, interval or toolchain.
