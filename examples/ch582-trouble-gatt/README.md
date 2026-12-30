# CH582 Trouble GATT Secure Peripheral

Single-link BLE peripheral on the `ch583` backend combining Trouble Host,
LE 2M PHY, Data Length Extension (251-byte LL payloads), Channel Selection
Algorithm #2, LE Secure Connections Just Works bonding in DataFlash, and
Resolvable Private Address (RPA) privacy. LESC P-256 ECDH uses the low-stack
`crates/p256-min` backend.

## Identity and GATT database

- Local name: `wch582-s1`
- Random-static identity address: `C1:FF:EE:00:00:83` (`C1:FF:EE:00:00:84`
  when built with `accept-control`)
- Vendor service `00001000-b0cd-11ec-871f-d45ddf138840`:
  - `00001001-b0cd-11ec-871f-d45ddf138840`: 4-byte little-endian `u32`
    (Read and Write; requires encryption when `secure` is enabled)
  - `00001002-b0cd-11ec-871f-d45ddf138840` (`accept-control` only): lab-only
    read/write value for bond control (`DEL!`, `WIPE`, `FALT`) and encrypted
    long-write/large-ACL testing (up to 160 bytes)
- Persistence: dual-copy bond storage in the CH582 DataFlash pages at offsets
  `0x7E00` and `0x7F00`; link-layer CCM uses software AES-128, and DRBG
  entropy is seeded from internal ADC temperature noise.
- Status LED on `PB4` (active-low): slow pulse = advertising, double pulse =
  connected, triple pulse = fault, long pulse = run complete (120 s default,
  30 s with `short-run`, 360 s with `long-run`, 1800 s with `long-run-1800`).

## Feature flags

| Feature | Effect |
| --- | --- |
| `privacy` (default) | Enables `secure`, local RPA generation/rotation (900 s), and peer RPA resolution |
| `secure` | Enables Trouble LESC Just Works pairing, DataFlash bond persistence, and ADC entropy seeding |
| `rpa-fast` | Shortens RPA rotation timeout to 5 s (implies `privacy`) |
| `fal-filter` | Enables Filter Accept List connection filtering once at least one bond exists (implies `privacy`) |
| `accept-control` | Exposes the unauthenticated up-to-160-byte bond-control/diagnostic characteristic (implies `secure`) |
| `bond-fault` | Enables truncated-write fault injection for dual-copy recovery testing (implies `accept-control`) |
| `phy-peer` | Leaves LE 2M PHY initiation to the central instead of requesting it after connect |
| `short-run` | Shortens the finite run from 120 s to 30 s (for iterative acceptance runs; mutually exclusive with `long-run` and `long-run-1800`) |
| `long-run` | Extends the finite run from 120 s to 360 s (mutually exclusive with `short-run` and `long-run-1800`) |
| `long-run-1800` | Extends the finite run from 120 s to 1800 s for the >=30-minute stability gate (mutually exclusive with `short-run` and `long-run`) |

Build with `--no-default-features` for an unencrypted LE 2M / DLE / CSA #2
image.

## Build and flash

Place `ch5xx-hal`, `ch5xx-data`, and `trouble` (revision
`3aa6fd27b89cd5fc35f5c9b4f0c7f66795a14f70`) beside this repository.

```sh
cd examples/ch582-trouble-gatt
cargo build --locked --release
ELF=target/riscv32imac-unknown-none-elf/release/ch582-trouble-gatt
wlink --chip CH582 flash "$ELF"
wlink reset --chip CH582
```

## Verification notes

- Connect from Linux BlueZ (`bluetoothctl`) to `wch582-s1`, pair, and read or
  write `00001001-b0cd-11ec-871f-d45ddf138840`.
- Capture over-the-air traffic with an nRF Sniffer to verify LE 2M PHY update
  and turnaround timing, DLE length exchange, and CSA #2 channel selection.
- After the run parks, inspect the SRAM telemetry symbols `STATS`,
  `HOST_STATS`, `X1_STATS`, `PHY_STATS`, `SECURE_STATS`, and
  `PRIVACY_STATS` over SWD.

## Board verification record (PR #92 pre-merge)

- **10/10 encrypted bonded reconnect vs Linux BlueZ** (PR #92 pre-merge commit
  `1d67663`, `--features privacy,long-run`, CH582M board vs Linux BlueZ):
  `_ebss = 0x200046a4`, `14,684 B` link-time static stack gap, `12,240 B`
  measured peak stack (`2,444 B` headroom); `HOST_STATS` `connections=10,
  disconnects=10, reads=10, writes=1, value=0xddccbbaa, errors=0`, `TX_LATE=0`,
  `SUPV=0`, `BRIDGE_FAIL=0`.
- **30-minute sustained encrypted run vs Linux BlueZ** (PR #92 pre-merge commit
  `8117daa`, `--features privacy,long-run-1800`, CH582M board vs Linux BlueZ):
  `_ebss = 0x20004734`, `14,540 B` link-time static stack gap, `12,240 B`
  measured peak stack (`2,300 B` headroom); `1,800.0 s`
  (`STATS[32]=1,800,001,808 us`), `44,348` events, `45,871` TX/RX PDUs,
  `SUPV=0`, `BRIDGE_FAIL=0`, `errors=0`, `max_steady_poll=1,057 us` (`TX_LATE`
  was not separately recorded on this run).
- **Dual-board supervision-timeout recovery** (dual CH582M boards, plus Linux
  BlueZ GATT reconnect check): both peripheral walk-away (central halted
  mid-link -> peripheral recovered advertising and served BlueZ GATT R/W) and
  central peer-vanish (peripheral halted -> central recorded
  `HCI_ERROR_CONNECTION_TIMEOUT` `0x08` without fault) passed.
