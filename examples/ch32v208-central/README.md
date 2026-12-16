# CH32V208 C1 central (LE 1M initiator + GATT client)

This finite example is the CH32V208 **central** counterpart to
`examples/ch585-central`. It scans with the real soft HCI, selects one
controlled peripheral by local name, initiates a legacy LE 1M connection, runs
a real Trouble `GattClient` service discovery / read / write / read-back,
disconnects, and repeats three times. It is a prototype for single-link central
operation, not a qualified BLE controller.

The advertised name is exactly `wch208-c1`. The controlled sources are
`tools/peripheral.swift` (macOS CoreBluetooth, bring-up) and
`tools/android-gatt/` (`BluetoothGattServer` + `BluetoothLeAdvertiser`, formal
acceptance).

**Test-only link parameters.** The connection uses the constant access address
`0x12345678` and CRCInit `0x00555555`, channel map = all 37 channels, hop 5,
SCA 0, `WinSize=8`, `WinOffset=0`. They are exported as ELF symbols (`AA`,
`CRC_INIT`, `WIN_SPEC`, `CONNECT_OFFSET`) and checked by the runner before it
touches the probe. This example does not use a CSRNG and must not be treated as
an interoperable production configuration.

## CONNECT_IND is scheduled (V208)

CH583/CH585 initiate with hardware auto-TIFS (`MODE=0xD9` + `TX_TRIG` while
still in the ADV RX window). On CH32V208 that path does **not** raise
`TX_DONE`: at ADV `RX_DONE`, `MODE` collapses `0xD9`→`0x51`, and a following
`TX_TRIG` puts nothing on air (sniffer: ADV only; firmware: arm ~1 µs then
timeout ~716 µs with `IRQSTAT=0x5`).

This example therefore scans in plain RX (`set_initiator_rx(false)`) and
sends the prepared CONNECT_IND with scheduled `tx_basic` at
`rx_done_us + CONNECT_OFFSET` via `Ch32v208Radio::initiate_tx`.
`CONNECT_OFFSET` is `120` (software deadline from the RX_DONE poll stamp; true
ADV air end is a few µs earlier). `150` landed late for Mac; `140` cleared Mac
timeouts but Android's longer ADV_IND shifted the poll stamp later and kept
`first_rx=0` until `120`. The arm path runs from `.highcode` / `.highcode_low`.

**This is not a measurement of air IFS.** Firmware counters and Mac GATT show
whether the peer accepted CONNECT_INDs; they do not prove 150 µs spacing.

## GATT test

Per connection the host discovers service `00001000-b0cd-11ec-871f-d45ddf138840`,
resolves characteristic `00001001-...` as `Characteristic<u32>`, reads the
initial value `0x0000002A`, writes `0x0000002B`, and reads it back. The expected
value is tracked across cycles because the peer keeps its characteristic value
after a disconnect.

Android's `BluetoothGattServer` does **not** synthesize the Client
Characteristic Configuration descriptor for a `PROPERTY_NOTIFY` characteristic;
the app publishes `0x2902` explicitly. Without it a spec-following client that
resolves `cccd_handle` during discovery fails with NotFound even though read and
write would work.

## Build

The firmware is built from this directory so the target/linker configuration
applies. The tools do not build firmware. `hot-low.x` places `.highcode_low`
below `0x20000` and asserts that the loadable image ends at or before
`0x70000`.

```sh
cd examples/ch32v208-central
cargo build --release                 # 60 s run
cargo build --release --features short-run   # 25 s run
cargo build --release --features bogus-peer  # nonexistent-peer negative image
```

All builds share `target/riscv32imac-unknown-none-elf/release/ch32v208-central`.
The `bogus-peer` image has a different `BOGUS_PEER` symbol value; copy it aside
before rebuilding the default image and pass it with `--bogus-elf`.

## Run

Probe is fixed to the CH32V208 board `1a86:8010:7E238F0602BE`. Re-check the
board and probe for every hardware session.

```sh
# Mac bring-up, positive phase
python3 -I tools/run.py --source mac --phase positive \
    --out local-docs/research/experiments/v208-c1-mac

# Android formal acceptance: all phases
python3 -I tools/run.py --source android --phase all \
    --elf  target/riscv32imac-unknown-none-elf/release/ch32v208-central \
    --bogus-elf target/riscv32imac-unknown-none-elf/release/ch32v208-central-bogus \
    --out local-docs/research/experiments/v208-c1-android
```

The runner checks the image identity (name, AA, CRCInit, service UUID, run
length, bogus flag) and the V208 `.highcode_low` layout, flashes through
`tools/v208_io.py`, never reads the probe before `RUN_SECONDS + 3`, and restores
`ch32v208-rf-smoke` afterwards.

Phases: `positive` (3 connect/GATT/disconnect cycles, both sides checked),
`negative-nosource`, `negative-wrong-name`, `negative-no-service`,
`negative-bogus-peer` (initiator timeout, no CONNECT_IND, Host receives
`0x3e`), and `peer-vanish` (hold the first ATT read, turn the phone's Bluetooth
off, require exactly one disconnection and a clean idle end). `peer-vanish`
needs the Android source and records whether the link ended by supervision or a
peer terminate in `end_mechanism`.

Offline evaluation/preflight checks:

```sh
python3 -I tools/test_run.py
```

## Validation status

**Mac and Android short-run positive board-verified (2026-12-16).** Probe
`1a86:8010:7E238F0602BE`, source name `wch208-c1`, short-run 25 s / 3 cycles.

- Auto-TIFS `MODE=0xD9` path: `connect_sent=0`, sniffer CONNECT_IND=0.
- Scheduled `tx_basic` initiate with `CONNECT_OFFSET=120`:
  - Android (`android-offset-120-20261216-223956`) and Mac
    (`mac-offset-120-20261216-224109`): `connect_sent=3`, `first_rx=3`,
    `create_conn_timeouts=0`, GATT `reads=6` / `writes=3`, Host
    `cycles_completed=3`. Earlier Mac greens at 140 remain valid; Android
    offsets 130–148 were `first_rx=0`.

Offline `tools/test_run.py` passes. Release / short-run / bogus-peer build.

Not delivered here: encryption/pairing/SMP, HOGP-central, CSA#2 beyond the
shared stack, DLE, 2M/Coded, extended or periodic advertising, multiple
simultaneous links, Host privacy, notification acceptance, production
randomness, throughput/power, and calibrated air IFS.
