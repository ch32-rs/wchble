# CH592 HID keyboard

This finite Trouble peripheral uses the shared `BleResources`,
`PeripheralRunner` and `IdleHook` on a 26 KiB CH592. It advertises as
`ch592-hid` with keyboard appearance `0x03C1`. A run lasts 120 s.
`short-run` selects 30 s and `long-run` selects 360 s.

**Both builds send released keys only by default.** Opt in to `demo-key` only with
an isolated test host. It alternates usage `0x04` and release and can
type into the focused application. The LEDs are an in-memory byte.

## Build and enrollment

Use the sibling repositories pinned in [CI](../../.github/workflows/ci.yml).
From this directory build one profile and flash the corresponding ELF.

```sh
cargo build --locked --release
cargo build --locked --release --no-default-features
```

- The default secure build uses LE Secure Connections Just Works with
  `p256-min`, CH592 AES and a single bond. Reserve two 256-byte DataFlash
  pages at offsets `0x7800` and `0x7900` before flashing. These are separate
  from [ch592-secure](../ch592-secure/README.md). Both slots must be
  readable and either erased or valid. To enroll a different central,
  explicitly clear only the two keyboard pages and forget the old bond on
  the central. Keys are stored in plaintext. Just Works lacks MITM
  authentication. Use an isolated bench for first enrollment.
- The keyboard advertises a fixed random-static identity, resolves the
  bonded central's RPA and applies connection filtering after enrollment.
  It restores the confirmed record before advertising if the Host loses
  its working copy. A failed restore stops advertising. The fixed address
  is trackable. Use a unique identity for deployed devices.
- The unencrypted build has a separate identity, omits SMP and leaves
  DataFlash untouched. Any nearby central can access this test keyboard.

## GATT behavior

The 35 attributes cover GAP, GATT, Device Information with sample PnP ID,
Battery with a fixed 100% value and HID. Service discovery and the two
Report Reference descriptors remain public. In the secure build, HID
Information, the 63-byte Report Map (including Read Blob), report values,
CCCD writes, Protocol Mode and Control Point require encryption.
Notifications also require a confirmed bond. The plain build allows
these accesses for debugging.

| Function | Report | Boot |
| --- | --- | --- |
| Input, 8 bytes | `0x2A4D`, reference `00 01` | `0x2A22` |
| Output, 1 byte | `0x2A4D`, reference `00 02` | `0x2A32` |

Each input has its own CCCD. The selected protocol sends an eight-byte
report without an ID prefix every 500 ms while subscribed and awake.
Write Protocol Mode by command (1 Report, 0 Boot). Write Control Point
by command (0 suspend, 1 resume). Both outputs accept a one-byte request
or command and read back the same LED value. Invalid commands are
discarded without a response. Each connection starts awake in Report
mode with zeroed inputs and LEDs. Trouble retains bonded subscriptions
in RAM across disconnect. After a board reset subscribe again. This
example persists the bond only.

With `demo-key`, a pending release survives protocol changes, a disabled
CCCD and suspend until the selected input can notify again. A successful
notification updates both readable input values. The native
[HID fixture](../../tests/hid-host/src/lib.rs) checks these transitions
with a mock clock and the CH592 GATT handlers.

## Linux BlueZ checks

Use Python 3, GNU `stdbuf` and BlueZ's interactive `btgatt-client`.
Set `KEYBOARD_ADDRESS` to the chosen build's address from a scan or
reverse the six bytes of `IDENTITY` in [main.rs](src/main.rs) for BlueZ.
Leave `demo-key` disabled. The client checks the fixed ATT handles of
this example at MTU 23.

For the plain build, reset the board and run

```sh
python3 tools/verify.py "$KEYBOARD_ADDRESS" --paced
```

For secure enrollment use a BlueZ agent with NoInputNoOutput capability
and explicitly pair the test keyboard. Allow the connection parameter
update before key agreement. A desktop HID plugin can initiate pairing
or reconnect automatically, occupy the ATT socket and change LED state.
For direct ATT tests disconnect this keyboard and disable automatic
trust for it while retaining the bond. Verify that BlueZ still reports
it as bonded. Reset without clearing DataFlash and run

