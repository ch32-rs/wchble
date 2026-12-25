# ch592-trouble-adv

CH592 Host bring-up image. A `SoftRunner` controller plus Trouble Host drives
legacy advertising. This is the `small-ram` path used by `ch573-trouble-adv`,
on the 26 KiB CH592. There is no GATT service yet.

The advertising loop sends `ADV_IND`, primes the scan response, and receives
with the shared `link::receive` path. A software `tx_basic` after `RX_DONE`
did not put a `SCAN_RSP` on air in the CH592 peripheral runs, so this image
uses the primed response. That choice is carried over from the peripheral
example. It has not been re-measured on this Host image.

## Build

```sh
cd examples/ch592-trouble-adv
cargo build --release
```

The 2026-12-25 release build linked. ELF sha256
`975063ef6aa9cd714e1ca922cd7c833bafbb67754f8b8f9ba338abdb17f7618a`.
`_ebss` `0x200038d0`, `_stack_start` `0x20006800`, gap 12080 bytes. That gap
is not a measured stack peak. The image is not board-verified. No flash,
connection, or GATT result is claimed here.

## Limits

- Link-only milestone. Not flashed in the change that added the example.
- No GATT, no 2M, no DLE.
- Connection and GATT come after this image links.
