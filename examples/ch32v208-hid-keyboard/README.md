# CH32V208 HID-over-GATT keyboard

A standard HOGP keyboard (service `0x1812`) on the real Trouble Host, ported
from `examples/ch585-hid-keyboard` to the CH32V208 backend. Reports are only
emitted on an encrypted link (LE Secure Connections Just Works) and the two
dual-copy stores keep bonds and the peer's client ATT table across reboots.

The RF/Host plumbing is the `examples/ch32v208-ble` pump adapted to the V208
HAL/clock/radio; `src/host.rs` holds the HOGP GATT table and report tick. The
example is built with `wchble` feature `small-ram` (one link, small HCI rings)
because the Host future and V208 SRAM cannot both hold the full-size rings; the
V208 `.highcode` placement is preserved in that configuration so hot RF/LL
code still runs from low flash. `SoftRunner` lives in static RAM and the main
stack frame is ~1.9 KiB.

## Build

Run from the example directory so its `.cargo/config.toml` selects the
RISC-V target:

```sh
cd examples/ch32v208-hid-keyboard
cargo build --release --features secure,accept-control # Android rounds, RUN_SECONDS=60
cargo build --release --features secure               # plain secure image
cargo build --release --features secure,long-run      # 360 s manual window
cargo build --release --features secure,privacy,rpa-fast
cargo build --release --features secure,privacy,fal-filter
cargo build --release --features bond-fault           # storage-fault build
cargo build --release                                 # plain link, HID table only
```

`accept-control` adds the vendor bond-command characteristic (`1A01`) used by
`tools/bond_wipe.swift`; it is non-default and must never be part of a product
image. `hot-low.x` places `.highcode`, `memcpy`, and `memset` below `0x20000`
and asserts that the loadable image ends at or before `0x70000`, where the
bond/client-ATT stores begin. `tools/hid_run.py` validates that layout before
flashing.

Privacy/FAL images publish the encrypted `00001000`/`00001001` fixture used by
the shared `android-pair` APK, omit Battery/HID from the live GATT table (a
bonded HOGP keyboard would make Android retain the ACL and block RPA
rotation), advertise Flags+name only with Unknown appearance, and use static
address `C1:FF:EE:00:00:42`. HOGP remains in non-privacy secure builds.

## GATT contract

| Service | Characteristic | UUID | Properties | Value |
| --- | --- | --- | --- | --- |
| GAP | Device Name / Appearance | `2A00` / `2A01` | Read | `wch208-hid` / `0x03C1` |
| DIS | Manufacturer / Model / FW | `2A29` / `2A24` / `2A26` | Read | `wchble` / `ch32v208-hid-keyboard` / `x4b-0.1` |
| DIS | PnP ID | `2A50` | Read | sample USB-IF / pid.codes identity |
| Battery | Battery Level | `2A19` | Read | fixed `100` |
| HID | HID Information | `2A4A` | Read (no encryption) | `11 01 00 00` |
| HID | Report Map | `2A4B` | Read (no encryption) | 63-byte boot keyboard map |
| HID | HID Control Point | `2A4C` | Write Without Response | `0x00`/`0x01` recorded |
| HID | Protocol Mode | `2A4E` | Read + Write Without Response | `1` report, `0` boot |
| HID | Report (keyboard input) | `2A4D` | Read + Notify, `2908=[0,1]` | 8 bytes |
| HID | Report (LED output) | `2A4D` | Read + Write + Write Without Response, `2908=[0,2]` | 1 byte |
| HID | Boot Keyboard Input | `2A22` | Read + Notify | 8 bytes |
| HID | Boot Keyboard Output | `2A32` | Read + Write + Write Without Response | 1 byte |
| vendor | Bond control (only `accept-control`) | `00001a01-…` | Write | `DEL!` / `WIPE` / `FALT` |
| vendor | Report mirror | `00001a02-…` | Read + Notify | diagnostic copy of the 8-byte HID input report |
| vendor (privacy only) | Encrypted u32 fixture | `00001000` / `00001001` | Read + Write + Notify | init `0`; android-pair writes `43` |

