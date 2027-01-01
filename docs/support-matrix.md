---
created_at: "2026-12-28T21:36:09+08:00"
updated_at: "2027-01-01T12:58:56+08:00"
---

# WCH BLE / 2.4G MCU Support Matrix

CH573 and CH592 updated 2026-12-31. The original matrix landed in PR #71. Per-capability evidence is in [ble-capability-parity.md](ble-capability-parity.md); open work is in [BACKLOG.md](../BACKLOG.md); backend and example navigation is in [FAMILIES.md](../FAMILIES.md).

## Status grades

| Grade | Meaning |
| --- | --- |
| `N/A` | Not supported by the hardware |
| `out-of-scope` | Deliberately not pursued (LE Coded PHY, proprietary 2.4G, OTA/DFU) |
| `absent` | No implementation, or the backend is still a stub |
| `code` | Builds or links; no host or board result |
| `host-tested` | Host tests pass; no board result |
| `board-verified` | Recorded run on a named board and probe; covers only the recorded subset |
| `prod-ready` | Meets every exit criterion of a readiness tier below, with long-run and recovery evidence. No chip qualifies yet |

Other markers: `peer-limited`, `SRAM-limited`, `TBD` (not confirmed from an official source).

## Hardware baseline

Flash is the total FlashROM, except CH32V208, whose 480 KB is CodeFlash and excludes its 28 KB bootloader. Clock is the maximum system clock.

| Chip | Core / clock | Bluetooth | PHY | Flash | SRAM | Notable | Official EVT BLE library | wchble backend |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| CH570 | QingKe RISC-V3C / 100 MHz | No official BLE support (2.4G only) | 2.4G 1M/2M | 256 KB | 12 KB | AES-128 | None; 2.4G `libCH57xRF.a` | None |
| CH572 | QingKe RISC-V3C / 100 MHz | BLE 5.0 | 2M/1M | 256 KB | 12 KB | AES-128 | `libCH572BLE_PERI.a` (broadcaster and peripheral roles only) | `ch572` (stub) |
| CH571 | QingKe RISC-V3A / 60 MHz | BLE 4.2 | 1M | 256 KB | 18 KB | AES-128 | `libCH57xBLE.a` (inferred; no CH571 EVT) | None |
| CH573 | QingKe RISC-V3A / 60 MHz | BLE 4.2 | 1M | 512 KB | 18 KB | AES-128 | `libCH57xBLE.a` | `ch573` |
| CH581 | TBD | TBD | TBD | TBD | TBD | TBD | TBD (CH585 EVT HAL has a CH581M branch) | None |
| CH582M / CH582F | QingKe RISC-V4A / 80 MHz | BLE 5.3 | 2M/1M/500K/125K | 512 KB | 32 KB | AES-128 | `LIBCH58xBLE.a` | `ch583` |
| CH583M | QingKe RISC-V4A / 80 MHz | BLE 5.3 | 2M/1M/500K/125K | 512 KB | 32 KB | AES-128 | `LIBCH58xBLE.a` | `ch583` |
| CH584 | QingKe RISC-V3C / 78 MHz | BLE 5.4 | 2M/1M | 512 KB | 96 KB | AES-128, NFC | `libCH58xBLE.a` (CH585 EVT) | None |
| CH585 | QingKe RISC-V3C / 78 MHz | BLE 5.4 | 2M/1M | 512 KB | 128 KB | AES-128, NFC, USB HS | `libCH58xBLE.a` | `ch585` |
| CH591 | QingKe RISC-V4C / 80 MHz | BLE 5.4 | 2M/1M | 256 KB | 26 KB | AES-128 | `LIBCH59xBLE.a` (inferred; no CH591 EVT) | None |
| CH592 | QingKe RISC-V4C / 80 MHz | BLE 5.4 | 2M/1M | 512 KB | 26 KB | AES-128 | `LIBCH59xBLE.a` | `ch592` |
| CH595 | QingKe RISC-V3C / 80 MHz | BLE 5.4 | 2M/1M | 256 KB | 32 KB | AES-128 | `libCH59xBLE.a` | `ch595` (stub) |
| CH596 | QingKe RISC-V3C / 80 MHz | BLE 5.4 | 2M/1M | 256 KB | 32 KB | AES-128, 1.2–1.8 V supply (datasheet V1.1) | CH595 EVT library (inferred) | None |
| CH587 | QingKe RISC-V3C / 124 MHz (datasheet V1.2; V1.0 listed 120 MHz) | BLE 5.4 | BLE 2M/1M; 2.4G up to 4M | 512 KB (CH587M/F/D) / 1 MB (CH587W) | 256 KB | AES-128, AES-CCM, ECC accelerator, NFC | CH587EVT v1.3 `libCH58xBLE.a` (`BLE6_LIB_V1.0`), separate family | None |
| CH32V208 | QingKe V4C / 144 MHz | BLE 5.3 | 2M/1M | 480 KB | 64 KB | CRC unit only; Ethernet, CAN | `libwchble.a` | `ch32v208` |

