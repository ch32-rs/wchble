# CH592 RF verify smoke

On-target verification for `wchble`'s CH592 (CH59x) RF path.

## What it does

1. Bring up SYSCLK 60 MHz from the on-board HSE (`ch5xx-hal` `rcc`)
2. Start a free-running SysTick µs clock (`InstantUs`)
3. `Ch592Radio::new` → `init` (`LLE_DevInit → RFEND_DevInit → TXCtune →
   BB_DevInit`)
4. Dump DevInit markers (`LLE+0x06/14/2c/3c/50/54/0c`, `RFEND+0x28/44`,
   `BB+0x00/10/2c/34/38`)
5. Multi-channel ADV_IND TX on **37 / 38 / 39**
6. Two RX arming rounds on ch38 (arm-clear / timeout still proves the path)
7. Loop: ADV_IND on 37/38/39 + the vendor `RF_PHY` reference frame on ch39,
   with a periodic RX check on ch37

SDI markers: `rf init ok`, `LLE …` / `RFEND …` / `BB …`, `tx ch{37,38,39} ok`,
`rx listen hit|arm-clear`, `adv loop`, `rx loop hit len=N crc=true`.

## Board evidence (2026-12-22)

CH592 on WCH-Link probe `1a86:8010:2FC58F06B4A9`; `probe-rs info` reported
family `0x0b` (CH59X), Chip ID `0x92000000`, detected as CH592. Image built
with `cargo build --release` from `main` @ `23fd1c5` (ELF sha256
`2433b12b33d73f4c1ca46970b5ed138fe66844c29bdb158dffd9ab97fc3422d9`), flashed
with `wlink -d 1a86:8010:2FC58F06B4A9 flash --enable-sdi-print`.

- SDI: `rf init ok`, the six `tx ch3x ok` lines, both RX rounds `arm-clear`,
  then `adv loop` and `rx loop hit len=34 crc=true` (ambient advertiser).
- nRF Sniffer for Bluetooth LE (`1915:522a`, serial `8D4391AA608D9EE4`):
  two captures (78 s and 48 s; the sniffer ran past the requested 30 s and
  10 s, cause not checked) hold 117 and 96 CRC-valid `ADV_IND` frames carrying
  AdvA bytes `c1:ff:ee:00:00:01` and local name `wch592`, with no CRC-bad
  target frame. RSSI was mostly −58 to −63 dBm. The 78 s capture also holds
  one `SCAN_REQ` to that address from `28:af:42:30:5c:65`. Raw records are local-only under
  `local-docs/results/ch592-p1-s0-20261222/`.
- Limits: the passive sniffer scan saw ch37 far more often than ch38/ch39
  (198/3/12 CRC-valid `ADV_IND` over both captures), so ch38/ch39 on-air TX
  rests on a few frames each and the cause was not checked. `wlink flash`
  printed no verify result. No connection, 2M, Host or GATT claim follows
  from this example.

The earlier 2026-11-08 record named probe `1a86:8010:F93D8F067E10` and a
CH32V208 reference receiver plus macOS CoreBluetooth. That probe now maps to a
CH585, so the 2026-11-08 board identity is not trustworthy and that record is
kept only as history.

Two CH592-specific traps this example guards: `TX_DONE` at window expiry is not
radiation (verify with the second receiver), and the `IRQSTAT` W1C is gated by
`LLE+0x0C` bit 17.

## Build / flash

```bash
cd examples/ch592-rf-smoke
cargo build --release
wlink -d 1a86:8010:<SERIAL> flash --enable-sdi-print \
  target/riscv32imc-unknown-none-elf/release/ch592-rf-smoke
```

Open the probe's SDI serial port (`/dev/cu.usbmodem<SERIAL>2`) before flashing
so the boot lines are not lost. Requires a sibling checkout of
[`ch5xx-hal`](https://github.com/ch32-rs/ch5xx-hal) at `../../../ch5xx-hal` and
`wlink` on `PATH`. `wlink --watch-serial` may open another attached probe's
serial; pin the probe with `-d` for flashing and read SDI on its own
`cu.usbmodem…` port.
