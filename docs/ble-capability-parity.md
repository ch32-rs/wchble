---
created_at: "2026-12-11T22:49:00+08:00"
updated_at: "2026-12-31T17:54:15+08:00"
---

# BLE capability parity: WCH EVT examples vs wchble

Status: 2026-12-31. [CH592 peripheral measurements](../examples/ch592-trouble-adv/README.md#peripheral-measurements)
cover 1M/2M GATT, 251-octet DLE, CSA #2, ten reconnects, a 1,800 s hold
and supervision recovery after injected RX loss against Linux BlueZ.

Previous status: 2026-12-30. CH582M rows reflect `main` (`70ed723`, `ch582-trouble-gatt`
vs Linux BlueZ: 10/10 encrypted bonded reconnect with `TX_LATE = 1`, `SUPV = 0`,
`errors = 0`, ELF SHA-256 `89b2ce2b...`) and PR #92 pre-merge verification
(1,800.0 s sustained encrypted run on `8117daa` vs BlueZ, and dual-board
supervision-timeout recovery with BlueZ reconnect verification).
Previous status: 2026-12-28. CH592 rows reflect PR #70 (extended-scanner example and
status alignment), including a 2026-12-28 board round for passive extended
scan, AUX follow and periodic sync on 1M/2M secondary; no other board run was
made for this update.
Previous status: 2026-12-27. The CH582M Trouble GATT peripheral passed BlueZ
discovery, read/write/read-back, notification, reconnect, and a 275.644-second
hold (later superseded by the 2026-12-30 PR #92 10/10 reconnect and 1,800.0 s
runs). CH583M board validation is deferred (shares `ch583`).
Previous status: 2026-12-25. CH592 rows updated on branch
`ch592-p3-peripheral`, rebased onto `main` @ `f18131a`. Previous status:
2026-12-22, `main` @ `23fd1c5`, after the RF smoke re-run.

Previous status: 2026-12-20, `main` @ `196ba68` plus the `ch32v208-parity`
branch commits. V208 CP dual-role now lives in `examples/ch32v208-cp-gatt`
(crate split 2026-12-19, not re-run on the board). HOGP on that crate builds/links (binary)
after `codegen-units = 1`; board not verified. HID privacy/FAL was re-run
2026-12-20 after the `9d0056f` CCCD snapshot fix. The phase work was
originally merged in PR #57 (`16ec2dc`).

This document maps the BLE capability surface of the WCH official EVT
examples to what this repository actually implements. It is deliberately
conservative: an official example folder is not evidence that the chip, the
vendor library, or wchble supports the capability; a wchble module is not
evidence that the capability works on air. Each row states the source that was
read and the current evidence grade.

## Evidence grades

| Grade | Meaning |
| --- | --- |
| `board-verified` | A recorded run on a named board and probe, with image hash, peer and result. |
| `host-tested` | Unit/integration tests or a host-side fixture pass; no board claim. |
| `code` | Code exists and builds; no host or board claim. |
| `unverified` | Code or documentation exists but the claimed behaviour was not exercised. |
| `absent` | No implementation in this repository. |
| `external-evidence` | The official example exists only in an external repository; its behaviour was read there, not run locally. |

Rules:

- Official EVT rows were checked by reading `*_main.c`, the role/profile
  sources, `CONFIG.h`, and the library headers. Folder names alone were not
  used.
- `local-docs/` is an optional, separately managed local repository. A
  `board-verified` row may cite a local result path; when `local-docs` is not
  present, the row keeps the date/board/probe summary and says the raw record
  is local-only.
- CH32V208 BLE examples are not in the local `CH32V20xEVT` extraction (only
  `EVT/EXAM/SRC` is present). Rows sourced from
  `openwch/ch32v20x` are marked `external-evidence` with the commit.
- Board identity must be re-checked for every hardware session.

## Official inventory

### GAP roles and connection scale