CH578/CH579 are ARM Cortex-M0 BLE 4.2 parts and are out of scope.

## Official EVT binary library families

Chips that ship the same EVT library are expected to share the same BLE capability ceiling and RF driver, differing mainly in memory, peripherals and package.

| Library family | EVT | Library | Version string | Size (bytes) | SHA-256 (first 12) | wchble backend |
| --- | --- | --- | --- | --- | --- | --- |
| CH570 (2.4G-only) | CH572EVT | `libCH57xRF.a` | `CH57x_RF_BASIC_LIB_V1.2.0` | 24,044 | `dbc7d38e7a78` | None |
| CH572 | CH572EVT | `libCH572BLE_PERI.a` | `CH572_BLE_PERI_LIB_V1.4.1009` | 611,066 | `87239b97db19` | `ch572` (stub) |
| CH571/CH573 | CH573EVT | `libCH57xBLE.a` | `CH57x_BLE_LIB_V2.20` | 879,748 | `419224cc2866` | `ch573` |
| CH582/CH583 | CH583EVT | `LIBCH58xBLE.a` | `CH58x_BLE_LIB_V2.13` | 1,144,872 | `13bd910bc647` | `ch583` |
| CH584/CH585 | CH585EVT | `libCH58xBLE.a` | `CH585_BLE_LIB_V1.5.1109` | 1,400,364 | `ad9798cb7ea3` | `ch585` |
| CH584/CH585 | CH585EVT | `libCH58xBLE_PERI.a` | `CH585_BLE_LIB_V1.5.1109` | 1,132,360 | `2e009252ad36` | `ch585` |
| CH591/CH592 | CH592EVT | `LIBCH59xBLE.a` | `CH59x_BLE_LIB_V1.4.4` | 1,201,408 | `d2027de9e84b` | `ch592` |
| CH595/CH596 | CH595EVT | `libCH59xBLE.a` | `CH59x_BLE_LIB_V1.0.3` | 1,137,654 | `380f70e53741` | `ch595` (stub) |
| CH587/CH586 | CH587EVT (v1.3) | `libCH58xBLE.a` | `BLE6_LIB_V1.0.1125` | 1,083,380 | `e3d3472e1042` | None |
| CH587/CH586 | CH587EVT (v1.3) | `libCH58xBLE_PERI.a` | `BLE6_LIB_V1.0.1125` | 827,946 | `c9ff1f5e7dbb` | None |
| CH32V208 | CH32V20x EVT | `libwchble.a` | `CH32V20x_BLE_LIB_V1.40` | 1,217,020 | `30ae6bbe3f06` | `ch32v208` |

Findings:

