---
created_at: "2026-12-05T11:53:58+08:00"
updated_at: "2027-01-01T00:02:53+08:00"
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
| CH592 / `ch592` | [ch592.rs](src/rf/family/ch592.rs) | [CH592 builds](#ch592-builds) and [board evidence](docs/ble-capability-parity.md#ch592-evidence) | [Open gates](BACKLOG.md#ch592). Package variant and LED pins unrecorded. |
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

## CH592 builds

Use [Rust 1.95.0](rust-toolchain.toml) and the sibling checkouts pinned by
[firmware CI](.github/workflows/ci.yml). Place [ch5xx-hal](https://github.com/ch32-rs/ch5xx-hal/tree/68df425cbcfb0ffdbd503b312c995d3bee1b1831) (`68df425c`),
[ch5xx-data](https://github.com/ch32-rs/ch5xx-data/tree/69a378607b4383343fb73535327cd9e1125fed39) (`69a37860`)
and, for Host builds, [trouble](https://github.com/embassy-rs/trouble/tree/3aa6fd27b89cd5fc35f5c9b4f0c7f66795a14f70) (`3aa6fd27`, `bt-hci` 0.11)
alongside `wchble`.

Update the HAL and data checkouts together. Cargo locks `ch5xx-metapac`
at `3b9fb5a`. The HAL is a path dependency and reads the data tree at
build time. [ch5xx-data #35](https://github.com/ch32-rs/ch5xx-data/pull/35)
identifies CH592 as QingKe V4C. [ch5xx-hal #22](https://github.com/ch32-rs/ch5xx-hal/pull/22)
selects the V4C runtime, which sets `CORECFGR` to `0x1f` during startup on
both Rust targets. The examples rely on this initialization.

Run Cargo **inside** the selected example so it reads that directory's
target and linker configuration.

| Example | Purpose | Build selection |
| --- | --- | --- |
| [RF smoke](examples/ch592-rf-smoke/) | Continuous RF bring-up | `cargo build --release` |
| [Peripheral](examples/ch592-peripheral/) | Connect-only LL fixture | Default or `long-run` |
| [Extended scanner](examples/ch592-ext-scan/) | Passive single-AUX follow | Add `sync` for periodic reception |
| [Trouble GATT](examples/ch592-trouble-adv/) | Full-size Peripheral data path | `dle` for 244-byte values, `long-run,dle` for reconnects, `hold-1800,dle` for a sustained link |
| [Secure](examples/ch592-secure/) | Single bond, local RPA by default | `identity-adv,fal-filter` for static advertising with filtering |
| [Keyboard](examples/ch592-hid-keyboard/) | Peripheral HID | Secure by default, `--no-default-features` for plain ATT. Use `demo-key` only in isolation. |
| [Central](examples/ch592-central/) | One peer by address or peripheral-first [1P+1C](examples/ch592-central/README.md#concurrent-1p1c) | Default for single-link. `--no-default-features --features cp` for the dual-role build with Linux BlueZ and CH582M. |
| [Keyboard client](examples/ch592-hogp/) | Non-bonding LESC Central with encrypted Report mode | Default. Use the [volatile CH582M keyboard](examples/ch592-hogp/README.md#build-and-run) as the peer. |
| [DTM](examples/ch592-dtm/) | In-process HCI RX or TX | Default 1M RX. For other pairs use `--no-default-features` and one role and PHY. |
| [Extended advertiser](examples/ch592-ext-adv/) | Single AUX | Add `periodic` for the train and `phy-2m` for 2M secondary packets |

The first three examples select `riscv32imc-unknown-none-elf`. The other
seven use `riscv32imac-unknown-none-elf`. Use `cargo build --locked --release`
for the nine examples with tracked lockfiles. For instance, from the
repository root run one of these commands.

```sh
(cd examples/ch592-trouble-adv && cargo build --locked --release --features long-run,dle)
(cd examples/ch592-hid-keyboard && cargo build --locked --release --no-default-features)
(cd examples/ch592-dtm && cargo build --locked --release --no-default-features --features role-tx,phy-2m)
```

### CH592 memory profiles

`small-ram` reduces HCI queues. `small-ram-highcode` also places
time-critical response code in SRAM for T_IFS. Trouble GATT uses this
profile with full packet buffers. Secure, Central and the keyboard client add `hci-packet-128`.
The Peripheral keyboard adds `ll-packet-128`, which also selects 128-byte HCI packets and
limits LL plaintext to 124 octets with space for the MIC. Recheck
[stack headroom](docs/ble-capability-parity.md#ch592-stack-audits) after
changing features, dependencies or compiler.

The three Trouble Peripheral applications use `BleResources` and the
shared `PeripheralRunner` with idle work outside the response path.
Secure and HID share [CH592 storage](examples/ch592-common/),
[`p256-min`](crates/p256-min/) and the
[`BondManager`, `SingleBond` and `BondIdleHook` integration](crates/wchble-trouble/).
CH592 and CH573 share the [Central controller](examples/ch58x-common/central.rs)
and [GATT client](examples/ch58x-common/central_host.rs). CH582M has its
[own Central implementation](examples/ch582-central/src/main.rs) and served
as the [GATT Peripheral](examples/ch582-trouble-gatt/) in the CH592 Central
tests. CH592 and CH582M share the [DTM fixture](examples/ch58x-common/dtm.rs)
and [extended advertiser](examples/ch58x-common/ext_adv.rs). Each chip
still needs its own timing and stack checks.

### Reproducing CH592 checks

- Use Linux BlueZ and Python 3. The [GATT length checks](examples/ch592-trouble-adv/README.md#build-and-exercise)
  require Bleak 3.0 or newer and `AcquireNotify`. Reverse the little-endian
  `RAND_ADDR` bytes for BlueZ. [HID checks](examples/ch592-hid-keyboard/README.md)
  use `btgatt-client` and GNU `stdbuf`. Use an nRF Sniffer for PHY,
  CRC, T_IFS and LL lengths. Host output alone cannot establish them.
- For a two-board run, save the peer firmware first, then restore and
  verify it by read-back afterward. For finite images reset, wait for
  the entire budget plus shutdown margin, read parked SRAM once and
  reset. Verify the stage and elapsed time using the exact ELF and the
  example's counter map. Central requires `STAGE = 3` and
  `CENTRAL_STATS[0] = 9`. Never poll or halt a live radio over SWD.
  RF smoke runs continuously. Keep raw logs, addresses and keys private.
- Audit the production ELF with `llvm-nm` and check `ram-mem.x`, the RAM
  copy sections, `.highcode` and copy helpers. For a separate compiler
  audit use a toolchain permitting the unstable `-Zemit-stack-sizes`
  flag. Split aliases from `llvm-readelf --stack-sizes` before demangling.
  Independently inspect `llvm-objdump -d -C` for calls, tail jumps and
  register-sized stack adjustments. Budget for indirect calls and
  interrupts. Compare with a painted stack on the matching board build.
  Paint can miss startup and untouched frame space.