| Capability | Official source (CH585 EVT unless noted) | What the source actually does | wchble status | Gap / disposition |
| --- | --- | --- | --- | --- |
| Broadcaster | `EXAM/BLE/Broadcaster/APP/broadcaster.c` | `GAPRole_BroadcasterInit`; `GAP_ADTYPE_ADV_NONCONN_IND`; 100 ms interval | `board-verified` legacy `ADV_NONCONN_IND` on CH573/CH585 (`src/ll/adv.rs`, `examples/ch585-rf-smoke`, `examples/ch573-adv`) | None for legacy broadcaster |
| Observer | `EXAM/BLE/Observer/APP/observer.c` | `GAPRole_ObserverInit`; active scan `TRUE`; 4.8 s scan duration | `board-verified` passive legacy observer (`src/ll/scan.rs`, `examples/ch573-observer`, `examples/ch585-observer`); active scan exists separately (`ch573-scanner`, `ch585-active-scanner`) | Active scan default differs; no legacy gap |
| Peripheral | `EXAM/BLE/Peripheral/APP/peripheral.c` | `GAPRole_PeripheralInit`; `ADV_IND` + scan response; 2M request after connect | `board-verified` single-link peripheral (`src/ll/link.rs`, `examples/ch585-peripheral`, `examples/ch32v208-ble`) | 2M only on CH585/CH592/V208; no Coded |
| Central | `EXAM/BLE/Central/APP/central.c` | `GAPRole_CentralInit`; GATT client discovery/read/write; 2M request | `board-verified` single-link central + GATT client on [CH573 with a CH582 peer](../examples/ch573-central/README.md) (LE 1M), [CH592 with a CH582M peer](../examples/ch592-central/README.md) (LE 1M) and CH585 (`src/ll/link/central.rs`, `examples/ch585-central`); V208 uses scheduled `tx_basic` initiate (auto-TIFS `0xD9` dead on silicon; `CONNECT_OFFSET=120`) — Mac and Android short-run board-verified 3/3 (`examples/ch32v208-central`, 2026-12-16) | No multi-central yet; V208 HOGP-central / LESC central still open |
| Combined peripheral + central | `EXAM/BLE/CentPeri/APP/centPeri_main.c` | Calls both `GAPRole_PeripheralInit` and `GAPRole_CentralInit` | `board-verified` 1P+1C on CH585 (`examples/ch585-trouble-gatt --features cp`) and V208 outbound GATT (`examples/ch32v208-cp-gatt`, Mac `wch208-c1`/`FFF1`, `CONNECT_OFFSET=120`, 2026-12-16 combined image; crate split 2026-12-19 not re-run); V208 HOGP builds/links (binary), board not verified | V208 HOGP board round still open |
| Multiple central links | `EXAM/BLE/MultiCentral/APP/multiCentral.c`; `CONFIG.h` `CENTRAL_MAX_CONNECTION=3` | Up to 3 central links | `code`/`host-tested` 4-slot table behind `multi-link` (`src/ll/sched.rs`, `src/hci/transport.rs`) | CH585 round peer-limited at 1 outbound link |
| Multiple peripheral + central | `EXAM/BLE/MultiCentPeri/APP/multiCentPeri_main.c`; `CONFIG.h` `PERIPHERAL_MAX_CONNECTION=1`, `CENTRAL_MAX_CONNECTION=3` | 1 peripheral + 3 central by default | `code`/`host-tested` 1P+3C (`examples/ch585-trouble-gatt --features multi-link`); V208 example builds (`ch32v208-cp-gatt --features multi-link`) but board round is **SRAM-limited** (SoftRunner ~32 KiB + 4×CpLink; Host never arms RF, 2026-12-16 combined image; crate split 2026-12-19 not re-run) | CH585 peer-limited; V208 SRAM-limited on 64 KiB |

Official `CONFIG.h` defaults are the same 1 peripheral + 3 central on
CH583/CH592/CH595/CH572/CH573. This is the default link-count target, not a
claim that every chip has the RAM to hold it in wchble.

### PHY, DLE and connection features

