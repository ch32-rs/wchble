# CH573 active scanner (P3b)

Legacy active scanner on a CH573: listen on 37/38/39, answer scannable
advertisements with a `SCAN_REQ`, and record the `SCAN_RSP` that follows.
30 s finite run, RTT-free (STATS in RAM), polling path (no BLE ISR).

## What it proves

The CH573 receive path plus a timed `SCAN_REQ` TX and a chained response
listen. The peer is the CH585 scannable broadcaster (`C1:FF:EE:00:00:12`),
which advertises `ADV_SCAN_IND` on all three channels and answers requests
with a `SCAN_RSP` carrying its name. Acceptance is the scanner-side
classification: PDU type `SCAN_RSP`, AdvA equals the answered advertiser, and
the name matches. The CH585 side counters are the independent cross-check.

The build answers only `TARGET_ADDR` by default; set it to `None` for a
generic scanner (it will then request every scannable advertisement).

## Timing model (the part that matters)

- Passive window: `rx_basic(30_000)` (15 ms counted window) on one channel,
  then `rx_poll` until `Done`/`Timeout`; `shut` and a 5 ms rest after every
  path, otherwise the next window is deaf.
- `SCAN_REQ`: software deadline `Done + 108 us`, then
  `tx_then_listen_counted`. The deadline is a software offset from the
  polled `RX_DONE`, not a T_IFS. With no advertising pre-arm on the
  scheduled path, the air start lands at the deadline plus the TX ramp.
  An nRF sniffer following the CH585 peer captured this board's requests
  (ScanA `31:00:00:ee:ff:c1`): 145 of 161 sent were paired, with
  `ADV_SCAN_IND` end -> `SCAN_REQ` start 146–155 us (median 151). The peer
  listens for 500 us after its advertisement, so the exchange still
  completes.
- Response: `tx_then_listen_counted(.., 4_000)` stops the TX engine at its
  bit9 (air end), arms a counted 2 ms listen (`CMD=1`, `MODE=0x59`, guarded
  `COUNT`), and returns; `rx_poll` ends on the count, with a 3 ms host bound.
  `last_arm_us` is the TX-exit-to-armed gap sampled by the driver.

The post-TX listen used to be deaf for the whole window: the TX window's
`GUARD/COUNT` leaves BB `IRQSTAT` TIMER1 asserted, and the first `rx_poll`
treated that stale flag as "window over" and parked the engine (`MODE=0x45`).
Every RX arm now drops `TIMER1|TIMER2` together with the payload/CRC bits.

## Build / flash

```
cargo build --release
tools/ch5xx-preflight/target/release/ch5xx-preflight \
    --probe "${PROBE:?select the CH573 probe}" --chip CH573 --verify \
    examples/ch573-scanner/target/riscv32imac-unknown-none-elf/release/ch573-scanner
```

The preflight helper halts once, stops the BLE engine (a halted core does not
stop the DMA), downloads, verifies and starts the image. `--family` defaults
to `ch573` from the chip name. Never flash the CH573 with the CH585 probe.

## Running it against the CH585 peer

1. Flash/start this image (30 s run).
2. Within the run, reset the CH585 carrying `ch585-scannable` (8 s run) with
   the CH585 probe. Its advertising starts when the image starts.
3. After both runs park, read both sides:

```
python3 tools/read_stats.py           # this board, CH573
```

Key fields: `windows`, `parsed`, `pdu_adv_scan_ind`, `adv_a_target`,
`attempts`, `sent`, `late`, `rsp_completions`, `rsp_accepted`,
`rsp_name_match`, `rsp_watchdog`, `last_tx_entry_us`, `last_margin_us`,
`last_arm_us`, `last_rsp_latency_us`, `ch_adv_mask`, `ch_rsp_mask`.

## Acceptance (2026-12-02)

CH573 scanner `a58709c8…` (offset 108) against `ch585-scannable`
`7e37dd94…`, both images flashed with verify. Counters after the 30 s run
parked: `adv_a_target`/`attempts`/`sent` 161, `late` 0, `req_err` 0,
`rsp_accepted`/`rsp_name_match` 105, `rsp_crc_ok` 105, `rsp_watchdog` 0,
`ch_adv_mask` = `ch_rsp_mask` = 7, `last_arm_us`/`max_arm_us` 14.
`rsp_timeouts` 55 are windows after the peer's 8 s run ended.

On air (nRF sniffer following the CH585 peer): 145 requests from this
board's ScanA were paired, `ADV_SCAN_IND` end -> `SCAN_REQ` start 146–155 us
(median 151, n=145); the peer's `SCAN_RSP` followed 146–154 us after the
request end (median 150, n=144).

## Acceptance (2026-12-01)

CH573 scanner `b24c87d0…` against `ch585-scannable` `7e37dd94…`, peer started
3 s into the 30 s run, both images flashed with verify. This was the
offset-114 run; its request air start was not captured.

- Run A (clean): `adv_a_target`/`sent` 154, `late` 0, `rsp_accepted` 106,
  `rsp_name_match` 106. Every accepted frame is a `SCAN_RSP` from the
  addressed AdvA carrying the name `wch585-p2`; `rsp_timeouts` 48 are
  windows the peer never answered.
- Run B (live peer read at +3 s): the peer's `LAST_REQ` held the scanner's
  own request, `c3 0c 31 00 00 ee ff c1 / 12 00 00 ee ff c1` (ScanA
  `31:..:c1`); 20 of 41 answers passed type+AdvA+name before the halted
  peer stopped advertising.
- Both runs: `last_arm_us`/`max_arm_us` 14 (TX air end → RX armed),
  `rsp_watchdog` 0; Run A saw advertisements and responses on all of
  37/38/39 (`ch_adv_mask` = `ch_rsp_mask` = 7).

## Non-claims

- `sent` is a TX completion, not air evidence by itself; acceptance needs the
  on-air capture above.
- The 108 us constant is a software offset from the polled `RX_DONE`, not a
  measured air T_IFS. The captured 146–155 us distribution is the evidence;
  it includes sniffer timestamp granularity and ambient timing.
- Not a scan-window/scan-interval implementation: one advertisement per
  15 ms window and a 5 ms rest is a bring-up schedule, not the scanning
  behavior of the specification.
