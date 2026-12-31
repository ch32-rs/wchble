---
created_at: "2026-12-05T11:53:58+08:00"
updated_at: "2026-12-31T17:54:15+08:00"
---

# Chip and family navigation

**CH57x bring-up uses CH573.** Verify the target with `probe-rs info` each session.

Use the chip-specific backend and example together. A module or feature being
present does not by itself establish functional, on-air or acceptance status.
The [README RF table](README.md#wchble) summarizes backend status;
[BACKLOG](BACKLOG.md) holds open work and acceptance gates. Example READMEs
state the scope and evidence of each example. Source and dated evidence decide
any conflict; a merged PR alone does not close a gate. The
[BLE capability parity map](docs/ble-capability-parity.md) maps the WCH
official EVT example surface to the implementation and states the evidence
grade and gap for each row. The
[support matrix](docs/support-matrix.md) summarizes chip hardware, EVT library
families, capability grades, and product-readiness tiers.

| Chip / feature | Backend | Example and evidence entry | Roadmap |
| --- | --- | --- | --- |
| CH32V208 / `ch32v208` | [ch32v208.rs](src/rf/family/ch32v208.rs) | [RF smoke](examples/ch32v208-rf-smoke/README.md); [Trouble advertising](examples/ch32v208-trouble-adv/); [shared link + NUS GATT](examples/ch32v208-ble/README.md); [DTM](examples/ch32v208-dtm/README.md); [extended adv](examples/ch32v208-ext-adv/README.md); [extended scan/sync](examples/ch32v208-ext-scan/README.md); [HID keyboard](examples/ch32v208-hid-keyboard/README.md); [Trouble GATT peripheral](examples/ch32v208-trouble-gatt/README.md); [CP dual-role](examples/ch32v208-cp-gatt/README.md); [central](examples/ch32v208-central/README.md) (Mac/Android short-run 3/3 at `CONNECT_OFFSET=120`) | No dedicated roadmap currently identified |
| CH571 | No separate backend feature | No current CH571 board or acceptance implied | No active roadmap identified |
| CH572 / `ch572` | [ch572.rs](src/rf/family/ch572.rs) (stub) | No CH572 on-target example in this repository; not the connected CH573 board | No active roadmap identified |
| CH573 / `ch573` | [ch573.rs](src/rf/family/ch573.rs) | [RF smoke](examples/ch573-rf-smoke/README.md), [observer](examples/ch573-observer/README.md), [peripheral](examples/ch573-peripheral/README.md), [Trouble advertising / Host connection](examples/ch573-trouble-adv/README.md), [124-octet DLE and volatile RPA/FAL](examples/ch573-trouble-adv/README.md#dle-and-privacy-on-18-kib); [Central / GATT client](examples/ch573-central/README.md), [1M DTM](examples/ch573-dtm/README.md), [unencrypted HID keyboard](examples/ch573-hid-keyboard/README.md); [P4 status / P5](BACKLOG.md#ch573-p4--experimental-delivery-and-remaining-acceptance) | [18 KiB SMP stack audit](examples/ch573-trouble-adv/README.md#smp-stack-audit) and [open gates](BACKLOG.md#ch573) |
| CH582M / `ch583` | [ch583.rs](src/rf/family/ch583.rs) | [CH582M RF smoke](examples/ch582-rf-smoke/README.md); [unencrypted peripheral](examples/ch582-peripheral/README.md) (BlueZ GATT verified); [secure Trouble GATT peripheral](examples/ch582-trouble-gatt/README.md) (LE 2M, LESC bonding, RPA privacy, 251 B DLE, CSA #2, PR #74); [DTM 1M/2M](examples/ch582-dtm/src/main.rs), [extended/periodic adv](examples/ch582-ext-adv/src/main.rs), [extended scan/sync](examples/ch582-ext-scan/src/main.rs) (dual-board verified, PR #75); [central GATT client](examples/ch582-central/src/main.rs) (dual-board verified, PR #76); [HID keyboard](examples/ch582-hid-keyboard/README.md) (BlueZ verified, PR #78); 1P+1C/HOGP `SRAM-limited` on 32 KiB (#79); CH583M separate board run deferred (shares `ch583` backend) | `local-docs/ch582-ch583-ble-roadmap.md` |
| CH585 / `ch585` | [ch585.rs](src/rf/family/ch585.rs) | [RF smoke](examples/ch585-rf-smoke/README.md), [Trouble GATT](examples/ch585-trouble-gatt/README.md), [central](examples/ch585-central/README.md), [extended scanner](examples/ch585-ext-scan/README.md), [DTM](examples/ch585-dtm/README.md); [BACKLOG](BACKLOG.md) | CH585 local roadmap below |
| CH592 / `ch592` | [ch592.rs](src/rf/family/ch592.rs) | [RF smoke](examples/ch592-rf-smoke/README.md), [connect-only peripheral](examples/ch592-peripheral/README.md), [Trouble advertising / Host GATT](examples/ch592-trouble-adv/README.md) (LE 1M GATT in PR #67, plus 1M/2M, 251-octet DLE and CSA #2 with Linux BlueZ), [Secure peripheral](examples/ch592-secure/README.md#board-checks) (LESC, DataFlash, RPA and FAL with a local RPA reconnect gap), [HID keyboard](examples/ch592-hid-keyboard/README.md) (encrypted and plain Report/Boot reconnects), [Single-link Central](examples/ch592-central/README.md), [DTM](examples/ch592-dtm/README.md) and [extended and periodic advertising](examples/ch592-ext-adv/README.md), [extended scanner (1M/2M + periodic sync board-verified)](examples/ch592-ext-scan/README.md); [open CH592 gaps](BACKLOG.md#ch592); package variant and LED pins not yet recorded | No dedicated roadmap currently identified |
| CH595 / `ch595` | [ch595.rs](src/rf/family/ch595.rs) (stub) | No CH595 on-target example in this repository | No dedicated roadmap currently identified |

The optional, separately managed `local-docs/` contains the CH573 roadmap
(`local-docs/ch57x-ble-roadmap.md`), CH585 roadmap
(`local-docs/ch585-ble-role-roadmap.md`) and topic/evidence index
(`local-docs/README.md`). These files are not distributed in the main repo.
They describe stage definitions and historical planning; current outstanding
work and gate status belong in BACKLOG, and tracked example documentation
must remain usable without them. The former multi-chip planning is historical and does not establish a CH572 task or board.

Stage identifiers are scoped: **CH573 P1** is PHY primitives, whereas
**CH585 P1** is broadcasting; CH573 P4 and CH585 P4 also differ. Always name
the chip and roadmap when referring to a stage. CH585 Phase 1 central HOGP
and Issue #9 use separate A1/B1/C1 namespaces; qualify those too.

[`FamilyCaps`](src/rf/family/caps.rs) contains RF constants and DMA bounds, not
a BLE feature or acceptance matrix. The shared CH58x/CH59x radio runtime is
currently selected for CH585 and CH592; other backends retain their own paths
and chip-specific initialization. Do not infer compatible register tables or
hardware validation from a family name.
