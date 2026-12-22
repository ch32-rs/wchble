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

Confirm the probe before flashing. On 2026-12-22 the CH592 was
`1a86:8010:2FC58F06B4A9`, Chip ID `0x92000000`.

```sh
wlink -d 1a86:8010:2FC58F06B4A9 flash --enable-sdi-print \
  target/riscv32imc-unknown-none-elf/release/ch592-peripheral
```

`STATS` is a 64-word counter block. Slot meanings match the CH585 peripheral
runner. This example has no automatic runner; read the block after the image
parks. The 60-second ELF built on 2026-12-22 placed `STATS` at `0x20005658`.
That address is build-specific.

Start an nRF sniffer follow only after the name is on air. `--follow` sent
before the address was seen did not lock in the 2026-12-22 runs. A capture
that still contains other advertisers is not a follow capture.

## Board result, 2026-12-22

Probe `1a86:8010:2FC58F06B4A9`, `probe-rs info` Chip ID `0x92000000`.
Images: 60 s ELF sha256
`fad4732c7daf964e957459534e5574909a025c2fccd4747f7b0c2f53cbc4fb31`,
360 s ELF sha256
`202466228093d84a15c5935d186c7c5b56239ad0561c308d40c427f138513cc7`.
Built from this example on branch `ch592-p3-peripheral`, base `23fd1c5`.
Peer: macOS connect-only client, name `wch592-p3`. Sniffer
`1915:522a` serial `8D4391AA608D9EE4`. Raw logs are local-only under
`local-docs/results/ch592-p3-peripheral-20261222/`.

What the board did:

- A `CONNECT_IND` was accepted. The follow capture of the 360 s image saw
  one CRC-valid `CONNECT_IND` from the Mac, 150 us after the preceding
  `ADV_IND` ended.
- The Mac client never reported `connected`. Each attempt ended in
  `timeout_connecting`.
- Firmware then ran connection events, but most events received nothing.
  One 60 s run recorded 30 events, 3 received PDUs, 3 transmitted PDUs,
  27 missed events, and supervision timeout after 886644 us. The 360 s
  follow run recorded 5 connections with data, 135 events, 9 received and
  9 transmitted PDUs, 126 missed events, and 5 supervision timeouts.
  Longest connection in that run was 855277 us. `tx_late` was 0.
- The same follow capture saw four central `LL_VERSION_IND` packets on the
  connection access address, about 60 ms apart, and no peripheral packet
  after them. One of the four had a bad CRC. Firmware counted transmitted
  PDUs for those connections, so a returned `tx_basic` success is not
  evidence that the response was on air.
- Four Mac `SCAN_REQ` packets arrived 150 or 151 us after the `ADV_IND`.
  No `SCAN_RSP` was present in that capture. Firmware counted 3 scan
  responses in the same run.

Peripheral T_IFS is **not measured**. The sniffer did not observe a
peripheral `SCAN_RSP` or a peripheral connection response, so there is no
150 us sample for this board. The 150 us figures above are the Mac's
request spacing, not this peripheral's response spacing.

The cause of the missing responses is not established. Advertising itself
was received with a good CRC, and the connection receive windows stayed
open for the widened interval, so the failure is after a received request
or connection packet. Do not treat the firmware TX counters as an air
result.

## Limits

- No GATT, no Android run, no 2M, no DLE.
- `wlink flash` printed no verify result.
- The package and LED pins of this board are still unrecorded.
- A successful Mac hold needs the missing peripheral responses explained
  first. This example is not a CH592 connection acceptance.
