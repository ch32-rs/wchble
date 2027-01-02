# wchble BLE bring-up backlog

Updated 2027-01-01. Open checkboxes here are **active product-readiness
gates only**. Deferred, hardware-blocked and non-blocking follow-ups live in
[Deferred / Parked](#deferred--parked) without open checkboxes. Do not retry
away failures or retroactively change archived results. Stage status follows
merged PRs; a PR that lands code is not the same as a milestone gate closing.

Product-readiness tiers and per-chip grades:
[docs/support-matrix.md](docs/support-matrix.md). Per-capability evidence:
[docs/ble-capability-parity.md](docs/ble-capability-parity.md).

## How to read these docs

| Need | Read |
| --- | --- |
| Chip / feature, code and example entry | [Chip and family navigation](FAMILIES.md) |
| Hardware / readiness summary | [Support matrix](docs/support-matrix.md) |
| Capability evidence grades | [BLE capability parity](docs/ble-capability-parity.md) |
| Active acceptance gates | [Active product-readiness gates](#active-product-readiness-gates) below |
| Deferred / parked work | [Deferred / Parked](#deferred--parked) |
| Stage definitions / delivery order | Local `local-docs/ch57x-ble-roadmap.md` or `local-docs/ch585-ble-role-roadmap.md` (optional, separate repository) |
| Whether a gate passed | Dated `local-docs/results/*` (not in the main repo); cite path/SHA only |
| User-facing “what works” | Root `README.md` and example READMEs |

Letter namespaces collide — always qualify them:

- CH573 P1 is PHY primitives; CH585 P1 is broadcasting. P4 also differs.
- **Phase 1** A1/A2/B1/B2/C1 ≠ **Issue #9** A1/A2/B1/B2 (PR #10/#12) ≠
  roadmap/baseline **C1** central (`examples/ch585-central`, PR #2).
- BACKLOG **Phase 1** (central HOGP closed loop) ≠ roadmap **P1** Broadcaster.
- Peripheral HOGP keyboard (PR #7 / X4b) ≠ central HOGP host (PR #35 / `hogp`).

## Current baseline

The CH57x bring-up target is **CH573**. Verify the target and probe for
each session.
A CH572 backend stub or historical plan does not identify the connected board
or authorize CH572 hardware work.

CH592 identification was rechecked on 2026-12-22. The older 2026-11-08
assignment was unreliable. The package variant and LED/button pins remain
unrecorded.

- **CH592.** The [ten examples](FAMILIES.md#ch592-builds)
  cover separate roles on 26 KiB SRAM. See the [M1–M4 results and stack
  audits](docs/ble-capability-parity.md#ch592-evidence), [open gates](#ch592)
  and [review follow-ups](#ch592-review-follow-ups). No readiness tier
  has passed all its criteria.
- **CH582M / CH583 status (2026-12-30).**
  - **Stage 0/1 (PR #68, PR #74):** `examples/ch582-peripheral` and
    `examples/ch582-trouble-gatt` passed BlueZ GATT discovery, read/write,
    notification, reconnect, LE 2M PHY, LESC Just Works bonding in DataFlash
    (`p256-min` + hardware AES), RPA/FAL privacy, 251-byte DLE, and CSA #2.
  - **Stage 2 (PR #75):** `examples/ch582-dtm` (1M/2M),
    `examples/ch582-ext-adv`, and `examples/ch582-ext-scan` (`sync`) are
    dual-board verified on CH582 (1M and 2M secondary + periodic sync).
  - **Stage 3A/3B (PR #76, PR #78, PR #79):** `examples/ch582-central` (#76)
    is dual-board verified against `ch582-trouble-gatt` (3/3 GATT read/write
    cycles, `TX_LATE=0`, `SUPV=0`, `BACKPRESSURE=0`). `examples/ch582-hid-keyboard`
    (#78) is board-verified against BlueZ (`0x1812` HID service discovery,
    `20,611 B` stack gap unencrypted, `16,359 B` stack gap with `privacy`).
    PR #79 adds `dual-link` and a 2-slot `CentralLink` control FIFO; concurrent
    Trouble-Host 1P+1C / Central HOGP was measured at `16,329 B` static
    `.data+.bss` + `>16,976 B` stack (`>33.3 KiB > 32 KiB` SRAM) and is gated
    off as `SRAM-limited` on CH582.
  - **Backpressure & RF timing (PR #81, PR #92):** Added a 2-slot `Session::pending_control`
    FIFO (for `small-ram` and larger chips) plus `.highcode` zero-copy `respond()`
    and `wchble opt-level = 3` in `ch582-trouble-gatt`, cutting BlueZ `DUP`/`RETX`
    by 50% (`280 -> 140`, `284 -> 142`) and eliminating `LLID=3` `RX_BACKPRESSURE`.
    PR #92 ported the `T_IFS` hot-path and SRAM optimizations (`pending_enc` merge,
    direct ACL staging, `small-ram-highcode`, DataFlash outlining + RAII guard) and
    passed on `ch582-trouble-gatt`: against Linux BlueZ on `main` (`70ed723`,
    `privacy,long-run`, ELF SHA-256
    `89b2ce2b5804ba77b951d9b2362e7dd0eadc015bab34ddfbd89241b0dc8763fd`), 10/10
    encrypted bonded reconnects (`_ebss = 0x2000468c`, `14,708 B` static stack
    gap, `12,272 B` peak stack, `2,436 B` headroom, `TX_LATE = 1`, `SUPV = 0`,
    `BRIDGE_FAIL = 0`, `errors = 0`, `1,514` events); and on PR #92 pre-merge
    commits, a 30-minute sustained encrypted run (`8117daa`, `privacy,long-run-1800`,
    `_ebss = 0x20004734`, `14,540 B` static stack gap, `12,240 B` peak stack,
    `2,300 B` headroom, `1,800.0 s`, 44,348 events, `SUPV = 0`, `errors = 0`;
    `TX_LATE` and ELF hash not separately recorded) plus dual-CH582 supervision-timeout
    recovery (peripheral walk-away and central peer-vanish, with BlueZ GATT
    reconnect verifying peripheral recovery). Remaining for CH582M `prod-ready`: a
    second peer device (macOS/Android/iOS), the library-wide Issue #9 TX timeout
    quiescence audit, and optional `TX_LATE = 0` / 1M & 2M air `T_IFS` calibration.
  - **CH583M:** Shares the `ch583` backend and identical `LIBCH58xBLE.a`;
    separate CH583M board validation is deferred. Remaining CH582M gates are
    below.
- **Done (bring-up):** CH573 RF smoke + FamilyCaps; ADV_NONCONN_IND on
  37/38/39 with nRF sniffer and macOS; CH585 P2/P3/P4 and roadmap C1 central
  board-verified; CH585 Phase 1 controller/HOGP code in PR #35 (gates still
  open below). See example READMEs for contracts and evidence boundaries.
  Raw captures stay local.

See [`examples/ch585-trouble-gatt/README.md`](examples/ch585-trouble-gatt/README.md)
for the GATT contract, test commands, counters and detailed validation
boundaries.

---

## Active product-readiness gates

Unchecked items below are the only open acceptance work that blocks a
product-readiness tier. Tier definitions:
[docs/support-matrix.md](docs/support-matrix.md#product-readiness-tiers).

### Library-wide / Peripheral readiness

These three items close Basic Peripheral (and therefore Secure Peripheral)
on every chip that shares the SoftRunner / link path, notably CH585 and
CH32V208.

- [ ] **Issue #9 — TX timeout quiescence / hardware single-instance ownership
  audit**, plus the advertising `advDelay` distribution check. Needs evidence
  first; do not change code without a reproduction.
- [ ] **Supervision-timeout recovery on hardware.** Merge of the peripheral
  walk-away case and the central `peer-vanish` gap: Mac/Android peers normally
  end with `LL_TERMINATE_IND`, so on-air supervision expiry is covered only by
  unit tests. Record a controlled silent-peer (or withheld-ACK) run that
  expires supervision, reports the Host reason, recovers advertising, and
  restores a subsequent connection. Evidence of terminate-path closes does
  not close this gate. (CH582M verified both peripheral walk-away and central
  peer-vanish in PR #92; still open for CH585 and CH32V208.)
- [ ] **≥30-minute sustained long-run stability.** Longest recorded CH585 hold
  in backlog evidence is 360 s; CH582M passed `1,800.0 s` (`long-run-1800`,
  44,348 events, `SUPV = 0`, `errors = 0`, `12,240 B` peak stack) against
  BlueZ in PR #92; still open for CH585 and CH32V208.

### CH585 Central & Dual-role (HOGP)

Phase 1 controller/HOGP **code landed in PR #35**; milestone **open**.
PASS (archived): B1, B2, C2, C3, A3; A1 initiator policy 1 on hardware; A2
offline ledger fixture. Local scoreboard (not in git):
`local-docs/results/phase1-status-20261125.md`.

Open gates (each is PASS/FAIL on a recorded image; common evidence rule:
`elf_sha256`, scripted peer + firmware counters, capture where named,
`errors=[]`, `TX_LATE=0`, no supervision expiry, smoke restored):

- [ ] **Scan policy 0 Filter_Duplicates on hardware (Phase 1 A1 / Issue #9
  B6).** Policy 0 applies Filter_Duplicates by device address and ignores
  directed advertising not addressed to this scanner. Policy 1 FAL filtering
  and directed TargetA delivery were observed on CH585
  (`local-docs/results/ch585-scan-filter-20261210/`,
  `…/ch585-scan-filter-20261211/`). Policy 0 repeated suppression is still
  unproven on the bench (four-slot cache eviction not directly traced).
- [ ] **Initiator handling of resolved identity addresses (Issue #9 B6b).**
  With resolution enabled, advertising reports use Address_Type 0x02/0x03,
  but LE Create Connection accepts only 0x00/0x01 and examples match AdvA
  raw. Needs initiator-side identity matching. No current example enables
  resolution, so this is latent but still an active Central gate.
- [ ] **Peripheral-initiated L2CAP Connection Parameter Update response
  (Phase 1 C1).** Code is in tree; still needs a peer that actually requests
  parameters (#30 evidence).
- [ ] **Real-device HOGP parameter-request clause (Phase 1 D1).** HOGP host
  (`hogp` / #29) is in tree; remaining D1 work is peer-limited evidence for
  the parameter-request clause (other D1 clauses have partial evidence).
- [ ] **CP reverse connect order (peripheral first, then central).** Starting
  the phone after the Mac link failed: the fixture advertises ~11 s after
  boot while the app's scan budget is ~10 s and a live link leaves ~2.8%
  scan duty. Needs a longer scan budget or denser background policy.
- [ ] **CP Create Connection Cancel with a live link.** Command gate and
  initiator teardown are covered offline; hardware only exercised the
  no-target scan timeout.
- [ ] **Two-link ACL credit end-to-end streaming (Phase 1 A2 / X3.3).**
  Controller ledger landed in PR #35 and is covered offline; hardware
  streaming (≥10k fragments both ways across two handles) is still missing.
- [ ] **1P+1C CP regression after the scan-window change.** The CP pump now
  honors the Host's scan window/interval instead of a fixed 6 ms window.
  Re-run Mac + phone 1P+1C acceptance before treating this as a shared-code
  improvement.

Archived from this set: **CP inbound existing-bond reconnect** (one-line
X3.5c item) — superseded by Phase 1 C3 bonded-reconnect PASS evidence.

1P+3C remains `host-tested` / `peer-limited` (CH585) or `SRAM-limited`
(CH32V208); see Deferred.

### CH32V208

- [ ] **HOGP / LESC central on board + crate-split re-run.**
  `examples/ch32v208-cp-gatt --features hogp` builds/links after
  `codegen-units = 1` (2026-12-19 split); board not verified. The dual-role
  crate split and the single-link peripheral split of 2026-12-19 have not
  been re-run on the board. Library-level long-run and supervision-timeout
  recovery are the shared items above. Evidence root
  `local-docs/results/ch32v208-parity-20261216/`.

### CH592

Completed checks apply to the named image and peer. The
[readiness tiers](docs/support-matrix.md#product-readiness-tiers) are cumulative.

- [x] **Baseline.** RF smoke, connect-only MTU exchange, LE 1M Trouble GATT
  with CH585 and Android (#67), and passive single-AUX scanning and periodic
  sync from CH585 on both secondary PHYs (#70).
- [x] **M1 · Plain Peripheral (#106).** [BlueZ](examples/ch592-trouble-adv/README.md#peripheral-measurements)
  exercised 1M/2M, 251-octet DLE, CSA #2, 10/10 reconnects, a separate
  1,800 s hold and recovery from injected RX loss.
- [x] **M2 · Secure Peripheral (#108).** [Just Works and DataFlash](examples/ch592-secure/README.md#board-checks),
  local RPA rotation and a separate 10/10 encrypted reconnect run with a
  static advertiser, peer RPA resolution and FAL.
- [x] **M3 · Peripheral HID (#109).** [BlueZ direct ATT](examples/ch592-hid-keyboard/README.md#board-checks)
  exercised encrypted and plain Report/Boot reconnects, LEDs and suspend/resume.
  Bonded CCCDs survived disconnect in RAM. Reset required resubscription.
- [x] **M4 · CH582M peer (#110).** [Single-link Central](examples/ch592-central/)
  by address on LE 1M, bidirectional [1M/2M DTM](examples/ch592-dtm/),
  [extended and periodic TX](examples/ch592-ext-adv/) on both secondary PHYs.
  Completed the [1P+1C sizing audit](examples/ch592-central/README.md#concurrent-1p1c).
- [x] **Connect-only Peripheral.** The [32-row BlueZ runs](examples/ch592-peripheral/README.md#bluez-deadline-checks)
  measured a 3,964 B peak with 2,700 B left. The 360 s image held one
  link for 357.50 s, recorded 31 empty events out of 7,334 and closed at
  the run limit with a termination ACK, local `0x16` and no supervision
  timeout. All 7,453 sampled connection replies measured 149–150 µs.
- [x] **Basic Peripheral, Linux.** One [GATT release](examples/ch592-trouble-adv/README.md#active-scan-response-and-reconnect-checks)
  allowed SCAN_RSP, completed 10/10 reconnects and closed locally with
  `0x16`, a termination ACK and no supervision loss in a single-link run.
  Separate timeout recovery checks reused the last written value.
- [ ] **Basic Peripheral, second peer.** On the same release as Linux,
  [macOS](examples/ch592-trouble-adv/README.md#corebluetooth-on-the-same-release)
  completed discovery, reads, writes and notifications across three
  links after a supervision timeout. Reconcile the repeated losses and
  capture a CRC-valid CONNECT_IND through GATT before closing this gate.
- [ ] **Interrupted Linux hold.** Identify why the Central failed to
  acknowledge [on-air replies](examples/ch592-trouble-adv/README.md#interrupted-linux-hold).
  All three links ended with eight unchanged polls. Controlled reply
  loss reproduced the timeout boundary. Capture Central RX/CRC status
  during a natural failure, especially on channels 21–23. Separately
  confirm the termination ACK path after a repeat with local `0x22`.
- [ ] **Hardware faults.** The [CH592 radio audit](examples/ch592-trouble-adv/README.md#hardware-fault-checks)
  counted 4,821 completed data responses and 42,664 confirmed stops,
  including 32,768 stops with RX armed. Neither fault reproduced. Still
  need peer receipt after naturally lost TX completion and recovery
  after a physical stop failure. Injected LL results do not qualify.
- [x] **Secure enrollment and reconnect.** [Strict storage checks](examples/ch592-secure/README.md#strict-store-enrollment-and-reconnect)
  repeated deletion and LESC enrollment, verified 10/10 encrypted
  reconnects after reboot and captured connection updates. On LE 1M
  the Peripheral negotiated TX/RX limits of 251/124 B. GATT used four
  bytes. The advertiser used its static identity.
- [x] **Bonded reconnect to a local RPA.** [Linux BlueZ with active scan refresh](examples/ch592-secure/README.md#bonded-reconnect-to-a-local-rpa)
  mapped five advertiser RPAs to the saved identity. Initiator HCI and
  six CRC-valid CONNECT_IND packets matched. All six encrypted GATT
  checks passed without pairing, including two after rotation. Ordinary
  passive initiation timed out on this Central. The comparison of passive
  initiation and active scan refresh on another Central remains unverified.
- [x] **Central termination diagnosis.** [Paired traces](examples/ch592-central/README.md#paired-termination-audit)
  reproduced three supervision closes after peer ACK completion. CH592
  missed two responses and reported a bad CRC on the third. The peer
  had closed before retries. The RF cause and the exact historical
  failure remain unverified. This is a reliability limitation.
- [x] **Central security and HOGP.** The [CH592 keyboard client](examples/ch592-hogp/README.md)
  paired with a CH582M Peripheral using non-bonding LESC Just Works.
  Encrypted Report mode checks covered the map, LED write and read-back,
  and key presses and releases. Late transmissions occurred. One link
  ended with supervision loss after the HID checks. Central bonding
  and third-party keyboards remain unverified.
- [x] **Concurrent 1P+1C.** The [peripheral-first fixture](examples/ch592-central/README.md#paired-resets)
  served Linux writes while talking to a CH582M counter. Two of six
  paired resets passed the zero-late gate. All six recorded both
  termination ACKs. Peak paint reached 2,692 B with 3,556 B left.
- [ ] **1P+1C timing.** Capture both radio links independently, including
  ADV_IND to CONNECT_IND spacing and both close exchanges. Attribute the
  single late TX on each of four resets and quantify scheduling skips.

### CH582M (CH583M deferred)

- [ ] **CH582M second peer type and optional `TX_LATE = 0` / air `T_IFS`
  calibration.** `main` (`70ed723`, ELF SHA-256 `89b2ce2b...`) verified 10/10
  bonded reconnects (`TX_LATE = 1`, `SUPV = 0`, `errors = 0`, `1,514` events),
  and PR #92 pre-merge runs verified the 30-minute (`1,800.0 s`, `SUPV = 0`,
  `errors = 0`) sustained encrypted run against Linux BlueZ (`8117daa`) and
  dual-board supervision-timeout recovery. Remaining CH582M-specific items: a
  second peer type (macOS/Android/iOS) and optional `TX_LATE = 0` / nRF Sniffer
  1M & 2M air `T_IFS` calibration (Issue #9 TX timeout quiescence is tracked
  library-wide; separate CH583M board validation is deferred as it shares the
  `ch583` backend).
- [x] **CH582M Stage 3B (Peripheral HID & 1P+1C/HOGP evaluation).** Peripheral
  HID (`examples/ch582-hid-keyboard`, PR #78) is board-verified against BlueZ
  (`16,359 B` stack gap with `privacy`, `20,611 B` unencrypted). `dual-link`
  and 2-slot `CentralLink` control FIFO landed in PR #79; concurrent
  Trouble-Host 1P+1C / Central HOGP was measured at `>33.3 KiB` total RAM
  (`16,329 B` `.data+.bss` + `>16,976 B` stack) and is gated off as
  `SRAM-limited` on CH582's 32 KiB SRAM.

### CH573

- [x] **Single-link Central on LE 1M (2026-12-31).** The
  [Trouble GATT client](examples/ch573-central/README.md) scanned,
  connected to a CH582 peripheral, discovered the service and characteristic,
  read, wrote and verified the value across two reconnects per run.
- [x] **LE 1M Direct Test Mode (2026-12-31).** Verified
  [CH573 RX and TX](examples/ch573-dtm/README.md) against CH582.
  Receiver Test End matched the CRC-valid count in both directions.
  CH573 rejected 2M and Coded before accepting the 1M command.
- [x] **Unencrypted Peripheral HID (2026-12-31).** Linux BlueZ verified
  the [CH573 keyboard](examples/ch573-hid-keyboard/README.md) across three
  connections, including the Report Map, Report and Boot input notifications,
  LED writes, suspend/resume and state reset on reconnect.
- [x] **Bounded DLE and local privacy (2026-12-31).** Separate P5 images
  verified against Linux BlueZ and nRF Sniffer. DLE reached 124 LL octets
  and ATT MTU 124, with 117-byte GATT values on two links. The DLE stack
  watermark was 3,396 of 4,600 bytes. Local RPA rotation, GATT after
  rotation, FAL rejection of BlueZ and admission of a listed CH582 passed.
  Privacy used 3,092 of 5,384 stack bytes. See the
  [P5 measurements](examples/ch573-trouble-adv/README.md#dle-and-privacy-on-18-kib).
- [ ] **SRAM-limited on the measured builds.** A 251-byte plaintext DLE
  trial left 1,352 bytes. With one bond slot, Trouble LESC and Legacy-enabled
  builds left 4,112 and 4,064 bytes. Their individual pairing frames
  required 5,568 and 5,680 bytes. Linking DataFlash storage reduced the
  gaps to 2,288 and 2,240 bytes. The [SMP stack audit](examples/ch573-trouble-adv/README.md#smp-stack-audit)
  found global `z` reduced the single frame to 1,936 bytes. The nested
  paths still need 6,224 and 6,448 bytes against gaps of 4,232 and 4,184.
  Even the no-GATT probes overflow the budget. These are link-only results.
  Reduce SMP stack usage before testing encryption, pairing, persistent
  bonds, peer IRK resolution and desktop HID integration on air.
- [x] [Bounded DLE response timing](examples/ch573-trouble-adv/README.md#dle-response-timing).
  Moving ACL staging before RX reduced six late starts in two BlueZ
  cycles to zero across two six-cycle runs. Each run had two retries.
- [ ] Characterize residual retries and sustained DLE throughput.
- [x] **P5 reconnect and budget expiry on Linux BlueZ (2026-12-30).**
  nRF Sniffer showed unacknowledged late replies preceding supervision
  timeout. SRAM polling and copying reduced the response delay. BlueZ
  completed repeated read, subscribe, write, notify and read-back cycles.
  With a 12 s budget the peripheral sent `0x13` on air and the Host saw
  `0x16`. See the [P5 reconnect checks](examples/ch573-trouble-adv/README.md#reconnect-checks).
- [x] **P5 30-minute hold on Linux BlueZ.** Two runs each passed
  30 periodic read-backs after read, write and notify. Moving RX stop into
  SRAM reduced retransmissions on the five-cycle test. The sniffer only
  followed part of each hold. See [timing and coverage](examples/ch573-trouble-adv/README.md#rx-stop-timing-and-long-hold).
- [ ] **Sustained reliability.** A repeat closed with `0x08` after 916.81 s
  and the sniffer lost the link before the end. Check for successive missing
  ACKs or empty events with the new post-response history. An interrupted
  bench trial also trapped in the executor, with cause unconfirmed.
- [ ] **Disconnect panics and additional peers.** A no-server reconstruction
  reproduced the channel-manager panic after the initial HCI Reset
  overwrote the borrow flag. Smaller transport stack frames removed that
  overwrite. The separate instrumented connection-manager failure and a
  long hold with another central remain open. See the
  [stack investigation](examples/ch573-trouble-adv/README.md#historical-disconnect-panic).
- [ ] **Host notification after an unconfirmed stop (`StopTimeout`).** Since
  `91387c3` the example parks on an unconfirmed stop (shared stop-confirm
  rule). The 2026-12-30 `host-self-test` image on CH573 delivered
  Disconnection Complete `0x1f` to Trouble and parked after flushing the
  queue. A separate live GATT run injected a pending stop at the radio
  poll and verified the LL timeout, Host notice and park. The hardware
  bits cleared normally. [Check the latched bits](examples/ch573-trouble-adv/README.md#testing-an-unconfirmed-stop)
  on an unmodified build to verify a physical timeout. See
  [CH573 P4 / P5 notes](#ch573-p4--experimental-delivery-and-remaining-acceptance).

---

## Phase 1 gate definitions (CH585 Central HOGP)

Acceptance contract for the Central & Dual-role gates above.

The first stage covers tiers 1–2 as one milestone: a central that can host a
real HID device, after the claimed behavior is compliant. All four blocks are
required. **Acceptance is binary: every gate below passes on the recorded
image, or the milestone fails. There is no partial credit and no "known
limitation" waiver — anything not in scope is excluded before work starts,
not traded away afterwards.**

Common evidence rule for every gate: same release image with recorded
`elf_sha256`; scripted peer plus firmware counters, and a capture where the
gate names one; runner `errors=[]`; `TX_LATE=0`; supervision never expires;
smoke image restored and exact-name discovery confirmed afterwards.

End state: someone who never worked on the tree can flash the recorded image
and run the scripts to reproduce a real bonded HID mouse working end-to-end
and a central+peripheral dual-link round, with the evidence archived. This is
engineering-grade real-device bring-up, not a certification claim.

- **A. Compliance and flow control.** Issue #9 B6 residue (policy matrix
  below), X3.3 total ACL credit and `Number of Completed Packets` accounting
  plus outbound fragmentation and the real Session/scheduler wiring, and the
  Host poll budget inside security windows.
- **B. Central security (#27).** Outbound LESC initiation, key distribution,
  bond save/load, encrypted reconnect from an existing bond, and the failure
  and deletion paths — **code in PR #35**; hard prerequisite for HOGP because
  real devices hide reports until the link is encrypted.
- **C. Central interoperability (#30 and X3 CP gaps).** L2CAP Connection
  Parameter Update response, LL_CONNECTION_PARAM_REQ consistency,
  bonded-device reconnect with identity/RPA handling, CP reverse connect order
  and Create Connection Cancel with a live link — **most code in PR #35**;
  open items are gate evidence (especially C1/C4).
- **D. Acceptance vehicle (#29).** HOGP host example: 0x1812 discovery,
  Report Map read, Report Reference parsing, notification subscription and
  report decoding — **`hogp` in PR #35**; still needs a peer that exercises
  every D1 clause.

### Phase 1 gates (each gate is PASS/FAIL on its own)

- **A1 — HCI policy matrix.** Every scan/initiator policy value is either
  applied exactly as specified or rejected with `0x12`; no value is accepted
  silently. Required rows: scan policy 0 with Filter_Duplicates (a repeated
  device address is suppressed even when its payload changed, a second device
  is still reported, and the window resets only when scanning leaves the
  Scanning state); scan policy 1 reports only devices in the Filter Accept
  List, which is locked while active; initiator policy 1 connects to a device
  from the accept list and ignores Peer_Address; scan policies 2–3 are rejected
  with `0x12` because Extended Scanner Filter Policies is not advertised, and
  initiator policies 2–3 are reserved values also rejected with `0x12`.
  Directed advertising is delivered with event type `0x01` only when TargetA
  matches this scanner, under every policy (§4.3.3).
  PASS = 100% of matrix rows, with the applied rows also observed on hardware.
  Status 2026-12-11: host tests cover the applied rows, duplicate retention
  across a Filter_Duplicates change, the same-record TargetA rule and
  network-mode identity admission, but not every policy/role combination;
  suppression is bounded by the four-entry cache. On CH585 hardware policy 1
  with/without accept-list membership and Filter_Duplicates on/off were
  observed (`local-docs/results/ch585-scan-filter-20261210/`). A follow-up
  round (`local-docs/results/ch585-scan-filter-20261211/`) recorded 335
  Host-decoded directed reports with a matching TargetA and 0 with a wrong
  one, one report in each of two 5 s windows separated by stop/re-enable
  under policy 1, and 1 delivered / 1747 rejected pushes on the current
  library. FAL modification rejection while scanning and directed behavior
  under policy 1 remain host-only. Policy 0 repeated suppression is still
  not clean on the bench:
  repeated reports are consistent with four-slot cache eviction in the
  office RF environment, but eviction was not directly traced; only
  second-device name matches and generic reject counts were observed. Policy
  2–3 rejection has host evidence only; the gate requires board observation
  for applied rows, not rejected ones. A1 is not PASS because the full
  policy-0 applied row and the common recorded-image evidence are incomplete,
  not because of the rejection rows.
- **A2 — ACL credit conservation.** With a central and a peripheral link
  active concurrently, move at least 10,000 LL fragments both ways (Host ACL
  packets fragmented to the negotiated air length). For each handle, the sum
  of `Number of Completed Packets` equals the Host ACL packets the controller
  consumed, the Host never has more advertised buffers outstanding across both
  links than the controller reports, and no credit leaks or overflows appear.
  PASS = zero mismatches for both handles.
- **A3 — Host silence budget.** Outside pairing, every Host poll is at most
  100 ms. In each pairing window the link uses a 4 s supervision timeout, and
  the single LESC P-256 poll must stay below 2 s (supervision/2). Core bounds
  supervision and the 30 s ATT transaction, not the Host poll, so the gate is
  the measured poll against those bounds. PASS = both bounds hold and no
  supervision expiry occurs.
- **B1 — Central encryption.** Against a controlled LESC peripheral,
  central-initiated security reaches `Encryption Change` status 0 for both a
  first pairing and a reconnect from the stored bond, 10/10 rounds each;
  reconnect shows no re-pairing; the bond survives reset; deleting it forces
  pairing again. PASS = 10/10 in both scenarios, MIC failures 0, encryption
  procedure errors 0.
- **B2 — Security failure paths.** Missing key, rejected pairing and
  deleted-bond reconnect each produce the spec-defined error or termination
  and never hang. PASS = 3/3 rounds per case.
- **C1 — Parameter update.** A peripheral-initiated L2CAP Connection Parameter
  Update receives a response; when accepted the link adopts an interval in
  the requested range, when refused it keeps the previous parameters, and
  supervision holds. PASS = 10/10.
- **C2 — Connection Parameter Request consistency.** Either
  LL_CONNECTION_PARAM_REQ is not claimed and never used (the peer falls back
  to L2CAP), or it is implemented and answered per spec. PASS = the feature
  bit and the observed procedure agree, with no `LL_UNKNOWN_RSP` for anything
  claimed.
- **C3 — Bonded reconnect.** From off, a bonded peripheral's advertising is
  recognised (RPA resolved where used) and connected within 10 s with no user
  action and no re-pairing. PASS = 10/10.
- **C4 — CP order and cancel.** Peripheral-first and central-first orders
  each complete with both links healthy, and Create Connection Cancel with a
  live link returns Command Complete while that link's error and supervision
  counters stay unchanged. PASS = 10/10 each.
- **D1 — HOGP on a real device.** The encrypted link exposes 0x1812; the
  Report Map reads byte-exact; every input Report Reference is found and
  subscribed; at least 100 input reports arrive with decoded motion (nonzero
  dx/dy) and buttons; the device's parameter request ends with the link in
  its requested range; wake → reconnect → reports works with no user action.
  PASS = 10/10 rounds without re-pairing.

Out of phase 1: 2M corroboration and DTM, Service Changed, L0 extraction, OTA,
periodic/PAwR/ISO and the other optional features.

---

## Archived / completed (removed from open gates)

These were open checkboxes on `main` @ `2d23a3c` and are no longer active
gates:

| Former item | Disposition |
| --- | --- |
| CH573 PR #62 review-fix board re-run | Passed 2026-12-22 on macOS and Android; remaining panic/connect issues stay under the CH573 active gates |
| CH573 P5 “record image hash / commands / probe…” | Recording is standard practice across later rounds |
| CH573 P5 “proposed budget ≤8 hours” | 2026-12-05 milestone budget proposal; stale |
| One-off `wlink flash` silence (2026-12-06) | Not reproduced on re-flash |
| CSA #2 and bidirectional DLE acceptance | Hardware passed (algorithm 2, bidirectional 132-byte PDUs); keyed post-encryption `LL_LENGTH_*` capture only was left — not treated as a remaining gate |
| P3 historical 120 s joint failure | Superseded by later P3 ten-cycle and 360 s runs |
| Historical phone LL-control/ACK stalls | Recheck only if reproduced on a current image |
| Unexplained short-run freeze (2026-11-11) | 25 s one-off; five later runs clean |
| Bond records keyed only by peer identity | Superseded by local-identity bond/ATT store (see completed X4b / S3 work) |
| Host poll budget in security windows | Phase 1 A3 on the hogp matrix already PASS; historical HID figure is not current status |
| “Periodic advertising / SYNC / PAwR untouched” | Periodic TX and sync verified in separate fixtures on CH585, CH32V208, CH582M and CH592 (#70, #110). PAwR and coexistence remain open. |

Also removed: the superseded CH592 status paragraph that still said “Host and
GATT are not started”, and the status line that listed extended scanning as
unverified (superseded by PR #70).

---

## CH573 P4 — experimental delivery and remaining acceptance

The optional local execution plan `local-docs/ch573-p5-current-stage.md` is
the current CH573 workstream entry; `local-docs/ch573-current-stage.md` is
the P4 historical snapshot. This BACKLOG remains authoritative for open
defects; the local plans are not distributed with this repository.

**P4 accepted (2026-12-05)** under the revised criterion: one established
connection that is maintained is sufficient. Default image (`3eb3332c…55ca`)
held 60 s: 1/1 accepted, `first_anchor=1`, `connect_fail=0`, `supervision=0`,
peer termination 0x13. Evidence:
`local-docs/results/ch573-p4-bounded-20261205/p4-single-hold2/` (not tracked).

Earlier repeated-run / first-window observations are historical quality
follow-ups and no longer block P4; they are summarized under Deferred.

**P5 (started 2026-12-05):** Host example `examples/ch573-trouble-adv` —
macOS and Android GATT discover/read/write/notify board-verified
(2026-12-17/18). Android advertisement visibility root cause was SCAN_RSP
(2026-12-18). Linux BlueZ reconnect and finite-budget termination passed
on 2026-12-30. The CH573 checklist above tracks the remaining work.

---

## Passed capability highlights (index)

Not open gates. The full record of completed items (root causes, image hashes,
test names and evidence paths) and the original text of archived and deferred
items is in [BACKLOG.md at `2d23a3c`](https://github.com/ch32-rs/wchble/blob/2d23a3c/BACKLOG.md).

- **CH585:** P3 connect/hold; P4 Trouble Host GATT (macOS/Android); C1
  central; LESC/bonding/privacy; CSA #2 / DLE; LE 2M peripheral subset;
  dual-role 1P+1C; extended/periodic advertising and scan/sync; DTM;
  peripheral HID. Phase 1 HOGP code in PR #35.
- **CH32V208:** LinkRadio + NUS GATT; LESC/bonding/privacy/FAL; LE 2M/DLE;
  central short-run; CP dual-role (pre-split); extended scan/sync/adv; DTM;
  encrypted HID keyboard.
- **CH592** · [RF, Peripheral, Central, DTM and extended procedures](docs/ble-capability-parity.md#ch592-evidence)
  through #110. [Remaining gates](#ch592) include hardware fault recovery and dual-role timing.
- **CH582M:** Trouble GATT vs BlueZ (PR #68); LE 2M / LESC bonding / RPA & FAL /
  251 B DLE / CSA #2 (PR #74); 1M/2M DTM, ext/periodic adv & scan/sync (PR #75);
  Central GATT (PR #76); Peripheral HID keyboard (PR #78); 2-slot control FIFO
  & `.highcode` `respond()` (PR #81); 1P+1C `SRAM-limited` (PR #79); CH583M
  validation deferred.
- **CH573:** RF smoke; Observer; P3b SCAN_REQ; P4 single-hold; P5 Trouble
  GATT, single-link Central, 1M DTM, unencrypted keyboard, bounded DLE and
  volatile privacy. See the [remaining gates](#ch573).
- **Issue #9:** A1/A2/B1–B5/B7–B10 closed; B6/B6b residues are active above.
- **X6b boot manager + A/B slots:** PR #31; X6c secure DFU deferred (slot
  size).

---

## Extended scanning — capability-parity Phase 2 (2026-12-12)

Merged in PR #57. SoftRunner extended scanning is `board-verified` on CH585
(2026-12-12), CH32V208 (2026-12-16) and CH592 (PR #70, 2026-12-28) for the
fixture's passive AUX / periodic-sync envelope. CH592 transmission used a
separate CH582M receiver in #110. Remaining extended-scan scope
(AUX chain on air, active `AUX_SCAN_REQ`, CH573 code-only, etc.) is Deferred.

---

## Deferred / Parked

No open checkboxes in this section. These items are explicitly deferred,
hardware-blocked, optional, or non-blocking. Revisit only when a product
need, hardware or size scheme unblocks them.

### CH585 resource profiles (PR #131)

- The [six-run CH585 comparison](docs/resource-profiles.md#two-credit-ch585-board-comparison)
  recovered default throughput within 1.2% using two TX credits for serialized
  writes and notifications. Keep `paired-tx` opt-in. Measure peak stack use
  and calibrated T_IFS before changing defaults. Recheck the 25600 B static
  RAM limit on toolchain changes, as the measured build leaves 4 B.
- S0/S1 (privacy), CP (dual role) and HID passed the applicable build checks.
  Board tests were blocked by occupied persistent bond slots. Use isolated
  storage or a dedicated test board before running these four images.

### CH592 encrypted GATT follow-ups

Use the [244-byte Linux BlueZ results](examples/ch592-secure/README.md#encrypted-gatt-with-bounded-buffers)
as the baseline. Keep the four-packet default while these checks are parked.

- **RX backpressure and retransmissions.** The four-packet run recorded
  277 backpressure events, 1,180 duplicates and 1,210 retransmissions
  over 2,226 exchanges. Compare matched runs at fixed connection parameters.
  Correlate Host polling, ACL credit return and LL sequence numbers before
  attributing retries to queue pressure. Recheck data integrity and stack
  headroom after any tuning.
- **Two-packet endurance and peer coverage.** Pool use peaked at 2/2.
  Repeat the 1,800 s workload with two packets, then test both sizes with
  another Central such as Android. Include fresh enrollment, reset and ten
  bonded reconnects. Require matching notifications and read-backs, all TX
  credits returned and no allocation failures or supervision losses.
- **Independent link evidence.** The sniffer followed 8/10 encryption
  starts per pool. Capture Central HCI events alongside the air trace for
  all ten links and during sustained traffic. Match encryption, negotiated
  lengths and disconnect reasons to board counters. Report capture gaps
  separately from link failures.
- **Shutdown timing.** One 30 s enrollment still showed stage 2 after a
  4 s margin. A later snapshot and a separate run with a 15 s margin
  reached stage 3. Compare reset, first and last advertising timestamps
  and the firmware clock without polling live SRAM. Establish a reliable
  end-of-run signal before shortening the margin.

### CH592 review follow-ups

These checks are non-blocking for the documentation milestone.

- **M1.** [Issue #107](https://github.com/ch32-rs/wchble/issues/107)
  has [1,064 µs board results](examples/ch592-trouble-adv/README.md#short-dle-time-limits)
  and Host tests for asymmetric PHY changes and encrypted retries. Add full
  4-byte and 244-byte inverted Write Commands to the existing short-command
  tests. Require unchanged read-back and success counts, no notification
  and no ATT response on air.
- **M2.** Exercise the application loop with a mismatched Host key and
  no BondLost delivery. Check disconnect, blocked GATT while closing,
  restoration of the original identity with `FilterConn` and enrollment
  disabled, and no advertising on failed recovery. Distinguish premature
  radio stops from explicit cleanup in the advertising-channel test.
- **M3.** Drive `exercise()` offline through the actual command sequence.
  Inject a notification between suspend and the mode read. Require both
  CCCD reads before registration. Keep emitted-frame and disassembly
  inputs independent in local stack audits.
- **M4 · Final SyncInfo (#110).** Both periodic snapshots ended with an
  AUX pointing to event 187 at 30,001,010 µs. The 30 s fixture transmits
  only events 0–186. Omit SyncInfo when the next anchor falls outside
  the budget or finish the announced event. Test anchors just before,
  exactly at and just after the exclusive cutoff, including timer wrap.
- **M4 · Central initiation (#110).** Drive an unconfirmed `Submitted`
  result through the firmware's consumption path. Assert that it takes
  the pending request, stops scanning and enters establishment using the
  expected end time. Current tests construct the link after testing the
  radio window separately.

### Other deferred items

**CH573 P4 historical quality follow-ups (non-blocking since 2026-12-05
P4 accept):** first-window misses / late TX vs vendor baseline; RAM/Flash
placement and always-on counters; repeated multi-platform connect cycles;
CH585 fake-central address fix; invalid-LL SN/NESN review; Host CID /
malformed ATT review; longer diagnostic windows / parallel HCI flake.

**CH573 passive observer follow-ups:** a ≥10-minute observation matched against
a simultaneous sniffer and a second vendor comparison in one phone session;
about 25% of known-good frames fail the `Done` CRC bit5; multi-frame
window/interleaving cases; rare skipped TX PDU when the bit9 kick misses its
500 µs window.

**CH32V208 bring-up residues:** local close at the cap; real stop-failure
injection; one-off entropy-gate boot failure after erase.

**Library-wide long-term:** driver-owned fixed DMA workspace (evaluate RAM,
copy and T_IFS cost per chip).

**CH573 small-ram regression coverage:** gated single-link backpressure,
lifecycle/reset, ACL credit recovery and generation-reuse cases.

**Phone acceptance options:** deeper per-platform rounds; classify
uncontrolled phone connection/discovery failures from evidence.

**Sniffer tooling:** whole-run connection following intermittency; orderly
sniffer shutdown.

**2M remaining scope:** 1M-only peer fallback, Coded PHY, Central-side PHY
(`pp`/`cp` keep both bits clear).

**Service-layer stress / old phone notes:** silent burst drops by design;
long-write peer dependence; UART throughput stress; certain Android models'
UART-echo supervision symptom (interval hypothesis rejected; controller RX
behavior still unexplained).

**Timing / resources / observability:** calibrated air timing; Host
scheduling WCET / stack headroom; physical-run queue/credit diagnostics.

**Reproducible builds:** sibling Trouble/HAL checkout provenance; original
V208 example locked-build drift.

**Central short rounds / test constants:** short C1 rounds are not
multi-minute stability; test-only AA/CRCInit; Android CCCD synthesis note.

**iOS security round:** backlogged 2026-11-12 by project decision; no iOS
client in-tree.

**Security / bonding hardening:** single Android green-run depth; air
capture of post-delete rejection; multi-bond / resolving list; bond write
scheduling; GATT database fingerprint for client ATT records; shared
bond-store module extraction; LTK at rest.

**HID platform limits / extensions:** stock Android privileged GATT;
explicit Android HID connect trigger; **LESC key-agreement RF-pump
starvation** (can expire peer supervision during non-preemptible P-256 —
parked with HID hardening, not promoted to Secure Peripheral gate);
macOS `bond_wipe` stall; macOS HID audit limits; Report Map beyond
keyboard; encrypted ATT capture decode; pump duplication vs L0.

**Dual-link / multi-link extensions:** concurrent new pairing rejected by
design; CC / MultiCentPeri out of scope; CH585 1P+3C board round
(`peer-limited`); four-link ACL credits; concurrent Create Connection out of
phase; V208/CH592/CH573 four links (`SRAM-limited` on V208).

**Extended scan remaining scope:** AUX chain follow on air; active extended
scan; CH592 remaining (active scan, chains, connectable/scannable sets,
PAwR coexistence, sniffer/Android cross-check, stack headroom); CH573
extended scanning code-only.

**Periodic advertising remaining scope:** train + connection coexistence;
advertiser list on air / duplicate filtering; Sync Lost / Create Sync
deadline edges; RX window vs SCA / miss drift; PAwR.

**DTM remaining scope:** UART/USB H4 HCI transport; vendor `0xFFxx`
extensions and Coded PHY DTM on capable hardware.

**OTA / DFU:** secure image 345,384 B exceeds the 216 KiB slot — BLE DFU
deferred until a size scheme (feature-dieted carrier or vendor fixed-LIB
layout); abandon lab-only/CRC-only DFU; park cannot advertise DFU.

**Extended advertising extra corroboration:** 2M nRF Connect manual
corroboration; `scan_req_rx` observation.

---

## Explicitly outside current milestones

Multiple connections beyond accepted 1P+1C, Coded PHY, ISO/LE Audio,
direction finding, LE Power Control, connection subrating, and product
profiles beyond HOGP are future scope decisions, not compatibility claims.
Proprietary 2.4G and LE Coded where hardware lacks it are out of scope per
the support matrix.
