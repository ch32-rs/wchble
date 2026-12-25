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
`_stack_start - _ebss` is under 6 KiB. The measured connection frames sum to
4288 bytes, so a 4 KiB floor was below that sum. `build.rs` passes
`ram-mem.x` before `link.x`. On this toolchain the link succeeded with this
ASSERT.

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

`STATS` is a 65-word counter block. Slots 0-63 match the CH585 peripheral
runner, except as listed below. Slots 10/11 count accepted `SCAN_REQ` and
finished waits.
Slot 61 counts run-limit terminate requests. Slot 62 counts primed
`respond` waits that returned without a TX completion, on both the
advertising path and the connection path. Slot 64 counts connection waits
whose `transmit` entry, after `write_tx_pdu`, was more than 150 us after the
RX end. That entry is not the instant the buffer was patched. Slot 47 is the
channel map, and slot 63 is `STAT_BRIDGE_FAIL`.
There is no automatic runner; read the block after the image parks. Reads on
a running board can freeze advertising, and `reset` clears the block. The
address is build-specific. The 2026-12-25 image below has `STATS` at
`0x20004b5c`.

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
`b33cf35591916014016c590271504a0bda3f470a55ec4dedade8db88faa722a4`. A local
note records that hash and the symbols `_ebss` `0x20004f90`, `_stack_start`
`0x20006800`, gap 6256 bytes. The saved run265 flash log is empty, and that
note is timestamped before commit `6795ea6`. Those files do not show a
rebuild or a flash verify after that commit. The gap is not a measured
stack peak. run265 below used this image. A later commit stops the radio
on a CRC-good oversize receive, so this hash is not that later image.

The image after that stop change rebuilt as ELF sha256
`c3dc88e18b5352bc1d553180f4525c667239fde202a2f38f3c3f0516f51301fe`.
`_ebss` and `_stack_start` are unchanged, and the 6 KiB link assert passed.
That image was not flashed.

run265 on that image: CH592 counted 1 connection, 128 events, 15 received
PDUs, 15 transmits, 0 late, 8 accepted scan requests, 8 finished scan
responses, slot 62 = 23, slot 64 = 0, slot 61 = 0, close reason 8, duration
3836271 us, stage 9. Slot 62 equals the 15 connection transmits plus the 8
scan responses. The CH585 counted 1 connection and 1 disconnect. Close
reason 8 is the supervision timeout. The run-limit terminate did not run.
These are firmware counters, not an air capture.

The earlier review image `abd2b303` is run263. Its slot 62 counted only
connection waits.

## Limits

- No GATT, no Android run, no 2M, no DLE.
- Connection-event T_IFS still has only the two 148 us samples.
- The run-limit terminate is host-tested through the shared API and has not
  closed a board connection.
- advDelay was not measured as a distribution.
- The automatic response can fire for a frame that is not a request to this
  device. Untested.
- After an accepted advertising request, the primed wait is about T_IFS plus
  airtime plus 300 us, and the advertising loop also allows a 600 us receive
  window. That wait blocks the next advertising event.
- A primed `respond` that returns `Ok` still advances SN/NESN. Slot 62 is
  the only counter that says the send was not confirmed.
- The package and LED pins of this board are still unrecorded.