```sh
python3 tools/verify.py "$KEYBOARD_ADDRESS" --secure --paced
```

Start each invocation after a board reset. Use at least three secure
cycles to check both a single subscription and a pair across reconnects.
Each secure link must start unencrypted. The verifier disables BlueZ
security retries, checks four denied reads (including a map blob at
offset 22), sends a Boot command and enables encryption. It then reads
both CCCDs before registering either notification handler, verifies the
full map and information, and checks that Report mode is still selected.

With three or more secure cycles the first leaves only Report subscribed
and verifies silence in Boot mode. The second must find Report alone
enabled. Subsequent cycles must find both enabled. Plain links always
start with both disabled. The dual-subscription checks include LED writes
and read-back, silence from the suspend command through the mode read and
a further 1.1 s, resume, and a final switch to Boot before disconnect.

The verifier records the arrival time, handle and length of each input
printed by `btgatt-client`, including output interleaved with command
replies. BlueZ can omit notifications without a registered handler.
Check board counters for submissions, encryption, LTK reuse and pairing.

## SRAM and stack

The keyboard opts in to `ll-packet-128` (124 plaintext octets and four
MIC bytes) with `small-ram-highcode`. The default CH592 link storage is
unchanged. The four-packet Host pool has a 128-byte MTU. Build the table
before entering the function holding the Host futures. The confirmed
bond doubles as the pending snapshot. Only the save path constructs the
general-purpose write queue.

The stack top is `0x20006800`. The linker requires at least 11,456 B.
With CI dependencies the four keyboard configurations have these gaps
and direct call estimates (bytes).

| Profile | `_ebss` | Gap | Emitted frames | Disassembly estimate |
| --- | --- | ---: | ---: | ---: |
| Plain | `0x20003054` | 14,252 | 6,976 | 6,976 |
| Secure | `0x20003b1c` | 11,492 | 10,528 | 10,544 |

Use `-Zemit-stack-sizes` for the firmware target. Split the raw symbol
aliases in each `llvm-readelf --stack-sizes` row **before** demangling.
Follow calls in `llvm-objdump -d -C`, including register-sized stack
adjustments. For example, the plain initializer reserves 256 B with
`addi` and 6,032 B with `lui`, `addi` and `sub sp, sp, a0`.

The plain initialization path through table population, characteristic
creation, lock, push and copy costs
`16 + 6288 + 288 + 48 + 96 + 160 + 64 + 0 + 16 = 6976` B.
The secure path includes a 4,224 B runner frame, 560 B RX poll and nested
SMP and AES calls. The secure initializer returns before the runner starts.
Direct calls give estimates only. Indirect calls and interrupts may add
stack use. Check response and memory copy code placement in SRAM too.

Wait for the full budget plus shutdown margin before a single SRAM
read, then reset. Never halt the live radio. Require `STATS[0] == 3`
and check elapsed time at word 39. Count contiguous `0x5aa55aa5`
words from aligned `_ebss` to estimate unused stack. The paint starts
in main and can miss unwritten frame space.

## Board checks

Linux BlueZ ran the direct ATT client against a CH592 board. The checks
used released keys. They do not establish desktop key delivery or HID
qualification.

### Revised permission and subscription checks

The 30 s secure audit image (`0b7d2368c496`, ELF SHA-256 prefix) reused
the saved bond. The sniffer saw ATT error `0x05` on HID Information,
Report Map, a Read Blob of that map at offset 22 and Report input before
encryption. BlueZ then read back all four information bytes and all 63
map bytes. The board recorded five permission denials including the
Boot command. Peak stack was 7,524 B with 3,968 B left.

An initial run of the secure release (`53d009ceef1a`) stopped the
client on link four when a Report notification arrived during a switch
to Boot. Client timing cannot tell whether it was already in flight.
The verifier now sends the switch or suspend command just after a fresh
notification and still rejects any unexpected input during the change.