- **Same name, different library.** CH592 and CH595 both ship `libCH59xBLE.a`, but the binaries and versions differ. CH583 and CH585 libraries both carry `CH58xBLE` in the name and are also different binaries. CH587 also calls its archives `libCH58xBLE.a` / `libCH58xBLE_PERI.a`, but the string is `BLE6_LIB_V1.0.1125` (header `VER_FILE "BLE6_LIB_V1.0"`), it bundles new objects (`ll_monitored.o`, `tmos_int.o`), and its ROM image is `CH587BLE_ROMx.hex`: treat it as a separate family, not a CH585 build.
- **CH587 ships low-level sources.** The CH587EVT `EXAM/BLE/LIB` directory carries `ip_core.c/.h`, `rfend.c`, `rf_ip.c/.h` and `tmos.c/.h` as C sources; its archive has no `bb.o`, `lle.o`, `rfend.o` or `rf_ip.o` (63 objects vs 88 in CH585, CH585-only includes `P256_ECDH_RISCV.o`, `aes_soft.o`, the `rf_*` set and `tmos.o`/`tmos_hw.o`).
- **CH584 vs CH585.** Both link the same `.a`, but the fixed-library ROM images `CH584BLE_ROMx.hex` and `CH585BLE_ROMx.hex` differ: about 94.3% of bytes at shared addresses match.
- **Low-level objects differ across families.** `bb.o`, `lle.o`, `rfend.o` and `ll_core.o` have distinct hashes in every EVT. All BLE libraries export the same low-level entry points (`BLE_LibInit`, `BB_DevInit`, `LLE_DevInit`, `RFEND_DevInit`, `LL_Init`). Exported-symbol overlap is 91–96% among the CH582/CH583, CH591/CH592, CH595/CH596 and CH32V208 libraries, 85–89% between CH584/CH585 and those, and lower for CH571/CH573 and CH572. CH587 sits below the band against the CH58x families (on the same basis, 80% overlap with CH585 and 88% with CH583) and has no prebuilt `bb.o`/`lle.o`/`rfend.o`, so its driver code is not the CH585 one. Shared APIs do not mean identical drivers.
- **Grouping evidence.** CH582 and CH583: the openwch/ch582 and openwch/ch583 repository trees are identical. CH571/CH573, CH591/CH592 and CH595/CH596: shared datasheet and SFR chip IDs; the CH595 library header names CH595/CH596 and the CH595EVT project type is `CH595/6`. CH571, CH591 and CH596 have no separate EVT, so their grouping is inferred.
- **CH572 supports the broadcaster and peripheral roles only.** The openwch/ch570 README says the BLE role can only be initialized as a broadcaster or a peripheral. Its library has no central, master, initiator or observer objects and exports `GAPRole_PeripheralStartDevice` and `GAPRole_BroadcasterSetCB`; the CH572EVT BLE examples are peripheral examples.
- **CH570** has no official BLE support and uses only the 2.4G RF library, which contains RF objects and no link-layer or host objects.
- The fixed-library ROM images carry the same version string as their library. The CH595 ROM image is linked in the `0xC000` address range; the other families use `0x40000`/`0x50000`. The BLE register window is at `+C000H` in every SFR header (`+C000H–DFFFH` on CH585, `+C000H–D3FFH` elsewhere).
- **Driver count.** There are eight BLE library families. wchble has working backends for five; CH572 and CH595/CH596 are stubs and CH587/CH586 has no backend. Sibling chips (CH571, CH582, CH584, CH591, CH596) should not need a new RF driver, but only CH582M has its own board record.
- CH585 and CH592 share wchble's CH58x/CH59x radio runtime even though their official libraries are different families.

## Chip × capability matrix

