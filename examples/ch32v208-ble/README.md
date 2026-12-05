# CH32V208 BLE framework skeleton

Starting point for a CH32V208 BLE application on `wchble`. It brings the
whole init chain up and leaves the BLE role logic — advertising, connections
and GATT — as `TODO`s.

This example is a skeleton, not a functional BLE role and not acceptance
evidence. The verified legacy-ADV slice remains
[`examples/ch32v208-trouble-adv`](../ch32v208-trouble-adv/README.md).

## What it does

1. 96 MHz SYSCLK from the 32 MHz HSE (`/4 × 12`)
2. BLE AHB clock + HSE load trim
3. `Ch32v208Radio::new` + `init`, 1M PHY, advertising AA/CRC
4. `wchble::hci::new()` SoftController + `SoftRunner`
5. Trouble Host stack with a static random address
6. Three joined tasks: HCI pump, Host runner, application task

SDI markers: `wchble ch32v208 ble framework`, `chip CH32V208WBU6`,
`hclk=…`, `rf init ok`, `hci host up`, `app task up (role logic TODO)`.

`FRAMEWORK_STATS[0]` is 1 once init completes; `[1]` counts HCI poll loops.
Read them with `probe-rs read` while halted.

## Where to add the role logic

| Location | TODO |
| --- | --- |
| `controller_task` | Execute SoftRunner radio requests on the V208 radio |
| `app_task` | Advertise / scan / connect and register GATT services |

`LinkRadio` is not implemented for `Ch32v208Radio` yet; a connectable role
must add that backend first (the CH573 link engine in `src/hci/link.rs` is the
reference).

## Build / flash

```bash
cd examples/ch32v208-ble
cargo build --release
# With several WCH-Links attached, pin the V208 probe by serial:
wlink -d 1a86:8010:<SERIAL> flash --enable-sdi-print \
  target/riscv32imac-unknown-none-elf/release/ch32v208-ble
```

Requires sibling checkouts of [`ch32-hal`](https://github.com/ch32-rs/ch32-hal)
at `../../../ch32-hal` and [`embassy-rs/trouble`](https://github.com/embassy-rs/trouble)
at `../../../trouble` (crates.io `trouble-host` 0.8 still pins `bt-hci` 0.10;
the example needs the sibling `main` with 0.11).