The revised 30 s plain audit image (`98b13fe48382`) completed two
connections with both CCCDs initially zero. Each read the full map and
both references, exercised both modes and checked suspend and resume.
The board submitted 9 Report and 15 Boot notifications. The sniffer saw
9 and 13 with valid CRCs and eight zero bytes each. The client printed
9 and 7 while the handlers were active. These counts cover different
observation windows. The capture includes Boot notifications after
the final mode check. Peak stack was 6,956 B with 7,296 B left.

After reset, the same 120 s secure release completed five BlueZ client
cycles. The board recorded **six** connections and closes, including one
supervision timeout. The capture contains an extra connection attempt
without observed ATT traffic or encryption startup. There were five LTK
request/reply pairs, five encrypted links with the existing bond, zero
new pairings, five rejected malformed mode commands and 25 permission
denials. Each client saw four denied reads followed by successful
encrypted read-back. The sniffer followed encryption startup on four
links. Encrypted ATT checks use the client and board traces.

Before registration, Report/Boot CCCDs read back as `0/0`, `1/0`,
`1/1`, `1/1`, `1/1`. The first link subscribed to Report alone.
The other four exercised both inputs, LEDs and suspend/resume. The board
submitted 31 Report and 31 Boot notifications. BlueZ printed 18 and 14.
Peak stack was 7,524 B with 3,968 B left. The board parked at stage 3
with one verified bond and no Host, MIC or notification errors.

### Earlier images at `75ba881`

These runs predate the HID Information and Report Map permission fix.
The old secure image allowed both reads before encryption. Its reconnect
test registered both inputs on every link, so it did not independently
verify CCCD retention.

- The 120 s unencrypted audit build (ELF SHA-256 prefix `2ec2c2209680`)
  completed three connections without a reset. Each cycle read the full
  map and both Report References, switched to Boot and back, exercised
  both LED write methods and checked silence during suspend. The board
  counted six Report and 21 Boot notifications, three closes, no Host or
  notification errors and no supervision timeouts. Peak stack was
  6,956 B with 7,296 B remaining.
- A separate 30 s plain audit run (`93f407a7e827`) completed two cycles.
  The sniffer captured two connection requests, two terminations, four
  Report and 14 Boot notifications with valid CRCs and no SMP. Notification
  counts matched the board. Both invalid mode commands were rejected.
- In a separate enrollment run the secure audit build (`c68967a1b21e`)
  initialized the store and saved one bond in 20,043 µs. The sniffer
  captured both SMP public keys, DHKey checks and encryption startup.
  This run included unsuccessful automatic pairing attempts before
  explicit BlueZ pairing, eight Host errors and one supervision timeout.
  It measured a 9,380 B peak with 2,112 B remaining. Use the separate
  bonded run below to assess reconnects.
- After reset the 120 s secure release (`eaf5aa1ebf0c`) restored one
  bond and completed 5/5 encrypted reconnects. Each cycle first got
  `0x05` on a protected read and sent an unencrypted Boot command.
  After encryption the client confirmed Report mode. The board counted
  ten permission denials and five rejected invalid mode commands.
  It recorded five peer RPA resolutions, five LTK request/reply pairs,
  five encryptions with a bond, five closes, zero new pairings and one
  verified bond at shutdown. It submitted 21 Report and 35 Boot
  notifications and processed five writes to each LED handle. No MIC,
  Host, notification, late TX, bridge or supervision failures were
  recorded. Peak stack was 7,524 B with 3,968 B remaining. The sniffer
  captured encryption startup on five distinct links. The client and
  board counters provide the encrypted ATT evidence.

## Parked telemetry

`STATS` follows the [secure peripheral layout](../ch592-secure/README.md#parked-telemetry).
Words 9 and 10 are unused here. `HID_STATS` contains zero-based 32-bit
counters except for the last LED value.

| Words | Meaning in order |
| --- | --- |
| 0–3 | Report ticks, Boot ticks, suspended ticks, GATT or notification errors |
| 4–8 | Report notifications, Boot notifications, Report writes, Boot writes, last LEDs |
| 9–13 | Protocol writes, control writes, map reads including blobs, permission denials, rejected writes |