| Capability | Official source | What the source actually does | wchble status | Gap / disposition |
| --- | --- | --- | --- | --- |
| LE 2M | `Peripheral`, `Central`, `HID_*`, `SpeedTest_*`, `MultiCentPeri` call `GAPRole_UpdatePHY(..., GAP_PHY_BIT_LE_2M, ...)` | Requests 2M after connect; datasheets list 2M for CH585/CH583/CH592/CH595/CH572/V208 | `board-verified` CH585 single link (`x1b-2m`) and CH592 Trouble GATT with Linux BlueZ, `code` V208 | Multi-link 2M and ext-adv coexistence still open |
| LE Coded (500K/125K) | `CH583EVT/EXAM/BLE/LIB/CH58xBLE_LIB.h` exposes Coded; `CH583DS1` lists 500K/125K. No CH585/CH592/V208 example enables it; one CH585 PAwR line is commented out | Vendor library can expose Coded on CH583; official examples do not demonstrate it | **Rejected explicitly** in `set_phy` on CH32V208, CH585 and CH592: a Coded request keeps 1M and never programs coded registers; SoftRunner HCI rejects Coded masks/commands (`HCI_UNSUPPORTED_FEATURE`) | Phase 7 closed as rejection; no Coded board claim |
| DLE | `CONFIG.h` `BLE_BUFF_MAX_LEN=251` on CH585/CH583/CH592/CH595; `27` on CH573/CH572 | Vendor buffer can hold 251-byte ACL; examples negotiate MTU | `board-verified` DLE path (`src/ll/dle.rs`, `examples/ch32v208-ble --features dle`) | CH592 verified at 251 octets on 1M/2M. [CH573](../examples/ch573-trouble-adv/README.md#dle-response-timing) verified at 124 octets with 117-byte GATT values. The 251-octet trial is `SRAM-limited`. Throughput unverified |
| CSA #2 | Vendor library uses channel selection algorithm #2; `CONFIG.h` has no explicit switch | Official stack uses CSA #2 by default | `board-verified` CSA #2 (`src/ll/conn.rs`) | CH573 on-air CSA #2 remains unverified |
| Privacy / RPA / FAL | Vendor `GAPBondMgr` + privacy examples; `CONFIG.h` `BLE_SNV` | Bond storage, RPA, filter accept list | `board-verified` on CH585 (`examples/ch585-trouble-gatt --features privacy`) and CH32V208 (`examples/ch32v208-hid-keyboard --features privacy[,rpa-fast|fal-filter]`, `tools/privacy_run.py`, 2026-12-16; re-run 2026-12-20 after the `9d0056f` CCCD snapshot fix) | [CH592](../examples/ch592-secure/README.md#board-checks) verified local rotation separately from bonded peer RPA resolution and FAL. [CH573](../examples/ch573-trouble-adv/README.md#volatile-privacy-and-filtering) verified volatile local RPA rotation and connection filtering separately from SMP. The CH32V208 keyboard privacy images omit live HOGP so Android releases the ACL for RPA rotation; non-privacy secure builds keep full HOGP |
| LE Secure Connections / bonding | Vendor `GAPBondMgr`; HID/ANCS examples pair | LESC, bonding, key storage | `board-verified` (`src/ll/enc.rs`, `examples/ch585-trouble-gatt --features secure`) | [CH592](../examples/ch592-secure/README.md#board-checks) verified Just Works, DataFlash and ten encrypted reconnects. [CH573 stack audit](../examples/ch573-trouble-adv/README.md#smp-stack-audit) found Trouble LESC and Legacy-enabled SMP `SRAM-limited` before DataFlash, even without GATT. Platform-specific pairing UI still peer-limited |

### Extended, periodic and PAwR advertising

| Capability | Official source | What the source actually does | wchble status | Gap / disposition |
| --- | --- | --- | --- | --- |
| Extended advertising (primary + AUX) | CH585 has no dedicated folder; `SYNC_ADV` uses periodic; vendor library supports extended sets | `ADV_EXT_IND` + `AUX_ADV_IND`; secondary PHY selectable | `board-verified` one set, non-connectable, non-scannable, 1M/2M AUX on [CH592](../examples/ch592-ext-adv/README.md), CH585 (`examples/ch585-trouble-gatt --features x2-ext-adv`, `examples/ch585-ext-adv`) and CH32V208 (`examples/ch32v208-ext-adv`, 2026-12-16) through raw HCI 0x2036/0x2037/0x2039 (`src/ll/adv.rs` `ExtAdvState`) | No connectable/scannable ext set; no AUX chain |
| Extended scanning | `SYNC_SCAN/APP/observer.c`; vendor `GAPRole_ObserverStartDiscovery` with extended info | Scans extended advertising, reads `periodicAdvInterval`, creates sync | `board-verified` on CH585 (2026-12-12, post-re-review round) and CH32V208 (2026-12-16, `examples/ch32v208-ext-scan`): 0x2041/0x2042, extended-header/AuxPtr parsing and 0x0d reports (`src/ll/scan.rs`, `src/hci/runner.rs`); the `Data` field of the HCI event matched the 128-byte X2a marker byte-for-byte (CH585: 1M 38/38, 2M 35/35 AUX; V208: plain 1M 30 reports/32 AUX, plain 2M 58/61; sync 1M 186 reports/0 misses, 2M 181/1). Sources were the CH32V208 beacon fixture for CH585 and `examples/ch585-ext-adv` (1M/2M, plain/periodic) for CH32V208. CH592 has its own example (`examples/ch592-ext-scan`, `board-verified` 2026-12-28: plain 1M 36/36 AUX, plain 2M 22/22, sync 95/0 misses 1M and 176/0 2M, marker matched); CH573 is `code` through the shared controller | Passive 1M primary only; active scan/`AUX_SCAN_REQ` is not implemented; long AuxPtr offsets, ACAD, chains and the directed/anonymous on-air paths are code-only |
| Periodic advertising | `SYNC_ADV/APP/broadcaster.c` | Periodic advertising enabled; `DEFAULT_PERIODIC_INTERVAL=80` (100 ms); ADI and TX power included | `board-verified` HCI-driven on-air advertiser on [CH592 with CH582M sync](../examples/ch592-ext-adv/README.md), CH585 and CH32V208 (2026-12-16): `examples/ch585-ext-adv --features periodic[,phy-2m]` and `examples/ch32v208-ext-adv --features periodic[,phy-2m]` send SyncInfo in AUX_ADV_IND and one AUX_SYNC_IND per 160 ms round through 0x203e/0x203f/0x2040; scanners received 1M/2M periodic reports (CH585->V208: 186/0 and 181/1; V208->CH585: 179/4 and 171/6) with the X2a marker match. HCI/LL state and builders remain host-tested (`src/ll/adv.rs`, `src/ll/sync.rs`, `src/hci/runner.rs`). The V208 fixture (`examples/ch32v208-ble --features x2-periodic-beacon[-2m]`) remains a direct-state signal source | Connection coexistence still open; no periodic list/PAwR |
| Periodic sync | `SYNC_SCAN/APP/observer.c` | `GAPRole_CreateSync`, periodic interval, sync timeout, periodic reports | `board-verified` on CH585 and CH32V208 (2026-12-16): `examples/ch585-ext-scan --features sync` and `examples/ch32v208-ext-scan --features sync` establish explicit-address `0x2044` sync and receive 0x0f reports from the raw-HCI periodic sources on both secondary PHYs. V208 scanner: 186 (1M, 0 misses) and 181 (2M, 1 miss) reports; CH585 scanner: 179/4 and 171/6; `Periodic_Advertising_Interval` 128 and the **last** HCI 0x0f `Data` matched the 128-byte X2a marker. Earlier CH585 round against the V208 fixture: 165/0 and 175/4. `SyncInfo`/`SyncReceiver` (`src/ll/sync.rs`) and cancel/list/receive-enable/`0x10` are `host-tested` (`bt-hci` decoded) | Receive-only; no nRF Connect peer check; periodic list on-air path, `0x2046`/`0x2059` on air, and connection coexistence are not board-verified |
| PAwR advertiser | `PAwR_ADV/APP/adv_periodic.c` | 4 subevents, 16 response slots, 32-byte subevent data; `GAPPawr_SetSubeventData` | `absent` | Phase 6 (stretch) |
| PAwR responder | `PAwR_RSP/APP/rsp_sync.c`, `rsp_peripheral.c` | Syncs to periodic train, responds in its slot | `absent` | Phase 6 (stretch) |

`SYNC_ADV` is a broadcaster example: it demonstrates periodic advertising, not
periodic advertising coexisting with a connection. `SYNC_SCAN` is an observer
example: it demonstrates sync establishment and periodic reports, not a
connection. Coexistence must be tested separately.

### Profiles and applications

| Capability | Official source | What the source actually does | wchble status | Gap / disposition |
| --- | --- | --- | --- | --- |
| Heart Rate | `HeartRate/APP/heartrate.c` | HRS measurements every 2 s; Battery and DIS | `absent` as a profile; GATT/DIS/Battery primitives exist | Phase 5 |
| Cycling Speed and Cadence | `CyclingSensor/APP/cyclingsensor.c` | CSC measurements; Battery and DIS | `absent` as a profile | Phase 5 |
| Running Speed and Cadence | `RunningSensor/APP/runningsensor.c` | RSC measurements; Battery and DIS | `absent` as a profile | Phase 5 |
| HID keyboard | `HID_Keyboard/APP/hidkbd.c` | HID over GATT; report map; 2M request | `board-verified` encrypted keyboard on CH585 (`examples/ch585-hid-keyboard`) and CH32V208 (`examples/ch32v208-hid-keyboard`, 2026-12-16). [CH573](../examples/ch573-hid-keyboard/README.md) verified with BlueZ over unencrypted ATT | CH573 Report and Boot input, LED output and reconnect. CH573 pairing remains open. [CH592](../examples/ch592-hid-keyboard/README.md) verified encrypted and plain Report/Boot reconnects with BlueZ |
| HID mouse | `HID_Mouse/APP/hidmouse.c` | 4-byte mouse report; 2M request | `absent` as an example; HOGP host parses mouse reports (`src/hogp.rs`) | Phase 5 |
| HID consumer control | `HID_Consumer/APP/hidconsumer.c` | Consumer report; 2M request | `absent` | Phase 5 |
| HID touch | `HID_Touch/APP/hidtouch.c` | 6-byte touch report; 2M request | `absent` | Phase 5 |
| ANCS client | `Peripheral_ancs_client/` | GATT client for Apple Notification Center Service; requires iOS peer | `absent` | Phase 5, `peer-limited` without an iPhone |
| UART over GATT | `BLE_UART/APP/peripheral.c` | UART FIFO bridged to a GATT write/notify pipe | `board-verified` NUS-style pipe (`examples/ch585-trouble-gatt`) | WCH-compatible service mapping still open |
| Throughput test | `SpeedTest_Peripheral`, `SpeedTest_Central` | ATT throughput test; 2M request; 7.5 ms connection interval | `absent` as an example; DLE/2M primitives exist | Phase 5 |
| BLE USB dongle | `BLE_USB/APP/peripheral.c`, `app_usb.c` | USB HID dongle bridging a BLE HID device to a host | `absent`; requires a USB device stack | Out of scope |
| BR/EDR SSP + NFC OOB | `HID_BTSSP_NFC/` | BR/EDR SSP and NFC out-of-band pairing, not a BLE-only profile | `absent`; no NFC or BR/EDR stack | Out of scope |
| Remote controller | `CH592EVT/EXAM/BLE/RemoteController*` | Vendor remote-control application | `absent` | Out of scope |
| IoCHub / network | `IoCHub_NET/` | Proprietary WCH network application | `absent` | Out of scope |
| Mesh | `MESH/` + `libMESH.a` | Closed vendor mesh library | `absent`; closed library cannot run on our controller | Out of scope |
| LWNS | `LWNS/` + `LIBWCHLWNS.a` | Closed vendor network stack | `absent` | Out of scope |
| RF Basic / RF PHY | `RF_Basic_Tx/Rx`, `RF_PHY_Tx/Rx/Hop` | Private 2.4 GHz modes (arbitrary frequency, AA, 251-byte payload, hopping), not BLE advertising/connection | `absent` by design; our `tx_basic`/`rx_basic` are BLE-path primitives | Out of scope |

### OTA, test mode and chip enablement

| Capability | Official source | What the source actually does | wchble status | Gap / disposition |
| --- | --- | --- | --- | --- |
| OTA / IAP | `BackupUpgrade_IAP`, `BackupUpgrade_JumpIAP`, `BackupUpgrade_OTA`, `OnlyUpdateApp_*`; OTA PDF | Vendor boot layout with fixed LIB and swappable APP; OTA transport is vendor-specific | `code` image header/boot selection (`src/ota/mod.rs`); boot-manager and slot examples (`examples/ch585-boot-manager`, `ch585-ota-layout`); no BLE DFU transport | Blocked: secure image 345,384 B > 216 KiB slot; user decision 2026-11-24 rejects CRC-only/lab DFU |
| Direct Test Mode | `Direct_Test_Mode/APP/RF_dtm.c`, `RF_main.c` | HCI DTM over UART1 at 115200: 1M/2M RX/TX, Test End, enhanced 0x2033/0x2034, power/PA/LNA/single-carrier | SoftRunner path `board-verified` on [CH573 with CH582](../examples/ch573-dtm/README.md) (1M RX/TX), [CH592 with CH582M](../examples/ch592-dtm/README.md) (1M/2M RX/TX) and on CH585 and CH32V208 (2026-12-16): V208 RX 1M/2M vs CH585 TX and V208 TX 1M/2M vs CH585 RX, `rx_ok` 15131/20997 and 17339/25467 with Test End counts; whitening OFF / EVT AA+CRC; UART H4, vendor `0xFFxx`, and Coded DTM not claimed | Phase 4 SoftRunner merged; UART HCI follow-up |
| CH585 BLE Host | CH585 EVT examples | Full vendor Host/GATT roles | `board-verified` Host/GATT/central/HOGP (`examples/ch585-trouble-gatt`, `ch585-central`) | Primary target |
| CH32V208 BLE Host | `openwch/ch32v20x @ b375bbb`, `EVT/EXAM/BLE/*` (external-evidence) | Same example families, including PAwR/SYNC folders | `board-verified` peripheral/NUS/secure/DLE/2M (`examples/ch32v208-ble`), SoftRunner DTM (`examples/ch32v208-dtm`), extended scan/sync (`examples/ch32v208-ext-scan`), raw-HCI extended/periodic advertising (`examples/ch32v208-ext-adv`), encrypted HID keyboard + privacy/FAL (`examples/ch32v208-hid-keyboard`, 2026-12-16; privacy/FAL re-run 2026-12-20 after the `9d0056f` CCCD snapshot fix), Mac/Android central 3/3 via scheduled TX (`examples/ch32v208-central`, `CONNECT_OFFSET=120`, 2026-12-16), CP 1P+1C outbound GATT (`examples/ch32v208-cp-gatt`, 2026-12-16 combined image); HOGP builds/links (binary) on the 2026-12-19 split crate, board not verified; 1P+3C `multi-link` SRAM-limited | Secondary target; Coded explicitly rejected; PAwR not verified |
| CH573 BLE Host | CH573 EVT examples | Legacy broadcaster/observer/peripheral/scannable; no SYNC/PAwR | `board-verified` legacy roles; P5 Host/GATT Mac (2026-12-17) and Android ADV+GATT (2026-12-18) on `examples/ch573-trouble-adv`. Central discovery, read, write and reconnect with CH582 on `examples/ch573-central`. Unencrypted Peripheral HID on `examples/ch573-hid-keyboard` | [Linux BlueZ reconnect, deadline expiry and two 30-minute holds](../examples/ch573-trouble-adv/README.md#reconnect-checks) verified 2026-12-30/31. One intermediate hold timed out |
| CH592 BLE Host | CH592 EVT examples | Same families as CH583 plus RemoteController. The local CH592 EVT has no PAwR folder | `board-verified` RF smoke, connect-only peripheral with residuals, 1M Trouble GATT with a CH585 central and Android (#67), Linux BlueZ GATT on 1M/2M with 251-octet DLE, CSA #2 and reconnects | [CH592](../examples/ch592-secure/README.md#board-checks) verified LESC, DataFlash, local RPA rotation and peer RPA filtering. [HID keyboard](../examples/ch592-hid-keyboard/README.md) verified in Report and Boot modes. Natural TX completion loss, failed stops and reconnect to a local RPA remain open. CH582M peer tests verified single-link Central, 1M/2M DTM and extended and periodic advertising. Passive extended scanning with periodic sync is verified separately (#70) |
| CH583 BLE Host | CH583 EVT examples | Same families as CH592 minus RemoteController | Shared LinkRadio; CH582M Trouble GATT (`examples/ch582-trouble-gatt`, PR #74: 2M, LESC bonding, RPA/FAL, 251 B DLE, CSA #2), DTM/ext-adv/ext-scan (PR #75), Central (`examples/ch582-central`, PR #76), and Peripheral HID (`examples/ch582-hid-keyboard`, PR #78) are board-verified on CH582M | Concurrent 1P+1C / Central HOGP is `SRAM-limited` on 32 KiB SRAM (`>33.3 KiB`, PR #79); separate CH583M board validation deferred |
| CH572 / CH595 | CH572/CH595 EVT examples | CH572: peripheral/HID/SpeedTest/RF_PHY; CH595: broad family | `absent`; both are `stub_radio!` backends | Out of scope until MMIO is ported and a board is available |

## Per-chip support

| Chip | BLE version (datasheet) | PHY | Backend | Host/examples | Board evidence | Notes |
| --- | --- | --- | --- | --- | --- | --- |
| CH585 | 5.4 | 2M/1M | Full `LinkRadio`; Coded explicitly rejected | Host/GATT, central, HID, NUS, HOGP | `board-verified` | Primary target; 128 KiB SRAM; Coded not listed |
| CH32V208 | 5.3 | 2M/1M | Full `LinkRadio`; Coded explicitly rejected | Peripheral/NUS, secure, DLE, 2M, DTM, extended scan/sync, raw-HCI ext/periodic adv, HID keyboard + privacy/FAL, central, CP 1P+1C | `board-verified` (HID/privacy/FAL/DTM/ext/periodic/central Mac+Android; CP outbound GATT) | Secondary target; 64 KiB SRAM; HOGP builds/links (binary), board not verified; 1P+3C multi-link SRAM-limited (`multi-link` Host links ~49 KiB BSS) |
| CH573 | 4.2 | 1M | Full `LinkRadio` | Legacy adv/observer/peripheral/scannable + Host GATT (Mac + Android + Linux BlueZ) and single-link Central GATT client (CH582), [1M DTM](../examples/ch573-dtm/README.md), [unencrypted keyboard](../examples/ch573-hid-keyboard/README.md), [124-octet DLE and volatile privacy](../examples/ch573-trouble-adv/README.md#dle-and-privacy-on-18-kib) | `board-verified` | P5 Mac GATT 2026-12-17; Android ADV+GATT 2026-12-18 (`d4c838c2…`); 18 KiB SRAM; `small-ram` HCI 128 B; RX polling, stop and timed TX in `.highcode` |
| CH592 | 5.4 | 2M/1M | Full `LinkRadio`, Coded explicitly rejected | RF smoke, connect-only peripheral, Trouble GATT peripheral, HID keyboard, single-link Central, DTM, extended and periodic advertising and extended scanner with sync | `board-verified` RF smoke, connect-only SCAN_RSP timing and connection close in counters, 1M Trouble GATT (#67), 1M/2M GATT, 251-octet DLE, CSA #2 and reconnects with Linux BlueZ, passive extended scan and periodic sync on 1M/2M secondary (#70). The 2026-11-08 run is untrusted history | 26 KiB SRAM. Host and ext-scan examples use `small-ram`. [CH592](../examples/ch592-secure/README.md#board-checks) verified LESC, DataFlash and 10/10 encrypted reconnects with a static advertiser and peer RPA filtering. Reconnect to a local RPA remains open. The [1P+1C sizing build](../examples/ch592-central/README.md#concurrent-1p1c) is `SRAM-limited`. Active ext scan and chains remain open |
| CH582M | 5.3 | 2M/1M (`board-verified`) | Shared CH582/CH583 LinkRadio | [Peripheral](examples/ch582-peripheral/README.md), [Trouble GATT](examples/ch582-trouble-gatt/README.md), [DTM](examples/ch582-dtm/src/main.rs), [ext-adv](examples/ch582-ext-adv/src/main.rs), [ext-scan](examples/ch582-ext-scan/src/main.rs), [central](examples/ch582-central/src/main.rs), [HID keyboard](examples/ch582-hid-keyboard/README.md) | BlueZ GATT + LESC bonding/RPA/2M/DLE/CSA #2 (#74); dual-board 1M/2M DTM, ext/periodic adv & scan/sync (#75); dual-board Central GATT (#76); BlueZ HID keyboard (#78); 2-slot control FIFO & `.highcode` `respond()` halved `DUP`/`RETX` (#81); 10/10 bonded reconnect on `main` `70ed723` (`TX_LATE = 1`, `SUPV = 0`, `errors = 0`, ELF `89b2ce2b...`) & 1,800.0 s sustained encrypted run (`8117daa`) vs BlueZ + dual-board supervision-timeout recovery (#92) | Second peer type (macOS/Android/iOS), library-wide Issue #9 TX timeout quiescence audit, and optional `TX_LATE = 0` / 1M & 2M air `T_IFS` calibration open; concurrent 1P+1C & Central HOGP `SRAM-limited` on 32 KiB (#79) |
| CH583M | 5.3 | Datasheet lists 2M/1M/500K/125K | Shares the `ch583` backend | Uses CH582M examples | Deferred (shares `ch583` backend and `LIBCH58xBLE.a` with CH582M) | Separate CH583M board validation deferred |
| CH572 | 5.0 | 2M/1M | `stub_radio!` | None | No current board | Out of scope |
| CH595 | 5.4 | 2M/1M | `stub_radio!` | None | No current board | Out of scope |

## Disposition

| Area | Disposition |
| --- | --- |
| Multi-link 1P+3C | Phase 1: `code`/`host-tested` (four-slot table behind `multi-link`, example builds). CH585 board round is `peer-limited` (shared Mac BD_ADDR). V208 `ch32v208-cp-gatt --features multi-link` builds and was board-tried with Mac+Android+CH585 peers (2026-12-16 combined image) but is **SRAM-limited**: SoftRunner ~32 KiB + 4×CpLink leaves too little stack for the dual-role Host to arm RF; CH592/CH573 not enabled |
| Extended scanning | Phase 2: `board-verified` on CH585 and CH32V208 (2026-12-16) for the fixed 600 µs single-AUX case on 1M/2M secondary, with the HCI 0x0d event `Data` byte-checked. Passive 1M primary; active `AUX_SCAN_REQ` is not implemented; long AuxPtr offsets, ACAD, chains and directed/anonymous on-air paths are code-only. CH32V208 has its own HCI scanner example (`examples/ch32v208-ext-scan`), and CH592 has `examples/ch592-ext-scan` (`board-verified` 2026-12-28 for 1M/2M secondary and periodic sync) |
| Periodic advertising + SYNC | Phase 3: periodic HCI commands (0x203e-0x2040, 0x2044-0x204a, 0x2059) and events (0x0e/0x0f/0x10) are `host-tested` (`bt-hci` wire-decoded). HCI-driven periodic advertiser on air (`examples/ch585-ext-adv`, `examples/ch32v208-ext-adv`) and sync receive (`examples/ch585-ext-scan`, `examples/ch32v208-ext-scan`) are `board-verified` on 1M/2M (2026-12-16; last 0x0f payload matched). Periodic list on air and connection coexistence remain open |
| DTM | Phase 4 SoftRunner: `board-verified` on both CH585 and CH32V208 for 1M/2M RX and TX (2026-12-16 V208 two-way round: V208 RX `rx_ok` 15131/20997, V208 TX with CH585 RX 17339/25467). CH573 passed 1M RX and TX against CH582 with Test End counts (2026-12-31). UART H4, vendor commands and Coded DTM remain open |
| Profiles | Phase 5 inventory: HRS/CSC/RSC/HID mouse/consumer/touch/ANCS/SpeedTest remain `absent` on CH585 and CH32V208 (GATT/HOGP primitives exist; no profile examples). ANCS would be `peer-limited` without iPhone; BLE_USB/NFC/IoCHub out |
| PAwR | Phase 6 stretch, CH585; no claim if timing fails |
| PHY honesty | Phase 7: Coded is rejected explicitly by CH32V208/CH585/CH592/CH583 `set_phy` and by HCI; no Coded board claim; LE 1M/2M are `board-verified` on CH582M (#74) |
| OTA | Blocked; document size/layout conditions, do not build CRC-only DFU |
| Mesh/LWNS/RF_Basic/RF_PHY | Out of scope |
| CH572/CH595 | Out of scope until MMIO ported and board available |

## Known evidence conflicts and traps

1. **CH592 board identity.** The probe assignment recorded on 2026-11-08
   later mapped to CH585. Treat that run as untrusted history. CH592 was
   re-checked on 2026-12-22 (Chip ID `0x92000000`).
2. **CH32V208 board identity.** Probe assignments have changed between
   sessions. Re-check each time.
3. **CH585/CH592/CH32V208 Coded.** `set_phy` now rejects Coded explicitly by
   keeping 1M; the datasheets list only 2M/1M and no Coded board evidence exists.
   The old fall-through behaviour is removed.
4. **CH582/CH583 hardware vs driver.** `src/rf/family/ch583.rs` now implements
   the shared `LinkRadio`; CH582M P2 GATT passed with Linux BlueZ (#68).
   The backend accepts LE 1M and LE 2M (#74). nRF Sniffer measured normal
   CH582M connection exchanges. CH583M board validation is deferred.
   Datasheet or vendor-library PHY claims do not establish driver support.
5. **Official folder names.** `SYNC_ADV` demonstrates periodic advertising,
   not periodic advertising plus a connection. `Broadcaster` is
   `ADV_NONCONN_IND`, not scannable. `PAwR_ADV` includes a central connection
   path for its test flow; that does not make PAwR a GATT profile.
6. **V208 external examples.** The local `CH32V20xEVT` extraction lacks the
   BLE examples. Rows from `openwch/ch32v20x` are `external-evidence`; running
   them on the board requires fetching that repository at the recorded commit.

## Verification log for this document

- Read CH585 `CONFIG.h` and the GAP role/profile mains listed above.
- Read CH585 `SYNC_ADV`, `SYNC_SCAN`, `PAwR_ADV`, `PAwR_RSP`,
  `Direct_Test_Mode`, and the HID/HeartRate/Cycling/Running/ANCS/UART/
  SpeedTest sources.
- Read CH583/CH592/CH595/CH572/CH573 example inventories and `CONFIG.h`.
- Listed `openwch/ch32v20x` at commit
  `b375bbbc7dfe8642d6fb7c17e6d3207ee1c3c9c1` (2026-10-19) and read its BLE
  example inventory.
- Read the wchble sources named in the status column; no board run was made
  for this document.
- Phase 1 (2026-12-11): `multi-link` raises `MAX_LINKS` to four and the
  CH585 example builds for 1P+3C. Host tests pass (`cargo test`, 77;
  `--features ch585,controller`, 550; `--features ch585,controller,multi-link`,
  552; `--features ch32v208,controller,multi-link`, 552).
- CH585 board attempt (2026-12-11): reached
  1 inbound + 1 outbound link with a complete GATT cycle and `TX_LATE=0`;
  the second outbound connect landed on the first advertiser because three
  macOS `CBPeripheralManager` processes share one controller address. The
  round is peer-limited, not a firmware result; see
  `local-docs/results/ch585-multi-link-20261211.md`.
- Phase 2 (2026-12-12): `scan.rs` parses extended headers (ExtHdrLen, AdvMode,
  AdvA/TargetA, ADI, AuxPtr, SyncInfo, TxPower, ACAD) and AUX data;
  `SoftRunner` implements 0x2041/0x2042, extended duplicate filtering by
  address+SID, duration/period and `LE Scan Timeout`, and encodes
  `LE Extended Advertising Report` (0x0d). `examples/ch585-ext-scan` drives
  the controller through raw HCI and follows AuxPtr on 1M/2M. Tests:
  `cargo test` 77; `--features ch585,controller` 570;
  `--features ch32v208,controller` 570; `--features ch585,controller,multi-link`
  572.
- Phase 2 board round (2026-12-12, second round after the PR #57 review,
  CH585): scanner image `cc98d51b…`; source
  was the CH32V208 beacon fixture, image
  `c032bea1…` (1M) and `32a333f3…` (2M). 1M: 42 `ADV_EXT_IND`, 42/42
  followed, 42 reports, 0 dropped, secondary PHY 1; 2M: 36 seen, 36/36
  followed, 36 reports, 0 dropped, secondary PHY 2. Both runs compared the
  `Data` field of the actual HCI 0x0d event with the 128-byte marker, byte
  for byte, with `stage=3` and no command or arm errors. No nRF sniffer was
  attached for a cross-check. The V208 default image `2b223454…` was restored
  afterwards. The earlier round (`1de04cc4…`, internal-buffer comparison)
  remains in `local-docs/results/ch585-ext-scan-20261212.md` as history.
- Final Phase 2 round after the second Codex pass (2026-12-12, scanner
  `64d59788…`; V208 `cc81f78c…` 1M / `6e001e1e…` 2M): 1M 38/38 and 2M 35/35
  AUX followed, HCI 0x0d `Data` byte-matched the marker, no command, arm or
  drop errors.
- Phase 3 (2026-12-12): `src/ll/sync.rs` adds `SyncInfo` and `SyncReceiver`;
  `src/ll/adv.rs` adds `PeriodicAdvState`; `SoftRunner` implements
  0x203e-0x2040, 0x2044-0x204a and 0x2059 with 0x0e/0x0f/0x10 events. Final
  board round (scanner `f52bd484…`; V208 `799e93e9…` 1M / `b1638fb9…` 2M):
  165 (1M, 0 misses) and 175 (2M, 4 misses) HCI 0x0f reports, interval 128,
  last payload matched the X2a marker.
- Phase 4 (2026-12-12/13): `src/ll/dtm.rs` and SoftRunner LE Direct Test
  Mode. Final CH585 RX vs V208 TX round: 1M `953a7512…` → 17515 CRC-OK /
  Test End; 2M `e0423940…` → 25747. V208 TX fixtures `9c383225…` (1M) and
  `be21245e…` (2M) unchanged.
- Final branch tip `0bc5af0` (merged as `16ec2dc`): `cargo test` 77;
  `--features ch585,controller` 590.

## Maintenance

Update this document when a capability moves between `absent`/`code`/
`host-tested`/`board-verified`, when a board/probe identity changes, or when an
official EVT example changes behaviour. Keep `BACKLOG.md` as the authority for
open work and acceptance gates; this document is the capability map, not a
second task list.
