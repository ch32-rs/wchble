# CH32V208 BLE peripheral (shared link engine)

A connectable, scannable advertiser on `wchble` for the CH32V208. It brings up
the same init chain as [`ch32v208-trouble-adv`](../ch32v208-trouble-adv/README.md)
and drives the shared link engine (`src/ll/link.rs`) through the `LinkRadio`
backend of `Ch32v208Radio`.

There are no GATT services, no security and no central role; one connection at
a time. The verified legacy-ADV slice remains `ch32v208-trouble-adv`.

## What it does

1. 96 MHz SYSCLK from the 32 MHz HSE (`/4 × 12`)
2. BLE AHB clock + HSE load trim
3. `Ch32v208Radio::new` + `init`, 1M PHY
4. `SoftRunner` + Trouble Host with static random address `c1:ff:ee:00:00:42`
5. Three joined tasks: controller pump, Host runner, advertiser

Each advertising event sends `ADV_IND` on 37/38/39 and then opens a 600 µs
listen window for `SCAN_REQ` / `CONNECT_IND`. `SCAN_RSP` goes out one T_IFS
after a valid request. On `CONNECT_IND` the controller switches to connection
events through `link::step`, and advertises again when the link ends.

A connection runs for at most 30 minutes. Before that cap the controller asks
the engine to send `LL_TERMINATE_IND`, so the peer sees the link end instead of
waiting for its supervision timeout; the cap closes locally only if that
handshake has not finished. Any stop that does not confirm idle parks the
controller (stage 8, site in slot 65) until reset: the session and the DMA
buffers are left untouched and nothing re-arms the radio.

SDI markers: `wchble ch32v208 ble framework`, `chip CH32V208WBU6`,
`hclk=…`, `rf init ok`, `hci host up`.

## Board counters

`V208STATS`, `LINKSTATS` and `SCAN_RSP_TX` are `#[no_mangle]` statics. Get
their addresses with `llvm-nm` on the ELF, then read them with
`wlink -d <probe> dump <addr> <len>`.

`V208STATS`:

| Slot | Meaning | Slot | Meaning |
| --- | --- | --- | --- |
| 0 | init stage (7 = running, 8 = parked) | 26 | lowest controller stack pointer |
| 1 | controller poll iterations | 27 / 28 | stop failures / stopped receives |
| 2 | advertising enabled | 29 | stack pointer at panic |
| 3 | ADV PDU length | 30 | session active |
| 4 / 5 | ADV TX ok / errors | 31 | close reason |
| 6 | advertising bursts | 32 / 33 / 34 | CONNECT_IND seen / parsed / parse errors |
| 7 | last HCI command failure | 35 | other advertising-channel PDUs |
| 8–15 | newest HCI command opcodes | 36 | listen misses |
| 16 | Host state | 37 / 22 / 25 / 23 | SCAN_RSP TX busy / late / timeout / other |
| 17 | panic marker (`0xdead0001`) | 38 / 39 / 50 | ADV TX busy / timeout / late |
| 18 / 19 | panic line / column | 40 / 41 | stage in an advertising event / its timestamp |
| 20–23 | panic file name, 4 bytes per slot | 42 / 43 | event-0 arm / post-arm offset |
| 24 | heartbeat, µs | 44–49, 51–59 | channel, interval, steps, Continue, events served, channel map, CONNECT_IND facts |
| 60 / 61 | listen arm after ADV end / TX-to-stop, µs | 62 / 63 | executor wake lateness / miss offset, µs |
| 64 | budget terminate requested | 65 | park site (1 link, 2–6 advertising, 7 budget close) |
| 66 / 67 / 68 | spawn failure: controller / host / advertiser | | |

`LINKSTATS` (shared engine):

| Slot | Meaning | Slot | Meaning |
| --- | --- | --- | --- |
| 6 / 7 | RX armed / RX done | 24 / 25 | duplicates / retransmits |
| 8 | CRC errors | 26 | control PDUs received |
| 15 | first anchors | 28 | terminate acknowledged |
| 16 | connection events | 37 | close reason |
| 17 / 18 | RX PDUs / TX ok | 41 | accepted PDUs |
| 19 / 20 | TX late / TX error | 56 / 57 | TX pre / post latency, µs |

Reading counters halts the core and breaks the radio until the next reset, so
the order is: reset → run → one dump at the end → reset. Do not leave SDI
print enabled during a run (`wlink sdi-print disable`).

## Timing

`tx_basic` triggers a scheduled response `TX_AIR_LEAD_US` (5 µs) before the
engine's deadline. This radio needs 35 µs from trigger to first bit where the
engine assumes 30 µs; without the lead an nRF sniffer measured a 155 µs T_IFS
and an Android peer treated 37% of the responses as lost. With the lead the
T_IFS is 150.2–150.4 µs (149–152). The lead is a per-board calibration; re-measure
after changing the board or the PHY.

