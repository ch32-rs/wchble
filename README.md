# wchble

Embassy-style Bluetooth Low Energy layer for WCH MCUs, consumed by
[`ch32-hal`](https://github.com/ch32-rs/ch32-hal) and
[`ch5xx-hal`](https://github.com/ch32-rs/ch5xx-hal) — not a standalone firmware
crate.

HALs own clocks, NVIC, Embassy executor, and board bring-up. This crate owns
the radio → link layer → soft HCI path that Trouble Host drives,
mirroring how Embassy splits [`bt-hci`](https://github.com/embassy-rs/bt-hci) +
[`trouble`](https://github.com/embassy-rs/trouble) from chip HALs.

```text
Trouble Host          (in HAL examples / apps)
    ↕  bt-hci (in-process soft HCI)
wchble::hci
    ↕
wchble::ll            # Rust link layer
    ↕
wchble::rf            # pure Rust MMIO radio HAL
    ↕
ch32-hal / ch5xx-hal  # RCC BLE clock, HSE trim, IRQ install, time
```

For chip-specific code, examples and roadmap scope, see [chip and family navigation](FAMILIES.md).
Open work and acceptance gates are in [BACKLOG](BACKLOG.md). The
[BLE capability parity map](docs/ble-capability-parity.md) compares the WCH
official EVT example surface with what this repository actually implements,
with per-chip evidence grades. The
[support matrix](docs/support-matrix.md) summarizes chip hardware, EVT library
families, capability grades, and product-readiness tiers.
The [firmware resource guide](docs/resource-profiles.md) covers ELF budgets,
HCI queue sizes and SRAM code placement.
Use the [symptom index](docs/pitfalls.md) to find known bring-up issues
and the [diagnostic guide](docs/diagnostics.md) to check them on a host or board.

CH57x bring-up uses **CH573**. Verify the target and probe before flashing.

RF backends (cfg-per-family under `src/rf/family/`):

| Feature | Status |
| --- | --- |
| `ch32v208` | DevInit/cal + channel/shut/tx_basic/rx_basic/ISR (open `wch_rf`); [on-target RF smoke](examples/ch32v208-rf-smoke/README.md) records a 2026-11-08 run; `LinkRadio` backend drives the shared link engine in [`examples/ch32v208-ble`](examples/ch32v208-ble) — advertising, SCAN_RSP and one accepted connection verified on air (2026-12-05, Android and macOS peers, nRF sniffer T_IFS 150 µs) |
| `ch572` | CH5xx map + unique new-table constants (`0x64` / `0x16000F`); MMIO TBD |
| `ch573` | LE 1M with 18 KiB SRAM and DMA at `0x20004000..0x20008000`. Verified [advertising](examples/ch573-adv), [passive scanning](examples/ch573-observer), [Peripheral GATT and reconnect](examples/ch573-trouble-adv/README.md#reconnect-checks), [single-link Central](examples/ch573-central/README.md), [1M DTM](examples/ch573-dtm/README.md) and [unencrypted HID keyboard](examples/ch573-hid-keyboard/README.md). Separate P5 images verify [124-octet DLE](examples/ch573-trouble-adv/README.md#dle-response-timing) and [volatile RPA/FAL](examples/ch573-trouble-adv/README.md#volatile-privacy-and-filtering). [Trouble SMP and bonding](examples/ch573-trouble-adv/README.md#smp-stack-audit) are `SRAM-limited`. |
| `ch583` | iSLER-based polling RF init/cal + LE 1M/2M TX/RX — **verified on CH582M** ([RF smoke](examples/ch582-rf-smoke)); LE 1M/2M, LESC bonding, RPA/FAL privacy, 251-byte DLE, CSA #2, 10/10 bonded reconnect (`TX_LATE = 1` / `1,514` events, `SUPV = 0`, `errors = 0`), and a 1,800 s sustained encrypted run verified on CH582M against Linux BlueZ ([Trouble GATT](examples/ch582-trouble-gatt/README.md)), plus dual-board DTM, extended/periodic adv & scan/sync, central GATT, and supervision-timeout recovery ([support matrix](docs/support-matrix.md)) |
| `ch585` | DevInit/cal + channel/shut/tx_basic/rx_basic (carved CH585EVT lib) — **verified on air** (`examples/ch585-rf-smoke`) |
| `ch592` | [CH592 on 26 KiB](#ch592-on-26-kib) · RF, Peripheral GATT and HID, single-link Central including a keyboard client, DTM, extended advertising and passive sync. Separate board-tested images. |
| `ch595` | Near-CH585 tables without `nCO2522` (`0x84` highs); MMIO TBD |

CH573 RF checks cover [TX](examples/ch573-rf-smoke) and
[byte-exact RX](examples/ch573-rx-smoke) with RSSI and the hardware
CRC verdict (`BB+0x38` bit 5). The LLE IRQ uses `install_ble_irq` and
PFIC VTF slots 2/3. The driver applies ten `TxPower` levels via
`set_tx_power` at initialization. A same-board vendor comparison on
2026-11-29 traced weak RSSI to channel programming and baseband setup.
Preserving `RFCTRL.SHUT` and setting `0x0100_8000` in `BB_DevInit`
restored RSSI from about −89 to −60 dBm, matching the vendor and sniffer
readings within a few dB.

Uncertain fields are tagged `UNCERTAIN` / `Certainty::*` for silicon debug.

> **RF/LL/HCI bring-up requires independent on-air verification.** A stale
> sticky W1C `TX_DONE` can make TX report success without transmitting; clear
> completion status before a new TX. Respect the radio's DMA alignment
> requirements and seed a valid AdvA. Verify radiation with a second receiver,
> not merely a TX completion or timeout.

This repository used to wrap closed WCH `.a` BLE libraries via bindgen. That
path is gone; the open register-level work continues from the CH32V208 NimBLE
RF bring-up (`wch_rf`).

## CH592 on 26 KiB

The [CH592 backend](src/rf/family/ch592.rs) supports LE 1M and LE 2M.
Choose an image by role. The BLE 5.4 hardware label does not imply
qualification or support for every optional procedure.

| Image | What ran on hardware | Boundary |
| --- | --- | --- |
| [Peripheral GATT](examples/ch592-trouble-adv/README.md#peripheral-measurements) | LE 1M/2M, 251-octet DLE, CSA #2, 10/10 reconnects, a 30-minute hold and recovery from injected RX loss | Unencrypted. [1,064 µs DLE limits](examples/ch592-trouble-adv/README.md#short-dle-time-limits) verified on a 1M → 2M link. |
| [Secure Peripheral](examples/ch592-secure/README.md#board-checks) | LESC Just Works, one DataFlash bond, peer RPA resolution and FAL, 10/10 encrypted reconnects with a static advertiser, [244-byte encrypted reads, writes and notifications for 30 minutes](examples/ch592-secure/README.md#encrypted-gatt-with-bounded-buffers) | [Six local RPA reconnects](examples/ch592-secure/README.md#bonded-reconnect-to-a-local-rpa) passed with a BlueZ active scan refresh. Passive initiation timed out. |
| [HID keyboard](examples/ch592-hid-keyboard/README.md) | Report and Boot reconnects with Linux BlueZ over encrypted and plain ATT | Direct ATT tests with released keys. Desktop input remains unverified. |
| [Central](examples/ch592-central/README.md) and [DTM](examples/ch592-dtm/README.md) | One LE 1M GATT client link and separate bidirectional 1M/2M radio tests with a CH582M peer | [Concurrent 1P+1C](examples/ch592-central/README.md#concurrent-1p1c) served concurrent Linux writes and a CH582M counter. Two of six resets passed the zero-late gate. |
| [Keyboard client](examples/ch592-hogp/README.md) | LESC pairing, encrypted HID discovery, LED write and read-back, key presses and releases | One CH582M keyboard in Report mode. No bonding. Late transmissions and a supervision close observed. |
| [Advertiser](examples/ch592-ext-adv/README.md) and [scanner](examples/ch592-ext-scan/) | Single AUX and periodic packets with 1M/2M secondary PHYs | Passive scan only. The finite advertiser can announce a final anchor beyond its budget. |

See the [image and build guide](FAMILIES.md#ch592-builds),
[measurements by revision](docs/ble-capability-parity.md#ch592-evidence),
[readiness criteria](docs/support-matrix.md#product-readiness-tiers) and
[remaining work](BACKLOG.md#ch592). No CH592 tier is `prod-ready`.

## Workspace

| Path | Role |
| --- | --- |
| `src/rf` | L0 radio HAL |
| `src/ll` | L2 link layer |
| `src/hci` | L3 soft HCI (`bt-hci` Controller) |
| `examples/` | Board examples for RF, controller procedures and Trouble applications |

On-target bring-up examples live in this repo while the HAL integration is in
flight; production firmware still belongs in the HAL repos.

## Features

```bash
# Radio / family only (HAL RF bring-up)
cargo check --locked --features ch32v208

# Soft HCI + LL surface for Trouble
cargo check --locked --features ch32v208,controller

# CH592 Peripheral controller tests on the host
cargo test --locked --lib --features ch592,controller,small-ram-highcode
```

Enable **at most one** chip feature (`ch32v208`, `ch572`, `ch573`, `ch583`,
`ch585`, `ch592`, `ch595`).

## HAL integration sketch

```rust,ignore
// inside ch32-hal / application after BLE AHB clock + HSE trim (IRQs still off):
use wchble::hci::{self, SoftRunner};
use wchble::rf::family::ch32v208::Ch32v208Radio;
use wchble::rf::txrx::RX_DMA_MIN;
use wchble::rf::Radio;

static RX: StaticCell<[u8; RX_DMA_MIN]> = StaticCell::new();
let mut radio = Ch32v208Radio::new(RX.init([0; RX_DMA_MIN]))?;
radio.init(&hal_clock)?; // LLE → RFEND → BB → cal; HAL enables NVIC after

let controller = hci::new(); // ExternalController<HciTransport, 4>
let mut soft = SoftRunner::new();
// soft.set_bd_addr([...]);

// join Trouble's runner with SoftRunner::run — SoftRunner must reply
// Command Complete or Host exec hangs waiting on the in-process channel.
// let stack = trouble_host::new(controller, &mut resources);
```

For on-target RF smoke before Trouble, see
[`examples/ch32v208-rf-smoke`](examples/ch32v208-rf-smoke),
[`examples/ch582-rf-smoke`](examples/ch582-rf-smoke), and the CH585 and CH592
RF smoke examples. The CH32V208 BLE example
([`examples/ch32v208-ble`](examples/ch32v208-ble)) brings up the same init
chain plus SoftRunner/Trouble Host and runs the shared link engine as a
connectable scannable advertiser; a minimal NUS GATT server (write → notify)
is new as of 2026-12-06. Verify transmitted packets with a second receiver.

## Status

**CH585 direct-radio bring-up** (2026-11-09):
[`ch585-scannable`](examples/ch585-scannable) has verified scan responses;
[`ch585-peripheral`](examples/ch585-peripheral) adds an unencrypted LE 1M,
CSA #1 connection prototype. macOS connect/hold/disconnect has passed ten
successive 10-second cycles with firmware data RX/TX evidence and a clean
360-second finite run. A separate 120-second client hold completed, but joint
firmware acceptance failed on a duration discrepancy and a later extra connection
with supervision timeout; it is not reported as passing. This example bypasses
the scaffold HCI runner: it is not yet a Trouble/GATT peripheral, and air IFS is
unmeasured.

**CH585 P4 real Host/GATT integration** (2026-11-10):
[`ch585-trouble-gatt`](examples/ch585-trouble-gatt) connects the event-level radio
pump to a bounded single-connection soft HCI/ACL bridge and real Trouble Host.
The native real-Host fixture passes discovery, read/write, notification, credit
recycling and reconnect tests. With nominal HSE/PLL timing and a corrected RX
completion deadline, two separate five-cycle macOS runs passed service/
characteristic discovery, reads, writes, verified sequence notifications,
unsubscribe and normal disconnect/reconnect. Each run completed 25 reads,
65 writes and 50 notifications, with clean finite RF finish and smoke recovery. Earlier failed attempts are retained. The original
single-cycle capture had a CRC-bad CONNECT and required forced shutdown. A separate
new capture verified all three connections, bidirectional data and notifications,
with clean SIGINT shutdown in that run. Packet evidence then exposed a receive
start/completion deadline mix-up; its correction reduced missed events from
168/339 to 1/172 and restored 1:1 data exchange in the captured links. Whole-run
sniffer following and orderly shutdown remain intermittent, not guaranteed.

The first manual P4 phone check succeeded on 2026-11-10: the user reports all
five requested steps (read, Write Request/readback, notifications, disabled-
notification write/read, disconnect/reconnect persistence) completed on Android,
and a later iOS attempt also succeeded, in one directly flashed 360-second window.
Firmware recorded four accepted connections and disconnects, six reads, five
writes, five queued notifications, `0xAAAAAAAA` final value, no Host/bridge/RF
stop/TX/RX/supervision error, and a clean 360.000021 s finish; smoke recovery and
discovery passed. Both platforms' counters share that window, so platform
attribution relies on the user's separate UI observations. This is one manual
session per platform, not the planned three isolated acceptance rounds or
wireless capture evidence; sustained reliability remains unverified.

The preflight defect is fixed in `tools/ch5xx-preflight`: one retained probe
session halts, stops the engine, requires two zero acknowledgements, verifies
the download and starts the image. Two clean three-cycle macOS acceptance runs
then passed with exactly three connections/disconnects, fifteen reads, thirty-
nine writes, thirty notifications and no missed events, retries, supervision or
bridge errors; smoke recovery passed both times. Earlier attempts are retained:
one had an extra connection while a phone was still present, and one hit a
transient download failure. Sustained reliability, supervision-timeout recovery,
queue-pressure stress and calibrated air timing remain unverified. Open gaps are
tracked in [`BACKLOG.md`](BACKLOG.md). See the example for the finite runner and
safety/recovery policy.

**CH585 P5 service expansion** (2026-11-10):
[`ch585-trouble-gatt`](examples/ch585-trouble-gatt) now also exposes the
standard Device Information Service (manufacturer/model/revision) and a Nordic
UART-style write/notify pipe. The native real-Host fixture covers DIS discovery
and reads plus a UART write/echo notification; a three-cycle macOS run read all
three information fields and echoed three distinct strings without RF, Host or
bridge errors, then restored smoke. ATT MTU remains 23, so long-data/MTU
negotiation and UART flow stress are not yet validated. See
[`BACKLOG.md`](BACKLOG.md).

**CH585 OTA slot-A layout** (2026-11-15):
[`ch585-ota-layout`](examples/ch585-ota-layout) links the app at `0x4000`
(slot A, 216 KiB) and leaves a four-byte jump at the reset vector `0x0`, so one
non-secure release ELF both resets into the slot and runs from it. After reset
the image advertised `wch585-ota` to a macOS CoreBluetooth scan (69
observations), and the board was restored to the smoke image. The stub stands
in for the real boot manager: an update still rewrites the whole image. Secure
builds of the trouble-host examples exceed one slot.

**CH585 X3 dual-link PP/CP subsets** (2026-11-18):
[`examples/ch585-trouble-gatt`](examples/ch585-trouble-gatt) can now drive two
links from one scheduler table. `--features pp` holds two peripheral links and
keeps advertising while a slot is free; `--features cp` holds one outbound
central link to an Android GATT server and one inbound peripheral link from a
macOS client in the same round. Both pass finite macOS/Android rounds (host two
connections/disconnects, clean rate and bridge error counters, smoke restored).
Plaintext PP/CP subsets landed first; `pp+secure` closed in PR #25 and central
encrypted outbound / HOGP host paths landed in PR #35. Still open: reverse CP
connect order and Create Connection Cancel on hardware (Phase 1 C4), the
Phase 1 A2 total ACL-credit streaming claim, and the rest of the X3.3
acceptance scope (see `BACKLOG.md`). Phase 1 central HOGP **code is merged**;
the milestone stays open until every Phase 1 gate PASSes.

**CH585 X2a extended advertising (advertiser subset)** (2026-11-20):
[`examples/ch585-trouble-gatt`](examples/ch585-trouble-gatt) with
`--features x2-ext-adv[-2m]` runs a real Trouble `advertise_ext` beacon:
ADV_EXT_IND on 37/38/39 pointing at a data-channel AUX_ADV_IND 600 µs out
(same scheduled-TX path, so the air gap equals the AuxPtr), rotating aux
channel, DID rotation and the LE extended advertising feature bit. Both N=1
rounds passed on hardware (1M and 2M secondary): `adv_tx==aux_tx==rounds`
(453/456), `aux_late==0`, `events` matching the 160 ms interval, aux air time
exactly 80+8n / 44+4n µs, and the Android non-legacy scanner received the full
128-byte CRC-32 marker byte-for-byte (`secondary_phy:2` on the 2M image);
nRF Connect corroborates the 1M round. The first hardware round exposed a real
defect: the `Advertiser` returned by `advertise_ext` was dropped, and its Drop
guard disabled the set right after enabling (a doubled `0x2039` in the
controller log); fixed by holding the Advertiser with a mutation-checked
fixture gate. Verified subset only: non-connectable, non-scannable, one set,
128-byte data; coexistence against a live link, periodic advertising and
PAwR remain open (see `BACKLOG.md`).

**CH585 X1b LE 2M PHY subset** (2026-11-19):
[`examples/ch585-trouble-gatt`](examples/ch585-trouble-gatt) with `--features
secure,x1b-2m` advertises the LE 2M feature bit and moves one peripheral link
through `LL_PHY_REQ`/`RSP`/`UPDATE_IND`. Both initiators passed N=1 on hardware
(Host `LE Set PHY` and an Android `setPreferredPhy`): `LE Read PHY` 2/2, and
encrypted ATT MTU 124 reads/writes/notifications ran at 2M with no CRC or
supervision errors. Verified subset only: one peripheral link to a 2M-capable
central. The 1M-only peer fallback, Coded PHY and Central-side PHY remain
uncovered, and `pp`/`cp` builds keep both bits clear (see `BACKLOG.md`).

**Soft HCI Phase B verified on air** (2026-11-08): `hci::new()` is
`bt_hci::ExternalController` over bounded embassy channels; `SoftRunner`
answers Reset / ReadBdAddr / event masks / LE buffer size / legacy adv cmds.
[`examples/ch32v208-trouble-adv`](examples/ch32v208-trouble-adv) joins
SoftRunner with a Trouble Host and advertises ADV_IND on 37/38/39; macOS
CoreBluetooth sees `wchble` (`RSSI ≈ -54`) via
`examples/ch32v208-trouble-adv/tools/scan_wchble.swift`. Next: SCAN_RSP /
connections (Phase C).

**BLE capability parity Phases 1–4** (2026-12-13): merged in PR #57. The
branch adds a four-slot 1P+3C link table (`multi-link`; host-tested, CH585
board round peer-limited), extended scanning and periodic sync on CH585
(board-verified against CH32V208 fixtures), and SoftRunner LE Direct Test
Mode (CH585 RX vs V208 TX, 1M/2M). Capability grades and open items:
[docs/ble-capability-parity.md](docs/ble-capability-parity.md),
[docs/support-matrix.md](docs/support-matrix.md), and
[`BACKLOG.md`](BACKLOG.md).

## License

Apache-2.0. See `LICENSE-APACHE`.
