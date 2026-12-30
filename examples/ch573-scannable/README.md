# CH573 scannable advertiser (P3b)

`ADV_SCAN_IND` -> `SCAN_REQ` -> `SCAN_RSP` on a CH573, 60 s finite run, RTT-free
(STATS in RAM). Channels 37/38/39 in rotation, 5 ms rest after every exchange.

## What it proves

A second radio sends a `SCAN_REQ` after each advertisement; this example
receives it and answers with a `SCAN_RSP`. Acceptance is on-air: a third
receiver (CH585 `ch585-observer --features exchange-trace`) chains the
`ADV_SCAN_IND` -> `SCAN_REQ` -> `SCAN_RSP` on one channel and timestamps every
PDU at its own `RX_DONE`. Both gaps share that detection delay, so subtracting
the PDU airtime gives the true air intervals.

Two sessions on 2026-12-02 with image `7076efb3…` (requester: macOS active
scan; observer image `ed40b14a…`; "clean" = a CRC-valid triple addressed to
this AdvA on one channel):

| Session | Clean triples | ADV end -> REQ start | REQ end -> RSP start |
| --- | --- | --- | --- |
| A | 20 | 148–152 us (median 151) | 149–152 us (median 150) |
| B | 31 | 148–152 us (median 151) | 147–152 us (median 150) |

The request interval is the requester's; the response interval is this
example's air start, 147–152 us around the 150 us T_IFS.

The CH573 active scanner (`../ch573-scanner`) was independently captured by an
nRF sniffer answering the CH585 peer at 146–154 us (n=144), so the same
scheduled-TX path is calibrated from both roles.

## Timing model (the part that matters)

- ADV TX: `MODE=0x5a`, pre-arm `COUNT=0xa0`, `GUARD=0x8303`, window
  `(len<<4)+0xF0`, `GUARD=0xc303`, `CMD=2`. bit9 fires at TX end.
- Do **not** wait out the kicked 200 us count: the LLE stays in TX mode there
  and never reports the PDU as received. Return at bit9, force-stop, then arm
  the free-running RX (`CMD=1`, `MODE=0x59`); the request lands ~150 us after
  the ADV and the effective RX start must beat it.
- Response: software deadline `Done + 108 us`, `tx_basic`. The driver only
  applies the `0xa0` advertising pre-arm when there is no absolute deadline;
  with a deadline the count is zero and the TX starts from the programmed
  window. Keeping the pre-arm pushed every response ~80 us late.
- The response air start is therefore ~150 us after the request air end; the
  old ~198 us claim was a receiver-side artifact (a polled `RX_DONE` end that
  lagged the actual air end) and is withdrawn.

## Build / flash

```
cargo build --release
tools/ch5xx-preflight/target/release/ch5xx-preflight \
    --probe "${PROBE:?select the CH573 probe}" --chip CH573 --verify <elf>
```

The preflight helper halts once, stops the BLE engine (a halted core does not
stop the DMA), downloads, verifies and starts the image. `--family` defaults
to `ch573` from the chip name. Never flash the CH573 with the CH585 probe.

## Reading STATS

`tools/read_stats.py` resolves the `STATS` symbol from the ELF, so a stale
build cannot be read by mistake. Key fields: `req_accepted`, `rsp_sent`,
`crc_ok/crc_err`, `bad_length`, `ch_req_mask`, `last_margin_us`.

## Non-claims

- The `SCAN_RSP` air start is measured at 147–152 us after the request ends;
  that is the observed spread over two sessions with this scheduling path,
  not a claim about every run, temperature or peer timing.
- The 108 us constant is a software offset from the polled `RX_DONE`. The
  measured air interval is the acceptance criterion; the constant alone is
  not.
- One advertisement per channel window with a 5 ms rest is a bring-up
  schedule, not the specification's scan-window/scan-interval behavior.
