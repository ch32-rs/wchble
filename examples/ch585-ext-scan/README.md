# CH585 extended scanner

Passive extended scanner for `ADV_EXT_IND` + `AUX_ADV_IND`. It programs the
controller through raw HCI (`LE Set Extended Scan Parameters` 0x2041 and
`LE Set Extended Scan Enable` 0x2042), follows `AuxPtr` to the secondary
channel and PHY, assembles `AUX_CHAIN_IND` data, and queues HCI
`LE Extended Advertising Report` events (subevent 0x0d).

Evidence: `board-verified` on 2026-12-12 (second round after the PR #57 review
fixes). The CH585 scanner queued 42 (1M) and 36 (2M) reports with zero AUX
failures, and the `Data` field of the actual HCI 0x0d event matched the
128-byte X2a marker byte-for-byte. The source was the CH32V208 beacon fixture
(`examples/ch32v208-ble --features x2-ext-adv-beacon[-2m]`), a single-AUX
advertiser with a fixed 600 µs AuxPtr offset; the scanner and the advertiser
cannot share one radio. A second CH585 running
`examples/ch585-trouble-gatt --features x2-ext-adv` also works as the source.

The board run covers that fixed-offset, single-AUX case on a passive 1M
primary with 1M/2M secondary. Long AuxPtr offsets, ACAD content, AUX chains
and the directed/anonymous on-air paths are code-only.

## Behaviour

- Primary scan: channels 37 → 38 → 39, one window per channel. The window and
  interval come from 0x2041 (`Scan_Window`/`Scan_Interval`, 0.625 ms units).
- On a CRC-valid `ADV_EXT_IND` with `AuxPtr`, the radio switches to the
  auxiliary channel and PHY (1M or 2M), waits until the `AuxPtr` offset less a
  small arm lead (with 500 ppm drift allowance), and accepts the packet only
  when its ADI matches the primary's.
- At most three auxiliary packets are followed per advertising event
  (`AUX_CHAIN_IND`); every hop that carries ADI must match the primary's.
  Data is concatenated in reception order; a truncated or abandoned chain is
  reported as data status 2 (truncated), never as "more data to come".
- `AdvMode`, ADI (SID), TxPower, AdvA, TargetA, SyncInfo and ACAD are decoded.
  `Scanning_PHYs` accepts only bit 0 (LE 1M primary); bit 2 (Coded) and the
  reserved bits return `Unsupported Feature`. There is no primary 2M scan:
  2M is the secondary PHY selected by `AuxPtr`.
- Extended and legacy scanning are mutually exclusive. Enabling one while the
  other runs returns `Command Disallowed`, as does changing parameters while
  scanning is enabled.
- `Duration`/`Period` are honored by `SoftRunner::poll_ext_scan`; a finite
  duration queues `LE Scan Timeout` (subevent 0x11).
- No matching by name or address: every advertising set is reported and the
  peer check lives in the runner script.

The follow windows are timed from the capture clock of the packet carrying
`AuxPtr`; a follow that still misses the window is counted in `AUX_FAIL` and
is not retried indefinitely.

## Counters

`STATS` (48 words) is published for the runner; see `tools/run.py` for the
index list. The important ones:

| Word | Name | Meaning |
| --- | --- | --- |
| 2 | stage | 3 = finished, 0xe1 = HCI setup failed, 0xee = stop failed |
| 5 | windows | RX arms |
| 6 | arm_errors | channel or LLE arm failure |
| 10-11 | primary_seen / primary_ext | advertising PDUs / `ADV_EXT_IND` |
| 13-15 | aux_ok / aux_fail / aux_retries | AuxPtr follow outcome |
| 16-17 | chain_ok / chain_fail | `AUX_CHAIN_IND` outcome |
| 18-19 | reports / reports_dropped | extended reports queued / dropped |
| 20-26 | last event metadata | event data length, SID, PHYs, event type, aux channel/offset |
| 33 | command_fail | 0x2001/0x2041/0x2042 failed |

`EVENT_DATA` keeps the first 240 bytes of the `Data` field of the last
`LE Extended Advertising Report` event as handed to the Host, and
`LAST_DATA_LEN` is that event's `Data_Length`. The runner compares these
bytes with the X2a marker, so the check covers the HCI payload itself rather
than an internal pre-encoding buffer.

## Build and run

```sh
cd examples/ch585-ext-scan
cargo build --release

# Source board: CH32V208 (probe 1a86:8010:7E238F0602BE in this project).
cd ../ch32v208-ble
cargo build --release --features x2-ext-adv-beacon      # or -2m
wlink -d 1a86:8010:7E238F0602BE flash \
  target/riscv32imac-unknown-none-elf/release/ch32v208-ble

# Then, with the CH585 scanner's probe attached:
cd ../ch585-ext-scan
python3 tools/run.py --out /tmp/ch585-ext-scan-1m --secondary-phy 1m
python3 tools/run.py --out /tmp/ch585-ext-scan-2m --secondary-phy 2m
```

The runner flashes the scanner, waits `RUN_SECONDS + 3 s`, reads `STATS` and
`EVENT_DATA`, compares the event payload to the X2a marker (128-byte manufacturer
AD structure, `127 0xFF 'W' 'C'` + sequence + CRC-32), and restores the smoke
image only when every check passed. It does not flash the advertiser.

The V208 fixture transmits a fixed 160 ms round: `ADV_EXT_IND` on 37/38/39 and
the `AUX_ADV_IND` 600 µs later on a rotating data channel. Its counters live in
`X2STATS` (`llvm-nm` for the address; the V208 image was restored after the
round).

## Non-claims

- No calibrated RSSI, duty-cycle or loss-rate claim.
- No active scanning, no `AUX_SCAN_REQ`, no connectable/scannable extended
  sets, no periodic advertising or SYNC.
- A run with no peer is a harness failure, not a scanner result: the primary
  counters stay zero and the runner fails.
