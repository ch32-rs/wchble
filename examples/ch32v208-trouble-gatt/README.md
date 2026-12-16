# CH32V208 Trouble GATT dual-role (CP)

A dual-role (1 Peripheral + 1 Central) GATT example on the real Trouble Host,
ported from `examples/ch585-trouble-gatt` to the CH32V208 backend. The
Peripheral side hosts the same vendor / NUS / DIS GATT table as
`ch32v208-hid-keyboard`; the Central side drives a HOGP host client when built
with `--features hogp`.

The RF/Host plumbing uses the `examples/ch32v208-ble` pump adapted for V208
HAL/clock/radio (`hot-low.x` linker script, SysTick µs clock, software
`Aes128`). `SoftRunner` lives in static RAM via `new_in_place`. The example
is built **without** `small-ram` because dual-role needs ≥2 link slots.

## Build

```sh
cd examples/ch32v208-trouble-gatt
cargo build --release --features secure,privacy,cp    # CP dual-role (links)
cargo build --release --features secure               # single-link peripheral
cargo build --release                                 # plain link, no encryption
```

### HOGP (flash-blocked)

```sh
cargo build --release --features hogp                 # FAILS: see below
```

The `hogp` feature (`cp` + `privacy` + `wchble/hogp`) does **not** link on
V208. The CP image (`secure,privacy,cp`) ends at flash address `0x06F40C`,
leaving only 3,060 bytes free before the bond store at `0x70000`. The HOGP
report-map parser exceeds that budget, and the linker asserts:

```
error: image overlaps the bond slots at 0x70000
```

This is a **flash size blocker**, not an SRAM problem. The CP build uses
~29 KiB BSS with ~35 KiB stack free — well above the ≥8 KiB threshold.
HOGP on V208 requires either moving the bond store higher (reducing available
bond pages), shrinking the image (stripping features), or a code-size
reduction in the HOGP parser.

## SRAM budget (CP build, `secure,privacy,cp`)

| Resource | Value |
| --- | --- |
| Flash end | `0x06F40C` (445 KiB) |
| Free before 0x70000 | 3,060 bytes |
| BSS | 29,444 bytes |
| Stack headroom | ~35 KiB |

## Probe

Board probe: `1a86:8010:7E238F0602BE` (CH32V20X via wlink). Re-check per
session.

## Differences from CH585

- **Radio**: `Ch32v208Radio` with `LinkRadio::stop()` (3-arg `initiate_tx`).
- **AES**: software `Aes128` (hardware AES at `0x4002_4300` does not complete
  the KAT on this chip).
- **Flash**: `V208Flash` at `0x70000`–`0x70400` (256-byte pages); erase/program
  must run from `.highcode` or the core faults.
- **Clock**: SysTick-based µs counter (no `ExtendingTicks`).
- **No `small-ram`**: the CP table needs ≥2 link slots.
- **No `multi-link`, `x2-ext-adv`, PHY stats, or `pp`-related features**.
- Peripheral address `c1:ff:ee:00:00:2a`, local name `wch208-g1`
  (CP `wch208-c1` / HOGP `wch208-h1`).

## Status

- **CP (`secure,privacy,cp`)**: builds and links. Not board-verified (no
  hardware round yet).
- **HOGP (`hogp`)**: flash-blocked at link time (see above). No board round
  possible until the flash budget is resolved.
- **Single-link (default / `secure`)**: builds and links. Shares the V208
  peripheral pump from `ch32v208-ble`.
