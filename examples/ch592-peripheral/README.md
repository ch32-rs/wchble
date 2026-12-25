# CH592 connect-only peripheral

Finite LE 1M peripheral for the CH592. It is a port of
[`examples/ch585-peripheral`](../ch585-peripheral/README.md): legacy `ADV_IND`
on channels 37/38/39, `SCAN_RSP`, `CONNECT_IND`, and the shared link engine
(`src/ll/link.rs`) through `Ch592Radio`. There is no HCI Host, GATT database,
pairing, or encryption. ATT requests other than Exchange MTU get Request Not
Supported. The advertised name is `wch592-p3` and the address is
`c1:ff:ee:00:00:92` (random).

The default image runs for 60 seconds, then stops the radio and parks.
`--features long-run` runs for 360 seconds. `main` stays in flash. The
advertising loop, `run_connection`, and the shared link hot paths stay in
RAM. A flash-resident advertising loop missed `CONNECT_IND`. `memcpy` and
`memset` are placed in RAM by `ram-mem.x`.

`opt-level = "s"` is required to link; `opt-level = 3` overflowed SRAM by
6536 bytes of `.bss` in the 2026-12-22 build. The link fails if
`_stack_start - _ebss` is under 4 KiB.

## Build and run

```sh
cd examples/ch592-peripheral
cargo build --release
swiftc -O tools/central.swift -o /tmp/ch592-p3-central
```

Confirm the probe and chip before flashing. The CH592 probe is
`1a86:8010:2FC58F06B4A9`, Chip ID `0x92000000`.

```sh
ELF=target/riscv32imc-unknown-none-elf/release/ch592-peripheral
probe-rs info --probe 1a86:8010:2FC58F06B4A9
probe-rs download --probe 1a86:8010:2FC58F06B4A9 --chip CH592 --verify $ELF
probe-rs reset --probe 1a86:8010:2FC58F06B4A9 --chip CH592
```

`STATS` is a 64-word counter block. Slot meanings match the CH585 peripheral
runner, except slots 10/11 count accepted `SCAN_REQ` and finished waits, slot
62 counts primed responses that returned without a TX completion, and slot 63
counts those waits whose patch started more than 150 us after the RX end.
There is no automatic runner; read the block after the image parks. Reads on
a running board can freeze advertising, and `reset` clears the block. The
address is build-specific. The 2026-12-25 image below has `STATS` at
`0x20004b18`.

For a peripheral T_IFS capture use a wide sniffer capture (no `--follow`) and
filter on the advertiser address in tshark.

## How the response is sent

Before an advertising-window RX, and before each connection RX, the backend
points the TX DMA pointer (`LLE+0x78`) at the response buffer. After any RX
in that window the LLE may send whatever that buffer holds, about 150 us
later. That includes a `SCAN_REQ` for another device, a neighbour `ADV_IND`,
and a `CONNECT_IND`. Software cannot veto the send. The connection path
primes an Empty PDU placeholder; the real PDU is written over it before
T_IFS. `respond` waits T_IFS plus airtime plus 300 us from the RX end. The
hardware-sent frame does not raise `TX_DONE`, so that wait returning `Ok` is
not proof the patched frame went on air. A patch later than T_IFS can leave
the placeholder on air. Slot 62 counts these unconfirmed waits.

That the hardware sends the frame itself is the working explanation, not a
proven mechanism. `TXBUFPTR` reads back only its low 16 bits.

A software `tx_basic` after `RX_DONE` never put a `SCAN_RSP` on air in the
2026-12-22 runs. The shared `link::transmit` still adds 120 us before a
software response. On this chip the primed path does not use that 120 us.

## Board result, 2026-12-22

Probe `1a86:8010:2FC58F06B4A9`, Chip ID `0x92000000`. Sniffer serial
`8D4391AA608D9EE4`. Raw logs and captures are local-only.

### Peripheral T_IFS (SCAN_REQ end to SCAN_RSP start)

Image: 60 s ELF sha256
`903df8d24d7076c08f620ba3137a6be14cba704be5970cf5c1c092322e5ed73e`, flash
verified. Wide capture, four runs.

- 8 samples: 147, 147, 148, 148, 148, 148, 148, 148 us. All were `SCAN_RSP`
  headers `0x44`, length 17, CRC good, on the request channel.
- 19 board-addressed requests were captured and 8 have a same-channel
  `SCAN_RSP`. The other 11 are not evidence of no response, because the
  sniffer left the channel. Firmware counted 28 accepted requests and 28
  completed responses.

## Board result, 2026-12-25

Initiator: CH585, local central image, not in this repository. Initiator
random address `c1:ff:ee:00:00:21`. Peripheral address `c1:ff:ee:00:00:92`.
CH592 probe `1a86:8010:2FC58F06B4A9`, Chip ID `0x92000000`.

Earlier image `cd362b60`: several runs connected, held, and closed with
reason 8. Those are firmware counters. Connection-event T_IFS has two on-air
samples, both 148 us, from follow capture run207 on an earlier image. Later
follow captures decoded 0 connection data packets. Most connection events
were empty on the board counters. The cause is not located.

Review image, 60 s ELF sha256
`abd2b303514223d1ba413f9b02b6fd5c434858d5d18749a623fa3b8f827f8bfe`, rebuilt
and flash-verified on 2026-12-25. `_ebss` `0x20004f48`, `_stack_start`
`0x20006800`, gap 6328 bytes. Measured frames: `main` 752, `advertise` 336,
`run_connection` 2896, `connection_event` 208, `receive` 64, `transmit` 32.
Those frames leave 2040 bytes before radio frames. This is not a measured
peak.

run263 on that image: CH592 counted 2 connections, 264 events, 53 received
PDUs, 53 transmits, 0 late, 53 unconfirmed primed waits, 0 late patches,
close reason 8, duration 4016268 us, stage 9. The CH585 counted 2
connections and 2 disconnects. Slot 61 stayed 0, so the run-limit terminate
did not run: the central disconnected first. These are firmware counters,
not an air capture.

## Limits

- No GATT, no Android run, no 2M, no DLE.
- Connection-event T_IFS still has only the two 148 us samples.
- The run-limit terminate is host-tested through the shared API and has not
  closed a board connection.
- advDelay was not measured as a distribution.
- The automatic response can fire for a frame that is not a request to this
  device. Untested.
- The package and LED pins of this board are still unrecorded.
