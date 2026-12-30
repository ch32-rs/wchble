# CH573 HID keyboard

Single unencrypted LE 1M peripheral using the [P5 controller and Trouble
Host](../ch573-trouble-adv/src/lib.rs). The default build sends **released
keys only**. Use a test central on an isolated bench. Any nearby central
can subscribe and write the LED state. Pairing, bonding, privacy and
integration with a desktop input driver remain open.

## Build

Use the sibling `ch5xx-hal`, `ch5xx-data` and `trouble` revisions pinned
in [CI](../../.github/workflows/ci.yml). From this directory run

```sh
cargo build --locked --release
```

Verify the chip is a CH573 and [stop the BLE engine](../ch573-trouble-adv/README.md#build-and-flash)
before flashing the release ELF. The advertised
keyboard has appearance `0x03c1` and scan response name `ch573-hid`.
The optional `--features demo-key` alternates a key press (usage `0x04`)
and release every 500 ms once subscribed. **This can type on a host.**
CI links both builds. Only the default was exercised on air.

## GATT layout

| Service | Values |
| --- | --- |
| GAP / GATT | Device name and keyboard appearance, empty GATT service |
| Device Information | Model number and sample PnP ID |
| Battery | Fixed 100% test value |
| HID `0x1812` | HID Information, 63-byte Report Map, Control Point and Protocol Mode |
| HID Report protocol | Eight-byte input with CCCD and one-byte LED output, each with a Report Reference |
| HID Boot protocol | Boot Keyboard Input with its own CCCD and Boot Keyboard Output |

The map uses no Report IDs. Both output characteristics reflect the same
LED byte in memory. The example drives no physical LEDs. Only the selected
protocol sends notifications, every 500 ms while subscribed and awake.
Each new link starts in Report mode, awake, with zeroed reports and
subscriptions cleared.

## Verify with Linux BlueZ

Use Python 3, GNU `stdbuf` and BlueZ's interactive `btgatt-client` on
the command path. Give the client access to the adapter. Set
`KEYBOARD_ADDRESS` to the keyboard's random-static address from a scan
or by reading `ADDRESS` in [main.rs](src/main.rs) in reverse byte order.
Close other connections to the keyboard first.

```sh
python3 tools/verify.py "$KEYBOARD_ADDRESS"
```

The script uses a direct BlueZ ATT connection at low security and MTU 23.
It checks the fixed handles of this build, reads the full map with Read
Blob, verifies both Report References, DIS and Battery, then subscribes
to both inputs. It tests LED Write Request and Boot Write Command with
read-back, switches protocols, checks for silence during suspend and
observes resumed notifications. It leaves Boot mode and LEDs set before
disconnecting and repeats twice without resetting the board.

The desktop BlueZ HID plugin requested SMP during a separate discovery
attempt. That connection ended with `0x05`. This test covers unencrypted
GATT interoperability only. No system Bluetooth configuration change is
needed for the direct client.

## SRAM and stack

The 18 KiB build uses `small-ram`, 128-byte HCI packets, a two-packet
Trouble pool (MTU 27) and single-entry queues. P5's `compact` feature
keeps 32 P5 diagnostic words and selects `ch573-legacy-ll`. The controller
limits negotiated payloads to 27 bytes and reserves four more for a MIC.
Other examples retain their usual link buffers. The 35-attribute table
is built in the uninitialized server slot and moved out in a separate
function to limit simultaneous stack frames.

The release linker requires at least 4,096 bytes between `_stack_end`
and `_stack_start`. With the updated CH573 TX timeout, local builds of
both CI configurations left 4,152 bytes with the pinned dependencies.
The default build used 14,280 bytes
of static SRAM including code in RAM. Check the symbols again after
changing dependencies or compiler settings.

At the start of the main task, before HAL setup, the example fills unused
stack words from `_stack_end` to 128 bytes below the current SP with
`0xa55a69c3`. After disconnect, halt and read this range. Count the
untouched bytes from the low end and subtract from the linker gap.
This estimates the deepest write after marking. It excludes early boot
and may miss unwritten frame space. It provides no worst-case bound.

## Board results (2026-12-31)

Before the long TX timeout change, the default firmware left a 4,168-byte
gap. BlueZ passed three consecutive connections
(two reconnects, one boot). nRF Sniffer followed all three. Each trace
contained HID service discovery, the exact 63 map bytes at offsets
0, 22 and 44, both CCCD enables, both eight-byte input notifications,
LED writes, mode and control commands and termination with `0x13`.
There was no SMP in these three traces. After the run the stack marker
showed 3,076 bytes used and 1,092 bytes untouched.

The firmware queued 11 Report and 21 Boot notifications. The capture
included one repeated Boot notification. `LINKSTATS` recorded eight
local retransmissions, zero late TX, zero supervision timeouts and
918 RX backpressure events. These counts include repeated attempts.
The sniffer showed repeated reads of Protocol Mode and Boot Keyboard
Output following Write Commands in the same connection event. The
small-RAM HCI bridge has only one RX slot and holds the receive sequence
when it cannot accept another packet.

For comparison, `python3 tools/verify.py --paced "$KEYBOARD_ADDRESS"`
waits 150 ms after each Write Command. On the same firmware all three
BlueZ cycles passed again, with zero RX backpressure events, three
local retransmissions and the same stack watermark. The sniffer captured
both notification paths in each cycle but missed the HID discovery
response on the middle link. This comparison changes client timing only.
The default verifier keeps immediate read-back to exercise the busy path.
