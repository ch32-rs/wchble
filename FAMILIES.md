# Chip and family navigation

**Current CH57x bring-up board: CH573** (probe `1a86:8010:5CED8F06E1D2`; user-provided `probe-rs info` returned Chip ID `0x73000000`, mapped to CH573 by probe-rs; verify for each session). CH572 is a separate chip, not the connected board or an implicit current task.

Use the chip-specific backend and example together. A module or feature being
present does not by itself establish functional, on-air or acceptance status.
The [README RF table](README.md#wchble) summarizes backend status;
[BACKLOG](BACKLOG.md) holds open work and acceptance gates. Example READMEs
state the scope and evidence of each example. Source and dated evidence decide
any conflict; a merged PR alone does not close a gate. The
[BLE capability parity map](docs/ble-capability-parity.md) maps the WCH
official EVT example surface to the implementation and states the evidence
grade and gap for each row.

| Chip / feature | Backend | Example and evidence entry | Roadmap |
| --- | --- | --- | --- |
| CH32V208 / `ch32v208` | [ch32v208.rs](src/rf/family/ch32v208.rs) | [RF smoke](examples/ch32v208-rf-smoke/README.md); [Trouble advertising](examples/ch32v208-trouble-adv/); [shared link + NUS GATT](examples/ch32v208-ble/README.md); [DTM](examples/ch32v208-dtm/README.md); [extended adv](examples/ch32v208-ext-adv/README.md); [extended scan/sync](examples/ch32v208-ext-scan/README.md); [HID keyboard](examples/ch32v208-hid-keyboard/README.md); [Trouble GATT peripheral](examples/ch32v208-trouble-gatt/README.md); [CP dual-role](examples/ch32v208-cp-gatt/README.md); [central](examples/ch32v208-central/README.md) (Mac/Android short-run 3/3 at `CONNECT_OFFSET=120`) | No dedicated roadmap currently identified |
| CH571 | No separate backend feature | No current CH571 board or acceptance implied | No active roadmap identified |
| CH572 / `ch572` | [ch572.rs](src/rf/family/ch572.rs) (stub) | No CH572 on-target example in this repository; not the connected CH573 board | No active roadmap identified |
| CH573 / `ch573` | [ch573.rs](src/rf/family/ch573.rs) | [RF smoke](examples/ch573-rf-smoke/README.md), [observer](examples/ch573-observer/README.md), [peripheral](examples/ch573-peripheral/README.md), [Trouble advertising / Host connection](examples/ch573-trouble-adv/README.md); [P4 status / P5](BACKLOG.md#ch573-p4--experimental-delivery-and-remaining-acceptance) | CH573 local roadmap below |
| CH582M / `ch583` | [ch583.rs](src/rf/family/ch583.rs) | [CH582M RF smoke](examples/ch582-rf-smoke/README.md); this board result does not independently validate every CH583 variant | No dedicated roadmap currently identified |
| CH585 / `ch585` | [ch585.rs](src/rf/family/ch585.rs) | [RF smoke](examples/ch585-rf-smoke/README.md), [Trouble GATT](examples/ch585-trouble-gatt/README.md), [central](examples/ch585-central/README.md), [extended scanner](examples/ch585-ext-scan/README.md), [DTM](examples/ch585-dtm/README.md); [BACKLOG](BACKLOG.md) | CH585 local roadmap below |
| CH592 / `ch592` | [ch592.rs](src/rf/family/ch592.rs) | [RF smoke](examples/ch592-rf-smoke/README.md), [connect-only peripheral](examples/ch592-peripheral/README.md); probe `1a86:8010:2FC58F06B4A9` (Chip ID `0x92000000`); package variant and LED pins not yet recorded | No dedicated roadmap currently identified |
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
