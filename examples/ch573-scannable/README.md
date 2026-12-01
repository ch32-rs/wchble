# CH573 scannable advertiser (P3b)

`ADV_SCAN_IND` -> `SCAN_REQ` -> `SCAN_RSP` on a CH573, 60 s finite run, RTT-free
(STATS in RAM). Channels 37/38/39 in rotation, 5 ms rest after every exchange.

## What it proves

A second board (CH585 active scanner pinned to this AdvA) sends a T_IFS
`SCAN_REQ` after each advertisement; this example receives it and answers with
a `SCAN_RSP`. Acceptance is the scanner-side classification (PDU type, AdvA,
manufacturer marker), not `rsp_sent` alone. On-air: the nRF sniffer pcap shows
the `ADV_SCAN_IND` and a `SCAN_REQ` 150-152 us after the advertisement ends,
addressed to this device.

## Timing model (the part that matters)

- ADV TX: `MODE=0x5a`, pre-arm `COUNT=0xa0`, `GUARD=0x8303`, window
  `(len<<4)+0xF0`, `GUARD=0xc303`, `CMD=2`. bit9 fires at TX end.
- Do **not** wait out the kicked 200 us count: the LLE stays in TX mode there
  and never reports the PDU as received. Return at bit9, force-stop, then arm
  the free-running RX (`CMD=1`, `MODE=0x59`); the request lands ~150 us after
  the ADV and the effective RX start must beat it.
- Response: software deadline `Done + 114 us`, `tx_basic`. Measured on an
  independent receiver: the `SCAN_RSP` starts ~198 us after the request ends
  (T_IFS is 150 us), RSSI ~-45 dBm. The ~48 us overrun is the TX pre-arm
  count on top of the software deadline; this is a bring-up exchange, not a
  conformant T_IFS responder.

## Build / flash

```
cargo build --release
tools/ch5xx-preflight/target/release/ch5xx-preflight \
    --probe 1a86:8010:5CED8F06E1D2 --chip CH573 --verify <elf>
```

The preflight helper halts once, stops the BLE engine (a halted core does not
stop the DMA), downloads, verifies and starts the image. `--family` defaults
to `ch573` from the chip name. Never flash the CH573 with the CH585 probe.

## Reading STATS

`tools/read_stats.py` resolves the `STATS` symbol from the ELF, so a stale
build cannot be read by mistake. Key fields: `req_accepted`, `rsp_sent`,
`crc_ok/crc_err`, `bad_length`, `ch_req_mask`, `last_margin_us`.

## Non-claims

- The `SCAN_RSP` air start is ~198 us after the request ends, **not** the
  150 us T_IFS. A peer tolerating it is not protocol conformance.
- The 114 us constant is a software offset from the polled `RX_DONE`, not a
  measured air interval.
- One advertisement per channel window with a 5 ms rest is a bring-up
  schedule, not the specification's scan-window/scan-interval behavior.