The 63-byte report map, PnP/battery sample values, encryption-required report
and CCCD permissions, and the `2A4A`/`2A4B` no-encryption exception follow the
CH585 HID example and the same HOGP 1.1 and macOS discovery rationale.

The bond store uses slots `0x70000`/`0x70100` and the client-ATT store uses
`0x70200`/`0x70300` (256-byte pages), in the same code flash as the image.
`src/flash.rs` keeps erase/program in `.highcode`. A fresh image can restore a
stored CCCD table when the peer reconnects (`CATT_STATS.restore_ok`).

Advertising data: Flags, complete 16-bit service list `0x1812`, Appearance
(`0x19`), complete local name. Static random address `C1:FF:EE:00:00:22`
(`…:32` with `accept-control`, whose table adds `1A01`), fixed across boots so
the bond store can answer the peer's stored LTK.

## Reports and counters

Once the input report CCCD is written, a one-second tick sends the fixed cycle
`a` down, release, `b`, release, `c`, release, `d`, release. The sequence
resets at every subscription rising edge. Reports are never sent while the
link is unencrypted.

`HID_STATS[16]` carries `magic`, `version`, `reports_sent`, `notify_errors`,
`subscription_edges`, `led_writes`, `led_value`, `control_point_writes`,
`control_point_last`, `protocol_mode`, `protocol_mode_writes`,
`boot_input_sent`, `report_map_reads`, `hid_info_reads`,
`blocked_unencrypted`, `last_error`. `HOST_STATS[16]` carries `phase`,
`connections`, `disconnects`, `security`, `errors`, `last_error`,
`advertise_attempts`. `STATS[64]` keeps the shared P4/S2 layout; after a clean
V208 stop `STATS[34]` (LLE MODE) is `0` because `Ch32v208Radio::shut()` clears
MODE, unlike the CH585 idle value `0x30000`.

## macOS security gate

```sh
python3 examples/ch32v208-hid-keyboard/tools/hid_run.py \
  --out local-docs/results/<unique>
```

The runner flashes `secure,accept-control`, drives `tools/hid_host.swift` over
the vendor report mirror, waits out the embedded 60 s budget, reads the
counters, and restores the smoke image. Apple filters `0x1812` from
CoreBluetooth discovery and refuses programmatic pairing, so this gate checks
the unencrypted link refusal (`hid_security_gate_ok`, gate code 5 or 15),
encrypted mirror refusal, `reports_sent == 0`, `blocked_unencrypted > 0`, and a
clean stop. It does not prove encrypted HID report bytes; those are covered by
the Android rounds.

Offline checks:

```sh
python3 -m unittest discover -s examples/ch32v208-hid-keyboard/tools -p 'test_*.py'
swiftc -typecheck examples/ch32v208-hid-keyboard/tools/hid_host.swift
```

## Android system-HID rounds

The encrypted report path and OS-level input device are validated with
`tools/android_hid_run.py` (shared `android-pair` APK, `hid` mode, target
`wch208-hid`). The phone must have Bluetooth on and no stale bond for
`wch208-hid` before a fresh-bond round; unpair it in Settings first and close
Settings.

```sh
# fresh bond: system HID host discovers, subscribes, and receives reports
python3 examples/ch32v208-hid-keyboard/tools/android_hid_run.py \
  --out local-docs/results/<payload-dir> --expect payload \
  --preserve-bond --pair-tap 786,2121

# bonded peer: app discovers 0x1812, platform gate, OS input device
python3 examples/ch32v208-hid-keyboard/tools/android_hid_run.py \
  --out local-docs/results/<app-dir> --expect app \
  --preserve-bond --settings-connect --pair-tap 786,2121
```

