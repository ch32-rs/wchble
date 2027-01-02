# CH592 secure peripheral

This finite example uses Trouble LE Secure Connections Just Works, a single
bond, encrypted GATT and a rotating local resolvable private address (RPA).
Just Works provides encryption without MITM authentication. The example
identity is fixed for bench use. Use unique identities for deployed devices.
The optional Filter Accept List (FAL) restricts connection requests to the
bonded identity after enrollment. Address filtering alone cannot authenticate
a peer.

## Storage and startup

Reserve **two 256-byte DataFlash pages** before flashing. The default
four-byte service uses offsets `0x7C00` and `0x7D00`. The optional `dle`
service uses **`0x7A00` and `0x7B00`** and a different static identity
because adding a notification descriptor changes the cached GATT table.
Both packet pool sizes share the DLE identity and bond. Check the selected
pages are available on the test board. Each build accesses only its pair.

Strict boot requires both pages to be readable. Each must be erased or
contain a valid record. Two erased pages cause the firmware to generate
and save a local IRK. An IRK-only snapshot permits first enrollment.
A read error, invalid header or bad CRC blocks advertising and writes,
even if the other page holds a valid IRK-only snapshot. Retry after a
transient read fault clears. A partially programmed first bond is treated
as corruption because it cannot be distinguished from a damaged bond.

The example keeps the confirmed peer separate from Trouble's working
keys. Only a bonded, encrypted first PairingComplete can enroll a peer.
BondLost, another pairing or a changed working key closes the connection.
Before advertising again the example restores the confirmed record if
needed and uses it for bondability and the optional FAL. Failed recovery
or an unconfirmed Host bond stops advertising for this boot.

`BondIdleHook` saves the confirmed bond outside the radio guard interval.
Advertising waits for a verified save. Shutdown re-reads both slots and
checks the IRK and complete bond against the confirmed state and Host.
To recover from persistent corruption or deliberately change peers,
clear only the two reserved pages on a dedicated test board and forget
its previous bond on the peer. Stored keys are not encrypted at rest.
Keep RAM dumps and pairing logs private.

The ADC sampling check rejects a stuck input. It does not certify entropy.
The radio AES known-answer test runs before the Host starts. Link CCM uses
CH592 AES. The Host ECB/CMAC adapter reloads the key and falls back to
software on hardware timeout. `p256-min` handles the synchronous P-256 work.
Pair after service discovery and the requested supervision timeout update
to allow time for ECDH.

## Run with Linux BlueZ

Use the sibling HAL, data and Trouble revisions pinned by CI. Run from this
directory with a single matching board nearby and Bleak installed.

```sh
cargo build --locked --release --features short-run,rpa-fast,fal-filter
```

Flash the image and reset. Within the 30 s window run

```sh
python3 tools/reconnect.py --pair
```

For the static advertiser reconnect run, build and flash without clearing DataFlash, reset,
then run the client without `--pair`.

```sh
cargo build --locked --release --features identity-adv,fal-filter
```

```sh
python3 tools/reconnect.py --count 10
```

The default budget is 120 s. `long-run` selects 360 s. `rpa-fast` changes
the local RPA timeout from 900 s to 5 s. For the static advertiser test,
`identity-adv` explicitly advertises the static random identity while
retaining peer RPA resolution. This makes the peripheral trackable. It
cannot be combined with `rpa-fast`.

The client scans by name on each iteration, reads the protected four-byte
value, writes its inverse with a Write Request, reads back the entire
value and disconnects. Commands are
ignored. Short Write Requests return application error `0x80`, oversized
Write Requests return `0x0D`. Use board counters to distinguish encryption
with a restored bond from fresh pairing.

## Encrypted 244-byte transfers

The `dle` profile advertises as `ch592-dle`. It requires encryption for
the value and its notification descriptor. A subscribed client receives
one notification after each accepted 244-byte Write Request. At ATT MTU
247, a write or notification takes 251 bytes with the L2CAP header and
a read response takes 249. Trouble assembles these in a 251-byte packet.
The Host and controller exchange at most 124 data bytes per ACL packet,
so each operation needs a start and at least two continuations. The
encrypted LL buffer fits 124 plaintext bytes and a four-byte MIC.

