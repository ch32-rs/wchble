# CH592 connect-only peripheral

Finite LE 1M peripheral for the CH592. It is a port of
[`examples/ch585-peripheral`](../ch585-peripheral/README.md): legacy `ADV_IND`
on channels 37/38/39, `SCAN_RSP`, `CONNECT_IND`, and the shared link engine
(`src/ll/link.rs`) through `Ch592Radio`. There is no HCI Host, GATT database,
pairing, or encryption. ATT requests other than Exchange MTU get Request Not
Supported. The advertised name is `wch592-p3` and the address is
`c1:ff:ee:00:00:92` (random).

The default image runs for 60 seconds, then stops the radio and parks.
`--features long-run` runs for 360 seconds. Hot paths and `memcpy`/`memset`
are placed in RAM by `ram-mem.x`, the same layout rule as the CH585 example.
The CH585 trace of 128 rows does not fit in 26 KiB with this RAM code, so
this example keeps 64 trace rows. `opt-level = "s"` is required to link;
`opt-level = 3` overflowed SRAM by 6536 bytes of `.bss` in the 2026-12-22
build.

## Build and run

```sh
cd examples/ch592-peripheral
cargo build --release
swiftc -O tools/central.swift -o /tmp/ch592-p3-central
```

Confirm the probe and chip before flashing. On 2026-12-22 the CH592 was
`1a86:8010:2FC58F06B4A9`, Chip ID `0x92000000`.

```sh
ELF=target/riscv32imc-unknown-none-elf/release/ch592-peripheral
probe-rs info --probe 1a86:8010:2FC58F06B4A9
probe-rs download --probe 1a86:8010:2FC58F06B4A9 --chip CH592 $ELF
probe-rs verify --probe 1a86:8010:2FC58F06B4A9 --chip CH592 $ELF
probe-rs reset --probe 1a86:8010:2FC58F06B4A9 --chip CH592
```

`STATS` is a 64-word counter block. Slot meanings match the CH585 peripheral
runner, except slots 10/11 count accepted `SCAN_REQ` and finished waits. There
is no automatic runner; read the block after the 60 s image parks. Reads on a
running board can freeze advertising, and `reset` clears the block. Its
address is build-specific: the image below has it at `0x20005aa0`.

For a peripheral T_IFS capture use a wide sniffer capture (no `--follow`) and
filter on the advertiser address in tshark. A `--follow` capture of this
board never showed a `SCAN_RSP`.

## How the SCAN_RSP is sent

Before every advertising-window RX the example calls `LinkRadio::prime_response`,
which points the TX DMA pointer (`LLE+0x78`) at the `SCAN_RSP` frame, and the
shared `link::receive` leaves the engine running after `RX_DONE`
(`finish_rx`). The LLE then transmits that frame by itself about 150 us after
the request. `respond` waits out T_IFS plus airtime (the hardware-sent frame
does not raise `TX_DONE`) and the example stops the engine. RX polling and
stop use the backend `LinkRadio` code, not a local copy. Software `tx_basic` after `RX_DONE`, scheduled or not,
never put a `SCAN_RSP` on air in earlier runs. That the hardware sends the
frame itself is the working explanation, not a proven mechanism.

## Board result, 2026-12-22

Probe `1a86:8010:2FC58F06B4A9`, Chip ID `0x92000000`. Branch
`ch592-p3-peripheral`, base `23fd1c5`. Peer: Mac scan-only client and the
Mac connect-only client. Sniffer `1915:522a` serial `8D4391AA608D9EE4`. Raw
logs and captures are local-only.

### Peripheral T_IFS (SCAN_REQ end to SCAN_RSP start)

Image: 60 s ELF sha256
`903df8d24d7076c08f620ba3137a6be14cba704be5970cf5c1c092322e5ed73e`, flash
verified. Wide capture (no `--follow`), 12 x 4 s Mac scans per run, four runs.

- 8 samples where the sniffer stayed on the request channel: 147, 147, 148,
  148, 148, 148, 148, 148 us (min 147, max 148). All were `SCAN_RSP` headers
  `0x44`, length 17, CRC good, on the request channel.
- The sample count is small. The sniffer hops about once per packet and left
  the channel after most requests, so those requests say nothing about the
  response. In those four runs 19 board-addressed requests were captured
  and 8 have a same-channel `SCAN_RSP` (firmware counted 28 accepted
  requests and 28 completed responses); for the other 11 no response was
  captured, which is not evidence that none was sent.
- Not measured: connection-event responses, 2M, other peers. The shared
  `link::transmit` still schedules the connection response at RX end + 120 us
  with `tx_basic` and stops the engine right after; that offset is not
  calibrated on this chip and no connection-event frame from this board has
  been captured.

### Connection attempt (earlier image, ELF sha256 `fad4732c...`)

- A `CONNECT_IND` was accepted. The Mac client never reported `connected`
  (`timeout_connecting`).
- Connection events mostly received nothing. One 60 s run: 30 events, 3 RX,
  3 TX, 27 missed, supervision timeout after 886644 us. The follow capture
  saw central `LL_VERSION_IND` packets and no peripheral packet after them,
  so firmware TX counters are not on-air evidence.

## Review follow-ups (2026-12-22)

- advDelay: each advertising event now starts a 20 ms interval plus a
  pseudo-random 0-10 ms delay (xorshift seeded from the clock), measured from
  the event start. Board-verified only as far as advertising keeps running
  (adv rounds ~7200 in 60 s); the delay distribution was not captured.
- Run end: at the 60/360 s limit the example asks the link engine to send
  `LL_TERMINATE_IND` (0x16) and waits for its ACK, bounded by the supervision
  timeout, instead of cutting the radio. Host-built only; no connection was
  established on the board, so it has not run.
- The local stop and RX poll were removed in favour of `LinkRadio::stop` and
  `link::receive`.

## Limits

- No GATT, no Android run, no 2M, no DLE.
- Connection-event T_IFS is unmeasured and the connection is not accepted:
  the Mac client still ends in `timeout_connecting` (runs 136, 137, 150), and
  the 120 us scheduled-TX offset in `link::transmit` is not calibrated here.
- advDelay and the graceful terminate are not verified on a connection.
- Software cannot veto the auto response: after any RX in the advertising
  window the LLE may send the `SCAN_RSP`, including for a request addressed
  to another device or a `CONNECT_IND`. Only one run checked for this (no
  foreign requests arrived), so it is untested.
- The 600 us wait blocks the advertising loop after each accepted request.
- The package and LED pins of this board are still unrecorded.