The [CH592 evidence](ble-capability-parity.md#ch592-evidence) spans separate
images on 26 KiB SRAM. A PHY listed for a Peripheral link does not carry
over to the Central or HID application. [Build profiles](../FAMILIES.md#ch592-builds)
also differ in packet capacity. Board results below cover only the named
procedures.

| Capability | CH572 | CH573 | CH582M | CH583M | CH585 | CH592 | CH595 | CH32V208 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| RF smoke | `absent` | `board-verified` | `board-verified` | Unverified (no CH583M board run) | `board-verified` | `board-verified` (2026-12-22) | `absent` | `board-verified` |
| Legacy advertising / scanning | `absent` | `board-verified` | `board-verified` | Unverified (no CH583M board run) | `board-verified` | `board-verified` ADV_IND, SCAN_RSP and passive target discovery | `absent` | `board-verified` |
| Peripheral connection | `absent` | `board-verified` | `board-verified` | Unverified (no CH583M board run) | `board-verified` | `board-verified` single link, [connect-only deadline and T_IFS](../examples/ch592-peripheral/README.md#bluez-deadline-checks) | `absent` | `board-verified` |
| Trouble Host / GATT | `absent` | `board-verified` | `board-verified` | Unverified (no CH583M board run) | `board-verified` | `board-verified` [LE 1M/2M Peripheral](../examples/ch592-trouble-adv/README.md#peripheral-measurements) | `absent` | `board-verified` |
| Reconnect and long-run stability | `absent` | [BlueZ reconnect, deadline expiry and two 1,800 s holds](../examples/ch573-trouble-adv/README.md#reconnect-checks) verified. A repeat timed out. Physical stop timeout open | `board-verified` (10/10 bonded reconnect, 1800 s hold, supervision recovery; #92) | Unverified (no CH583M board run) | Partial: 360 s run passed; long-run item open | `board-verified` plain BlueZ 10/10, separate 1,800 s hold and injected-loss recovery | `absent` | Partial: long-run item open |
| LESC security and bonding | `absent` | [`SRAM-limited`](../examples/ch573-trouble-adv/README.md#smp-stack-audit) for Trouble LESC, Legacy-enabled SMP and DataFlash bonding even with global `z` | `board-verified` (#74) | Deferred (shares `ch583`) | `board-verified` | `board-verified` [Just Works, DataFlash, 10/10 encrypted reconnects with static advertiser](../examples/ch592-secure/README.md#board-checks) | `absent` | `board-verified` |
| Privacy (RPA / FAL) | `absent` | [Volatile local RPA and FAL](../examples/ch573-trouble-adv/README.md#volatile-privacy-and-filtering) `board-verified`, bonded resolution unverified | `board-verified` (#74) | Deferred (shares `ch583`) | `board-verified` | `board-verified` local rotation, peer RPA resolution, FAL and [local RPA reconnects](../examples/ch592-secure/README.md#bonded-reconnect-to-a-local-rpa) with BlueZ active scan refresh | `absent` | `board-verified` |
| LE 2M connection | `absent` | `N/A` | `board-verified` (#74) | Deferred (shares `ch583`) | `board-verified` | `board-verified` plain Peripheral | `absent` | `board-verified` |
| DLE / CSA #2 | `absent` | [124-octet DLE with prefetch](../examples/ch573-trouble-adv/README.md#dle-response-timing) `board-verified`, 251 octets `SRAM-limited`, CSA #2 unverified | `board-verified` (#74) | Deferred (shares `ch583`) | `board-verified` | `board-verified` 251 octets and CSA #2 on plain Peripheral. [1,064 µs per direction](../examples/ch592-trouble-adv/README.md#short-dle-time-limits) on 1M → 2M | `absent` | `board-verified` |
| Central role | `absent` | [Single-link 1M GATT client](../examples/ch573-central/README.md) `board-verified` | `board-verified` (#76) | Deferred (shares `ch583`) | `board-verified` | `board-verified` [one LE 1M GATT client link by address](../examples/ch592-central/README.md), CSA #1 | `absent` | `board-verified` |
| Dual role / multi-link | `absent` | `absent` | `absent` (`SRAM-limited` for 1P+1C, #79) | Deferred (shares `ch583`) | 1P+1C `board-verified`; 1P+3C `host-tested`, `peer-limited` | [1P+1C](../examples/ch592-central/README.md#concurrent-1p1c) `board-verified` with Linux BlueZ first and CH582M second. Two of six resets passed the zero-late gate. Four links disabled | `absent` | 1P+1C `board-verified`; 1P+3C `SRAM-limited` |
| Extended / periodic advertising | `absent` | `N/A` | `board-verified` (#75) | Deferred (shares `ch583`) | `board-verified` | `board-verified` [one set, common AUX and periodic TX](../examples/ch592-ext-adv/README.md) on 1M/2M secondary. Final SyncInfo [budget gap](../BACKLOG.md#ch592-review-follow-ups) | `absent` | `board-verified` |
| Extended scan / periodic sync | `absent` | `code` | `board-verified` (#75) | Deferred (shares `ch583`) | `board-verified` | `board-verified` [passive 1M primary, one AUX and sync on 1M/2M secondary](../examples/ch592-ext-scan/) | `absent` | `board-verified` |
| HID / HOGP | `absent` | [Peripheral keyboard](../examples/ch573-hid-keyboard/README.md) `board-verified` (unencrypted BlueZ ATT), central HOGP `absent` | Peripheral HID `board-verified` (#78); central HOGP `SRAM-limited` (#79) | Deferred (shares `ch583`) | Peripheral HID `board-verified`; central HOGP partial | [Peripheral keyboard](../examples/ch592-hid-keyboard/README.md) `board-verified` with Linux BlueZ direct ATT (encrypted and plain), [Central keyboard client](../examples/ch592-hogp/README.md) `board-verified` in encrypted Report mode | `absent` | Peripheral HID `board-verified`; central HOGP `code` |
| DTM | `absent` | [1M RX and TX](../examples/ch573-dtm/README.md) `board-verified` | `board-verified` (#75) | Deferred (shares `ch583`) | `board-verified` | `board-verified` [in-process 1M/2M RX and TX](../examples/ch592-dtm/README.md), no H4 | `absent` | `board-verified` |
| Proprietary 2.4G | `out-of-scope` | `out-of-scope` | `out-of-scope` | `out-of-scope` | `out-of-scope` | `out-of-scope` | `out-of-scope` | `out-of-scope` |
| OTA / DFU | `out-of-scope` | `out-of-scope` | `out-of-scope` | `out-of-scope` | `code`; BLE DFU deferred | `out-of-scope` | `out-of-scope` | `out-of-scope` |
| LE Coded PHY | `N/A` | `N/A` | `out-of-scope` | `out-of-scope` | `N/A` | `N/A` | `N/A` | `N/A` |

OTA/DFU is deferred because the secure image (345,384 B) exceeds the 216 KiB slot.

## Product-readiness tiers

| Tier | Exit criteria |
| --- | --- |
| **Basic Peripheral** | Connectable legacy advertising with SCAN_RSP; Trouble Host GATT discovery, read, write and notify against at least two peer types; automatic re-advertising and at least 10 reconnects; disconnect, supervision timeout and local deadline expiry reported to the Host and recovered; a finite long run (suggested 30 minutes or more) without supervision loss or panic; recorded image hash, probe, peer and failures |
| **Secure Peripheral** | Basic Peripheral, plus LESC pairing and bonding, encrypted reconnect from a bond, re-pairing after bond deletion, privacy (RPA rotation, FAL), connection parameter update, CSA #2, and LE 2M and DLE where the hardware supports them |
| **Central & Advanced** | Secure Peripheral, plus central connection and GATT client, central-side LESC/HOGP, dual role (1P+1C), and, as the product requires, multi-link, extended/periodic advertising, extended scan/sync and DTM |

Readiness is judged per tier. Each tier includes the exit criteria of the tiers before it, so an unmet Basic Peripheral item also keeps Secure Peripheral and Central & Advanced open. Gaps listed for one tier do not block a lower tier.

| Chip | Basic Peripheral | Secure Peripheral | Central & Advanced |
| --- | --- | --- | --- |
| CH585 | Not `prod-ready`. Peripheral GATT is `board-verified` with macOS and Android. Remaining: long-run stability (longest recorded run is 360 s; 30 minutes or more required), supervision-timeout recovery on hardware, and the Issue #9 TX timeout quiescence / single-instance hardware ownership audit. Not blocked by Central HOGP or 1P+3C | Not `prod-ready`. LESC, bonding, privacy, CSA #2, DLE and LE 2M are `board-verified`. Remaining: the same three Basic Peripheral items | Not `prod-ready`. Central connection, dual role (1P+1C), extended/periodic advertising, extended scan/sync and DTM are `board-verified`. Remaining: peripheral-initiated L2CAP Connection Parameter Update response, the parameter-request clause of the real-device HOGP test, dual-role peripheral-first connect order and Create Connection Cancel with a live link, scan policy 0 duplicate filtering, two-link ACL credit streaming on hardware, and initiator handling of resolved identity addresses. 1P+3C is `host-tested`, `peer-limited` |
| CH32V208 | Not `prod-ready`. Peripheral GATT is `board-verified`. Remaining: library-level long-run stability and supervision-timeout recovery; the single-link peripheral crate split of 2026-12-19 has not been re-run on the board | Not `prod-ready`. LESC, bonding, privacy, CSA #2, DLE and LE 2M are `board-verified`. Remaining: the Basic Peripheral items | Not `prod-ready`. Central connection, dual role (1P+1C), extended/periodic advertising, extended scan/sync and DTM are `board-verified`. Remaining: HOGP/LESC central builds but is not board-verified; the dual-role crate split of 2026-12-19 has not been re-run on the board. 1P+3C is `SRAM-limited` |
| CH592 | Not `prod-ready`. The [active scan response build](../examples/ch592-trouble-adv/README.md#active-scan-response-and-reconnect-checks) passed Linux GATT reconnects and a local deadline check. Three [supervision losses](../examples/ch592-trouble-adv/README.md#interrupted-linux-hold) showed stalled ACKs. The physical cause remains open. On the same release [macOS](../examples/ch592-trouble-adv/README.md#corebluetooth-on-the-same-release) passed three GATT cycles after a timeout. Repeats were unreliable and air confirmation is pending. The separate connect-only build passed its 360 s deadline check. Hardware fault checks remain open | Not `prod-ready`. [Strict enrollment](../examples/ch592-secure/README.md#strict-store-enrollment-and-reconnect), re-enrollment after deletion, 10/10 encrypted reconnects, connection updates and direct ATT HID verified. Six [local RPA reconnects](../examples/ch592-secure/README.md#bonded-reconnect-to-a-local-rpa) passed with a BlueZ active scan refresh. Basic Peripheral gates remain open. [244-byte encrypted GATT](../examples/ch592-secure/README.md#encrypted-gatt-with-bounded-buffers) passed 10/10 reconnects with each pool and a 30-minute four-packet run on Linux | Not `prod-ready`. [Paired termination traces](../examples/ch592-central/README.md#paired-termination-audit) show response loss and supervision closes. [Non-bonding LESC and Report mode](../examples/ch592-hogp/README.md) passed with one keyboard. Late transmissions occurred and one link timed out after the HID checks. [1P+1C](../examples/ch592-central/README.md#paired-resets) recorded overlapping GATT traffic and both termination ACKs with 3,556 B left. Late TX occurred on four resets. Extended and periodic tests use isolated peers |
| CH582M | Not `prod-ready`. Against Linux BlueZ: Trouble GATT discovery, read/write, notification, and 10/10 encrypted bonded reconnect (`main` `70ed723`, `privacy,long-run`, ELF SHA-256 `89b2ce2b5804ba77b951d9b2362e7dd0eadc015bab34ddfbd89241b0dc8763fd`, `_ebss = 0x2000468c`, `14,708 B` link-time static stack gap, `12,272 B` peak stack, `2,436 B` headroom, `TX_LATE = 1`, `SUPV = 0`, `BRIDGE_FAIL = 0`, `errors = 0`, `1,514` events) are `board-verified` (#68, #81, #92, #93); a 30-minute sustained encrypted run (`8117daa` PR #92 pre-merge, `privacy,long-run-1800`, `_ebss = 0x20004734`, `14,540 B` static stack gap, `12,240 B` peak stack, `2,300 B` headroom, `1,800.0 s`, 44,348 events, `SUPV = 0`, `errors = 0`; `TX_LATE` and ELF hash not separately recorded) is also `board-verified`. On dual CH582 boards (PR #92 pre-merge, with BlueZ GATT reconnect verifying peripheral recovery): supervision-timeout recovery (peripheral walk-away and central peer-vanish) is `board-verified` (#92). Remaining: a second peer type (macOS/Android/iOS), the library-wide Issue #9 TX timeout quiescence / single-instance ownership audit, and optional `TX_LATE = 0` / 1M & 2M air `T_IFS` calibration. CH583M separate board validation is deferred (shares `ch583` backend) | Not `prod-ready`. LE 2M, LESC bonding, RPA/FAL privacy, 251-byte DLE, CSA #2 (#74), 10/10 bonded reconnect, 1800 s encrypted hold (#92), and Peripheral HID keyboard (`examples/ch582-hid-keyboard`, #78) are `board-verified` against BlueZ. Remaining: the Basic Peripheral items | Not `prod-ready`. DTM 1M/2M, extended/periodic adv, and extended scan/sync (#75) plus single-link Central GATT client (#76) are `board-verified` on dual CH582 boards. Concurrent 1P+1C / Central HOGP is `SRAM-limited` on 32 KiB SRAM (`dual-link` + Trouble dual-role uses 16,329 B static `.data+.bss` + >16,976 B stack, >33.3 KiB > 32 KiB, #79) |
| CH573 | Not `prod-ready`. Trouble GATT is `board-verified` with macOS, Android and Linux BlueZ. BlueZ verified reconnect, budget expiry and a [30-minute hold](../examples/ch573-trouble-adv/README.md#rx-stop-timing-and-long-hold). A repeat timed out. Sustained reliability, a physical stop timeout and one historical panic remain open. | Not `prod-ready`. LESC and Legacy are `SRAM-limited`. Separate unencrypted P5 builds verified 124-octet DLE and volatile local RPA with FAL. No LE 2M | Not `prod-ready`. Single-link Central is `board-verified` with a CH582 GATT server. Peripheral HID is verified over unencrypted ATT. Dual role and central HOGP are `absent`; extended scanning is `code`; extended/periodic advertising is `N/A` |

## Sources and open questions

Hardware: WCH datasheets CH572/CH570 V1.0, CH573/CH571 V2.3, CH583/CH582 V1.9, CH585/CH584 V1.6, CH587/CH586 V1.2 (2026-12-22; V1.0 listed 120 MHz and AES-128 only), CH592/CH591 V1.9, CH595 V1.1, CH596 V1.1, CH32V208 V2.6, and the wch.cn product pages. EVT libraries: openwch/ch570, ch583, ch585, ch592, ch32v20x, plus the local CH572EVT, CH573EVT, CH583EVT, CH585EVT (v1.9), CH587EVT (v1.3, 2026-12-18), CH592EVT and CH595EVT copies.

- **CH581:** no official product page or datasheet entry. CH585 EVT and the product guide suggest a CH585-family BLE 5.4 part; memory, PHY and library are TBD.
- **CH584X:** flash entry in the selection table looks misprinted.
- **CH32V208:** hardware AES for BLE link encryption is TBD.
- **CH587:** CH587EVT v1.3 uses `libCH58xBLE.a` / `libCH58xBLE_PERI.a` named as CH58x but versioned `BLE6_LIB_V1.0.1125`, with its own `CH587BLE_ROMx.hex` and low-level sources in the LIB directory. No wchble backend. The EVT also ships `EXAM/ECC` (P-192/P-224/secp256r1/secp256k1 accelerator), hardware AES-CCM, and `PeripheralSC` with a hardware AES/ECC demo whose comment warns that hardware AES conflicts with the BLE baseband (mask BLE/RTC interrupts while accessing it). The EVT has `SYNC_ADV`/`SYNC_SCAN` but no PAwR examples.