The hot path runs from flash: the default link script keeps `.highcode` in
flash. On this board it met the timing with a 15 µs TX pre-latency.

## Verified on 2026-12-06

Image SHA256 `be97be67e06bd37e7b1a3e19cf5ff2d136f6fac345fcaabf70b5d05fe4f482a9`
built from the branch `ch32v208-link-radio` (base `99e9afe`). T_IFS is from
the nRF sniffer; the rest are board counters plus the peer log. "CRC errors"
is the board's count of received frames with a bad CRC.

| Run | Peer | Connections | Events | RX / TX PDUs | Duplicates | CRC errors | T_IFS |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Android, 10 s hold | `dev.wchble.probe` | 1 | 234 | 242 / 242 | 0 | 0 | 150.4 µs (149–151) |
| macOS, 10 s hold | CoreBluetooth | 1 | 355 | 354 / 354 | 0 | — | 150.3 µs (149–152) |
| 20 s, no peer | — | 0 | — | 576 ADV, 47 SCAN_RSP, 0 errors | — | 3 | — |

All links closed with reason `0x13` (remote user terminated) after the peer
disconnected, with 0 TX errors. The macOS row's capture had 0 connection
frames with a bad CRC; a separate macOS run without the sniffer also connected
and served 355 events.

Three macOS attempts in a row did not connect: CoreBluetooth never reported the
advertiser (`attempts=0` in all three), and one of those captures shows the
board advertising normally throughout. The same board connected from macOS
immediately in the two runs after that, and from Android before. This is the
peer-miss family of project pitfalls #24, now seen on macOS; unresolved.

A diagnostic image with the budget shortened to 8 s (SHA256 `1ee8936e…`, not
the shipped constant) ended an Android link 2.9 s after acceptance: the board
logged the request (slot 64) and close reason `0x16`, the capture shows the
2-byte peripheral-to-central terminate PDU, and the phone reported status 22
at 3.2 s.

Not verified: the 30-minute budget itself, the local close at the cap, the
park path (no stop failure occurred), supervision-timeout recovery, connection
parameter or PHY updates, CSA #2, encryption, and links longer than 11 s.

Earlier images with the same radio logic: `b232d421…` (before the second
review's fixes) passed one Android hold, one macOS cycle and a 20 s soak;
`c0ff8dda…` (before the first review's fixes) passed one Android hold, one
macOS cycle and a 20 s soak; `60db3d63…` (before comments and counter slots
were tidied) passed two Android holds and three macOS cycles with a 150.4 µs
T_IFS.

### Changes after the Codex review of PR #51

- A stop that does not confirm idle no longer clears the session or re-arms
  the radio; it parks the controller.
- The 30-minute budget terminates through the engine (`LL_TERMINATE_IND`)
  before the cap instead of closing locally only.
- `LINKSTATS` and `SCAN_RSP_TX` are exported like `V208STATS`.
- `V208STATS` has 72 slots; the spawn-failure markers moved off slots 37–39,
  which the advertising counters use.

### Changes after the second review (2026-12-06)

- The advertising interval is clamped to the HCI range (20 ms–10.24 s) instead
  of 200 ms, which silently overrode a Host interval above 200 ms.
- The advertising PDU is rebuilt when `adv_len` is 0 even if advertising was
  already enabled, so a Host enable that raced a failed build cannot leave the
  loop idle.
- Slot 5 counts every failed ADV transmit once (the unclassified-error branch
  added it a second time).
- Slot 60 is left untouched when the listen window was never armed instead of
  recording a wrapped "0 − tx_end" value.

## Known behavior with a GATT client

The example has no ATT/GATT server: it registers no services and does not run
the Host's per-connection loop, so ATT requests go unanswered. A client that
discovers services stays connected until its own timeout while the link keeps
running events. On 2026-12-05 an Android client connected in 0.6 s, got no
service-discovery result, and disconnected after 30 s with status 22; the
board served 621 events in that window.

## Build / flash

```bash
cd examples/ch32v208-ble
cargo build --release
# With several WCH-Links attached, pin the V208 probe by serial:
wlink -d 1a86:8010:<SERIAL> flash \
  target/riscv32imac-unknown-none-elf/release/ch32v208-ble
```

Requires sibling checkouts of [`ch32-hal`](https://github.com/ch32-rs/ch32-hal)
at `../../../ch32-hal` and [`embassy-rs/trouble`](https://github.com/embassy-rs/trouble)
at `../../../trouble` (crates.io `trouble-host` 0.8 still pins `bt-hci` 0.10;
the example needs the sibling `main` with 0.11).