Use Linux BlueZ with Bleak 3.1 and a controller that negotiates ATT MTU
247. Set `ADDRESS` to the DLE `IDENTITY` in BlueZ order, reversing its
six bytes. The client checks the address, advertised name, characteristic
properties and bond state. It requests AcquireNotify so that a read result
cannot masquerade as the preceding notification. Every transaction uses
a sequence number and checks the entire notification and read-back.
A reset clears the GATT value. Within a boot it survives disconnects.

Build each image from this directory, flash it without erasing DataFlash,
reset and start the corresponding client promptly. Start with a fresh
test identity on both sides. Use `pool-2` in place of `pool-4` to repeat
with two buffers. Select one pool and use `--no-default-features` for DLE.

```sh
profile=dle,pool-4,identity-adv,fal-filter
cargo build --release --locked --no-default-features --features "$profile,short-run"
# After flashing the 30 s image
python3 tools/large.py --address "$ADDRESS" --pair

cargo build --release --locked --no-default-features --features "$profile"
# After flashing the 120 s image and preserving the bond
python3 tools/large.py --address "$ADDRESS" --count 10

cargo build --release --locked --no-default-features --features "$profile,hold-1800"
# After flashing the 1,860 s image and preserving the bond
python3 tools/large.py --address "$ADDRESS" --seconds 1800
```

Wait for the whole firmware budget plus a shutdown margin **after each
reset**, even if the client exits early. Allow at least 15 extra seconds
for these bench runs. Do not poll SRAM while the radio
runs. Read 26,624 bytes once from `0x20000000` after parking. Keep the
snapshot private. With GNU readelf, llvm-nm, the matching unstripped ELF
and the client's final exchange count, check each run separately.

```sh
python3 tools/measure.py "$ELF" "$SNAPSHOT" --seconds 30 --packets 4 --writes 1 --enroll
python3 tools/measure.py "$ELF" "$SNAPSHOT" --seconds 120 --packets 4 --connections 10 --writes 10
python3 tools/measure.py "$ELF" "$SNAPSHOT" --seconds 1860 --packets 4 --writes "$EXCHANGES"
```

Require both client success and a passing JSON report. The tool checks
SRAM code against the ELF, stack paint, the parked state, bond and link
events, transaction counts, MTU, continuation counts, pool use and credit
return. The elapsed time in the report measures the firmware budget.
Only the client measures active traffic time. For independent air evidence,
start an nRF Sniffer before reset and follow the static random address.
Use the assigned access address from each CRC-valid CONNECT_IND. No keys
are needed to inspect LL headers, length negotiation or response timing.

## Stack audit

In the earlier four-byte audit, the default, pairing, reconnect and 360 s
privacy images all linked at `_ebss = 0x20003694`. The stack starts at
`0x20006800`, leaving 12,652 B. The linker requires 12,288 B. The
Flash engine, radio response, memcpy and memset run in SRAM. Keeping
memmove in Flash saves 804 B in the measured profile.

Use `-Zemit-stack-sizes` on the firmware target, inspect the ELF with
`llvm-readelf --stack-sizes --demangle` and cross-check the linked calls,
tail jumps and stack-pointer adjustments with `llvm-objdump -d -C`.
The direct call estimate is 10,448 B (10,464 B from prologues). It
includes the peripheral pairing path through bond update, address
resolution and fallback AES. This is an estimate, since indirect calls
and runtime branches also affect depth. Individual frames include main
(4,160 B), RX polling (560 B), peripheral pairing input (1,824 B),
P-256 shared secret (368 B) and scalar multiplication (448 B).
The executor polls RX, TX, control and GATT separately so RX does not
nest under the GATT polling frame. Four packets and three outbound queue
slots allow the public key and confirm to be queued together. The
single-peer write queue now lives only in the save path, outside SMP.

After reset, wait for the entire budget plus startup and shutdown margin.
Read SRAM once after parking, then reset. Never poll a live radio over
SWD. Check `STATS[0] == 3` and elapsed time before using a measurement.
Count contiguous `0x5AA55AA5` words starting at the aligned end of BSS
to obtain the remaining bytes. The measured peak is the gap minus this
remainder.

## Board checks

### Encrypted GATT with bounded buffers

