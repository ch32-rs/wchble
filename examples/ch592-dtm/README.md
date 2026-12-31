---
created_at: "2026-12-31T17:48:56+08:00"
updated_at: "2026-12-31T18:23:16+08:00"
---

# CH592 Direct Test Mode

Run a ten-second in-process HCI test with a [CH582M peer](../ch582-dtm).
Both boards use the [same fixture](../ch58x-common/dtm.rs), HCI RF
channel 19 (2440 MHz, BLE channel 17), a 37-byte PRBS9 payload and
whitening disabled. The TX loop delays 150 µs after each completion.
The example covers packet exchange and Test End accounting. It has no
external H4 interface and provides no RF conformance measurement.

## Run a pair

Use the sibling revisions in [CI](../../.github/workflows/ci.yml).
In this directory choose exactly one role and PHY. Default is 1M RX.

```sh
cargo build --locked --release
cargo build --locked --release --no-default-features --features role-tx,phy-1m
cargo build --locked --release --no-default-features --features role-rx,phy-2m
cargo build --locked --release --no-default-features --features role-tx,phy-2m
```

Build the peer in its own directory with the opposite role and matching
PHY. Save the original peer firmware before flashing and verify its
restoration by read-back afterward. Reset RX just before TX. Wait for
both budgets plus shutdown margin, read each parked image once, then
reset. Never halt either live radio.

Require `STATS[2] = 3` on both boards, nonzero TX and good RX counts,
and receiver Test End equal to good RX. The fixture uses HCI
`0x201D/0x201E` for 1M, `0x2033/0x2034` for 2M and `0x201F` to finish.
Test End returns zero for TX. Word 3 gives elapsed µs, 5 the role
(1 RX, 2 TX), 6 the PHY, and 7–8 the RF and BLE channels. Words 9–11
count TX, good RX and CRC errors. Words 12–16 hold arm errors, command
failures, Test End count, stop failures and last command status.

## Board results

| PHY | Transmitter | TX completed | Receiver | CRC OK | CRC errors | RX Test End |
| --- | --- | ---: | --- | ---: | ---: | ---: |
| 1M | CH582M | 13,844 | CH592 | 12,309 | 45 | 12,309 |
| 1M | CH592 | 14,030 | CH582M | 12,206 | 46 | 12,206 |
| 2M | CH582M | 18,528 | CH592 | 15,704 | 39 | 15,704 |
| 2M | CH592 | 18,864 | CH582M | 16,244 | 38 | 16,244 |

These reruns used CH592 stack audit images. Both boards parked without
arm, command or stop errors. The receiver counts CRC-valid completions
without checking PRBS9 contents. The host regression injects good, bad
and missing completions into the same counting path and checks both
the diagnostic slots and the HCI Test End response. The windows
start separately, so TX and RX totals include different time intervals.
All four CH592 audit images linked with `_ebss = 0x20001d04` and a
19,196 B gap to `0x20006800`. The linker requires 6,144 B. The
`-Zemit-stack-sizes` direct call estimate was 5,344 B and disassembly
gave 5,360 B. Stack paint measured 4,136 B on RX and 4,144 B on TX,
leaving 15,060 B and 15,052 B respectively on both PHYs.
