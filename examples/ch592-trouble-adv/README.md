# ch592-trouble-adv

CH592 Host bring-up image. A `SoftRunner` controller plus Trouble Host drives
legacy advertising and a small GATT server. This is the `small-ram` path used
by `ch573-trouble-adv`, on the 26 KiB CH592.

The advertising loop sends `ADV_IND`, primes the scan response, and receives
with a capture reload. A software `tx_basic` after `RX_DONE` did not put a
`SCAN_RSP` on air in the CH592 peripheral runs, so this image uses the primed
response.

CH592 is QingKe V4C. The current HAL selects the V3C runtime, which writes
`CORECFGR` `0x25`. On this board that leaves `mstatus.MIE` set after a CSR
`0x800` mask. The example writes the vendor value `0x1f` before `hal::init`.

## Build

```sh
cd examples/ch592-trouble-adv
cargo build --release
```

The target is `riscv32imac-unknown-none-elf`. The 2026-12-25 release ELF
sha256 is `15ca3ba99032b0459e9a5a1f49e1cbb1d322a65edcae7e8e9485bab23be169a7`.
`_ebss` `0x20004270`, `_stack_start` `0x20006800`, gap 9616 bytes. That gap
is not a measured stack peak.

## Board result

Firmware counters only, on probe `1a86:8010:2FC58F06B4A9`. There is no
sniffer capture, so advertising on air is not confirmed.

Five 25-second boots stayed in advertising with no panic. A `wlink reset`
after flash also reached advertising.

Against the local CH585 central, one run accepted `CONNECT_IND` and the Host
accepted the connection. The link then closed with supervision timeout
`0x08`: 133 events, 25 received packets, 108 empty events. GATT reads and
writes stayed 0. The central's last GATT error was client setup.

## Limits

- Connection does not stay up, and GATT read/write is not reached.
- No 2M, no DLE.
- The HAL still selects the V3C core for CH592. The `CORECFGR` write is local
  to this example.