On 2027-01-01 a CH592 board with WCH-Link ran the
[244-byte tests](#encrypted-244-byte-transfers) against Linux BlueZ.
The release images match the load bytes rebuilt from `dbfd6cb`. Both
pool sizes used static advertising, FAL, one Host ACL credit, ATT MTU 247
and a single peripheral connection. The [RAM comparison](../../docs/resource-profiles.md#ch592-secure-gatt)
separates the effect of TX staging from the packet pool.

Each exchange includes a Write Request, one matching notification and a
read-back. Each connection also starts with a read. TX counts below are
staged and completed Host ACL packets. Continuation counts are from the
Peripheral's perspective. The stack figures measure changes to painted
words, including pinned futures. They cannot bound every execution path.

| Pool | Run | ELF SHA-256 prefix | Links | Exchanges | TX staged / completed | TX / RX continuations | Peak stack / unused (B) |
| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: |
| 4 | Fresh enrollment | `893c4d99dcd5` | 1 | 1 | 29 / 29 | 6 / 2 | 9,364 / 3,152 |
| 4 | Bonded reconnects | `44f79ecb042f` | 10 | 10 | 150 / 150 | 60 / 20 | 7,508 / 5,008 |
| 4 | Continuous traffic | `6fe7d5904276` | 1 | 2,226 | 15,590 / 15,590 | 8,906 / 4,452 | 7,508 / 5,008 |
| 2 | Fresh enrollment, repeat | `67710a09489e` | 1 | 1 | 29 / 29 | 6 / 2 | 9,364 / 3,656 |
| 2 | Bonded reconnects | `3a75a517562d` | 10 | 10 | 150 / 150 | 60 / 20 | 7,508 / 5,512 |
| 2 | Reset without reflash | `67710a09489e` | 2 | 2 | 30 / 30 | 12 / 4 | 7,508 / 5,512 |
| 2 | Short traffic check | `67710a09489e` | 1 | 18 | 134 / 134 | 74 / 36 | 7,508 / 5,512 |

Both ten-link runs resolved ten peer RPAs and recorded ten LTK requests
and replies, ten bonded encryption events, ten closes and zero new
pairings. The two-packet run reused the bond from a four-packet build.
A separate two-packet enrollment followed by a reset without reflashing
verified two more bonded links. On that enrollment an early snapshot
still showed stage 2 after a 4 s margin. A later read showed stage 3.
The table uses an independent enrollment with a 15 s margin. The reason
for the timing difference is unknown.

All reported boots parked at stage 3 with one verified bond. Pool use
peaked at two packets and returned to zero. There were no allocation
failures, rejected or outstanding TX packets, Host or bridge errors,
MIC or security failures, late transmissions or supervision timeouts.
The two-packet configuration used every buffer at peak. Keep four as the
default until other peers and workloads have exercised the smaller pool.

The four-packet client ran for **1,800.057 s** in one connection.
The board counted 2,227 reads, 2,226 writes and 2,226 queued notifications.
It also recorded 277 RX backpressure events, 1,180 duplicates and 1,210
retransmissions. The two ten-link runs recorded 69 backpressure events
with four packets and 33 with two. These counts vary with radio conditions.
The test serializes requests and verifies integrity and progress. It does
not measure maximum throughput. Only the four-packet build ran for 30 minutes.

An nRF Sniffer followed both reported enrollments through SMP and LL
encryption startup. The Peripheral advertised RX/TX limits of 124/124 B
and the Central answered 251/251 B. The sniffer followed 8/10 encryption
starts in each ten-link run. On those 16 links, CRC-valid LE 1M data
included encrypted LLID 2, 1, 1 sequences with lengths 128, 128, 7 B in
both directions and 128, 128, 5 B from the Peripheral, including MICs.
The client and firmware verified values. The sniffer observed headers
without keys. The long run had no concurrent sniffer capture and local
Central HCI monitoring was unavailable.

For the ten-link captures, require a CRC-valid Central packet immediately
followed by a CRC-valid Peripheral reply on the same access address,
channel and event, with consecutive frame and Nordic packet counters.
All 1,015 eligible response gaps were 149–150 µs, including 68 pairs
with a 128-byte packet after encryption startup. The Nordic end-to-start
delta matched the difference in LE 1M start timestamps minus
`80 + 8 × previous_length` µs. Missing capture frames cannot establish
a response time or packet loss.

### Strict store enrollment and reconnect

On 2026-12-31 the CH592 and Linux BlueZ used firmware built from
`c6e3d66` (unchanged at `b3eccd6`) with
`identity-adv,fal-filter`. Both release builds advertised the static
random identity. The 30 s build added `short-run` (ELF SHA-256 prefix
`6707a77cc6eb`). The 120 s build (`1253f3b18649`) changed only the budget.
All GATT checks used the four-byte encrypted characteristic.

#### Reproduction

Use one Linux controller and one matching test board. Start an nRF Sniffer
before reset and follow the static address through the data channels. In
another terminal start [links.py](tools/links.py) with TShark access to
`bluetooth-monitor`. Set `ADDRESS` to the example identity in BlueZ order
(reverse the bytes of `IDENTITY`). The observer prints selected HCI events
for that address without saving raw traffic. Start it shortly before each
reset. Run the corresponding client command in a separate terminal after
reset.

| Run | Observer | Client |
| --- | --- | --- |
| Fresh registration, 30 s | `python3 tools/links.py --address "$ADDRESS" --require-update` | `python3 tools/reconnect.py --pair` |
| Restored bond, 120 s | `python3 tools/links.py --address "$ADDRESS" --seconds 140 --count 10` | `python3 tools/reconnect.py --count 10` |
| Reset without reflash, 30 s | `python3 tools/links.py --address "$ADDRESS" --count 2` | `python3 tools/reconnect.py --count 2` |

Require encryption enabled, Data Length Change and local Central close
(`0x16`) on each handle. For enrollment also require a successful parameter
update before encryption. Check the actual values below. Use the sniffer to
identify the PHY even when there is no PHY change event. HCI encryption
alone cannot distinguish pairing from reuse of a bond. Compare SMP and
the parked `STATS` counters each time.

#### Deliberate deletion

Only on the dedicated fixture, use a disposable offline build in place of
the normal Host and runner after `store::load`. Require exactly one loaded
bond, create a fresh `BondQueue`, call `request_delete()` and require
`store.flush(&queue, &clock, None)` to return `FlushResult::Cleared`.
Require a new `load_boot_strict()` to return `BondLoadStatus::Empty`
with writes enabled and no boot bonds. Park without advertising. This
deletes the local IRK along with the bond. The next normal boot creates
a new IRK. The deletion marker establishes logical deletion, without a
guarantee of physical erasure. Remove only the matching test identity
from BlueZ and verify its absence before reflashing the regular image.
No remote erase command or automatic reset of enrollment is enabled.

#### Observations

An initial 30 s boot successfully reused the previous bond. We then ran
the deletion procedure, paired, flashed the 120 s image without clearing
DataFlash and reset. After the ten reconnects we repeated deletion and
enrollment and reset the 30 s image in place.

| Run | Loaded bonds | New pairings | Bonded encryption events | Reads / writes | Peak stack / unused (B) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Previous bond | 1 | 0 | 1 | 2 / 1 | 7,444 / 5,208 |
| First enrollment | 0 | 1 | 0 | 2 / 1 | 9,300 / 3,352 |
| Reboot after first enrollment | 1 | 0 | 10 | 20 / 10 | 7,444 / 5,208 |
| Second enrollment | 0 | 1 | 0 | 2 / 1 | 9,300 / 3,352 |
| Reset after second enrollment | 1 | 0 | 2 | 4 / 2 | 7,444 / 5,208 |

On fresh enrollment the encryption event did not carry a restored bond.
Check `STATS[7]` for encryption, `[6]` for the confirmed pairing and
`[33]` for the strictly verified record. On reconnect `[8]` counts
encryption events with a restored bond.

The 120 s run passed **10/10** reconnects. The board resolved ten peer
RPAs and recorded ten admissions, LTK requests, replies and closes. It
counted 80 encrypted TX packets, 107 encrypted RX packets, 887 events
and two RX backpressure events. All ten CRC-valid CONNECT_IND packets
were followed through LL encryption startup without a captured SMP
pairing request. There was no new pairing on the board.

After the second enrollment, **2/2** reconnects resolved the peer RPA
and used the saved bond. Both links had an LTK request and reply and
an encryption start on air. There was no new pairing. Across all five
radio runs the board reached stage 3 with one verified bond, zero MIC
failures, security errors, Host errors, late TX, TX errors, supervision
timeouts and bridge failures. Linux reported local close `0x16` for all
15 links. The last board reason in each run was peer close `0x13`.

Both enrollments began with an empty strict store after deletion.
The sniffer captured the SMP pairing request and response, both public
keys, confirm, both random values, both DHKey checks and LL encryption
startup in each run. Each run verified one saved bond. Maximum queued save times were
19,984 and 19,975 µs respectively. Both runs recorded
`STATS[26] = 0x202802` as explained below.

Both CONNECT_IND packets specified a 48.75 ms interval, zero latency and
420 ms supervision timeout. LL_CONNECTION_UPDATE_IND specified instants
11 and 12 respectively. Linux reported a successful update to **40 ms,
zero latency, 2 s timeout** before enabling encryption on both links.
The board recorded one update each time. Reconnects used the original
48.75 ms and 420 ms settings.

All captured data packets with valid CRCs on the followed links used
**LE 1M**. The application did not request a PHY switch.
In each enrollment the Peripheral's LL_LENGTH_REQ advertised RX 124 B
and TX 251 B. The Central answered with 251 B both ways. Linux reported
the same effective **Peripheral TX 251 B, RX 124 B**, both 2,120 µs,
on enrollment and reconnect. These limits do not establish a full-length
encrypted transfer. The plain M1 251-byte exchanges used a different build.
See [local RPA reconnects](#bonded-reconnect-to-a-local-rpa) for the rotating builds.

Both regular images had the static stack figures above. The local
deletion build (ELF `dfffa45301ee`) had `_ebss = 0x200022cc`, a 17,716 B
gap, 3,504 B emitted and 3,520 B disassembled path estimates and a
3,492 B peak with 14,224 B unused on both boots.

### Bonded reconnect to a local RPA

On 2026-12-31 Linux BlueZ reconnected six times to five different CH592
advertiser RPAs using the same stored identity and bond. Two connections
targeted the second address of a boot. All six followed a fresh active
scan during a pending connection. Ordinary initiation still timed out in
the control below. These results cover one Linux Central.

#### Reproduction with a stored bond

Keep the strict enrollment above on both sides. Flash without erasing
DataFlash. Use `short-run,fal-filter` for a 30 s test with a 900 s address
timeout. Add `rpa-fast` for a 5 s timeout. Omit `identity-adv` in both
cases. Use one controller and one matching board. Start the nRF Sniffer
and the following initiator HCI observer before reset. Keep the output
private because it includes addresses.

```sh
tshark -n -l -i bluetooth-monitor -a duration:40 -T fields \
  -Y 'bthci_cmd.opcode in {0x2041,0x2042,0x200d,0x2043,0x2019} ||
      btcommon.eir_ad.entry.device_name == "ch592-secure" ||
      bthci_evt.code in {0x05,0x08,0x59} ||
      (bthci_evt.code == 0x3e && bthci_evt.le_meta_subevent in {0x01,0x0a,0x29})' \
  -e frame.time_relative -e bthci_cmd.opcode -e bthci_cmd.le_scan_type \
  -e bthci_cmd.le_scan_filter_policy -e bthci_cmd.le_scan_enable \
  -e bthci_cmd.le_initiator_filter_policy -e bthci_cmd.le_peer_address_type \
  -e bthci_cmd.bd_addr -e bthci_evt.code -e bthci_evt.le_meta_subevent \
  -e bthci_evt.le_peer_address_type -e bthci_evt.bd_addr -e bthci_evt.le_peer_rpa \
  -e bthci_evt.connection_handle -e bthci_evt.status \
  -e bthci_evt.encryption_enable -e bthci_evt.reason
```

Follow the current advertiser on the sniffer. For the rotation check,
wait for a second distinct RPA in CRC-valid ADV_IND packets, follow that
address and immediately start the client. Set `ADDRESS` to the previously
bonded **static identity** in BlueZ order, as for enrollment.

```sh
python3 tools/reconnect.py --bonded-rpa "$ADDRESS"
```

The client requires the named discovery to map to that random-address
BlueZ Device1 with Paired and Bonded set and Connected clear. It connects
using this device object. If the connect is still pending after 2 s, it
requests active scanning for up to 3 s, stopping on connection. The mode
excludes `--pair`. To check two successive links on the 900 s build, add
`--count 2`. Use the same capture and parked telemetry checks each time.

#### Initiator and air evidence

On the 900 s build a control with the same identity check and no scan
refresh found the bonded device. HCI showed an advertising report for
the on-air RPA, then passive scanning with filter policy `0x03`. The 10 s
connect expired without LE Create Connection or LE Extended Create
Connection. Neither the sniffer nor the board saw an addressed CONNECT_IND.

With the refresh, each pending connect switched from that passive scan
to active scanning with policy `0x00`. The next target report was followed
within 2 ms by LE Extended Create Connection (`0x2043`, direct peer,
random address). On each link the report, command, CRC-valid CONNECT_IND
AdvA and successful LE Enhanced Connection Complete peer address matched
the same current RPA. Check the random address flags and the high bits
`01` of the advertiser address. The HCI peer RPA field was zero and the
peer address type was random. The identity mapping was visible at the
BlueZ host interface. Controller-side resolution is unproven.

| Release features | ELF SHA-256 prefix | Boots | Links by boot | Local address targeted | LL encryption starts followed |
| --- | --- | ---: | --- | --- | ---: |
| `short-run,fal-filter` | `33be85bb1ec7` | 2 | 2, 1 | First on both boots | 2/3 |
| `short-run,rpa-fast,fal-filter` | `e3b48a501890` | 3 | 1, 1, 1 | First, second, second | 3/3 |

These verification runs used release firmware from `b3eccd6`, unchanged
at `7ae9c0a`. Each fast boot recorded five rotations. Following the
assigned access addresses, the sniffer captured LL_ENC_REQ, LL_ENC_RSP
and LL_START_ENC_REQ on five links with no preceding SMP pairing observed. The second link of the two-link boot yielded only six
CRC-valid data packets and missed encryption startup.

On **all six** links HCI recorded encryption enabled and a local Central
close (`0x16`). Each client read the protected four bytes, wrote their
inverse with response and verified the full read-back. The board counted
six peer RPA hits, six admissions, six LTK requests and replies, six
bonded encryption events, 12 reads, six writes, six closes and zero new
pairings. The last reason each boot was peer close (`0x13`). The two-link
boot recorded three RX backpressure events. There were no MIC failures,
security errors or supervision timeouts.

Every boot reached stage 3 with one loaded and one verified bond. Both
images matched the stack audit above (12,652 B gap, 10,448 B emitted,
10,464 B disassembled). The painted peak was 7,444 B with 5,208 B unused.
The scan refresh is a client workaround. The passive scan failure remains
unexplained and no change to the radio or bond store was needed.

### Enrollment recovery checks before the keyboard port

A local diagnostic build on CH592 replaced the restored Host bond with
a temporary key for the same identity and removed that key before
advertising. The example restored the original record and applied
`FilterConn`. After radio shutdown, controller admission checks accepted
the original identity and rejected a different one. The strict final
read matched the confirmed record. This injected the Host state change
without an over-the-air re-pairing.

After reflashing the unmodified `short-run,rpa-fast,fal-filter` release
image (ELF SHA-256 prefix `4f33e384a434`), the board loaded one bond,
applied the FAL and parked at stage 3 after 30 s with one verified bond.
The sniffer saw six distinct RPA-format addresses in CRC-valid packets.
The board submitted 181 responses for 181 allowed scan requests. With
no connection the stack peak was 7,972 B, leaving 4,680 B. No Linux
BlueZ controller was available to repeat pairing or encrypted reconnects
for this revision.

### Earlier Linux BlueZ runs at `e307b49`

Local RPA rotation and the ten bonded reconnects used separate
configurations. After reset with a local RPA, a scan found a device
by name and the BleakClient connection timed out. The name match alone
does not establish identity resolution. In 30 s the sniffer observed six
distinct RPA-format advertiser addresses. Neither the capture nor the
board recorded an addressed CONNECT_IND. The successful reconnects
used `identity-adv` with peer RPA resolution and FAL enabled.

The 30 s `short-run,rpa-fast,fal-filter` release image (ELF SHA-256
prefix `42c466deeb39`) paired once. The sniffer captured both SMP public
keys, confirm, both random values, both DHKey checks and the LL encryption
procedure. The board recorded two reads, one write, one saved bond,
a 19,998 µs save, four local RPA rotations and no MIC or supervision
failures. The measured stack peak was 9,636 B with 3,016 B remaining.
An earlier no-connection run with the four-packet pool measured a
7,780 B peak before pairing was exercised.

The 120 s `identity-adv,fal-filter` audit image (`5340a102e3f5`)
restored one bond.
BlueZ completed 10/10 connections with 20 reads and 10 writes. The board
reported ten peer RPA resolutions, ten admissions, ten LTK request/reply
pairs, ten encryption events with a bond, ten closes and no pairing.
It counted 78 encrypted TX and 110 encrypted RX packets, 859 link events
and 61 RX backpressure events. There were no MIC failures, security
errors, Host errors, late TX, supervision timeouts or bridge failures.
The stack peak was 7,780 B, leaving 4,872 B.

The sniffer captured eight of those ten connection requests. Of 372
CRC-valid SCAN_REQ packets addressed to the advertiser, 369 were
immediately followed by a CRC-valid SCAN_RSP on the same channel and
address at 149–150 µs. Capture gaps could account for the three unpaired
requests. CH592 now keeps RX primed through the scan response.
The previous implementation stopped RX and returned `Unsupported` on
the advertising channels, even for permitted requests.

A local negative control replaced the only FAL member with a different
static identity in a 30 s build. The same bonded peer attempted to connect.
All nine connection requests resolved to the peer and were rejected as unlisted. The board
admitted zero connections, retained one bond and parked at stage 3.

## Parked telemetry

`STATS` is a zero-based array of 32-bit words. Stage 3 means the finite
run finished. Failure stages 9–14 cover AES, entropy, IRK generation,
initial save, store validation and Host restore. Stages 15–17 indicate
a runner fault, a terminated task or failed enrollment verification,
respectively. Stage 17 includes lost completion events that leave an
unconfirmed bond, exhausted save retries and final record mismatches.
A panic parks at 255.

| Words | Meaning in order |
| --- | --- |
| 0–5 | Stage, storage boot (1 initialized, 2 loaded), bonds loaded, connections, closes, last reason |
| 6–11 | Bonded pairings, encryption events, encryption events with a bond, reads, writes, Host errors |
| 12–18 | LTK requests, replies, encrypted TX, encrypted RX, active encryption, MIC failures, security errors |
| 19–26 | Link events, late TX, TX errors, supervision, RX backpressure, bridge failures, peer RPA hits, last failed HCI command and status |
| 27–34 | Advertising TX, CONNECT_IND seen, admitted, FAL retries, FAL builds, parameter updates, bonds saved or retained, maximum queued save time in µs |
| 35–39 | RPA generations, rotations, successful resolutions, unlisted rejections, run time in µs |
| 40–43 | Allowed scan requests, submitted responses, late responses, other response errors |
| 44–47 (DLE) | Staged TX ACL continuations, decrypted RX continuations, ATT MTU at last write, notifications queued |
| 48–51 (DLE) | Live pool packets, peak live packets, allocation failures, rejected ACL TX packets |
| 52–55 (DLE) | Outstanding ACL TX packets at shutdown, pool capacity, nonempty ACL packets staged, accepted ACL completions |
| 56–57 (DLE) | Duplicate RX packets, LL retransmissions |

The TX counters cover Host ACL packets. LL retransmissions do not consume
another Host credit. The completion counter advances when the bridge
accepts an in-flight tag. This workload sends no zero-length Host packets.
Compare the completion count with the staged count even when the final
queue is empty, since disconnect can retire an unacknowledged packet.

Word 26 can show `0x202802` on first pairing. Trouble attempts to remove
the resolving-list entry before adding it. A new peer has no existing
entry and the controller returns status `0x02`. Check later resolution
and admission separately.
