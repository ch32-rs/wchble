---
created_at: "2026-12-31T17:58:41+08:00"
updated_at: "2026-12-31T18:22:05+08:00"
---

# CH592 single-link Central

A Trouble GATT client passively scans for a [CH582M GATT peripheral](../ch582-trouble-gatt/README.md),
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
failure (Host error stage 20) on each link. No secure Central, 2M data
link or HOGP client coverage is implied.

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

## CH592 stack audit

The release and audit builds had `_ebss = 0x20003a2c` and a gap of
11,732 B to `0x20006800`. The linker requires 6,144 B. With
`-Zemit-stack-sizes`, the longest observed direct path from a task
poll was 3,056 B in the controller. Disassembled prologues gave the
same estimate. The executor entry path and timer ISR each account
for another 128 B when budgeting across indirect calls and interrupts.
These estimates exclude any unobserved indirect paths. Stack paint
from board initialization inside the Embassy task measured 3,052 B,
leaving 8,680 B. Earlier startup frames precede the paint.

## Concurrent 1P+1C

The tested port is **SRAM-limited**. The result applies to the
current allocation strategy. A different initialization and packet
pool design could change the outcome.

For a sizing-only build, copy `ch585-trouble-gatt`, select the CH592
HAL and backend types, use this example's queue depths of one and
RAM copy sections, and build `--release --features cp` with size
optimization and LTO. Keep the four 128-byte Trouble buffers and
queued writes. Select `ch592,controller,dual-link,small-ram-highcode,ll-packet-128`
on wchble. For linking only, substitute `respond` and a clock sample
for the CH585-specific `initiate_tx`. This substitution does not
implement CH592 initiation timing. Do not flash the sizing build.

The isolated ELF placed `_ebss` at `0x20004744` (18,244 B static),
leaving 8,380 B. The 15,296 B `main` frame alone exceeded that by
6,916 B. Both stack-size metadata and the split stack decrement in
the disassembly confirmed the frame. A link assertion requiring that
frame failed. The estimated direct path through `cp_loop` (6,896 B
frame) reached 28,048 B including `main` with emitted metadata and
28,064 B from disassembly. Concurrent operation remains
disabled and has no board or watermark result.
