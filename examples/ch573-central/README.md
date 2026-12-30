# CH573 single-link Central

This example runs a Trouble GATT client on a CH573 with 18 KiB of SRAM.
It uses the [CH582 GATT peripheral](../ch582-trouble-gatt/README.md)
with its default features disabled. Both identities are fixed test values.
Use an isolated pair of boards, since another copy of the peer could match
the same filter.

## Reproduce the run

Use the sibling HAL, chip data and Trouble revisions pinned in
[CI](../../.github/workflows/ci.yml). From the repository root, build
each image in its own directory so Cargo picks up the target and queue sizes.

```sh
(cd examples/ch582-trouble-gatt && cargo build --locked --release --no-default-features)
(cd examples/ch573-central && cargo build --locked --release)
```

1. Identify the two chips before flashing the corresponding release images.
   Probe enumeration can change when another device is plugged in.
2. Start nRF Sniffer following the peripheral's random-static identity.
   Reset the CH582 first, then reset the CH573 while the peer is advertising.
   Keep both probes idle during RF activity.
3. Let the Central complete three cycles. For a new run reset **both** boards.
   Resetting just the Central leaves the peer's value at three.

Each cycle passively scans for the peer's connectable advertisement, stops
scanning and initiates through a one-entry filter accept list. The client
discovers the vendor service and characteristic by UUID on every connection.
It reads the previous little-endian `u32`, writes the next value with a
response, checks the read-back and requests disconnection. The three expected
transitions are 0 → 1, 1 → 2 and 2 → 3. A run has a 60 s budget with a
6 s limit on each pending initiation. An in-progress link termination keeps
its LL deadline.

## Controller and memory

The RF task scans channels 37–39 in windows of up to 15 ms. It prepares
`CONNECT_IND` before arming RX, timestamps RX completion from SRAM, then
schedules `tx_basic` at that timestamp plus 120 µs to allow for TX startup.
The shared [Central link](../../src/ll/link/central.rs) drives data-channel
TX and RX at a 30 ms connection interval with zero latency and a 2 s
supervision timeout. The task advances the event counter once per served
event. An unconfirmed RF stop parks the example without reusing DMA.

The build selects `small-ram`, 128-byte HCI packets, one connection, one
L2CAP channel, two 27-byte Host buffers and one entry per queue. The linker
reserves 816 bytes at the top of the DMA-accessible region for 804 bytes of
aligned buffers. It rejects less than 4,352 bytes between static allocations
and DMA. The tested release left 5,080 bytes for the stack. This is a
link-time allocation. Runtime peak stack usage remains unmeasured.

## Reading the result

Read the exported arrays as little-endian 32-bit words using the addresses
from the matching ELF. Indices start at zero.

| `CENTRAL_STATS` | Meaning |
| --- | --- |
| 0 | Phase. 1 boot, 2 scan, 3 initiate, 4 GATT, 5 final stop, 9 pass, 255 failure |
| 1–2 | Host advertising reports and matching reports |
| 3–8 | Connections, discoveries, verified reads, writes, disconnects and completed cycles. Expect 3, 3, 6, 3, 3, 3 |
| 9 | Failure code, zero on success |
| 10–11 | Last initial read and read-back. Expect 2 and 3 |
| 12–16 | Queued reports, initiations prepared, TX attempts, successful initiations and late initiations |
| 17–18 | Last RX end to TX completion in µs (includes airtime), and radio errors |
| 19–21 | LL close reason, skipped events and Host disconnect reason. Both reasons should be `0x16` |
| 22–23 | Panic line and column |

Failure codes 10–15 cover Host setup and disconnection, 21–28 cover GATT,
30 means RF stop failed, 31–32 cover initiation setup, 33 means the run
budget expired, 34 means failure reporting failed, 35 means unexpected
link closure and 36 means missing termination acknowledgements. Codes
101–103 indicate a Host runner exited. Code 255 indicates a panic.

`LINKSTATS` exposes the first 40 shared link counters. Check slots 19–21
for late TX, TX errors and RX arm errors, 25 for retransmissions, 28 for
three acknowledged terminations and 29–30 for supervision and establishment
failures. Phase 9 requires a confirmed radio stop, all three termination
acknowledgements and three local disconnect events at the Host.

## Board verification, 2026-12-31

Five consecutive paired resets passed all 15 connections, including ten
reconnects without resetting either board. Both boards counted 30 reads
and 15 writes in total. The Central counted 15 termination acknowledgements,
18 retransmissions across 288 connection events, zero late TX and zero
establishment or supervision failures.

nRF Sniffer captured all 15 `ADV_IND` to `CONNECT_IND` exchanges on the same
channel within each pair. The gaps were 150 µs eleven times and 151 µs four
times. Each connection showed ATT discovery, read, write request and response,
read-back and `LL_TERMINATE_IND` with reason `0x13`. The application counts
above exclude retransmitted packets.

The CH582 requests a PHY update on each connection. The CH573 replies
`LL_UNKNOWN_RSP` for `LL_PHY_REQ` and stays on LE 1M. The peer therefore
records three PHY update failures per run (`HOST_STATS[7] = 3`, last error
stage 20). GATT continues normally.

Coverage is limited to short, unencrypted LE 1M runs with CSA #1 and a
single fixture. Access addresses are validated and redrawn each connection
from a deterministic test generator. DLE, pairing, privacy, concurrent roles
and long Central holds remain outside this test.
