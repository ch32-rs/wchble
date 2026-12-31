---
created_at: "2026-12-31T23:09:57+08:00"
updated_at: "2026-12-31T23:24:57+08:00"
---

# CH592 Central keyboard client

This finite test pairs with a [CH582M keyboard](../ch582-hid-keyboard/)
and uses encrypted GATT in Report mode. The [CH592 keyboard](../ch592-hid-keyboard/)
exercises the opposite role. Use an isolated pair. The peer generates
test keystrokes and both addresses are fixed fixture values. The address
check is no substitute for authentication.

## Build and run

Use the [pinned sibling dependencies](../../FAMILIES.md#ch592-builds).
Run the following commands from the repository root.

```sh
(cd examples/ch592-hogp && cargo build --locked --release)
(cd examples/ch582-hid-keyboard && cargo build --locked --release --no-default-features --features volatile-peer)
```

The keyboard option skips persistent bond and client ATT loads and saves,
disables bonding, and disconnects unexpected addresses before serving HID.
It uses separate Host polls to keep the GATT application frame off the
pairing path. The Central uses thin LTO, `p256-min`, the CH592 AES adapter
and the [same ADC seeding routine](../ch592-common/entropy.rs) as the
secure Peripheral. Legacy pairing is disabled. Just Works gives no MITM
protection.

Reset the keyboard first, then the Central within a second. The Central
scans passively for the keyboard and initiates by address on LE 1M with a
30 ms connection interval and 4 s supervision timeout. Only unpublished
establishment failures (`0x3e`) allow up to three retries. A 20 s deadline
covers the security request and HID operations after GATT client setup.

Allow both radio budgets to expire (30 s keyboard, 60 s Central). Never
inspect a running radio through SWD. After parking, take one snapshot
per board and reset. Require Central `STAGE=3`, `CENTRAL_STATS[0]=9`,
one completed cycle in slot 8, no failure in slot 9, LL and HCI reasons
`0x16` in slots 19 and 21, one ACK in `LINKSTATS[28]` and no supervision
loss in slot 29. The keyboard ends at `STATS[2]=9`.

## What the client verifies

The client requests security and waits for both non-bonding pairing
completion and encryption before HID discovery. It checks the connection
security level again after the last notification. It discovers service
`0x1812`, compares HID Information and all 63 bytes of the
[fixture Report Map](../ch58x-common/keyboard_map.rs), and checks Protocol
Mode 1. Report Reference descriptors identify the input and output
characteristics. The client writes LED mask 2 and reads it back, registers
a listener before enabling notifications, and checks the input handle
and all eight bytes of each report for usages 4, 0, 5, 0 in order.

| Central counters | Meaning |
| --- | --- |
| `CENTRAL_STATS[4..=6]` | One discovery, four characteristic reads and one output write. Descriptor reads and the CCCD write are separate. |
| `CLIENT_STATS[2..=7]` | Encryption request and response, key request and reply, start request and response |
| `CLIENT_STATS[8..=12]` | Encrypted TX, encrypted RX, active, MIC failures, security errors |
| `CLIENT_STATS[16..=19]` | Pairing complete, encrypted event, map length, map FNV-1a checksum |
| `CLIENT_STATS[20..=25]` | Input and output handles, CCCD success, notifications, presses, releases |
| `CLIENT_STATS[31]` | Operation failure code. See [the client](src/keyboard.rs) and `CENTRAL_STATS[9]`. |

## Board results

The release images used the pinned Rust 1.95.0 build. The first 12 hex
digits of SHA-256 over the flat binaries were `d9778976b910` (Central) and
`af11485dd92f` (keyboard). Raising the keyboard link floor for this option
produced the identical flat binary.

On three resets of both boards the client recorded one non-bonding
pairing, one encryption event, one HID discovery, four characteristic
reads and one LED write per run. The map checksum was 3329994028. Input
and output handles were 29 and 33. Each run delivered two presses and
two releases. The keyboard counted one subscription edge, four reports,
one LED write with value 2, one map read and one HID Information read.
Both sides recorded active encryption and zero MIC or security errors.
Encrypted TX/RX counters were 17/25 on the Central and 25/18 on the
keyboard. These are LL processing counters, not on-air packet totals.

| Reset | HID checks | Central late TX / retries | Central termination ACK | Central LL close | Keyboard termination ACK / close |
| --- | --- | --- | --- | --- | --- |
| 1 | Pass | 16 / 29 | 1 | `0x16` | 1 / `0x13` |
| 2 | Pass | 16 / 166 | 0 | `0x08` | 1 / `0x13` |
| 3 | Pass | 16 / 30 | 1 | `0x16` | 1 / `0x13` |

Only resets 1 and 3 passed end to end, including the HCI close.
Reset 2 parked with failure 35 after supervision expiry. The RF task
stopped before Host close reporting. The keyboard recorded one submitted
but unconfirmed TX in each run. Aggregate counters cannot place that
event or the late transmissions within the procedure. This run used
paired board snapshots without an independent air capture. It lacks
the per-event trace of the [plain termination audit](../ch592-central/README.md#paired-termination-audit).
The cause of the missing ACK on this encrypted link is unknown.

These checks cover a single keyboard and a known Report Map. Central
bond persistence, Boot mode, third-party keyboards, reliable termination
and profile qualification remain outside this result.

## Stack audit

| Board | `_ebss` | Gap / floor (B) | Emitted / disassembled (B) | Painted peak / unused (B) |
| --- | --- | --- | --- | --- |
| CH592 | `0x200043dc` | 9,252 / 8,704 | 6,208 / 6,224 | 5,276 / 3,976 |
| CH582M | `0x20003b24` | 17,628 / 17,000 | 14,656 / 14,672 | 13,508 / 4,120 |

The estimates use `-Zemit-stack-sizes` on an audit rebuild and prologues
from the normal release. The Central figures start at the deepest task
poll. Adding 128 B for executor entry and a conservative 132 B for one
timer interrupt gives a 6,484 B budget from the disassembled estimate.
The timer allowance includes the 4 B assembly stub and reserves 128 B
for the Rust handler path, which used 96 B in this disassembly.
The peer path starts at main. Direct paths can miss indirect calls.
Stack paint covers the paths exercised after the watermark was set.
The contiguous SRAM code copies including memory routines end at
`0x20000bd8` and `0x20000f00` respectively.
