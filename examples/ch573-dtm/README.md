# CH573 Direct Test Mode on LE 1M

This ten-second fixture drives the SoftRunner HCI transport in process.
It pairs with [ch582-dtm](../ch582-dtm/src/main.rs) on HCI RF channel 19
(BLE channel 17, 2440 MHz). Both use a 37-byte PRBS9 payload, the DTM
access address and CRC seed, and whitening disabled to match the WCH EVT
fixture. The transmitter waits 150 µs after each packet. The test covers
interoperability between these fixtures. It does not establish RF
conformance or provide an external H4 transport.

## Build and run

Use the sibling HAL and chip data revisions in [CI](../../.github/workflows/ci.yml).
From the repository root, build one pair at a time. Changing roles replaces
the previous release binary in each project's target directory.

**CH573 receives from CH582**

```sh
(cd examples/ch573-dtm && cargo build --release --locked)
(cd examples/ch582-dtm && cargo build --release --no-default-features --features role-tx,phy-1m)
```

**CH573 transmits to CH582**

```sh
(cd examples/ch582-dtm && cargo build --release --no-default-features --features role-rx,phy-1m)
(cd examples/ch573-dtm && cargo build --release --locked --features role-tx)
```

Verify each target before flashing. Flash the receiver first and then the
transmitter. For a measured run reset the receiver and immediately reset
the transmitter. Leave the probes idle until both have finished. After
at least 11 seconds read the 24 little-endian 32-bit words at `STATS` on
each board. Locate each symbol in its own ELF, including after changing roles.

The CH573 release selects `small-ram` and `hci-packet-128`. Two 272-byte
buffers occupy the top of DMA-accessible SRAM. The linker checks placement
and requires at least 4,352 bytes between static storage and the buffers.
The measured link-time stack allocations were 13,332 bytes for RX and
12,340 bytes for TX out of 18 KiB. Runtime peak usage remains unmeasured.

## HCI and counters

Before starting, CH573 checks that Enhanced Receiver Test (`0x2033`)
rejects 2M and Coded and Enhanced Transmitter Test (`0x2034`) rejects 2M
and both Coded selectors. Each command must return `0x11` and leave DTM
inactive. The example then runs LE Receiver Test (`0x201d`) or LE
Transmitter Test (`0x201e`) and LE Test End (`0x201f`). The RF owner
acknowledges the stop only after the radio confirms idle.

| Word | Meaning |
| --- | --- |
| 0–2 | Magic `0x44544d31`, version 1, stage (1 initialization, 2 running, 3 done) |
| 3–4 | Elapsed µs and configured seconds |
| 5–8 | Role (1 RX, 2 TX), PHY (1), RF channel (19), BLE channel (17) |
| 9–11 | Completed TX packets, CRC-valid RX packets, RX CRC errors |
| 12–13 | Radio arm or TX errors, HCI failures |
| 14 | Test End packet count, equal to word 10 on RX and zero on TX |
| 15–16 | Stop failures and last HCI status |
| 17–18 | CH573 only. Rejected PHY commands (expect 5) and CRC-valid frames differing from the expected header, length or PRBS9 bytes (expect 0) |

CH573 failure stages are `0x10` for initialization, `0x11` for an unconfirmed
stop and `0x12` for a command or Test End mismatch. Stage 3 indicates test
completion. For a positive run also require nonzero TX and RX counts and
inspect the error counters. A receiver without a transmitter can legitimately
return zero. The two boards have independent start times and receive windows,
so the difference between TX and RX counts is not a packet error rate.

## Board results, 2026-12-31

Three consecutive runs per direction used the settings above. The TX count
comes from the transmitter's word 9. The three RX columns come from the receiver.

| Direction | Run | TX completed | RX CRC-valid | RX Test End | RX CRC errors |
| --- | ---: | ---: | ---: | ---: | ---: |
| CH573 → CH582 | 1 | 15,468 | 13,566 | 13,566 | 53 |
| CH573 → CH582 | 2 | 15,468 | 13,594 | 13,594 | 46 |
| CH573 → CH582 | 3 | 15,468 | 13,610 | 13,610 | 43 |
| CH582 → CH573 | 1 | 13,907 | 11,676 | 11,676 | 157 |
| CH582 → CH573 | 2 | 13,907 | 11,187 | 11,187 | 290 |
| CH582 → CH573 | 3 | 13,907 | 11,157 | 11,157 | 314 |

TX Test End was zero on both chips. Both boards finished with zero arm,
command and stop errors. CH573 rejected all five unsupported PHY requests
on each boot. All 34,020 CRC-valid packets received by CH573 in these
three runs matched the reference frame.

Resetting CH573 alone with CH582 parked gave zero RX packets, zero CRC
errors and Test End zero. A subsequent paired run completed 13,907 TX
packets and returned 11,105 at CH573 Test End with 305 CRC errors and
zero reference mismatches.
