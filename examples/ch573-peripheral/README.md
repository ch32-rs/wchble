# CH573 legacy BLE peripheral link

This example exercises the shared peripheral Link Layer on CH573: connectable
legacy 1M advertising, `CONNECT_IND`, CSA #1 connection events, reliable
empty/data PDUs and the implemented LL control procedures. It is a bring-up
example, not a complete Bluetooth controller or a GATT server. Incidental ATT
and LE signalling requests receive explicit minimal responses; unsupported ATT
commands and LE signalling rejects are ignored. Fragmentation and other CIDs
are not supported and may terminate the connection. Application
services, pairing, encryption, HCI, multiple connections, CSA #2, 2M and DLE
are outside its scope.

## Build and run

From this directory, build with `cargo build --release`. The image runs for
120 seconds (`--features long-run` selects 360 seconds), stops the radio and
parks. It advertises as `wch573-p4` with static random address
`C2:FF:EE:00:00:74`. Change the address when another device uses it; duplicate
advertiser addresses make over-the-air observations ambiguous.

On the CH573 board, use the repository preflight tool to stop the BLE DMA,
download and verify the exact image before starting it:

```sh
../../tools/ch5xx-preflight/target/release/ch5xx-preflight \
  --chip CH573 --probe <probe-id> --verify \
  target/riscv32imac-unknown-none-elf/release/ch573-peripheral
probe-rs reset --chip CH573 --probe <probe-id>
```

After the finite run has parked, `python3 tools/read_stats.py` reads the
statistics from the matching ELF. Probe reads halt the core and therefore
must not be used to observe a live connection. Use a separate BLE sniffer for
the independent air trace.

With `--features window-diag`, `tx_to_rx_max_us` measures from the polled TX
bit9 event to a subsequent RX arm in the same connection event.
`link_tx_rx_samples` gives the number of
paired observations; zero samples means the timing was not measured. These
are software timestamps, not measurements of on-air packet boundaries. The
default build does not collect these RX-arm timings.
`rx_poll_done_lag_us` is a polling-path sample, normally from advertising;
it is not a measurement of connection-event reception via `LinkRadio`.
Pass `--diagnostics` to `read_stats.py` to print any available raw trace arrays.

## Timing and evidence

**P4 is accepted under the user's 2026-12-05 revised criterion: one established
connection is maintained.** A default-image run held one connection for 61.2 s
with `supervision=0` and a normal peer termination (`tx_ok=1223`, `tx_late=2`);
evidence is in the local `results/` tree. The advertising-AA capture gate,
first-anchor failures, late transmissions and the controlled silent-peer
supervision test remain quality follow-ups, not P4 exit gates. The current
test-only features are bring-up instrumentation and need review and cleanup
before product use.

The advertising path uses a chained receive window and responds to a valid
`SCAN_REQ` at a calibrated software deadline. After a valid `CONNECT_IND`,
the example switches exclusively to the `LinkRadio` polling path; it does not
mix `rx_poll` with `LinkRadio` during a connection window. Advertising uses a
0–10 ms pseudorandom timing delay; that generator is not a security random
source. Some radio and link routines run from RAM, but their generated code
still calls helpers in flash; placement alone does not establish deadline compliance.

In one Android run with a uniquely addressed target, the phone held a
connection for 20 seconds and requested a priority change. A sniffer captured
bidirectional data and FEATURE, VERSION, channel-map and connection-update
control PDUs. The captured peripheral responses were 149–152 µs after the
preceding packet. The capture is a single run, not a conformance or reliability
claim: establishment retries and late transmit attempts were observed. Peer
disappearance, repeatability and the full LL control matrix remain follow-ups
under P5/quality; the revised P4 criterion does not require them.

Test-only features in `Cargo.toml` select bring-up experiments rather than the
default peripheral flow. Build and flash a fresh image for each experiment;
do not interpret board counters alone as proof of an on-air exchange.
In particular, `first-gate` changes advertising to channel 37 and changes the
scan-response deadline. `miss-snapshot` and `poll-gap` add measurements in or
around the receive window, which perturb timing and consume RAM. The RX bit 0
features force opposing experimental settings; enable at most one. The clock
features are placement and measurement experiments, not connection fixes.
Images with `ci-compare` retain the latest four connection summaries, while
the four saved CONNECT_IND packets are the first four; use their timestamps
and connection identifiers when correlating a run.
The CH573 RAM budget also limits combinations: `window-diag` with `late-diag`,
`miss-snapshot` or `poll-gap`, and `late-diag` with `miss-snapshot` or
`poll-gap`, do not fit the stack reservation in the current release build.
`window-diag,first-gate` also exceeds that reservation with the current
image. A successful link does not establish a safe runtime stack margin.