Unlike CH585's separate DataFlash, V208 stores share code flash, so `wlink
erase` would clear the bond before the app round. `--preserve-bond` dumps the
four store pages at `0x08070000`, flashes the code with `--no-run`, writes the
pages back, and resets once so firmware boots with the bond already loaded; the
smoke-image restore preserves the same pages.

A fresh-bond payload round needs both sides clean. The runner flashes the
`secure,accept-control` image (the build must carry the `BOND_ACCEPT_CONTROL_BUILD`
symbol when `--wipe-bond` is used; the preserve-bond flow above does not need
it). The system HID host performs its own discovery and subscribes; the
firmware must show `reports_sent >= 8`, `subscription_edges >= 1`,
`security=3`, `SECURE active >= 1`, no notify or security errors, and
`dumpsys input` must list `wch208-hid` with keyboard type 2. The app round is
the bonded-peer evidence: `records_loaded=1`, `CATT_STATS.restore_ok=1`,
`report_map_reads=0` (cached layout), encrypted link, and the app's
`hid_access_denied` (`BLUETOOTH_PRIVILEGED`) gate plus OS input device.

## Board evidence

Probe for this board is `1a86:8010:7E238F0602BE`; every runner verifies and
uses that serial. Recorded 2026-12-16 on `ch32v208-parity`:

- macOS security gate: `hid_security_gate_ok`, gate code 5, `errors=[]`,
  smoke restored (`local-docs/results/ch32v208-parity-20261216/hid-macos-smallram-highcode/`).
- Android fresh-bond payload: `hid_system_input_ok`, input device `wch208-hid`,
  `reports_sent=53`, `subscription_edges=1`, `encrypted_tx=68`,
  `bond.save_ok=1`, `errors=[]` (`…/hid-android-payload-preserve/`).
- Android bonded-peer app round: `hid_system_input_ok`, input device
  `wch208-hid`, `bond.load_result=1`, `records_loaded=1`,
  `CATT_STATS.restore_ok=1`, `reports_sent=58`, `encrypted_tx=89`, `errors=[]`
  (`…/hid-android-app-preserve/`).

## Privacy / FAL rounds

```sh
# RPA rotate + bonded reconnect (wipe the phone bond first)
cargo build --release --features secure,privacy,rpa-fast
python3 examples/ch32v208-hid-keyboard/tools/privacy_run.py \
  --out local-docs/results/<privacy-dir> --mode privacy \
  --pair-tap 786,2121 --preserve-bond

# FAL refuse unbonded Mac, then phone reconnect (Mac must not know wch208-hid)
cargo build --release --features secure,privacy,fal-filter
python3 examples/ch32v208-hid-keyboard/tools/privacy_run.py \
  --out local-docs/results/<fal-dir> --mode fal \
  --preserve-bond --expect-irk-fingerprint <fp-from-privacy> \
  --pair-tap 786,2121
```

Offline: `python3 -m unittest discover -s examples/ch32v208-hid-keyboard/tools -p 'test_privacy_run.py'`.

Board evidence (2026-12-16, probe `7E238F0602BE`, CPH2411; original image
`d888e5d`):

- Privacy `rpa-fast`: `privacy_rotation_ok`, 2 connections, IRK fingerprint
  persisted, smoke restored (`…/privacy/rpa-fast-2/`, bond-preserved
  `…/privacy/rpa-fast-bond/`).
- FAL `fal-filter`: Mac connect-probe silent refuse, `rejected_not_listed=26`,
  filter policy 2, phone `reconnect_encrypted_read_write_ok`, fingerprint
  match (`…/fal/filter-1/`).

Re-run 2026-12-20 after the `9d0056f` privacy CCCD snapshot fix, same probe
and phone, using images rebuilt at `7f104bb` (review `hot-low.x`
memcpy/memset placement):

- Privacy `rpa-fast`: `privacy_rotation_ok`, 2 connections, IRK fingerprint
  `00f5887f`, `tx_late=0`, smoke restored
  (`local-docs/results/ch32v208-pr61-review-20261220/privacy/rpa-fast-1/`).
- FAL `fal-filter`: Mac connect-probe silent refuse, `rejected_not_listed=31`,
  filter policy 2, phone `reconnect_encrypted_read_write_ok`, fingerprint
  match (`…/fal/filter-1/`).

Unverified on V208: iOS (not a HOGP host), the long-run 360 s manual window,
`bond-fault` runtime, and sniffer-level ATT byte decoding. The macOS client's
~31 s link after the app disconnect is macOS system-HID persistence, not a
V208 stall; the runner reads counters only after the finite budget.
