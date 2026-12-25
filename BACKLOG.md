# wchble BLE bring-up backlog

Updated 2026-12-13. These are open defects, evidence gaps and acceptance work,
not features implicitly promised by the current example. Keep functional,
capture, recovery, platform and compliance results separate. Do not retry away
failures or retroactively change archived results. Stage status follows merged
PRs; a PR that lands code is not the same as a milestone gate closing.

## How to read these docs

| Need | Read |
| --- | --- |
| Chip / feature, code and example entry | [Chip and family navigation](FAMILIES.md) |
| Stage definitions / delivery order | Local `local-docs/ch57x-ble-roadmap.md` or `local-docs/ch585-ble-role-roadmap.md` (optional, separate repository) |
| Acceptance gates / binary DoD | This file, §Phase N |
| What to work next | §Protocol-priority work queue below |
| Whether a gate passed | Dated `local-docs/results/*` (not in the main repo); cite path/SHA only |
| User-facing “what works” | Root `README.md` and example READMEs |

Letter namespaces collide — always qualify them:

- CH573 P1 is PHY primitives; CH585 P1 is broadcasting. P4 also differs.
- **Phase 1** A1/A2/B1/B2/C1 ≠ **Issue #9** A1/A2/B1/B2 (PR #10/#12) ≠
  roadmap/baseline **C1** central (`examples/ch585-central`, PR #2).
- BACKLOG **Phase 1** (central HOGP closed loop) ≠ roadmap **P1** Broadcaster.
- Peripheral HOGP keyboard (PR #7 / X4b) ≠ central HOGP host (PR #35 / `hogp`).

## Current baseline

The connected CH57x bring-up board is **CH573**, with recorded probe
`1a86:8010:5CED8F06E1D2`; verify the target and probe for each session.
A CH572 backend stub or historical plan does not identify the connected board
or authorize CH572 hardware work.

The current CH592 board is on WCH-Link probe `1a86:8010:2FC58F06B4A9`
(`probe-rs info`: family CH59X, Chip ID `0x92000000`, detected CH592;
re-checked 2026-12-22). The package variant and LED/button pins are not yet
recorded. The older CH592 record naming `F93D8F067E10` is untrusted because
that probe now maps to CH585.

- **CH592 support status (2026-12-25):** RF smoke is board-verified. The connect-only peripheral in `examples/ch592-peripheral` has on-air SCAN_RSP T_IFS samples and firmware-counter connection closes; see that example README. Host and GATT are not started. Previous 2026-12-22 note: only the RF smoke was board-verified.
  `examples/ch592-rf-smoke` built from `main` @ `23fd1c5` (ELF sha256
  `2433b12b…`) printed init/TX/RX markers on SDI, and the nRF sniffer saw
  CRC-valid `ADV_IND` frames with AdvA bytes `c1:ff:ee:00:00:01` named
  `wch592`, mostly on ch37 with only a few on ch38/ch39 (raw records
  local-only: `local-docs/results/ch592-p1-s0-20261222/`). That sentence was
  the 2026-12-22 state. Later connection evidence is in the 2026-12-25 item.

- **Done (bring-up):** CH573 RF smoke + FamilyCaps (`ch573-rf-bringup`; probe
  `1a86:8010:5CED8F06E1D2`, Chip ID `0x73000000`). ADV_NONCONN_IND on
  37/38/39 (AdvA `c1:ff:ee:00:00:73`, name `wch573`) **passes on air** with
  both the nRF sniffer and a macOS scan. DMA buffers must stay in SRAM
  `@0x20004000..0x20008000` (pointer registers keep the low 14 bits).
  `ch573-rx-isr` / `ch573-adv` / `ch573-txpower` / `ch573-observer` landed:
  ISR RX (`Done` carries the vendor `BB+0x38` bit5 CRC verdict), legacy
  broadcaster, TX power init-only, passive Observer.
- **Blocking experiment closed (2026-11-29):** same-board vendor vs ours
  (vendor library linked into Rust, passive GAP Observer vs `ch573-observer`,
  Android Advertiser + nRF sniffer). Initial verdict showed a **driver gap**
  (vendor/sniffer ~−62 dBm, ours ~−89 dBm), then Hypothesis 1 closed it:
  preserve `RFCTRL.SHUT` while programming the channel and fix `BB_DevInit`
  OR immediate to `0x0100_8000`. Re-A/B focus RSSI now ours **−60 dBm**,
  vendor **−62**, sniffer **−61**. Evidence:
  `local-docs/tmp/ch573-rx-verdict.md`,
  `local-docs/tmp/ch573-rx-verdict-h1.md`.
  CH573 P3a exit still open: a post-fix ≥10 min observation whose per-advertiser
  counts line up with a simultaneous sniffer, and a second A/B inside one
  phone session (the paired runs restarted the Advertiser, so its RPA moved).
  Count ratios also vary >2× between identical 60 s runs, so no count verdict
  without a sniffer window. The 2026-11-30 vendor control (same board/source:
  vendor 20 frames per 60 s at RSSI −49…−48, our observer at −49 and at its
  duty-cycle count) rules out a driver-level RX deficit; the low absolute count
  is scan-window duty. Still open: ~25% of known-good `crcgood` frames fail the
  `Done` CRC bit5 (clear at the payload event, asserting by `Done`) with window,
  abort, COUNT-reload and truncation ruled out; next is PHY
  demod/clock-offset. Also open: the multi-frame
  window/interleaving cases in the observer README, and the rare skipped TX PDU
  when the bit9 kick misses its 500 µs window (`ch573-adv`, a few per thousand).
- CH585 P2 scannable advertising has independent on-air validation.
- **P3b closed (PR #46 + close-out, 2026-12-02):** CH573 `SCAN_REQ` responder
  and active scanner. Root cause of the old lateness was the advertising
  `0xa0` pre-arm on the scheduled TX path; the driver now applies it only when
  there is no absolute deadline, and both examples use a `Done + 108 us`
  deadline. On air, the CH585 `exchange-trace` observer chains
  ADV→REQ→RSP with shared detection timestamps: two sessions with 20 and 31
  clean triples, `REQ end -> RSP start` 149–152 and 147–152 us (median 150
  both), `ADV end -> REQ start` 148–152 us (median 151). The nRF sniffer paired
  145 of the scanner's 161 requests at 146–155 us (median 151) with the peer's
  response 146–154 us after the request. The earlier ~198 us claim was a
  receiver-side polled-`RX_DONE` artifact and is withdrawn. Both examples
  remain bring-up exchanges, not scan-window/scan-interval implementations.
- CH585 P3 connect/hold/disconnect passed ten 10-second cycles and a finite 360-second
  run. After the nominal-clock and RX-completion fixes, a separate three-cycle
  3-second-hold regression passed with smoke restoration/discovery.
- CH585 P4 uses the real Trouble Host, bounded single-connection HCI/ACL bridge and
  actual LL-ACK-based credits. The native real-Host lifecycle fixture passes.
- Two isolated CH585 P4 macOS runs each passed five complete discovery/read/write/
  notify/unsubscribe/disconnect/reconnect cycles: 25 reads, 65 writes and 50
  independently checked notifications per run. Finite RF finish and smoke
  restoration/discovery passed. Neither run passed its whole-run capture gate.
- CH585 roadmap C1 central (`examples/ch585-central`) passed two isolated macOS positive runs
  and three isolated Android positive runs (CPH2411, Android 15), plus the
  Android five-phase runner (positive, three negatives, bogus peer) and a
  `peer-vanish` phase. CONNECT_IND is hardware-timed by the LLE;
  `CONNECT_OFFSET` is 0. CH585 P3 and P4 one-cycle regressions passed afterwards.
- CH585 Phase 1 controller/HOGP path (PR #35): `examples/ch585-trouble-gatt`
  `--features hogp` can central-initiate LESC, recover from BondLost, and host
  a scripted HID mouse. That is code + partial gate evidence, **not** Phase 1
  milestone closure (OPEN gates below).

See [`examples/ch585-trouble-gatt/README.md`](examples/ch585-trouble-gatt/README.md)
for the GATT contract, test commands, counters and detailed validation boundaries.
Raw captures and experiment records remain local; they are not required to build.

## CH573 P4 — experimental delivery and remaining acceptance

The optional local execution plan `local-docs/ch573-p5-current-stage.md` is the
current CH573 workstream entry for P5 scope, budget, stop conditions and
handoff; `local-docs/ch573-current-stage.md` is the P4 historical snapshot.
This BACKLOG remains authoritative for open defects and acceptance gates; the
local plans are not distributed with this repository.

### Status update — 2026-12-05 (user decision, CH573 project scope, prospective)

The user redefined the CH573 P4 exit criterion: **one established connection
that is maintained is sufficient**; repeated stable connections/receptions are
no longer required. The default image (`3eb3332c…55ca`) was reset, connected
once and held for 60 s (`timeout_ms=100000`): 1/1 accepted, `first_anchor=1`,
`connect_fail=0`, `supervision=0`, `max_connection_us=61,225,966`, `tx_ok=1223`,
`tx_late=2`, peer termination 0x13. **P4 is accepted under this revised
criterion.** Evidence:
`local-docs/results/ch573-p4-bounded-20261205/p4-single-hold2/` (not tracked).

The earlier repeated-run and first-window observations below are retained as
historical evidence and as quality/P5 follow-ups; they no longer block P4.
Earlier status paragraph (superseded 2026-12-05): PR #48 provides an
experimental peripheral link and diagnostics; a single 20-second Android
connection and a matched first-window capture established that traffic can
pass, not that establishment is reliable; later runs recorded first-anchor
failures, late TX and an early disconnect. Evidence and constraints:
`examples/ch573-peripheral/README.md`,
`local-docs/results/ch573-p4-review2-20261204/observations.md` and
`local-docs/results/ch573-p4-clock-comparison-20261204/observations.md` (the
local results are not tracked).

A bounded 2026-12-05 round on the default image (10 Android launches, two
preflight-verified runs) recorded 24 accepted connection requests, 7 first
anchors, 17 establishment failures and 15 late transmissions. Six requests
were associated with on-air data access addresses by AA and time order (board
and sniffer clocks are not synchronized; this is not a byte-identical CI
match); five of those showed the central's first data PDU repeated without a
peripheral ACK. Requests seen
by only the capture or only the board remain unassociated; the six associated
cases use AA and time order with unsynchronized clocks, not byte-identical
captures. Step 2 was attempted with a vendor overall control, a retargeted
CH585 fake central, and a fixed-frame AA/CRC/channel data test. Neither
attempt established a comparable receive condition: the synthetic transmitter
was not confirmed by a third-party receiver, and both candidate receivers
reported zero. Details:
`local-docs/results/ch573-p4-bounded-20261205/analysis.md` (not tracked).

A same-day follow-up used the prebuilt vendor EVT Peripheral as the on-air
baseline under the same phone, app, probe and nRF follow capture. The vendor
image was not more stable: 11 connect-only launches produced 17 captured
`CONNECT_IND` AAs, of which only one showed peripheral-direction frames, and 6
GATT-enabled launches gave 3 successful service discoveries, 1 no-connection
and 2 supervision timeouts. The default CH573 image under the same GATT
conditions completed service discovery on 5/5 launches (board:
`13/13` accepted, `first_anchor=5`, `connect_fail=8`, `supervision=0`). The
three-central-Empty-PDU first-window signature, confirmed by the Nordic
`direction` field, therefore also occurs on the vendor baseline and on links
whose GATT discovery succeeds; it is not evidence of a P4-specific receive
defect. Android `status=0` plus RSSI is an HCI-level result, not proof that the
link-layer peer answered. Samples are small and the app disconnects early when
its service is absent; this evidence corrected the first-window interpretation,
and P4 was subsequently accepted under the revised single-connection criterion.
Evidence: `local-docs/results/ch573-p4-bounded-20261205/evt-follow/` and
`p4-gatt/`.

The following items were exit blockers under the superseded repeated-stability
criterion. They are retained as non-blocking quality/P5 follow-ups.

- [ ] Investigate first-window misses and late transmissions with an
  independently verified on-air peer and matched board/sniffer traces. Compare
  the receiver and synchronization path with the vendor EVT baseline under the
  same phone/sniffer conditions; the 2026-12-05 follow run showed the same
  first-window signature there, so do not treat the vendor image as a cleanly
  working reference. Avoid treating synthetic traffic that has not been
  independently captured as proof of a receive failure.
- [ ] Measure and evaluate RAM/Flash placement of the generated TX, stop,
  clock and copy paths, the cost of always-on counters, and a minimal
  per-window stop. Check RAM/stack headroom and use controlled hardware
  comparisons before claiming any change improves timing. Repeated RXCFG18
  writes and register ordering likewise need hardware evidence before removal.
- [ ] Complete repeated Android and macOS connect/hold/disconnect cycles with
  independent PDU traces, silent-peer supervision and re-advertising,
  reconnection and LL control/parameter-update acceptance. Regress CH585 and
  CH573 P3b after shared or RF changes. Record failures, exact commit, image
  hash, commands, probe and raw captures.
- [ ] Fix the CH585 fake central's target address for this example and verify
  its CONNECT_IND and subsequent data frames independently on air, including
  interframe timing, before using it as a controlled P4 peer.
- [ ] Review how CRC-valid but otherwise invalid LL packets affect SN/NESN
  against the Core specification and encryption/backpressure rules; add shared
  layer regression coverage before changing existing behavior.
- [ ] The P4 example is not a complete Host: fragmentation, SMP and other
  unsupported CIDs may end a connection. Review response handling and malformed
  ATT requests against the Core specification when extending interoperability;
  pairing and GATT belong to P5, not this experimental example.
- [ ] Validate the longer diagnostic receive windows and supported feature
  combinations on air; use non-instrumented controls because register and poll
  measurements perturb timing. Investigate the previously intermittent
  parallel HCI unit-test failure before relying on parallel test results.

P5 prototyping has started (2026-12-05) on the revised P4 basis. Results that
depend on the P4 link remain experimental for production; the superseded
repeated-stability items above are follow-ups, not P5 prerequisites.

## CH573 P5 — controller / soft HCI / Host / GATT (started 2026-12-05)

Scope: connect `wchble::hci` SoftRunner + the shared link layer to the CH57x
family and run a real Trouble Host. The optional local execution entry is
`local-docs/ch573-p5-current-stage.md` (not tracked); its first milestone is
bounded and does not include security or multi-role work.

- [x] Build a minimal CH573 Host example (landed as `examples/ch573-trouble-adv`,
  not a separate `ch573-trouble-gatt` crate), reusing the CH573 P4
  radio/clock/IRQ pump and the non-secure single-connection Host subset of
  `examples/ch585-trouble-gatt`. Single connection, one custom GATT service
  (`0xFFF0` / `0xFFF1`).
- [x] Verify Host-driven advertising and connection on air, then Android
  service discovery, read, write and notification, with an independent capture
  and board-side evidence.
  - 2026-12-05: Host-driven advertising and a maintained connection are
    demonstrated on `examples/ch573-trouble-adv` (ELF
    `ccdcf816b7f3dd3339a421d2fa015956273993da1c48bbb05aa739821c139453`):
    a macOS peer connected at 10:40:11 HKT and held ~13 s; the board accepted
    the connection and served 480 events before supervision close 0x08.
    Evidence: `local-docs/results/ch573-p5-adv-20261205/connection-20261205.md`.
  - 2026-12-17 (branch `ch573-p5-rebase`): macOS CoreBluetooth completed
    service discovery, read, write and notify on image `34f658a5…` (custom
    `0xFFF0`/`0xFFF1`; CH573 `small-ram` HCI packet ceiling 128). Board
    `GATTSTATS` read=1 write=1 notify=1 last `0x44332211`, close 0x13.
    Evidence: `local-docs/results/ch573-p5-clue1-20261217/` (local).
  - **2026-12-18 (branch `ch573-p5-rebase`):** Android CPH2411 completed the
    same `0xFFF0`/`0xFFF1` discover/read/write/notify path on image
    `d4c838c2…` after placing `link::transmit` + `Ch573Radio::tx_window` in
    `.highcode` under `small-ram` (full RF hot-set overflowed the 18 KiB
    stack). Board `GATTSTATS` 1/1/1 last `0x44332211`, close 0x13; phone
    `summary` reads=1 writes=1 notifications=1. Evidence:
    `local-docs/results/ch573-p5-android-gatt-20261218/` (local).
- [ ] Investigate intermittent connection failures and disconnect panics;
  their causes are unknown. Reconnection and deadline expiry remain unverified.
  - 2026-12-22 (branch `ch573-p5-next`): on Trouble `3aa6fd2`,
    `Connection::next()` and `GattConnection::next()` take the connection
    table borrow only inside one `poll_fn` call and drop it before
    returning `Pending`, so neither holds a `RefCell` borrow across the
    disconnect. Host tests in `tests/trouble-host` (`disconnect.rs`) keep
    each `next()` pending, alone and beside another future, across a
    controller disconnect with reason `0x08`; both deliver `Disconnected`
    and reconnect without a panic. This does not reproduce the 2026-12-05
    panics, which ran an older Trouble revision and example; their cause
    stays unconfirmed.
  - 2026-12-22 14:12 evidence and what closing needs. Disconnect panics:
    the 2026-12-05 runs predate the current Trouble pin and example, and no
    2026-12-22 board run panicked after a disconnect (Android and macOS, local
    `0x13`, budget `0x16`). Closing needs either a board reproduction with the
    panic address and the older source, or a statement that the old
    combination is no longer supported. Intermittent connection failures:
    every 2026-12-22 Android and macOS pass connected on the first try, so the
    failure rate is unmeasured. One repeat (`budget20-repeat1`) closed with
    `0x08` about 1.2 s later than the other budget runs, after a slow GATT
    pass; its capture lost the link early, so the cause is unknown. Closing
    needs a counted series of connect attempts with captures of any failure.
  - 2026-12-17 (branch `ch573-p5-rebase`): Host HCI-init panic on current
    `main` was a CH573 stack overflow inside `trouble` `Runner::run`
    (`select3` of rx/control/tx). LTO mis-attributed it to
    `connection_manager::set_link_credits`. Fix: `runner.split()` into three
    embassy tasks. Enabling Trouble `gatt` then overflowed the ~4 KiB system
    stack during HCI init (no-LTO panic in `hci/transport.rs` `payload`);
    CH573 `small-ram` now uses `HCI_PACKET_CAPACITY=128` (other `small-ram`
    targets keep 255) and a two-slot controller→host ring. The 2026-12-17
    GATT image recorded ~6 KiB remaining stack; the later TX `.highcode`
    Android image recorded ~4.1 KiB. Mac A/B: `CONNECT_IND_POLL_LAG`
    30 and 0 both held ~8 s — lag defaults to 0. Evidence:
    `local-docs/results/ch573-p5-clue1-20261217/` (local). Reconnection and
    deadline expiry remain open.
- [ ] Handle `StopTimeout` in the CH573 example. This item's earlier wording
  was stale: since `91387c3` (2026-12-06) the example parks on an unconfirmed
  stop (`[31]=0xfffc`, radio and DMA buffers untouched) instead of dropping
  the session, which is the shared stop-confirm rule for `unsafe` link
  callers. The remaining gap is that the parked controller no longer pumps
  the soft controller, so a Host that is connected (or connects later) is
  never told the link ended. This path has not been observed on hardware.
  - 2026-12-22 (branch `ch573-p5-next`, not yet run on the board): on an
    unconfirmed stop, including a failed deadline close, the example now
    retires the link toward the Host with Disconnection Complete `0x1f`
    (`SoftRunner::connection_closed`) and then parks as before; the radio
    and DMA buffers stay untouched and the shared close rule is unchanged.
    The controller loop stays the only `pump_once` caller and pumps the
    notice out; `P5STATS[38]` is set after those pumps. Host test
    `an_unconfirmed_stop_keeps_the_shared_rule_and_the_owner_can_still_notify`
    covers the engine rule and the notice. `P5_BUDGET_SECS` builds a
    short-budget diagnostic image for the deadline run; the default 30-minute
    budget cannot trigger with a 5 s peer supervision timeout.
  - 2026-12-22 board re-run of the default image `883e0dfb…` (`c74c3a1`):
    one Android GATT pass and two Android passes in one boot each closed
    with `0x13` from the phone, `P5STATS[31]=0x13`, no panic. The `0x1f`
    notice path did not trigger and is still unobserved on hardware.
  - 2026-12-22 14:12: not board-testable with the current code. `StopTimeout`
    is returned only when the CH573 `stop()` does not see the LLE go idle
    within 100 µs. Neither the example nor `SoftRunner` has a hook to make
    that stop fail, so the host tests `a_queued_unconfirmed_stop_notice_reaches_the_host_once_the_loop_pumps`
    and `an_unconfirmed_stop_keeps_the_shared_rule_and_the_owner_can_still_notify`
    stay the evidence.
  - 2026-12-22 (independent review of PR #64, fixes host-tested only, not
    re-run on the board): (1) the park path pumped a fixed 20 times and then
    set `P5STATS[38]=1` even if the Host queue never took the event; it now
    waits for `SoftRunner::host_event_pending()` to clear and sets `[38]=2`
    after about 2 s while it keeps pumping (`notify_host_link_lost` follows
    the same rule). (2) A `StopTimeout` during HCI_Reset left the Host with
    neither a Command Complete nor a Disconnection Complete; the park path now
    calls `SoftRunner::reset_failed(0x03)` first (Core Vol 4 Part E §7.3.2) and
    the link end is reported afterwards. (3) The budget terminate sent `0x16`
    on air; `Session::request_owner_terminate` sends `0x13` and reports `0x16`
    to the Host, and an accepted Host disconnect keeps its own reason (§7.1.6).
    The earlier `0x16` captures above predate this. `ch32v208-ble` uses the
    same call; its build passes, its board behaviour is unchecked. (4)
    T_terminate (peripheral and central) starts when `LL_TERMINATE_IND` is
    queued, not when it is requested (Core Vol 6 Part B §5.1.6). The
    `terminate_after_control` closes (`0x06` after a key failure) queue an
    `LL_REJECT_IND`, not a terminate PDU, and are unchanged. Tests:
    `failed_reset_answers_the_host_and_keeps_the_link_reportable`,
    `a_full_host_queue_keeps_the_link_lost_event_pending_until_it_drains`,
    `an_owner_terminate_sends_0x13_and_reports_0x16_to_the_host`,
    `a_host_disconnect_outranks_an_owner_terminate_until_the_pdu_is_queued`,
    `t_terminate_starts_when_the_pdu_is_queued_not_when_it_is_requested`.
  - 2026-12-22 18:09–18:25 board run of the review fixes (`e329d19`, CH573
    probe `5CED8F06E1D2`, ChipID `0x73000000`): default image `319a310d…`, one
    CPH2411 GATT pass connected in 635 ms and read/wrote/notified correctly,
    `GATTSTATS` 1/1/1, no panic. 20 s image `7c0259e7…`: same GATT steps, then
    the phone reported status 19 (`0x13`, peer terminated) where the `0c5e8e90…`
    runs gave 22; board `[31]=0x16`, `[16]=2`, `[38]=0`. The capture followed
    the link to event 340 but has no `LL_TERMINATE_IND`, so `0x13` on air is
    inferred from the phone status, not seen in a frame. Open: one capture
    showing the PDU with error code `0x13`.
  - 2026-12-22 (second independent review of `e329d19`, host-tested only):
    (1) a Reset arriving while a Disconnection Complete sat in a full Host
    queue took the idle path, dropped the event and answered success; after an
    unconfirmed stop `SoftRunner::unconfirmed_stop` now makes every Reset fail
    with `0x03` until `radio_stop_confirmed`, and `notify_host_link_lost`
    uses it (`a_reset_after_an_unconfirmed_stop_fails_and_keeps_the_disconnect_event`).
    (2) HCI_Disconnect now goes through `request_host_terminate` (peripheral
    and central): the Host reason is on air, the local Host sees `0x16` (Vol 4
    Part E §7.1.6), a protocol failure still reports its own reason, an
    owner request yields to either until the PDU is queued, and the encrypted
    path freezes the reason when the ciphertext is built. A Disconnect accepted
    after the owner PDU is out cannot change that PDU; the link ends with
    `0x16`. Tests: `a_host_disconnect_outranks_an_owner_terminate_until_the_pdu_is_queued`,
    `an_accepted_host_disconnect_after_the_owner_pdu_still_ends_the_link`,
    `a_protocol_failure_reports_its_own_reason_to_the_host`,
    `an_encrypted_owner_terminate_freezes_its_reason_when_the_pdu_is_built`,
    and the central ACK test. (3) `link::budget_schedule` stretches a budget
    shorter than one T_terminate (timeout plus four intervals) so the hard
    cap cannot cut the handshake off; `ch573-trouble-adv` and `ch32v208-ble`
    use it (`a_short_budget_is_stretched_to_one_full_t_terminate`). Not run on
    a board.
  - 2026-12-22 (third independent review of `d19bd97`, host-tested only):
    (1) a Reset accepted as the budget cap closed the link was cleared with
    the link and never answered; `ConnectionBridge::disconnected` now treats a
    pending Reset as satisfied by the close (Command Complete `0x00`;
    `a_reset_accepted_as_the_link_closes_is_still_answered`). (2) The bridge
    could still accept an HCI_Disconnect after the LL fixed its PDU and lose
    the reason. The LL now collects an accepted, uncollected Disconnect
    (`LinkHost::take_disconnect_request`) and ranks it Host > protocol > owner
    just before the PDU is fixed, and calls `LinkHost::terminate_committed`
    when it is fixed; from then on the bridge refuses HCI_Disconnect with
    `0x0c` (Core Vol 4 Part E §7.1.6). Tests:
    `an_accepted_host_disconnect_is_ranked_before_the_pdu_is_fixed`,
    `a_host_disconnect_is_refused_once_the_terminate_reason_is_fixed`.
    (3) `link::step` (peripheral and central) holds the hard cap off a
    T_terminate that is already running, so it ends on the ACK or its own
    expiry and no longer depends on the reservation in `budget_schedule`
    (`a_running_t_terminate_outlasts_the_budget_cap`,
    `the_budget_cap_closes_once_the_t_terminate_has_run_out`,
    `a_cap_that_is_reached_before_the_terminate_is_queued_still_closes`).
    (4) Central encrypted: a protocol-failure PDU built early and a later Host
    Disconnect left air `0x1e` but report `0x16`. This was introduced by the
    earlier `request_host_terminate` in this PR, so it is fixed: the central
    now has the same freeze and ranking
    (`central_host_disconnect_outranks_a_protocol_failure_until_the_pdu_is_built`,
    `central_encrypted_protocol_failure_keeps_its_own_report_once_built`).
    Not run on a board.
    Open: no board run has seen `0x13` from the budget terminate yet.
  - 2026-12-22 (fourth review of `e741a23`, host-tested only): (1) a PDU
    fixed in the first event predates the bridge handle, so `terminate_committed`
    was ignored; `report_connection` now repeats it once the link is published
    (`a_terminate_fixed_in_the_first_event_is_committed_after_the_connection_is_published`,
    `central_terminate_fixed_in_the_first_event_is_committed_after_publish`).
    A third path, the `terminate_after_control` PDUs, now commits too.
    (2) T_terminate expiry without an ACK closes with `0x22`, not `0x08`/`0x16`
    (Core Vol 4 Part E §7.1.6), also for the scheduler's `Termination` cause
    (`an_unacknowledged_terminate_closes_with_0x22_not_the_budget_finish`,
    `central_unacknowledged_terminate_closes_with_0x22_after_the_budget`).
    (3) The session budget and the RF slot boundary are separate again:
    `link::step` treats `finish` as a hard slot end, and only the new
    `link::step_budget` (peripheral and central) holds it off a running
    T_terminate. Budget examples use `step_budget`; schedulers such as
    `ch32v208-cp-gatt` and the `ch585-trouble-gatt` table keep `step` with
    `ticket.hard_end_us()`
    (`an_rf_slot_boundary_is_not_stretched_by_a_running_t_terminate`,
    `central_slot_boundary_is_not_stretched_by_a_running_t_terminate`).
    Cross-built: `ch32v208-cp-gatt` (default, secure, privacy, acceptance,
    hogp, multi-link) and the other `step` users. Not run on a board.
    Open: a budget cap reached while an accepted Host Disconnect has not been
    queued yet still closes with `0x16` through `Finish`, so that reason is
    unconfirmed too.
  - 2026-12-22 (fifth review of `db7e1fb`, host-tested only): (1) the
    table's `event_deadline()` (peripheral and central) now returns the earlier
    of T_terminate and supervision while an LL_TERMINATE_IND is unacknowledged,
    with cause `Termination`, so a tie or a valid packet that refreshes
    supervision cannot turn the close into `0x08` or push it later
    (`equal_supervision_and_terminate_deadlines_report_the_terminate`,
    `the_table_deadline_stays_on_an_unacknowledged_terminate_after_a_valid_packet`,
    `central_table_deadline_stays_on_an_unacknowledged_terminate_after_a_valid_packet`).
    (2) The outer `while` of `ch32v208-hid-keyboard`, `ch32v208-trouble-gatt`,
    `ch585-hid-keyboard` and `ch585-trouble-gatt` (non-table path) stopped at the
    raw `finish`, so `step_budget` never ran during a T_terminate; the loops now
    continue while a session is live and leave through its `Control` result.
    Cross-built: those four plus `ch573-trouble-adv` (default and
    `P5_BUDGET_SECS=1`), `ch573-peripheral`, `ch585-peripheral`, `ch32v208-ble`
    and `ch32v208-cp-gatt` in six feature combinations. Not run on a board.
    Item (1) over-reached and is refined in the next entry: it reported
    termination even when supervision ran out first.
  - 2026-12-22 (sixth review of `427bf38`, host-tested only): the close is
    named by the timer that runs out first, and a tie goes to T_terminate
    (Core Vol 1 Part F §2.8). `ControlState::terminate_first_deadline_us`
    returns T_terminate only when it is not later than supervision, in
    `event_deadline()` and `expiration()` of both roles, so a Central that
    queued the terminate after its last valid packet and then lost the peer
    keeps `0x08` (`a_supervision_timeout_that_runs_out_first_keeps_0x08`,
    `central_supervision_timeout_that_runs_out_first_keeps_0x08`; both fail
    with the previous selection). Cross-built `ch573-trouble-adv`,
    `ch585-trouble-gatt`, `ch32v208-ble` and `ch32v208-cp-gatt` in six feature
    combinations. Not run on a board.
- [ ] Re-run the PR #62 review-fix image on the board. **2026-12-22 (branch
  `ch573-p5-next`, base `23fd1c5`):** image
  `06eb5a5bfeec551b514d68eca3ce63a9bbe0d350ac01efc4589b298dd3002db9` passed
  one macOS CoreBluetooth and one Android CPH2411 `0xFFF0`/`0xFFF1`
  discover/read/write/notify pass, each with an nRF capture; board
  `GATTSTATS` 2/2/2 (macOS) and 1/1/1 (Android), close `0x13`, no panic,
  re-advertising afterwards. Evidence:
  `local-docs/results/ch573-p5-next-20261222/` (local).
  **2026-12-22, default image `883e0dfbd68b…` of `c74c3a1`:** one Android
  pass (`GATTSTATS` 1/1/1) and two Android passes in one boot (`GATTSTATS`
  2/2/2, two CONNECT_IND to the board in one capture, pass 2 read back the
  value written in pass 1) completed discover/read/write/notify; close
  `0x13`, no panic, `[16]=2` afterwards. Same evidence directory.
  Deadline runs used `P5_BUDGET_SECS=20` images. A local close alone
  (`f3230e17…`) ended the link with `0x16` on the board, but the phone saw
  status 8 (supervision timeout): the engine does not transmit a queued
  `LL_TERMINATE_IND` before the forced close. Requesting the terminate one
  supervision window before the budget ends (`6291eb90…`) gave one run where
  the phone saw status 22 and the capture shows `LL_TERMINATE_IND` `0x16`.
  **2026-12-22 13:47–13:54, committed 20 s image `0c5e8e90…` (`b47f6a6`,
  read back with only padding bytes differing):** three boots, one Android
  pass each. Every pass completed read/write/notify (`GATTSTATS` 1/1/1), the
  phone reported status 22 about 15.2 s after connecting, the board closed
  with `P5STATS[31]=0x16`, `[16]=2`, no panic, and the board advertised again
  about 5 s after the link ended. Run 1 (`budget20-commit-0c5e8e90`): the
  capture shows CONNECT_IND at 13:49:58.640 (access address `0xd37c12d3`),
  the ATT discovery/read/write, and the peripheral's `LL_TERMINATE_IND`
  `0x16` at 13:50:13.585 (event 349, CRC ok). Runs 2 and 3 also ended with
  phone status 22 and board close `0x16`, but their captures stop on central
  empty PDUs without the terminate: run 2 followed the whole connection, run
  3 stopped capturing when the runner was interrupted. One captured
  terminate on the committed image. The default 30-minute budget is
  unchanged; the terminate now starts one supervision window before it.
  **2026-12-22 13:59–14:01, two repeats on `0c5e8e90…`:** repeat 2's capture
  shows the peripheral `LL_TERMINATE_IND` `0x16` (event 348, CRC ok), with
  phone status 22 and board close `0x16`; that run's GATT pass stopped after
  the reads because the phone app logged duplicate callbacks, cause unknown.
  Repeat 1 completed GATT but ended with phone status 22 and board close
  `0x08`, and its capture lost the connection early; the phone's 16 s hold
  ended near the disconnect, so that run does not show who ended the link.
  **2026-12-22 14:09–14:11, two more runs with a 19 s hold:** both completed
  GATT, phone status 22 about 14.6 s after connecting, board close `0x16`,
  no panic; both captures followed the link to its last events but contain no
  `LL_TERMINATE_IND`. Across all budget runs on `0c5e8e90…`, seven of eight
  closed with `0x16` about 14.5–14.7 s after connecting; repeat 1 closed with
  `0x08` at 15.8 s. Offline reading of repeat 2's phone log: the app logged one
  start but two scan matches, two connect calls and duplicate callbacks, while
  the capture has one CONNECT_IND and the board counted one connection. The
  duplicate callbacks came from the phone app, not the board.
  **2026-12-22 14:05, macOS on `883e0dfb…` (the image the user named; not the
  `b47f6a6` head build):** one pass and two passes in one boot each completed
  discover/read/write/notify on the Mac; board `GATTSTATS` 1/1/1 and 2/2/2,
  CONNECT_IND count 1 and 2, close `0x13`, no panic; pass 2 read back the
  value written in pass 1. Captures show each CONNECT_IND but not every ATT
  packet. The first flash of this image read back wrong at the tail of each
  4 KiB page; a reflash read back correctly before the runs. The head default
  image `95b9649f…` has not been run with macOS.
  The disconnect panic and intermittent connection failures remain
  unverified.
- [x] Resolve why the Android probe app does not receive the CH573
    advertisement although the ADV is on air (other scanners send SCAN_REQ).
    **2026-12-18 (branch `ch573-p5-rebase`):** root cause was firmware
    SCAN_RSP — a 16-byte `rsp_buf` dropped non-empty scan data, and the
    SCAN_RSP software IFS offset needed P4-style calibration (110 µs) so
    active scanners (Android reassembler) get a T_IFS response. Image
    `095798d7…`: two CPH2411 `scan_match` runs (87 ms and 15.8 s). The app
    8-result log cap does not block `scan_match`. Android GATT acceptance
    closed the same day on `d4c838c2…` (see gate above). Evidence:
    `local-docs/results/ch573-p5-android-vis-20261218/` (local).
- [ ] Adapt small-ram regression coverage for single-link backpressure,
  lifecycle and reset handling, ACL credit recovery, and generation reuse.
  Some default-profile tests for these behaviors are gated in small-ram;
  a passing small-ram suite does not establish equivalent coverage. The 54
  two-slot scheduler tests and two two-slot link tests are also gated
  (`not(feature = "small-ram")`). After restoring the three HCI packet-capacity
  tests that PR #62 had gated, `--features ch585,controller --lib` is 602
  passed (601 before the rebase onto `main` @ `9d536be`, which added one
  scheduler test) and `--features ch585,controller,small-ram --lib` /
  `--features ch32v208,controller,small-ram --lib` are 507 passed (255-byte
  `small-ram`). CH573 128-byte bounds cannot run as host lib tests with
  `ch573` (RISC-V asm); they are covered by
  `--features controller,small-ram,hci-packet-128 --lib` (507 passed).
  Remaining coverage gaps are still the gated single-link backpressure,
  lifecycle/reset, ACL credit recovery and generation-reuse cases listed
  above.
- [ ] Record image hash, commands, probe, peer, failures and raw captures;
  keep this milestone separate from SMP/bonding, 2M, DLE, multi-connection,
  CSA #2 and OTA.
- [ ] Proposed budget for the first milestone: ≤8 actual hours, pending user
  confirmation; stop and report at the limit or on a concrete blocker.

`wchble` builds with `--features ch573,controller,phy` as of 2026-12-05; that
is a compile check, not a board or Host result.

## CH32V208 LinkRadio — connection role bring-up (started 2026-12-05)

`Ch32v208Radio` implements the `LinkRadio` primitives (`clear_rx_status`,
`rx_state`, `note_capture`, `stop`) for the shared connection-event loop in
`src/ll/link.rs`, and `examples/ch32v208-ble` drives that engine as a
connectable scannable advertiser. The verified V208 slices are
`ch32v208-rf-smoke` (RF), `ch32v208-trouble-adv` (Host-driven ADV_IND), the
peripheral connection run below, and a minimal NUS GATT server in
`ch32v208-ble` (2026-12-06); none of them is a product result.

- [x] Drive the shared link engine from `examples/ch32v208-ble` (advertising,
  CONNECT_IND, connection events) and verify RX/TX, turnaround and
  capture-reload timing on air with an independent capture. 2026-12-06,
  branch `ch32v208-link-radio` (base `99e9afe`), image SHA256
  `be97be67…f482a9`: one Android hold and one macOS cycle, 0 TX errors,
  sniffer T_IFS 150.4 / 150.3 µs after adding a 5 µs trigger lead in
  `tx_basic`. The image `b232d421…` (before the second review's fixes) passed
  one Android hold, one macOS cycle and a 20 s soak; `c0ff8dda…` passed the
  same; `60db3d63…` passed two Android holds and three macOS cycles. The
  per-run table is in the example README; raw captures and logs are local-only
  under `local-docs/results/ch32v208-connection-20261205/`.
- [x] Measure whether the stop/arm path needs RAM placement on V208. The image
  has no `.highcode` section and the hot path runs from flash; it met the
  timing on this board (TX pre-latency 15 µs). One board, not a worst-case
  guarantee.
- [x] Record image hash, commands, probe, peer, failures and raw captures for
  the first V208 connection run; kept separate from CH573 P4/P5 and the CH585
  milestones (same local-only directory).
- [x] Minimal GATT server in `examples/ch32v208-ble`: GAP/GATT/NUS, a write to
  NUS RX echoed as a TX notification, and the Host per-connection loop.
  2026-12-06, branch `ch32v208-gatt-bringup` (base `c627640`), image
  `e200ea65…e8fb`: two Android `dev.wchble.probe` runs discovered
  GAP/GATT/NUS, enabled notifications, wrote `68656c6c6f` and received the
  echo; board `GATTSTATS (1,0,1,1,0,5,23,0)`, MTU 23, 0 stop failures, and
  re-advertising after the link ended. The nRF capture contains `CONNECT_IND`,
  the service discovery, CCCD write `0100`, Write Request/Response and the
  notification. Raw logs, pcap, counters and the ELF are local-only under
  `local-docs/results/ch32v208-gatt-20261206/`.
- [x] Fix the GATT-run disconnect: the app reported status 0 but the board
  closed with `0x08` and no terminate ACK. `LINKSTATS[38]` was 2, so
  `LL_TERMINATE_IND` had been received; `connection_event` kept the remote
  terminate in an event-local and dropped it when that event's ACK transmit
  returned `NotSent`. The central's retransmission was a duplicate, so no
  close was scheduled. `Session::remote_terminate` now persists across events,
  suppresses further traffic while pending, and closes after the ACK is sent;
  regression test `a_remote_terminate_survives_a_late_ack`. Fixed image
  `4fee955c…` closes `0x13` with `TERMINATED_ACK` 1 and `SUPERVISION` 0 in a
  GATT run and a connection-only control; 524 default / 488 small-ram tests
  pass. Reads, multi-connection and security were still untested at that point.
- [x] macOS NUS cross-check with `examples/ch32v208-ble/tools/nus_central.swift`:
  two runs discovered NUS, subscribed, wrote `hello` and received the echo;
  CoreBluetooth requested ATT MTU 185 (`last_att_mtu=185`), and both links
  closed `0x13` with `TERMINATED_ACK` 1 and `SUPERVISION` 0. The board
  re-advertised 0.8 s after the terminate. CoreBluetooth did not return the
  GAP service when asked together with NUS, so the device-name read was
  skipped. Evidence in the same local-only directory.
- [x] ATT Read on the same GATT slice: NUS RX is now Read+Write (no new
  attribute), and `nus_central.swift` reads RX after the write and checks the
  bytes before finishing. Image `1416c17a…`, macOS `mac-read`: 1 read,
  1 write, 1 notification, ATT MTU 185, close `0x13`, `TERMINATED_ACK` 1,
  `SUPERVISION` 0. An Android regression (`gatt5`) still did 1 write and
  1 notification at MTU 23 and closed `0x13`. The `AttributeTable<12>`
  capacity is still too small for a DIS service: an earlier attempt panicked
  in `push().unwrap()` and was reverted. Evidence in the same local-only
  directory.
- [x] LE Data Length Extension now passes a 64-byte round trip (2026-12-07).
  Root cause of the 2026-12-06 failure: the default link script appends
  `.highcode` after `.text`, and on this board code above the 128K flash
  boundary runs ~20x slower per loop iteration (626 µs vs 12.7 ms for the same
  10k loop). The 172K GATT image therefore ran `connection_event` and
  `write_tx_pdu` from the slow region and missed the T-IFS window.
  `examples/ch32v208-ble/hot-low.x` places `.highcode` right after the vector
  table. Image `325a911a…` (`--features dle`): one macOS 64-byte
  write/notify/read run passes, and three Android connections each end with
  `DataLengthUpdated` 1, close `0x13`, `SUPERVISION` 0.
  `GATTSTATS (1,0,1,1,0,64,247,0)`, close `0x13`,
  and the capture shows the board's 71-byte and 69-byte data PDUs at 150-151 µs
  T-IFS. Residual `TX_LATE` 6 per connection is the same with a 5-byte
  payload, so it is not the long-PDU path.
  Earlier builds: two runs on `40cea365…`, one on `da5d2e68…` and nine on
  `0a028846…` (four with a kept client log).
  Until `325a911a…` the board never sent its own `LL_LENGTH_REQ`: `service_dle`
  required a link with no outstanding response, which a continuously polled
  link never has between events. On Android DLE therefore never started
  (`DataLengthUpdated` 0); macOS only worked because the Mac initiates the
  procedure. `service_dle` now queues the request like the PHY request and the
  TX selector still waits for the peer's ACK (host test
  `a_host_data_length_request_starts_on_a_polled_link`). Evidence in
  `local-docs/results/ch32v208-dle-20261207/`.
- [x] LE 2M now passes on both peers and is calibrated (2026-12-07). The
  2026-12-06 failure (three Android connections lost to supervision, the
  central repeating `LL_PHY_UPDATE_IND`) did not reproduce after the
  flash-placement fix. Image `bdd1dc3f…` (`--features 2m`, the final source):
  2 Android connections and 1 macOS 64-byte run pass; 3 Android connections
  and 1 macOS 64-byte run pass on `234775b9…`, 5 Android connections and
  3 macOS 64-byte runs on `8d9e0294…`, and 8 Android connections and 2 macOS
  5-byte runs on the first two 2M builds. Every run on a build with the PHY
  code counters ends at PHY 2M/2M (counters 72/73); all runs end at close
  `0x13`, `SUPERVISION` 0. On air the first 2M images answered an empty PDU
  at 155-156 µs T-IFS and a data PDU at 149-150 µs; the V208 backend now pulls
  the empty case back 5 µs (`LinkRadio::rx_done_lag_us`), giving 150-153 µs,
  and Android duplicates/retransmits fell from 96-176 per connection to 17-18.
  An Android 2M connection was followed for 5 s (`2m-android-sniff1.pcap`):
  the board answered 15 central empty PDUs at 150-152 µs and central data
  PDUs at 149 µs. `--features dle,2m` (`a35ca596…`) passes 3 Android
  connections and 1 macOS run at 2M/2M with `DataLengthUpdated` 1. The code
  stays behind the `2m` feature flag. See pitfalls #35 and #39.
- [x] PR #52 review fixes (2026-12-07). The read-only review found a
  shared-engine race between an accepted `LL_ENC_REQ` and a queued DLE/PHY
  control PDU, a second Host DLE request that could overlap the first, a
  remote terminate acknowledged by a CRC-error retransmission that did not
  close, an over-long NUS write that still echoed the old value, and two
  macOS client state-machine gaps. Fixed in `0d65075`, `bf251d8`, `689c7f6`;
  the new regression tests bring the controller suite to 529 and small-ram
  to 493. Review-fix images: default `6eda19d7…`, `dle` `a6911c17…`, `2m`
  `e6f764c6…`, `dle,2m` `437e87e7…`. Board-verified: default macOS and
  Android 5-byte round trips; `dle` macOS 64-byte with `DataLengthUpdated` 1;
  `2m` macOS 5-byte at PHY 2M/2M; `dle,2m` macOS 64-byte and Android 5-byte at
  2M/2M with `DataLengthUpdated` 1 (`GATTSTATS (2,0,2,2,0,5,23,0)`,
  `LINKSTATS` terminate ACK 2, close `0x13`); a 65-byte write is rejected
  with ATT `0x0d` and not echoed (`GATTSTATS (1,0,0,0,0,0,247,0)`). A
  `dle,2m` stability repeat (2026-12-08: macOS `--cycles 3` 64-byte plus three
  Android 5-byte connections) passed 6/6; that batch recorded 1399 CRC errors
  against 10 in a control pair minutes later, not attributed to the image.
  The encryption-start path (`LL_ENC_REQ` → `LL_ENC_RSP` → start) is
  board-verified on CH585 with the same shared engine (fresh LESC pair,
  `SECURE_STATS active=1`, encrypted read/write; see
  `local-docs/results/ch585-secure-smoke-20261208.md`). V208 still enables
  neither encryption nor CRC-error injection, so the control-PDU collision and
  the CRC-error terminate branch remain host-test only there. Evidence:
  `local-docs/results/ch32v208-review-20261207/`.
- [x] Security/bond de-risk spike (2026-12-08, image `e3b801e6…`). The RE'd
  BLE AES at `0x4002_4300` never completes the FIPS-197 KAT, before or after
  RF init; link-layer AES-CCM stays on the shared software `Aes128`. A 256-byte
  fast-program page at `0x10000`/`0x40000`/`0x70000` survives a PFIC system
  reset, `wlink reset run` and a 3.3V power cycle, so `DualCopyStore` (one
  256-byte slot per page) is viable and needs a V208 `FlashRegion`. After
  `wlink flash -e`, repeated core resets read the erased pattern until a power
  cycle; verify persistence with a power cycle, not `-e` followed by a reset.
  V208 has
  no documented TRNG (temperature channel: 6 distinct values in 64 samples)
  and no documented hardware PKE, so LESC needs software P-256 and a measured
  DRBG seed.
  Evidence: `local-docs/results/ch32v208-security-spike-20261208/`.
- [x] LE Security + bonding (P0) and connection updates/CSA#2 (P1, 2026-12-09,
  image `4e27d3a8…`, `--features secure`; default `9f4888ee…`). LESC Just Works
  pairs with Android (one Pair tap); the NUS write/notify runs encrypted at
  MTU 23; the bond survives a flash reset (later run: `BONDSTATS` load 1, one
  record, added to the Host; `PairingComplete` 0) and reconnects through
  `LL_ENC_REQ`/`LL_ENC_RSP`, LTK reply and start (`SECSTATS` 1/1 for each,
  `active` 1, last error 0). With the phone bonded but the board's pages
  erased, the board rejects the LTK request (`SECSTATS` LTK request 1, reply 0,
  last error `0x06`), closes `0x06`, and Android removes its bond
  (`HCI_ERR_KEY_MISSING`); the next connection re-pairs fresh. A phone
  `CONNECTION_PRIORITY_HIGH` applies (`onConnectionUpdated interval=12→6→12
  status=0`) and the link keeps carrying encrypted traffic; `LINKSTATS[10]`
  and `V208STATS[57]` show CSA#2. Killing the phone's Bluetooth stack produced
  a real supervision timeout (`LINKSTATS[29]` 1, close `0x08`). The bond store
  is a two-page `DualCopyStore` at `0x70000`/`0x70100`; `hot-low.x` asserts the
  image stays below it; flash erase/program must run in `.highcode` or the
  core faults (`mcause=2`) and the pairing dies. Review fixes in this image:
  the Peripheral no longer sends `LL_CONNECTION_UPDATE_IND` (a Host `LE
  Connection Update` runs the Connection Parameters Request procedure, and
  the board shows only the Central's own update in `LINKSTATS[5]`), the
  deferred (encrypted) terminate closes on the sent ACK
  (`TERMINATED_ACK` 1, close `0x13`), no queued traffic is prefetched while
  that ACK is pending, a refused Host update completion is retained and
  retried, and the Host gets the real update completion status. Host tests:
  542 passed, small-ram 506. Evidence:
  `local-docs/results/ch32v208-p0p1-20261208/` (`counters-*-d9e03f75`,
  `counters-default-98f96c3a`, plus the final-image `counters-reconnect-4e27`
  and `counters-default-9f4888ee` with their `run-*.log`); the earlier
  `cea6a534…` runs are in the same page.
- [x] Closeout round (2026-12-09/10, branch `ch32v208-closeout`, base
  `97de7e4`). The early budget-terminate path ran on an encrypted Android
  link and closed at 1794.7 s with status 22 (`0x16`): budget terminate
  requested, `TERMINATED_ACK` 1, close `0x16`, 2622 writes/2622 notifications
  with 0 errors, SEC active 1, MIC 0. The terminate handshake finished 5.2 s
  before the cap, so the local hard-cap fallback was not reached. A CSA#2
  follow capture matches 1180/1180 events over the full
  37-channel map (CSA#1 34/1180). `secure,dle,2m` (`45a5e1d8…`): 3 writes/
  3 notifications, encryption active, `PhyUpdated` 1, `DataLengthUpdated` 1,
  PHY 2/2, DLE failures 0, close `0x13`. The opt-in `cp-trigger` puts
  `LL_CONNECTION_PARAM_REQ` (0x0F, interval 25 ms, timeout 4 s) on air
  against the macOS central. The final controller-entry image (`9ee6eb84…`)
  sends it at event 201; the receive mask has opcode 0x00 (`LINK[5]` =
  `0x1307`) and no 0x10 RSP, but no parameters. One earlier capture recorded
  a 0x00 at event 203 carrying the requested values. The earlier
  HCI-injected image (`113f3095…`) recorded the 0x0F and no reply in its
  capture.
  Android's feature bit 1 is clear, so the controller sends no 0x0F and
  completes the request with `0x1A`. Entropy over six boots (`c3fa3c30…`): ADC min-entropy
  1.0-1.25 bits per sample (5-7 distinct values, range 11-14), tick-delta
  min-entropy 1.5-1.7 bits; the health gate passes; still health-gated noise,
  not a quantified source. No stop failure was observed across all runs. Two
  `flash -e` cycles and four boots did not reproduce the stage-2 stall or the
  80 s silent start. Evidence:
  `local-docs/results/ch32v208-closeout-20261210/`.
- [x] Encrypted-link duplicate/retransmit/late root cause (2026-12-15,
  branch `docs/audit-20261213` base `228a45d` plus the local shared-engine
  changes). The 2026-12-10 observation (30-minute run dup = retx = 21178,
  8009 late / 42367 attempts; secure+DLE+2M 174/174, 172 late / 360) was
  caused by more hot code landing in the slow >128 KiB region as the secure
  image grew, plus whole-array copies in the event window. `RunnerHost` ACL
  wrappers, LL connection/control/DLE/enc helpers, `SoftRunner` bridge
  accessors and the V208 PHY-bit helpers now sit in `.highcode` (skipped for
  CH573, whose 18 KiB SRAM has no room for more); `DeferredRx`
  and `DeferredControl` copy only the received bytes in place, and the
  prepared encrypted TX slot is queued by reference instead of moving its
  251-byte buffer. Final Android-probe runs (CPH2411, probe
  `1a86:8010:7E238F0602BE`): `secure` `bf87a893…` 454 events / 549 RX /
  549 TX ok, late 0, dup 0, retx 0, SEC active 1, GATT 1/1, close `0x13`;
  `secure,dle,2m` `e287e547…` 458 events / 554 RX / 553 TX ok, late 1,
  dup 2, retx 2, PHY 2/2, `DataLengthUpdated` 1, close `0x13`; default
  `7da8c339…` 350 events / 350 RX / 346 TX ok, late 4, dup/retx 5, close
  `0x13`. Host tests 590 passed. Evidence:
  `local-docs/results/ch32v208-late-20261215/`.
- [x] Android encrypted GATT read (2026-12-15, branch
  `docs/audit-20261213` base `228a45d` plus working-tree changes). The NUS RX
  handler now counts accepted `GattEvent::Read` in `GATTSTATS[1]`; a probe-app
  copy with a `read` extra (`local-docs/research/android-probe-read`) read the
  written value after encryption. Image `9d51da92…` (`secure`, 15 s,
  CPH2411): Android `read_callback` status 0, hex `4142434445`,
  `matches:true`; `GATTSTATS (1,1,1,1,0,5,23,0)`, SEC encrypted TX/RX 5/10,
  active 1, MIC failures 0, `LINKSTATS` 357 events / 487 RX / 487 TX ok,
  late/dup/retx 0, close `0x13`, `TERMINATED_ACK` 1. Evidence:
  `local-docs/results/ch32v208-followup-20261215/`.
- [x] Central completes a Peripheral-initiated Connection Parameters Request
  (2026-12-15). Per Core 5.4 Vol 6 Part B 5.1.7.2 the Central must answer
  `LL_CONNECTION_PARAM_REQ` (0x0F) with `LL_CONNECTION_UPDATE_IND` (0x00) or
  `LL_REJECT_EXT_IND` (0x11), never `LL_CONNECTION_PARAM_RSP` (0x10). The
  earlier open wording expecting a 0x10 RSP was nonconformant. Shared
  `ControlState::on_central_pdu` now validates fields/offsets and chooses an
  interval using `PreferredPeriodicity`; `CentralLink` schedules the update,
  rejects invalid parameters with 0x1E, active-update collisions with 0x23,
  and unsupported feature bit 1 with `LL_UNKNOWN_RSP`. Plaintext/encrypted
  host tests cover these paths; board verification is unverified because the
  V208 example is Peripheral-only and the CH585 Central fixture lacks a peer
  CP setup.
- [x] Central-side encrypted terminate (2026-12-15). Fixed the deferred
  terminate so the close on the first fresh TX runs before waiting for RX and
  is not skipped by `RxResult::Missed` when the peer sends no packet after its
  encrypted `LL_TERMINATE_IND`; retry events still wait. Host test updated to
  a missed-RX next event. Host suite: 598 passed. Board verification is
  unverified (no encrypted Central board role). The historical 2026-12-10
  macOS/Android CP captures and their notes above remain as recorded.
- [ ] Open for this role: the local close at the cap itself (the peer ACK
  arrived first); a real stop failure (none observed; the engine can stop at
  deadlines before the RX completes, so a false return is not ruled out;
  currently fault-injection and host-test only); the one-off entropy-gate boot
  failure
  after `wlink erase` (seen once, not reproduced in this round's four boots).
  The budget terminate path also passed with two shortened budgets: 8 s
  (Android, status 22) and 20 s (`85e48050…`, macOS `CBErrorDomain` 7, close
  `0x16`, `MAX_CONNECTION_US` 19.20 s). Re-advertising after a link ends
  passed ten Android and ten macOS cycles (10/10 each, one board run each);
  the park path passed a fault-injected stop (diagnostic image `7b0952…`).
  Before the GATT slice above, a client that discovered services waited for
  its own timeout (30 s on Android and macOS) because no ATT server existed.
  The peer-miss in
  `local-docs/pitfalls.md` #24 appeared again: Android once, and three
  consecutive macOS attempts that never reported the advertiser; one of those
  captures shows the board advertising throughout. It did not reproduce in 25
  further controlled attempts. A third read-only review (2026-12-06) required
  the TX DMA lifetime to be explicit; the ADV/SCAN_RSP/connection buffers are
  now `static` cells and `Radio::tx_basic` documents the stop contract. Image
  `00993c3a…` smoke: macOS 10/10 cycles, Android 10 s hold, 20 s soak with 0 TX
  errors; the full table above remains the `be97be67…` evidence. Final
  hardening image `4f24b6c2…` passed one macOS connect cycle (1009 events
  served, close `0x13`, 0 stop failures); the earlier `6a9ce15c…` run covered
  the pre-fix code.
- [ ] Library-wide (not V208-specific): `link::{transmit, receive,
  connection_event, step}`, `central::{step, connection_event}` and
  `CpLink::step` are now `unsafe fn`; each `# Safety` section states that the
  TX/RX storage must stay valid at the same address until `stop` confirms
  idle or the device resets, that the radio must not be moved or reused, and
  that the implementation's `stop` must be truthful. The central TX-error and
  terminate paths now propagate `EventEnd::Stopped` instead of dropping the
  stop result. Shared-engine callers audited: V208, CH573 peripheral/
  trouble-adv, CH585 peripheral/HID/trouble-gatt (including the CP table),
  host test harnesses. A merge review then closed the direct-DMA paths in the
  CH573 P4 diagnostic example: every `radio.shut()` there is now a bounded
  `stop` that parks on an unconfirmed idle, covering the advertising loop,
  the peer-spy preamble, blind-tx, and tx-sweep; the CH585 CP background scan
  and CH573 trouble-adv advertising do the same. The blind-tx and tx-sweep
  frames now live in `.dma_buffer` static cells so a direct-DMA source
  outlives an unconfirmed stop; each single-feature release image placed its
  frame at 0x2000_7800. The CH573 post-`stop` T_IFS/SCAN_RSP
  timing is not yet measured on hardware. Direct
  `tx_basic`/`rx_basic` callers added before this hardening (other diagnostic
  examples) were not re-audited here.
  Long-term open item: a driver-owned fixed DMA workspace (copy in/out, poison
  on a failed stop) would remove the caller obligation; evaluate RAM, copy and
  T_IFS cost per chip before adopting it.
- [x] Shared engine, encrypted remote terminate (2026-12-09). The Peripheral
  closes once its event TX carried the ACK (late TX waits for the peer's
  resend), matching the plaintext path; the board runs close `0x13` with
  `TERMINATED_ACK` 1. The Central decrypted the terminate after its TX, so it
  closes after the next fresh TX; host-tested
  (`central_encrypted_terminate_closes_on_the_next_ack`), no encrypted Central
  board role yet. Plaintext tests remain
  (`a_remote_terminate_survives_a_late_ack`,
  `a_crc_error_retransmission_closes_a_pending_terminate`).
- [ ] Open: one 2026-12-06 run left the board silent right after `wlink flash`
  (80 s capture, no ADV frames; macOS peer saw nothing for 120 s). Re-flashing
  restored it. A debug attach in that state resets the core, so counters read a
  27.6 ms-old boot and cannot show the cause; the WCH-Link debug path is the
  only common factor seen. Needs a non-debug observer (SDI banner count) before
  it can be attributed to firmware.

## Protocol-priority work queue (2026-11-25)

The Core spec makes a feature mandatory only when its role, command or
feature bit is claimed (ICS); the tree stays compliant by leaving 2M/Coded
and other unimplemented features unadvertised. This queue orders the open
work by compliance risk first, then interoperability value, then optional
features by product demand. Details and evidence stay in the sections below;
this is the entry point. Items marked “code landed” still need gate evidence.

1. **Must fix — accepted behavior is incomplete or wrong.**
   - Issue #9 B6 residue: scan policy 0 now applies Filter_Duplicates by
     device address and ignores directed advertising not addressed to this
     scanner; scan policy 1 applies the Filter Accept List, and the list is
     locked while scanning. **Initiator policy 1 already uses the accept list
     and ignores Peer_Address (PR #35)**; scan policies 2–3 and initiator
     policies 2–3 still return `0x12`. Filter_Duplicates and policy-1
     accept-list filtering were observed on CH585 hardware on 2026-12-10
     (`local-docs/results/ch585-scan-filter-20261210/`); a directed ADV with
     event type `0x01` was observed on 2026-12-11 (335 matching / 0 wrong
     TargetA, no sniffer capture). The row stays open for the full policy-0
     row and common gate evidence.
     (**Issue #9** A2/B1 were fixed in PR #10 — not Phase 1 A2/B1.)
   - X3.3 / Phase 1 A2 acceptance gap: the controller-level ACL credit ledger
     landed in PR #35 and is covered offline; end-to-end hardware streaming
     (≥10k fragments both ways across two handles) is still missing. Outbound
     fragmentation and Session/scheduler wiring sit in the same subsection.
   - Host poll budget: a historical HID run recorded `max_host_poll_us=562,467`
     with `host_poll_overrun=1`. Phase 1 A3 on the hogp matrix already PASSed
     the dual bound (steady ≤100 ms, pairing P-256 <2 s); do not treat that
     historical HID figure as the current Phase 1 status.
2. **Central interoperability — code landed (PR #35); gates still open.**
   - L2CAP Connection Parameter Update / HCI 0x2013 path is in tree; Phase 1
     C1 (and D1’s parameter clause) still need a peer that actually requests
     parameters (#30 evidence).
   - Bonded reconnect and BondLost recovery are in tree; keep watching C3
     regressions. CP reverse connect order and Create Connection Cancel with a
     live link still need hardware (Phase 1 C4; Mac bluetoothd state).
   - Central HOGP host example (`hogp` / #29) is in tree; remaining D1 work is
     peer-limited evidence, not a missing host.
3. **Standard test evidence.**
   - 2M corroboration (X1b); mainstream peers request it.
   - DTM and `ch585-rf-basic` (X5), the entry point for any air-interface
     claim in X8.
4. **Service evolution.**
   - Service Changed (0x2A05) before a firmware update changes services under
     a retained bond; the current workaround changes the advertised identity.
   - OTA: X6c is deferred on the secure-carrier size boundary; no protocol
     work unblocks it.
5. **Structural / optional.**
   - L0 library extraction: prerequisite for X8 and a second chip.
   - Coded PHY (BLOCKED on instruments), periodic advertising /
     `SYNC_ADV`/`SYNC_SCAN`, PAwR, ISO/LE Audio, direction finding, LE Power
     Control and connection subrating: optional, add on product demand.

Two evidence tracks stay first-class and are not demoted by this queue:
independent phone acceptance and reliable sniffer evidence (sections below).
Multi-connection is not a compliance requirement; a single-link peripheral is
complete. X3's value is the central/HOGP use case, not conformance.

## Phase 1 milestone: central HOGP closed loop (confirmed 2026-11-24)

**Status (2026-11-25):** controller / central HOGP **code landed in PR #35**;
milestone **open**. Merge ≠ gate closure.

- **PASS** (archived evidence): B1, B2, C2, C3, A3; A1 initiator policy 1 on
  hardware; A2 offline ledger fixture.
- **OPEN:** C1; D1 parameter-request clause; C4 hardware; A1 Filter_Duplicates
  hardware row; A2 hardware streaming.
- Local scoreboard (not in git):
  `local-docs/results/phase1-status-20261125.md`.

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

## Issue #9 audit follow-ups (2026-11-14)

- [x] **A1 — async RX/TX DMA lifetime.** `rx_basic` (and the TX fast path) keep
  a raw DMA pointer after returning. Implemented on `ch585-a1-dma-lifetime` as
  `unsafe` + completion-contract variant (spec:
  `local-docs/research/ch585-a1-dma-lifetime-spec.md`): TX force-stops the LLE
  on timeout before returning, RX force-stops a still-armed window, waits for
  the LLE to report idle, and fails closed with `Error::Busy` before
  re-pointing, and every call site carries the contract. Offline: 201 lib tests
  per chip feature, host fixtures 7/1/1, 12 examples build. Hardware on the
  final images: P2 PASS (`adv=1053/1053`, restore scan), P3 PASS, P4/S2
  wipe/pair/reconnect PASS (`pairs_complete=1 save_ok=1`,
  `load_result=1 records_loaded=1`), C1 PASS on the same-image recheck (the
  first C1 run lost one CONNECT_IND and then hit a supervision timeout with
  unchanged timing counters, and is filed as RF loss, not a regression). The
  ownership-token variant stays the follow-up for X3/X5 or an interrupt-driven
  RX. Review follow-up: the TX contract now separates `Late` (no transfer
  started) from stop-before-return, and the RX arm path commits `rx_armed` only
  after `RXBUFPTR` names the buffer (P2/P3/C1 rerun on the final images).
- [x] **B2 — pending security work has no connection epoch.** A queued LTK reply
  survived disconnect and was returned for the next connection with handle 1.
  `SoftRunner` now stores both requests with the bridge epoch and drops them on
  disconnect/reset; a repeated Enable Encryption is no longer blocked by a stale
  entry.
- [x] **B3 — Instant boundaries.** `validate_instant` now treats only a modulo
  distance of at least `0x7fff` as past; distance zero is legal (§5.1.1) and is
  applied by the receiving event in both roles: the channel map updates CSA and
  the stored map, a connection update applies interval/latency/timeout only
  (WinOffset/WinSize do not apply) and keeps the packet as the new anchor.
  Tests: `instant_distance_32767_is_past_and_zero_is_legal`,
  `same_instant_update_uses_the_packet_as_anchor`,
  `same_instant_channel_map_applies_now` and the central-role
  `past_instant_is_rejected_but_same_instant_applies`.
- [x] **B4 — CRC-failed packet vs establishment/supervision.** Core §4.5 lets any
  received data-channel packet establish the link (and §4.5.5 uses the first
  received packet as the Peripheral anchor) even on a CRC error, while payload
  acceptance and supervision refresh need a valid packet. Both roles now
  follow that: `CentralConnection::on_rx` and
  `PeripheralConnection::on_rx_anchor_crc` establish on any AA match without
  refreshing supervision, and only a valid packet moves the supervision base.
  Tests: `crc_error_establishes_without_refreshing_supervision`,
  `crc_error_after_the_establishment_deadline_is_rejected`,
  `crc_error_first_packet_sets_the_anchor_without_refreshing_supervision`,
  `crc_error_does_not_move_an_existing_anchor`. CRC-error packets keep the
  header Length for anchor estimation and get a response (retransmit or Empty)
  exactly once; two consecutive CRC errors close the event (§4.5.1/§4.5.6),
  and the next RX window is recomputed after a successful response. Offline
  review R1/R2 PASS. The example-level CRC-only lifecycle fixture (including
  `bridge.connected` backpressure) is the first X3.2a deliverable.
  Current-tree hardware (2026-11-17): P3 (`e6d88ba9…`, 6 clean client rounds
  incl. `x3-n1-p3-repro1..5`), C1 (`3f3fae94…`), GATT reconnect
  (`105a6e9e…`) and fresh pairing (`7ade1071…`) pass with clean RF counters
  (`tx_late=0` on P3/C1). One P3 round (`x3-n1-p3b`) failed to finish
  (stage 2, runtime 0) and is retained as an unexplained observation. CRC-first
  establishment and the two-CRC-error event close are not yet fixed-point
  tested on air. HID encrypted reports were verified on 2026-11-22
  (`local-docs/results/x6b-boot-manager-20261122.md` §4).
- [x] **B5 — supervision timer at connection-update instants.** The timer now
  restarts at the instant's transmit window (`next_event`), but a deadline that
  was already reached before the instant is not extended by the new timeout;
  a deadline that falls between the instant and the offset window resets at the
  window instead of expiring during the wait. Tests:
  `update_instant_restarts_supervision_at_the_new_anchor`,
  `update_instant_cannot_extend_a_deadline_reached_while_waiting`,
  `update_window_resets_a_deadline_that_falls_before_the_window` (both roles).
  Current-tree P3/C1/reconnect/fresh-pair rounds pass, but none exercised a
  connection-update instant across the old deadline; air fixed-point evidence
  for the instant boundary is still pending.
- [ ] **B6 — scan/filter policy application.** Policy 0 now applies
  Filter_Duplicates by device address (§4.4.3.5: a changed payload from the
  same address is still a duplicate) and ignores directed advertising not
  addressed to this scanner (§4.3.3). The duplicate window spans the Scanning
  state and survives a Filter_Duplicates change; it is held in a four-entry
  round-robin cache with one slot per distinct device, so eviction is an
  implementation limit, not a window reset. Policy 1 applies the Filter Accept List and locks the list while
  scanning; scan policies 2–3 return `0x12` because Extended Scanner Filter
  Policies (feature bit 7) is not advertised. With resolution enabled,
  network-mode identity advertisements are rejected (§4.7); TargetA is
  resolved with the record paired with a listed AdvA, and an unlisted
  public/identity AdvA falls back to the global local IRK. Initiator policy 1 already
  matches the accept list and ignores Peer_Address (PR #35; Phase 1 A1
  policy-1 hardware row); initiator policies 2–3 still return `0x12` (S4b).

  Hardware evidence (2026-12-10, CH585 `ch585-central` scan-a1 images with a
  CH573 `ch573-adv` source, `local-docs/results/ch585-scan-filter-20261210/`):
  policy 1 with the CH573 address in the Filter Accept List delivered 372
  reports with Filter_Duplicates off and 1 report with it on (1417 pushes
  filtered by policy or duplicates); the same policy with an accept list
  without that address delivered 0 reports (1282 pushes filtered). Filters
  ran in the controller report path; `HOST_STATS[3]/[4]` and `STATS[58]/[60]`
  read back as expected. The 2026-12-11 round
  (`local-docs/results/ch585-scan-filter-20261211/`) added a CH573
  `ADV_DIRECT_IND` emitter: the Host decoded 335 directed reports with a
  matching TargetA and 0 with a wrong one (event type `0x01`; no sniffer
  capture). A policy-1 two-window run recorded one report in each 5 s window
  after stop/re-enable, and the current-library dedup run recorded 1
  delivered / 1747 rejected pushes (generic count). Policy 0 repeated
  suppression remains unproven on the bench: repeated reports are consistent
  with four-slot cache eviction in the office RF environment (140 `wch573`
  name matches in 10 s), but eviction was not directly traced; only
  second-device name matches (`HOST_STATS[14]=47`, saved tail read) and
  generic reject counts were observed. Name matches are not unique device
  counts. Tests: `filter_duplicates_suppresses_by_device_address`,
  `filter_duplicates_retains_the_window_across_a_mode_change`,
  `network_mode_identity_advertisement_is_not_reported`,
  `directed_target_uses_the_record_paired_with_the_advertiser`,
  `scan_filter_policy_one_uses_the_accept_list`,
  `directed_adv_is_reported_only_when_targeted`,
  `directed_adv_rpa_target_needs_local_resolution`,
  `scan_filter_policies_zero_and_one_are_accepted`,
  `create_connection_rejects_invalid_parameters`,
  `initiator_policy_one_uses_the_accept_list`.
- [ ] **B6b — initiator with resolved identity addresses.** With address
  resolution enabled, advertising reports use Address_Type 0x02/0x03
  (§7.7.65.2), but LE Create Connection accepts only Peer_Address_Type 0x00/0x01
  and the examples' initiator matches AdvA raw. A Host that resolves a peer and
  then connects cannot use the reported identity address; the path needs
  initiator-side identity matching (resolve AdvA, compare the identity, keep
  the on-air address for CONNECT_IND) and a decision on 0x02/0x03 handling.
  No current example enables resolution, so this is latent.
- [x] **B7 — HCI state restrictions.** Set Random Address now returns Command
  Disallowed while advertising, scanning or initiating (§7.8.4), and Set Scan
  Parameters while scanning (§7.8.10). Test:
  `scan_state_rejects_address_and_scan_parameter_changes` (and
  `random_address_is_rejected_while_initiating`).
- [x] **B8 — Own address selection per procedure.** `SoftRunner::initiator_addr`
  selects the initiator address from the request's Own_Address_Type, not from
  advertising state, and a random own address without an initialized random
  address returns Command Disallowed (§7.8.12). `finish_reset` restores the
  public BD_ADDR too. Tests:
  `public_own_address_survives_reset_and_selects_initiator_addr`,
  `random_own_address_requires_an_initialized_random_address`.
- [x] **B9 — HCI command-response contracts.** Create Connection Cancel without a
  pending initiation now returns Command Complete/Command Disallowed (§7.8.13);
  Host Number Of Completed Packets validates its handle list (malformed →
  Command Complete/Invalid Parameters) and generates no event for unknown
  handles (§7.3.40). Tests: `cancel_without_pending_is_command_complete`,
  `completed_packets_ignores_unknown_connection`.

B3/B7/B8/B9 are offline-verified on `ch585-b3-b9-hci-correctness` (210 lib
tests per chip feature, `tests/{secure,trouble,hid}-host`) and built into all
12 examples. Hardware on freshly rebuilt images: P3 PASS (`cae2eb91…`), C1
PASS (`5d004331…`, re-run against merged ch5xx-hal main after the HCI review
fix; the earlier `e889b449…` predates it) and P4 PASS after the late-TX fix
below (`85fc661a…`, `tx_late=0`, no retries, GATT cycle counters complete).
- [x] **B10 — Host→Controller queue has no enqueue epoch.** A Host command still
  in the one-slot `HOST_TO_CONTROLLER` channel when the link drops is parsed
  after reconnect and attributed to the new connection (`pending_input` reads
  the epoch on dequeue). `c40c008` stamped the packet at enqueue, but adding a
  field to `Packet` broke first pairing on hardware, so it was removed. Fixed
  without growing `Packet`: the channel item is `HostPacket { packet, scope }`,
  `Transport::write` binds `LinkKey { slot, generation }` at the producer, and
  the consumer never re-stamps. Stale ACL data is dropped; stale
  connection-scoped commands (0x0406/0x2019/0x201a/0x201b/0x2022) are answered
  with the correct response shape (`0x02`) instead of being applied. Tests:
  `stale_ltk_reply_is_answered_not_applied_after_handle_reuse`,
  `stale_disconnect_and_set_data_length_keep_their_response_shape`. Stale
  0x201a/0x201b replies now echo the handle as §4.5 requires.
  Hardware fresh pairing on the current tree PASS (`7ade1071…`,
  `secure,accept-control` opt-z+ICF, 2026-11-17): both sides cleared
  (`load_result=0`, phone unpair verified), `pairs_complete=1`, `save_ok=1`,
  six handshake counters = 1, encrypted TX/RX = 9/15, MIC/errors = 0
  (`local-docs/results/x3-n1-pair-20261117`). This is the fresh-pairing
  regression, not a fixed-point test of stale epoch injection.
- [x] **Peripheral Host connection report skipped after a late first response.**
  Found while validating the batch above. Both secure peripheral examples
  (`ch585-trouble-gatt`, `ch585-hid-keyboard`) reported LE Connection Complete
  only when the *first* received PDU's response was transmitted inside its
  window. When that TX returned `Late`, `on_rx_anchor` had already set
  `established`, so the report was never sent: the Host stayed in advertising,
  every ACL PDU was refused for backpressure, and the peer reached supervision
  timeout with no HCI error logged. Both now call one `report_connection`
  helper whenever `bridge.is_connected()` is false — after a successful
  response and also on the `Late` path, before any ACL data reaches the Host.
  Offline: `tests/trouble-host`; hardware: P4 trouble-gatt (Host connected and
  completed the GATT cycle).
- [x] **Peripheral late TX under live Host traffic (X1 DLE regression).**
  Introduced by the X1 DLE work, not by A1: bisect with three images shows
  `cd9a186` (11-12) `tx_late=0`, `b2db898` (pre-A1) `tx_late=35`, and the
  same pre-A1 image plus probes reproduces it. Two paths moved from
  `.highcode`-backed work into flash inside the peer's response window:
  `queue_next_host_fragment` (1124 B, queueing measured up to 103 us) and the
  LL_LENGTH_REQ handling (`ControlState::on_pdu` 52 us + `apply_data_length`
  55 us; the first request consumed 86 us and entered TX at 119 us against the
  120 us start deadline). Fixes: `.highcode` on `queue_next_host_fragment`,
  `apply_data_length`, and `ControlState::on_pdu`; control procedures without
  an Instant (0x08/0x09/0x0c/0x14/0x15) deferred to the post-event idle gap
  (`DeferredControl` / `service_control`, guarded so it never displaces a
  reply the encryption procedure or `service_dle` owns) because their reply
  may leave one event later. Result 35 -> 3 -> 1 -> 0.
  The review round showed how marginal the cold path was: a helper extraction
  rerolled code placement and the first LL_FEATURE_REQ then entered TX at
  95 us (late again), which is why the deferral now covers all Instant-free
  control procedures rather than DLE alone.
  Hardware: P4 `85fc661a…` PASS (`tx_late=0`, 61/61 data, no retries) and HID
  secure `6360c65b…` PASS. Evidence:
  `local-docs/results/diag-p4-*`, `review-p4-*`, `diag-hid-deferred`,
  `review-hid-*`.
  `max_host_poll_us≈1.2…2.16 ms` sits near the 2 ms poll guard on HID while
  its overrun counter stays 0-1 (the guard measures the gap, the counter
  counts an actual reserved-RX collision).
- [ ] **TX timeout quiescence / hardware ownership single-instance audit** and
  the advertising `advDelay` distribution check — need evidence first.

A2 (TX frame extent) and B1 (lifecycle slot reserve) are fixed in PR #10. B2,
the store hardening and the bond-identity/CCCD work below are fixed on the
`ch585-bond-session-correctness` branch.

## Resolved: safe pre-flash stop

- [x] **Single-session preflight (`tools/ch5xx-preflight`).** Standalone
  `probe-rs read` resumes all cores, so the old separate stop/idle reads could
  rearm RF. The helper halts once, performs engine shutdown, requires two zero
  CMD acknowledgements, then verifies the download and starts the image; any
  nonzero/missing acknowledgement refuses the download. Test and recovery
  flashes use it. Built against the pinned sibling probe-rs checkout because the
  published 0.32.0 target list predates CH585.
- [x] **Re-validated on hardware:** smoke flash/start/discovery, then two clean
  three-cycle macOS P4 acceptance runs (three connections, fifteen reads,
  thirty-nine writes, thirty notifications, zero missed/retry/supervision/bridge
  errors, smoke recovery). The earlier refusal and direct-flash phone window
  remain archived as separate attempts.
- [ ] **Supervision-timeout recovery is still untested.** The Mac central never
  withholds LL acknowledgements, so the planned phone walk-away/disconnect case
  remains open.

## Priority: independent phone acceptance

- [x] **First manual Android check (2026-11-10):** the user reports all five
  requested operations succeeded in a directly flashed 360-second window. Board
  counters show four accepted connections/disconnects, six reads, five writes,
  five queued notifications, `0xAAAAAAAA` final value and no Host/RF error.
- [x] **First manual iPhone check (2026-11-10):** the user separately reports a
  successful iOS attempt. It shares the same window's counters, so attribution
  rests on the user's UI observations rather than captured peer evidence.
- [x] **Multi-round acceptance via controlled Mac central (2026-11-10).** By
  project decision, repeated rounds use the scripted Mac client instead of
  repeated manual phone operation. Two clean three-cycle runs passed every
  read/write/notification/unsubscribe/disconnect/reconnect step with zero missed
  events or retries. This does not replace the separate one-round platform smoke
  checks above.
- [ ] **Optional deeper per-platform rounds:** if a platform-specific defect is
  suspected, repeat three isolated phone rounds with ten notifications each and
  no competing central. Not required by the current Mac-centered acceptance plan.
- [ ] **Classify any phone connection/discovery failure from evidence.** An
  uncontrolled phone attempt saw services but did not complete the intended
  workflow. This is neither acceptance nor proof of interference. Retain the
  phone operation log and platform separately from peer-address attribution;
  distinguish LL ACK/control stalls, missing ATT responses and UI symptoms.

Acceptance requires the phone's received values, not just Host notification
queue counters or a connected UI. Use a dedicated 360-second firmware window;
never use the automated Mac runner as a phone launcher. No runtime probe access;
collect after the complete finite budget plus margin, then restore smoke and
confirm exact-name discovery. A capture failure must not erase an independent
functional result or shorten the safe wait.

## Priority: reliable sniffer evidence

- [ ] **Whole-run connection following remains intermittent.** One three-cycle
  run captured all three valid CONNECTs, both data directions and ATT/notification
  sequences. A later three-cycle run captured only two complete links. Two newer
  five-cycle runs passed GATT but captured zero target CONNECTs, or one CRC-valid
  CONNECT with no data, respectively. Name-follow with scan-response following
  is an experimental comparison, not a proven repair.
- [ ] **Orderly sniffer shutdown is not consistently established.** Some runs
  exit cleanly on SIGINT; others require TERM/KILL. Keep bounded cleanup and
  report forced shutdown as unclean, even when the firmware/client passes.

Acceptance: for every requested connection in a controlled run, record a
CRC-valid target CONNECT, bidirectional CRC-valid data, the actual ATT exchange
and received notification sequence; stop cleanly within the SIGINT budget.
Startup/configuration logs alone are not proof of following. Do not weaken
capture checks, trim malformed PCAP tails, or blindly repeat until a pass.

## P5 service expansion gaps

- [x] **Device Information + UART echo v1:** standard DIS reads and a Nordic
  UART-style write/notify echo run in the Host/application layer. Native fixture
  and a three-cycle macOS run pass.
- [x] **ATT MTU negotiation and long data (2026-11-13).** The 60 s secure
  image now negotiates MTU 124 (128-byte packet pool), answers a 200-byte read
  with Read + Read Blob and a 200-byte write with Prepare/Execute; the Android
  app read back the identical pattern and the air opcode counters prove both
  paths. The same round exercised notification-queue pressure (12 attempts, 7
  queued, 5 queue-full). Evidence:
  `local-docs/results/x4-att-5-rx31/`, summary in
  [X4 results](local-docs/research/ch585-x4-att-results.md).
- [x] **Encrypted PDUs above the legacy 27 octets (2026-11-13).** An Android
  Central without DLE sent 28-octet encrypted data PDUs (24 plaintext + MIC);
  the LL refused them at four hardcoded 27-byte limits and, because the refusal
  happened before any TX, never acknowledged them. The peer retransmitted until
  the 5 s supervision timeout killed the link. The ceiling is now
  `ll::enc::MAX_ENCRYPTED` (27 plaintext + MIC) everywhere, and a refused PDU
  is recorded in `SEC_DIAG[63]`; the X4 runner fails on any such sample.
  Evidence: `local-docs/results/x4-att-3-badpdu/` (`0x001c1201` = header
  `0x12`, length 28), `x4-att-4-rx31/`, `x4-att-5-rx31/`.
- [ ] **X1 acceptance: CSA #2 and bidirectional DLE (implementation 2026-11-13).**
  The controller negotiates CSA #2 from the ADV/CONNECT_IND ChSel bits (Core
  sample vectors in unit tests). DLE advertises 251-octet buffers from startup,
  segments every Host ACL packet at the negotiated on-air size, keeps the HCI
  tag only on the final fragment, and scales receive windows with
  `rx_complete_allowance_us()`. `LL_LENGTH_*` octets are payload octets, so the
  controller advertises 247 under its 251-octet air ceiling and accepts the
  peer's payload plus MIC; effective limits stay 27 TX / 31 RX until the peer
  answers, then min(local, peer). Offline: 168 library tests, both Host
  fixtures, all examples build. Hardware (`att --require-dle`): algorithm 2
  with both ChSel bits, effective TX 251 / RX 132, 132-octet PDUs both ways,
  App `att_mtu_long_burst_ok`, no refused PDU. Regressions after the change:
  S2 fresh-bond `encrypted_read_write_ok`, X4b payload and app rounds green.
  Still to record: a keyed capture of `LL_LENGTH_REQ/RSP` (they are encrypted
  after `START_ENC_RSP`). 2M/Coded stay unadvertised in that build.
- [ ] **X1b: 2M/Coded PHY (2M peripheral subset, 2026-11-19).** `--features
  secure,x1b-2m` sets the LE 2M feature bit and runs
  `LL_PHY_REQ`/`RSP`/`UPDATE_IND` on one peripheral link. Both initiators passed
  N=1 on hardware (`x1b-2m-att-20261119f`, `x1b-2m-peer-20261119d`): LE Read PHY
  2/2, encrypted ATT MTU 124 reads/writes/notifications at 2M, `bad_crc=0`,
  `supervision=0`. Still open: 1M-only peer fallback (offline only), Coded PHY
  (request path and air timing), and Central-side PHY, so `pp`/`cp` builds keep
  both bits clear. Evidence and boundaries:
  `local-docs/results/x1b-2m-20261119.md`.
- [ ] **Burst drops are silent by design.** `try_notify_raw` returns
  `OutOfMemory` when the 8-deep notification queue is full; the X4 fixture
  counts it and moves on rather than waiting or retrying. This proves the
  pressure path but is not a flow-control policy; a profile needing lossless
  notification must add credit/backpressure semantics at the application layer.
- [ ] **Long writes depend on the peer's queued-write implementation.** The
  Android result relies on AOSP splitting a `WRITE_TYPE_DEFAULT` value larger
  than MTU-3 into Prepare/Execute writes. Other stacks may truncate or fail
  instead; the acceptance evidence is for CPH2411/AOSP only.
- [ ] **UART flow and throughput stress:** bursts beyond the Host credit window,
  backpressure with large payloads, and sustained bidirectional throughput are
  not tested. The current echo accepts at most 20 bytes per write at MTU 23.
- [ ] **Certain phone models: BLE link stability (2026-11-10):** some Android
  models lose bursts of peripheral PDUs and can drop the link. The visible
  symptom is the UART echo test: writing `hello` or UTF-8 "中文" to `6E400002`
  with TX notifications enabled disconnects on the affected phones. An
  address-followed sniffer capture reproduced it on two Android links (30 ms
  interval, 5 s supervision): the firmware accepted each write and queued the
  echo, but the Android central never acknowledged the echo notification at LL
  level (its NESN never changed) and stopped sending new packets. The
  peripheral retransmitted the identical, well-formed notification PDU (~165
  times over 4.95 s) until supervision timeout. The short Write Response was
  acknowledged; only the longer UART notification was not. The two iPhone links
  in that window performed discovery only, so OS specificity is not proven. The
  same echo passes on macOS and in the native fixture. Evidence:
  `local-docs/research/experiments/ch585-p5-android-capture-3/`.

  Follow-up (2026-11-10): the failing links all settled at 30 ms while the
  working CPH2411 used 48.75 ms, so a test feature was added to request a fixed
  interval over L2CAP (`conn-params-30`/`conn-params-48`, not in default
  builds). CPH2411 accepted the 30 ms request, and ten writes at 30 ms all
  echoed with zero retries; **the interval hypothesis is rejected**. At the
  same RSSI (-51 dBm) the failing phones lose bursts of eight to twelve
  peripheral PDUs even during discovery, while CPH2411 loses none, so the
  remaining question is the failing controllers' receive behavior and
  controller-to-host delivery. An HCI snoop bugreport for the failing PJZ110
  was generated on-device (file under
  `/data/user_de/0/com.android.shell/files/bugreports/`) but not yet pulled.
  Next: pull it, and capture a failing phone on the sniffer together with the
  enhanced probe (phone-side RSSI, repeated writes). Do not treat this as a
  firmware defect or an accepted phone behavior until one of those runs
  explains it. Evidence: `local-docs/research/experiments/ch585-app-conn30-*/`.

## Sustained radio/Host reliability

- [ ] **P4 sustained connection and long-run traffic:** short five-cycle runs do
  not establish multi-minute stability. Validate a finite long-run image with
  measured client hold/traffic duration, firmware timing, supervision/late/error
  counters, reconnect and safe recovery. Building a 360-second image is not
  on-device long-run acceptance.
- [ ] **P3 historical 120-second joint failure:** the Mac hold completed, but
  firmware duration and a later extra connection failed acceptance. Clock and
  RX fixes need a new controlled long-hold regression; they do not change the
  historical failure to a pass.
- [ ] **Historical phone LL-control/ACK stalls:** the earlier P3 mixed-platform
  window included repeated feature-control exchanges and supervision timeouts.
  Recheck only if reproduced in an isolated current-image window; do not assign
  captured peer addresses to a phone OS by operation order or assume GATT alone
  explains the symptom.

## Timing, resources and observability

- [ ] **Calibrated air timing/compliance:** nominal 62.4 MHz HSE/PLL conversion
  fixes the RC-reference scaling error, but does not calibrate oscillator error,
  RF-start latency or 150 us IFS. CPU RX_DONE/command timestamps and sniffer packet
  deltas are not a calibrated compliance result. Retain current deadline and
  SCA limits; do not fit arbitrary delays/ppm just to pass.
- [ ] **Host scheduling bounds and stack headroom:** the observed maximum poll
  of 987 us is not a WCET proof. The 2 ms guard cannot preempt `Future::poll`.
  Measure runtime stack high-water and loaded-path poll/prepare overruns before
  claiming robust scheduling/resource margin.
- [ ] **Physical-run queue/credit diagnostics:** native fixtures cover real
  five-slot credit recycling, backpressure, disconnect and stale-tag isolation.
  Add bounded queue high-water/credit-ledger observations for physical stress
  runs; current packet/Host counters do not provide these metrics.

## Reproducible builds and regression coverage

- [ ] **Sibling checkout provenance:** P4 requires the documented local Trouble
  revision (bt-hci 0.11) and executable lockfile. Document/reproduce matching HAL
  and Trouble checkouts on a fresh machine; the same registry version name is
  not a compatible substitute. Do not silently resolve new dependencies.
- [ ] **Original V208 example locked-build drift:** its sibling HAL metadata
  changed a metapac path dependency to a pinned Git source. An isolated adjusted
  copy built successfully, but the original example's locked build remains an
  unresolved reproducibility gap. Repair and validate deliberately, without
  unrelated lockfile regeneration or claiming the original command passed.

## C1 central gaps

- [ ] **Repeated but short rounds:** two macOS and three Android positive runs
  (three cycles each) passed, but this is not multi-minute stability. Longer
  holds and repeated phone rounds keep late/retry/supervision counters under
  observation.
- [ ] **Unexplained short-run freeze (2026-11-11):** one 25-second Mac run
  stopped updating firmware counters after the connection phase while the Mac
  logged three GATT cycles. Not reproduced in five later runs. A panic-location
  recorder now writes `STATS[63]`/`STATS[59]`; no diagnosis exists yet.
- [ ] **On-air supervision timeout:** the `peer-vanish` phase (adapter off,
  first ATT read held) ended through an Android `LL_TERMINATE_IND`
  (`remote_term=1`, `supervision=0`). No controlled peer goes silent without
  terminating, so supervision expiry is covered only by unit tests. Record the
  mechanism rather than relabelling the result.
- [ ] **Test-only link constants:** AA `0x12345678` and CRCInit `0x00555555` are
  fixed for the test sources. Production operation needs a real access-address
  and CRC policy, not a claim that this configuration is interoperable.
- [ ] **Android CCCD requirement:** `BluetoothGattServer` does not synthesize
  `0x2902` for a NOTIFY characteristic; the test source publishes it. Verify
  any future Android-based acceptance source does the same instead of treating
  the first failure as a controller defect.

## Security gaps (S2/S3)

- [ ] **iOS round never started (backlogged 2026-11-12 by project decision).**
  No iOS client exists in this repository and none was ever installed on the
  phone; the devicectl entry `mono@iphone` is a Mac development registration,
  not a bond. The intended client is the nRF Connect install already used for
  the P5 manual checks. Requires, on a live iPhone: Just Works pairing
  (system dialog), `dumpsys`-equivalent bond evidence or app-level bond state,
  an encrypted read/write, and a capture with no plaintext ATT. Do not claim
  cross-platform LESC support until this closes.
- [ ] **Android evidence is one green run.** Run53 (2026-11-12) is the only
  clean end-to-end record: bonded, encrypted read/write with every ATT status
  0, `SECURE_STATS` encryption counters, and a capture with ciphertext after
  `START_ENC_RSP`. It does not establish repeatability across boots, per-model
  behaviour, MTU above 23, or an encrypted notification path.
- [x] **Bond store (S3, 2026-11-12).** Two DataFlash pages, 24-byte header with
  payload/header CRC32 and a wrap-safe sequence, a zero-length tombstone for
  deletion, and the whole engine sequence in `.highcode` RAM with interrupts
  masked. The address is now fixed (`C1:FF:EE:00:00:16`) so a peer can find the
  key it stored on an earlier boot. Hardware evidence: probe reset and a real
  USB unplug/replug reconnect encrypted with `pairs_complete=0` and
  `save_attempts=0`; deletion produced `LL_REJECT_IND(0x06)` with
  `start_req=0`, then a fresh pairing wrote a new record; a truncated save left
  the older copy valid and the reboot loaded it (`winner_seq` unchanged). See
  [S3 results](local-docs/research/ch585-s3-results.md).
- [ ] **Air capture of the post-delete rejection.** Android re-pairs within the
  same app run after the peripheral rejects the stale key (`BONDED→BONDING→
  BONDED`), so the sniffer's first followed link shows the new pairing, not the
  `REJECT_IND`. The rejection is proven by firmware counters
  (`last_error=0x06`, `start_req=0`) and the phone's ATT 0x85, not on air.
- [ ] **Multi-bond and resolving list.** The store holds up to four records per
  slot and keeps the IRK field, but only one peer, one record and no RPA
  resolution were exercised on hardware. Capacity and IRK round-trip are
  host-tested only. A full table also has no admission policy: Trouble's
  `add_bond` returns `OutOfMemory` before `PairingComplete`, so a fifth peer
  fails at DHKeyCheck until a slot is freed. Define eviction/admission before
  insertion rather than evicting a trusted peer on an arbitrary attempt.
- [ ] **Bond records are keyed only by the peer identity.** A record stores the
  peer identity and IRK but not the local advertised identity, and DataFlash
  survives reflashes. A record written by an image that advertised a different
  address (the secure build once rotated the low octet from entropy) is loaded
  and offered to the same phone, so a fresh pairing fails at DHKeyCheck
  (`SMP_DHKEY_CHK_FAIL`, phone reports `BOND_REJECTED`) until the store is
  wiped. Observed 2026-11-14: the `...16` image loaded a record left by an
  earlier rotating-address boot (`records_loaded=1`), and `--mode wipe` cleared
  it (`load_result=0`, both slots `0xFFFFFFFF`) before a clean pairing
  (`pairs_complete=1`, `save_ok=1`). Test images sharing one board and one
  phone hit this repeatedly; wipe before a fresh-pair round and decide whether
  records should carry the local identity.
- [ ] **Bond write scheduling and durability policy.** A save takes ~22 ms; the
  deferral guard is `max(observed + 2 ms, 8 ms)`, so at intervals <= 24 ms
  nothing is persisted while connected (only on disconnect), and `WIPE`'s
  ~35 ms erase raises the guard for the rest of the boot. A cap at
  `interval/2` cannot make a 22 ms synchronous flash operation fit a 7.5 ms
  budget; the policy needs an explicit scheduling/durability decision.
- [x] **Store hardening from the S3 review.** `erase_all()` writes a tombstone
  before erasing and keeps the tombstone page until the old page is gone;
  `save()` seeds the sequence from slot headers when `load()` never ran;
  `load()` streams the payload CRC through a bounded scratch and keeps trying
  the other slot after one read error; `save()` reads the whole payload back.
  Covered by the mock flash's read-failure and payload-corruption injection.
- [x] **Bonded CCCD persistence.** Both secure examples now keep the raw
  `ClientAttTable` per peer in a second dual-copy store
  (`0x7C00`/`0x7D00`), keyed by the resolved peer identity and the local
  identity that wrote it, and apply it right after `with_attribute_server`
  (Core 5.4 Vol 3 Part G §3.3.3.3). A bonded peer resumes its subscriptions
  across a reboot without writing the CCCD again. Snapshots happen after an
  accepted CCCD write and on disconnect; the disconnect snapshot never creates
  a first record, so a peer that never subscribed costs no flash write. `DEL!`
  and `WIPE` clear both stores. The restore read-back proves the stored bytes
  landed on the same handles, not that those handles still host the same
  characteristics; see the GATT database fingerprint item below.
- [ ] **GATT database fingerprint for client ATT records.** Restore compares
  the read-back table byte for byte. A layout change that moves or resizes a
  CCCD, or changes a subscription value, is detected and rolled back, but a
  build that keeps the same handles and values under different characteristic
  UUIDs is byte-identical and can enable a notification through a handle that
  now belongs to another characteristic. Store the Core GATT database hash
  (`AttributeTable::hash()`: AES-CMAC over declaration handles and UUIDs) next
  to each client ATT record, bump the client ATT payload format, and refuse a
  record whose hash differs before `set_client_att_table` applies anything.
  Needs a hardware round: firmware layout change plus same-handle CCCD rename.
- [ ] **Shared bond-store and session module (after #7).** `bond.rs` in
  `examples/ch585-hid-keyboard` is a copy of the S3 example's file, and its
  `host.rs`/`main.rs` duplicate the secure session and control-characteristic
  handling. The unauthenticated `DEL!/WIPE/FALT` exposure, the delete/wipe race
  and the CCM ordering guard therefore each have two copies to fix. Extract the
  bond store (and ideally the session pump) once both examples' acceptance is
  stable; keep the per-example policy out of the shared layer.
- [ ] **Bond record security at rest.** The LTK is stored in plain DataFlash;
  SWD/probe reads it. Acceptable for bring-up, not claimed as tamper-resistant
  (security spec §2).

## X4b HID (encrypted-link keyboard)

- [x] **Android system-HID round executed (2026-11-12).** With the 360 s
  image, the pair helper plus the system HID host produced `reports_sent=354`,
  `subscription_edges=1`, `HOST security=3`, `SECURE active=1` and a
  `wch585-hid` keyboard in `dumpsys input` (`local-docs/results/x4b-android-1/`).
  Human-visible typing was not observed; the helper app's own summary is
  `timeout` because it targets the P5 vendor service.
- [x] **App-level HID recognition on Android (2026-11-12).** The helper app's
  `hid` mode discovers `0x1812` (8 characteristics, two `0x2A4D` reports),
  records the platform gate (`SecurityException: Need BLUETOOTH PRIVILEGED
  permission` on the first read) and then observes the OS input device
  (`input_device`: sources `0x101`, keyboard type 2) in `InputManager` and
  `dumpsys input` (`local-docs/results/x4b-android-5/`). Driven by
  `tools/android_hid_run.py --expect app`.
- [ ] **Stock Android blocks third-party HID-service GATT access.** Unprivileged
  clients cannot read or subscribe to `0x1812`; byte-level HOGP assertions must
  come from the system HID host (or a privileged/system app). Recorded, not
  worked around.
- [x] **A bonded Android host with a cached layout does not resubscribe.** After
  a first discovery, the system HID host keeps the cached service layout and
  never writes the report CCCD again, so a same-bond run showed
  `subscription_edges=0`. The firmware now restores the stored client ATT table
  itself, so reports flow without a new CCCD write; `android_hid_run.py
  --expect restored` gates that phase on `CATT_STATS.restore_ok` plus sent
  reports (hardware PASS 2026-11-22: `restore_ok=1`, 58 reports).
- [ ] **The Android HID host needs an explicit connect trigger.** A bonded peer
  gets no background connection after a reboot, and an adapter cycle did not
  bring the HID host back. Tapping the paired keyboard in Bluetooth Settings
  is deterministic; the runner automates it with `--settings-connect`
  (`uiautomator` bounds, ROM-localised labels avoided).
- [x] **Bond store is keyed by peer address only.** Reusing the store from an
  image with a different local identity made SMP fail: the phone had no bond
  for the new address while the Host still returned the old LTK. The bond and
  client ATT payloads now start with the local identity; a foreign record is
  ignored (`load_result=foreign`) and left in place rather than erased.
- [ ] **LESC key agreement can starve the RF pump past the peer's supervision
  timeout (2026-11-14).** On the macOS gate run the firmware answered the
  protected CCCD write with Insufficient Encryption (0x0F) after 3.8 s; the
  client then saw the link die with "connection has timed out unexpectedly".
  Firmware: `supervision=1`, `host_poll_overrun=2`, `max_host_poll_us=1222635`,
  `missed=5`, and `Host security=0` because the 10 s Security Request had not
  fired yet (`local-docs/results/x4b-macos-review2-20261114/`). The 1.22 s
  block is the documented non-preemptible LESC key agreement; the pump cannot
  transmit while it runs, so a peer that starts pairing right after a 0x0F can
  drop the link even though the example steps over its own missed events.
  A repeat with the first protected access held past the 10 s Security Request
  recorded SMP `PairingRequest`/`PairingResponse`/`PairingFailed` with one
  1.22 s poll and `supervision=0` (`x4b-macos-review3-20261114`), so the
  failure depends on when the peer's pairing lands relative to the connection
  events. Android's pairing survived the same build. Fix direction: move key
  agreement off the pump's critical path (precompute, or a preemptible crypto
  task), or guarantee the peer pairs before the first protected access.
- [ ] **macOS `bond_wipe.swift` stalls on the HID control image.** On
  2026-11-14 the helper connected, received `didConnect`, and then sent no ATT
  or SMP traffic at all for 19.5 s; the firmware TRACE shows only its own
  `LL_VERSION_IND`/`LL_FEATURE_REQ` before the 20 s supervision drop
  (`x1-hid-review-7`/`x1-hid-review-9`). The phone-driven `DEL!`/`WIPE` write is
  the working path; pinning the host-side cause needs a macOS HCI/packet log.
- [ ] **macOS cannot audit HID bytes.** CoreBluetooth filters `0x1812` from
  third-party discovery (Apple Accessory Design Guidelines, GATT Server
  section) and bluetoothd checks an unsigned CLI in with
  `fProgrammaticPairing 0`, so no pairing dialog or encrypted access is
  possible. The diagnostic mirror and client support a bonded host, but that
  path was never exercised on macOS.
- [ ] **Only a keyboard Report Map is implemented.** Consumer-control and mouse
  collections, output reports beyond the LED byte, and multiple Report IDs are
  absent.
- [ ] **Encrypted ATT is not decodable in captures.** The sniffer sees SMP and
  LL encryption but cannot read reports without the stored LTK; the
  `--sc-ltk-key` path was not wired into the runner.
- [ ] **The example duplicates the ~2100-line P4/P5 pump.** Extraction belongs
  to L0; the copied example is a validation artefact, not a second driver.

## X3 dual-link open items (2026-11-18)

The PP/CP subsets are closed in `local-docs/results/x3-6-closeout.md`. These
remain open and must not be read as verified:
- [x] **`pp+secure` (two encrypted links) — closed 2026-11-22.** PR #25
  (`ad729ae`): dual encrypted reconnect on hardware (`dual#6`), 38 cross-link
  notifications, one link dropped and one preserved, `TX_LATE=0`; the 3a
  refusal subset also passed. Residues (peer-visible 0x05 rejection,
  ECDH-entry blocking, pairing-burst coexistence) stay with the
  concurrent-pairing item below, not with the dual-link transport.
- [ ] **CP reverse connect order (peripheral first, then central).** Starting
  the phone after the Mac link failed: the fixture advertises about 11 s after
  boot while the app's scan budget is about 10 s and a live link leaves roughly
  2.8 % scan duty. Needs a longer scan budget or a denser background policy.
- [ ] **CP Create Connection Cancel with a live link.** The command gate and
  initiator teardown are covered offline; hardware only exercised the
  no-target scan timeout.
- [ ] **CP inbound existing-bond reconnect (X3.5c).**
- [ ] **Total ACL credits per connection.** X3.3 stays a limited HCI subset;
  the end-to-end credit total is not accepted.
- [x] **HID encrypted report — closed 2026-11-22.** With the `secure,accept-control`
  image (`738b74df…`), a fresh-bond Android round produced `reports_sent=22`,
  `subscription_edges=1`, `HOST security=3`, `SECURE active=1` and
  enc/start counters 1/1/1/1 (`x6-hid-enc-20261122/payload2`); the same-session
  restored round produced `CATT restore_ok=1`, `reports_sent=58` and
  `pairs_complete=0` with `ltk_request=1` (`…/restored`). The platform
  privileged-GATT limitation above is unchanged.
- [ ] **Concurrent new pairing.** Pairing while two links are live is rejected
  at SMP with Pairing Failed 0x05 by design; a multi-link pairing path has no
  acceptance evidence. Unverified 3b residues: peer-visible 0x05 rejection,
  ECDH-entry blocking and pairing-burst coexistence.
- [ ] **Host poll budget in security windows.** The HID 60 s refusal-gate run
  recorded `max_host_poll_us=562,467` with `host_poll_overrun=1`; the gate
  passed, but the Host poll budget inside pairing/security windows is not
  verified.
- [x] **Fresh-bond Gate 0 — closed 2026-11-21.** A wipe → fresh-phone-unpair →
  pair round on the shared-link engine passed with every gate green
  (`s4-redissect-opt3-pair2-20261121`: `load_result=0`, `pairs_complete=1`,
  `tx_late=0`, encrypted GATT 9T/13R, `mic_failure=0`, runner `errors=[]`,
  smoke restored). The manual-Unpair objection is also gone: the
  `android-bt-settings` skill automates the Settings unpair flow for future
  fresh-bond rounds.
- [ ] **CC (two DUT centrals) and MultiCentPeri.** Outside the verified scope.

## Multi-link 1P+3C — capability-parity Phase 1 (2026-12-11)

Merged in PR #57 (`16ec2dc`, 2026-12-13). `ble-capability-parity` adds a
four-slot link table behind the `multi-link` Cargo feature (default stays
two, `small-ram` stays one; `multi-link` and `small-ram` now fail to compile
together). The controller command queue rises to eight slots under the
feature, and `examples/ch585-trouble-gatt` gains `--features multi-link` with
three outbound macOS fixtures plus one inbound macOS central. Host tests cover
four-slot insertion, arbitration and a full link set;
`cargo test --features ch585,controller,multi-link` passes 552 at that tip.

- [ ] **CH585 1P+3C board round — blocked on peer hardware.** The 2026-12-11
  attempts reached 1 inbound + 1 outbound link and one complete GATT cycle
  with `TX_LATE=0`; three `mac_peripheral` processes on one Mac share a single
  controller address, so the second outbound connect lands on the first
  advertiser. `tools/multi_link_run.py` now reports that as peer-limited. A
  pass needs one advertiser controller per outbound link (e.g. Mac + Android
  + a third device). Evidence: `local-docs/results/ch585-multi-link-20261211.md`.
  Until then the capability is `code`/`host-tested`, not board-verified.
- [ ] **ACL credits with four links.** The Host still sees the two-link global
  report (`set_acl_credits_report(2)`); measure whether three concurrent client
  cycles stall on credits and record the safe value. Do not silently raise it
  to five per link.
- [ ] **CP regression after the scan-window change.** The CP pump now honors
  the Host's scan window/interval instead of a fixed 6 ms window. Re-run the
  1P+1C CP acceptance (Mac + phone) before treating this as a shared-code
  improvement; this round only ran `multi-link` images.
- [ ] **Concurrent Create Connection.** The pump still has one pending initiator
  and connects the three Centrals sequentially. Parallel creates are out of
  scope for this phase.
- [ ] **V208/CH592/CH573 four links.** Not enabled by default. V208 64 KiB can
  link a peripheral Host with `multi-link` (BSS ~49 KiB / ~15 KiB stack free;
  +`secure` ~53 KiB / ~12 KiB free, 2026-12-16) but has no 1P+3C example or
  board round. CH592/CH573 26/18 KiB stay one/two slots.

## Extended scanning — capability-parity Phase 2 (2026-12-12)

Merged in PR #57 (`16ec2dc`, 2026-12-13). `ble-capability-parity` adds
extended scanning: `src/ll/scan.rs` parses the extended header (ExtHdrLen,
AdvMode, AdvA/TargetA, ADI, AuxPtr, SyncInfo, TxPower, ACAD) and AUX data;
`SoftRunner` implements 0x2041/0x2042 with duplicate filtering by address+SID
(without cross-deduplicating anonymous advertisers), duration/period and
`LE Scan Timeout`, and encodes `LE Extended Advertising Report` (subevent
0x0d, including `Periodic_Advertising_Interval` when `SyncInfo` is present).
`examples/ch585-ext-scan` drives the controller through raw HCI and follows
AuxPtr on 1M/2M. Extended and legacy scanning are mutually exclusive. Host
tests at that tip: `cargo test` 77; `--features ch585,controller` 582;
`--features ch32v208,controller` 582; `--features ch585,controller,multi-link`
584. The capability is `board-verified` on CH585 (2026-12-12) for the
fixture's fixed 600 µs single-AUX case.

- [x] **CH585 board round.** Post-re-review round (2026-12-12): scanner image
  `64d59788…` on probe `1a86:8010:F93D8F067E10`; source was the CH32V208 beacon
  fixture on probe `1a86:8010:7E238F0602BE` (images `cc81f78c…`/`6e001e1e…`).
  Both runs compared the `Data` field of the actual HCI 0x0d event with the
  128-byte X2a marker, byte for byte, with no arm or drop errors: 1M 38/38 AUX
  followed, 2M 35/35. Evidence: `local-docs/results/ch585-ext-scan-20261212.md`
  (all rounds kept). No nRF sniffer was attached for a cross-check; the
  CH32V208 image was a signal source, not a role claim.
- [x] **PR #57 review & re-review fixes.** AuxPtr windows are scheduled from
  the offset with 500 ppm drift and hardware window sized to `lead + margin`,
  the first `AUX_ADV_IND` requires matching ADI on both primary and AUX while
  chain hops enforce matching ADI when present, abandoned/truncated chains
  report status 2, `run.py` compares the HCI event payload, `Scanning_PHYs`
  accepts only bit 0, anonymous advertisers are not cross-deduplicated, scan
  expiry stops scanning immediately while preserving/retrying `LE Scan Timeout`
  across `pump_once` and subsequent 0x2042 commands, and elapsed time is u64 so
  long Periods do not drift.
- [x] **2M AUX on air.** The 2M run reported `secondary_phy=2` and the same
  byte-exact event marker.
- [ ] **AUX chain follow is code-only.** The example concatenates up to three
  `AUX_CHAIN_IND` packets, but the X2a advertiser emits a single AUX packet,
  so chain assembly has no on-air source. Either add a chained X2a mode or
  accept that this path stays host-tested.
- [ ] **No active extended scan.** `AUX_SCAN_REQ` / scannable extended sets are
  not implemented; `Scan_Type` is passive only. Needed before scanning
  scannable extended sets, not needed for X2a.
- [x] **CH32V208 extended scanner board round (2026-12-16).** Added
  `examples/ch32v208-ext-scan` (plain and `--features sync`) and raw-HCI
  ext-adv sources `examples/ch585-ext-adv` / `examples/ch32v208-ext-adv`.
  Probe `1a86:8010:7E238F0602BE` (V208) and `1a86:8010:F93D8F067E10` (CH585):
  plain 1M `203e181e…` got 30 reports / 30 of 32 AUX, plain 2M 58 / 61 (both
  HCI 0x0d markers matched); sync scanner `7ac7d43b…` against CH585 periodic
  source got 186 reports / 0 misses (1M) and 181 / 1 (2M), interval 128, last
  0x0f payload matched. Evidence:
  `local-docs/results/ch32v208-parity-20261216/ext-scan/`.
- [ ] **CH592 connection acceptance is incomplete.** `examples/ch592-peripheral` advertises, answers `SCAN_REQ`, and has closed connections in firmware counters. Connection-event T_IFS still has only two 148 us air samples, most events are empty, and the run-limit terminate has not closed a board connection. Host and GATT are not started. See `examples/ch592-peripheral/README.md`.
- [ ] **CH592/CH573 extended scanning are code-only.** They share the
  controller code but have no extended-scan example or board run; do not infer
  capability from the shared path or the V208 result.

## Periodic advertising + SYNC — capability-parity Phase 3 (2026-12-12)

Merged in PR #57 (`16ec2dc`, 2026-12-13). `ble-capability-parity` adds
periodic advertising state/builders and periodic sync: `src/ll/sync.rs`
parses/encodes 18-byte `SyncInfo` and tracks periodic train timing over
CSA #2 (`SyncReceiver`, including per-capture `resync`); `src/ll/adv.rs` adds
`PeriodicAdvState` (`build_aux_sync_ind`, `sync_info`,
`build_aux_adv_ind_with_sync`); `SoftRunner` implements 0x203e/0x203f/0x2040
(periodic adv params/data/enable), 0x2044/0x2045/0x2046 (create/cancel/
terminate sync, async Command Status on 0x2044, cancel emits 0x0e with 0x44),
0x2047-0x204a (periodic advertiser list, locked during list-based create
sync), 0x2059 (receive enable), and 0x0e/0x0f/0x10 events (decoded with
`bt-hci` in host tests). Host tests at that tip: `cargo test` 77;
`--features ch585,controller` 582; `--features ch32v208,controller` 582;
`--features ch585,controller,multi-link` 584.

- [x] **CH585 periodic sync receive board round (1M and 2M).** Scanner image
  `f231d5c5…` (`examples/ch585-ext-scan --features sync`) on probe
  `1a86:8010:F93D8F067E10` against V208 periodic fixture
  `examples/ch32v208-ble --features x2-periodic-beacon[-2m]` on probe
  `1a86:8010:7E238F0602BE` (`050d31af…` 1M / `625296d7…` 2M). Both 30 s runs
  established sync (`interval=128` / 160 ms, `sid=0`, `confirmed=1`, `state=2`)
  and queued HCI 0x0f periodic reports; the firmware keeps only the last report
  payload, and that last `Data` field matched the 128-byte X2a marker
  byte-for-byte. Evidence: `local-docs/results/ch585-periodic-sync-20261212.md`.
  No nRF Connect peer or sniffer cross-check was run. After the Codex review
  fixes, a fresh board round used scanner `2eaa44e853a78fc8` against V208
  `799e93e94b066b5a` (1M: 180 reports / 0 misses) and `b1638fb94c0ac335`
  (2M: 177 / 3); HCI 0x0d `Periodic_Advertising_Interval` is now 128 on both.
  A second Codex pass (`phase3-rereview.md`) still failed F3/F5/F7; after the
  residual fixes, scanner `f52bd48400e39b46` retested 165/0 (1M) and 175/4 (2M)
  with the same fixtures and interval 128.
- [x] **HCI-driven periodic advertiser and V208 sync receive (2026-12-16).**
  `examples/ch585-ext-adv` and `examples/ch32v208-ext-adv` configure set 0
  through HCI 0x2005/0x2036/0x2037/0x203e/0x203f/0x2039/0x2040 and send one
  `AUX_SYNC_IND` per 160 ms round. Cross-board 1M/2M matrix on probes
  `1a86:8010:F93D8F067E10` and `1a86:8010:7E238F0602BE`: V208 scanner
  `7ac7d43b…` got 186/0 (1M) and 181/1 (2M) periodic reports from CH585
  images `d6ec6240…` / `2a7c8602…`; CH585 scanner `6880df83…` got 179/4 and
  171/6 from V208 images `8665eb06…` / `7af9aed0…`. All matched the 128-byte
  X2a marker, interval 128. Evidence:
  `local-docs/results/ch32v208-parity-20261216/ext-scan/` and `ext-adv/`.
- [ ] **Periodic train + connection coexistence.** `src/ll/sched.rs` still has
  a single background slot; periodic advertising/sync coexisting with an active
  connection is not implemented or board-verified and is not claimed.
- [ ] **Periodic advertiser list on air and duplicate filtering.** List
  commands 0x2047-0x204a are host-tested; `examples/ch585-ext-scan --features
  sync` exercises explicit-address `0x2044` only, and periodic duplicate
  filtering (`0x2044` bit 2 / `0x2059` bit 1) returns `Unsupported Feature`.
- [ ] **Sync Lost / Create Sync deadline edges (Codex rereview2).** After
  `catch_up`, `receive_periodic` can wait past the sync-lost deadline by up to
  one interval before `expired` runs; a packet accepted after that wall-clock
  deadline refreshes `last_rx` and can suppress Sync Lost. Create Sync only
  caps the pre-RX wait, not the RX window or the post-RX Established path
  (overrun is ms-scale on the 5 s timeout). Does not invalidate the 160 ms
  fixture board round; fix in the scanner hot path when tightening timeout
  honesty.
- [ ] **Periodic RX window vs SCA / miss drift.** `receive_periodic` uses a
  fixed lead/window; `SyncInfo.sca` is parsed but not applied. Needed for long
  intervals or multi-miss drift; out of the current board-verified envelope.

## Direct Test Mode — capability-parity Phase 4 (2026-12-12)

Merged in PR #57 (`16ec2dc`, 2026-12-13). `ble-capability-parity` adds
SoftRunner HCI LE Direct Test Mode matching WCH EVT link params
(AA `0x71764129`, CRC init `0x555555`, whitening OFF): `src/ll/dtm.rs`
(channel map, PRBS9/15, PDU layout, PHY gate); SoftRunner handlers for
classic `0x201d`/`0x201e`/`0x201f` and Enhanced V2 `0x2033`/`0x2034`
(PHY 1M/2M only; Coded → Unsupported Feature); `radio_busy_for_dtm()` covers
connections/ext/periodic/sync, not only `roles_active()`. Board gate is
SoftRunner + probe `STATS` (`examples/ch585-dtm` + `tools/dtm.py`); V208 peer
is `examples/ch32v208-dtm` continuous TX fixture. Host tests on the final
branch tip (`0bc5af0`): `cargo test --features ch585,controller` 590 passed.

- [x] **CH585 SoftRunner DTM RX board round (1M and 2M).** DUT
  `examples/ch585-dtm --features role-rx,phy-1m` / `…,phy-2m` on probe
  `1a86:8010:F93D8F067E10` against V208 TX fixture on
  `1a86:8010:7E238F0602BE`. Gate is peer CRC-OK / Test End count, not
  TX_FINISH. Evidence: `local-docs/results/ch585-dtm-20261212.md`.
  - First pass (pre stop-ack fix): 1M `227de152…` / V208 `9c383225…`
    (`rx_ok=17518`); 2M `8ecdd539…` / V208 `be21245e…` (`rx_ok=25822`).
  - Retest on tip `3e58a2c` (Test End keep-stop + bounds/Reset fixes):
    1M (`/tmp/ch585-dtm-1m-r3`) CH585 `cc653f9041c638e6…`, V208
    `9c383225d2576ceb…`; `rx_ok=17529`, `crc_err=64`, `end=17529`.
    2M (`/tmp/ch585-dtm-2m-r2`) CH585 `53f0674e785dd960…`, V208
    `be21245eb43f1767…`; `rx_ok=25831`, `crc_err=114`, `end=25831`.
    Smoke restored both rounds; V208 default `7945e318…` restored after.
  - Codex round on `4af2a43` (review: `local-docs/tmp/pr57-phase4-codex-review.md`):
    fixed TX `Test End` to report `0x0000` (Core §7.8.30; EVT returns its TX
    count — documented divergence), the example now retires `bridge.reset_finished`
    for Reset-during-DTM, and `0x2035` refuses while scan/initiating owns the
    shared random address. Retest: 1M (`/tmp/ch585-dtm-1m-r4`) CH585
    `63cded2c766a41b2…` → `rx_ok=17525`, `end=17525`; 2M (`/tmp/ch585-dtm-2m-r3`)
    CH585 `21aa9951a63b30bc…` → `rx_ok=25961`, `end=25961`; V208 TX binaries
    unchanged (`9c383225…` / `be21245e…`). Host suite 590.
  - Final review pass: `LE Test End` outside a running test now returns
    `Command Disallowed` (Core §7.8.30; EVT returns success with 0 —
    documented divergence). Final gate 1M (`/tmp/ch585-dtm-1m-r5`) CH585
    `953a7512cb3692f5…` → `rx_ok=17515`, `end=17515`; 2M (`/tmp/ch585-dtm-2m-r4`)
    CH585 `e0423940ebbe5400…` → `rx_ok=25747`, `end=25747`.
  - Remaining known divergence (kept by decision): `LE Test End` Command
    Complete is emitted before the RF owner's stop ack; subsequent radio
    enables stay Command Disallowed until `dtm_ack_stopped`. A strict tester
    may expect the CC only after the stop.
- [ ] **UART / USB H4 HCI transport.** SoftRunner+probe is the Phase 4 gate;
  EVT-style UART1 @ 115200 H4 is deferred.
- [ ] **Vendor `0xFFxx` DTM extensions.** Power / XT32M / single-carrier / PA /
  LNA are out of scope.
- [ ] **Coded PHY DTM.** HCI rejects Coded; no board claim.
- [x] **CH585 as TX DUT / V208 SoftRunner HCI DUT (2026-12-16).**
  `examples/ch32v208-dtm` now drives `0x201d`/`0x201e`/`0x201f` and
  `0x2033`/`0x2034` through SoftRunner (`--features fixture` keeps the old
  direct-drive source). Two-way board round on V208 probe
  `1a86:8010:7E238F0602BE`: V208 RX 1M `rx_ok=15131`, 2M `rx_ok=20997`
  against CH585 TX; V208 TX 1M/2M measured by CH585 RX `rx_ok=17339` /
  `25467`. Evidence: `local-docs/results/ch32v208-parity-20261216/`.
- [ ] **CH573 1M DTM board gate.** Not this phase; P5 stays paused.

## X2a extended advertising open items (2026-11-20)

The advertiser subset is closed in `local-docs/results/x2a-ext-adv-20261120.md`.
X2a-3 coexistence passed N=1 on `ch585-x2a-3-coex`
(`local-docs/results/x2a-3-coex-20261121.md`): a complete Mac GATT cycle with
`TX_LATE=0` while extended advertising ran against the live link (`aux_skip=11`
admission skips, Android byte-exact marker). The first three rounds' failure was
a build-recipe artifact, not firmware logic: opt-z+`--icf=all` breaks the pp
RX→TX response deadline. **2026-11-21 follow-up: the recipe split itself is
closed** — opt-3 pairing no longer fails on the shared-link engine, so
opt-z+ICF is retired project-wide and every example builds plain release
(`local-docs/results/single-recipe-20261121.md`, clean round
`s4-redissect-opt3-pair2-20261121`). Remaining open items:
- [x] **Per-role build-recipe enforcement — resolved by retirement.** No
  per-role profiles remain to enforce; keep `TX_LATE=0` as the on-target gate
  and add the offline `.highcode` nm ownership check (design doc L0b in
  `local-docs/ch585-build-recipe-hardening.md`) if a static preflight is
  wanted.
- [ ] **OTA slot size — strategy settled 2026-11-21, not a squeeze project.**
  Single-recipe measurement (`objdump -p` LOAD span from slot base 0x4000):
  default 175,868 B, pp 175,808 B, x2-ext-adv-coex 182,540 B — **all fit the
  221,184 B slot with 39–45 KiB headroom**; secure 345,384 B and
  secure,privacy,rpa-fast 352,940 B overflow by 124–132 KiB. The overflow is
  entirely the secure family (SMP + crypto + trouble-host security ≈ 170 KiB).
  Direction (user decision, same day): do not invest in squeezing the full
  secure image into a doubled slot; instead (a) **feature-dieted OTA carrier
  image** — a non-secure or trimmed feature set already fits twice with room
  for a boot manager; and (b) consider the **vendor scheme layout**: WCH's
  own OTA keeps the Bluetooth function code at a fixed low region and swaps
  only the high-address firmware — the fixed region never changes across
  updates, so the slot math is "swap region fits", not "two full images fit".
  Per this decision an opt-z size override for OTA is off the table entirely.
- [x] **X6b boot manager + A/B slots — done 2026-11-22.** 16 KiB boot manager
  at 0x0, slot A 0x4000 / slot B 0x3A000, 32 B stamped headers, dual-copy
  metadata at DataFlash 0x70000/0x70100, N=2 rollback, host stamping and
  runner tools. Hardware R1–R8 PASS (slot pick, bad magic, bad header CRC,
  never-good rollback, truncated good write, double-invalid park); normal
  boot 22–23 ms. Boot validates headers only: CH585's flash-algorithm crate
  exposes no CodeFlash read for this chip and long engine reads are
  nondeterministic, so image integrity moves to the writer (X6c), matching
  WCH's `BackupUpgrade_*` verify-on-write model. Merged as PR #31
  (`748b6e98`, 2026-11-23). Evidence
  `local-docs/results/x6b-boot-manager-20261122.md`.
- [x] **Coex branch shared-path changes — resolved by review.** Of the three
  un-cfg'd pp_loop edits, two are one reservation-pattern redesign kept as
  shared improvements (`ADV_EXIT_US` 160→1000, `ADV_SCHEDULE_LEAD_US`
  request-at-due): a plain-pp regression round on the branch
  (`x2a-coex-pp-regress-20261121`, `passed=true`) matched the old-pattern
  control rounds byte-for-byte on the client GATT cycle (5/13/10) with
  TX_LATE=0 while zeroing the 16–23 background-overrun noise and cutting
  fragment failures 6→4. The third edit (`Decision::Skipped` clearing
  `adv_work`) was reverted: Skipped carries a LinkId (a skipped *connection*
  event; background expiry is BackgroundMissed), so clearing the local
  handle without `remove_background` desyncs the reservation table — the
  regression rounds never exercised it (skips=0). Evidence:
  `local-docs/results/x2a-3-coex-20261121.md` §4 and
  `local-docs/tmp/x2a-coex-impl-review.md` F1.
- [ ] **2M nRF Connect manual corroboration.** The 2M round is backed by the
  APK `secondary_phy=2` plus firmware `last_aux_phy=2`; no second-face manual
  capture was taken.
- [ ] **`scan_req_rx` observation.** The feature bit promises no AUX_SCAN_REQ
  answer by design; scanner retry behavior was not separately captured.
- [ ] **Periodic advertising, SYNC_ADV/SYNC_SCAN and PAwR** are untouched X2
  scope.

## X6c deferred: the secure DFU carrier does not fit a slot (2026-11-24)

- [ ] **X6c BLE DFU is deferred until a size scheme exists.** Spec §6 requires
  DFU to be open only to bonded-and-encrypted links; that pulls in
  `trouble-host/security` and makes the carrier 345,384 B plain release
  against a 221,184 B slot (over by 124,200 B). Non-secure builds are
  175,868–182,540 B and fit with 37–44 KiB headroom, so the transport is not
  the size problem. The retired opt-z recipe only reaches 216,632 B
  (4.5 KiB headroom) before any DFU code, so a build-flag tweak cannot close
  the gap. Trimming app features has not been shown to recover ~120 KiB.
- [ ] **Decision (user, 2026-11-24): abandon the lab-only / CRC-only DFU
  path.** A CRC-only service without the bond/encryption gate is not a
  product capability and must not be built as one; X6c and X6d stay
  unstarted.
- [ ] **Unblock conditions, none adopted.** (a) Vendor fixed-LIB +
  swappable-APP layout (the `BackupUpgrade_*` model) so the security stack is
  not duplicated; (b) a single-slot, no-rollback trade-off; (c) another size
  reduction that lets the secure image fit with DFU code. Revisit when one is
  chosen.
- [ ] **Park cannot advertise DFU.** The 16 KiB boot manager has no
  radio/HCI, so `NoValidSlot`/`AllFailed` park stays terminal (BOOT_STATS +
  watchdog) and recovery is probe-based. Spec §3.3/§5 still say park enters
  "DFU advertising mode"; that promise must be rewritten with X6c, not left
  standing.
- X6b is unaffected: the boot manager and A/B slots are size-valid for
  non-secure images, and R1–R8 pass.

## CH32V208 capability-parity follow-ups (2026-12-16)

Branch `ch32v208-parity` continues aligning V208 Host/examples with the CH585
board-verified surface. Probe remains `1a86:8010:7E238F0602BE` (re-check each
session). Evidence root: `local-docs/results/ch32v208-parity-20261216/`.

- [x] SoftRunner DTM, extended scan/sync, raw-HCI extended/periodic advertising
  board rounds (see Phase 2–4 sections above).
- [x] Encrypted HID keyboard example (`examples/ch32v208-hid-keyboard`)
  board-verified; keeps `.highcode` under `small-ram`.
- [x] Central initiator backend + example (`initiate_tx`,
  `examples/ch32v208-central`) builds and passes offline `tools/test_run.py`.
- [x] **Central Mac short-run positive (2026-12-16).** Root cause of the
  CH583-style path: on V208, ADV `RX_DONE` collapses initiator `MODE`
  `0xD9`→`0x51`; `TX_TRIG` then never raises `TX_DONE` and the sniffer sees no
  CONNECT_IND. Fix: scan in plain RX and schedule CONNECT_IND with `tx_basic`
  at `rx_done+CONNECT_OFFSET`. `150` from the RX_DONE poll stamp landed late
  (Mac intermittently ignored the IND); `140` cleared Mac timeouts but Android
  (longer ADV_IND → later stamp) kept `first_rx=0` for offsets 130–148.
  `CONNECT_OFFSET_US=120` passes both peers. Probe `1a86:8010:7E238F0602BE` /
  source `wch208-c1`. Android at 120 (`android-offset-120-20261216-223956`)
  and Mac at 120 (`mac-offset-120-20261216-224109`); earlier Mac greens at 140
  remain valid: `connect_sent=3`, `first_rx=3`, `create_conn_timeouts=0`, GATT
  `reads=6`/`writes=3`, Host `cycles_completed=3`.
- [ ] **HOGP / LESC central on V208.** No encrypted Central board role yet;
  CH585 `hogp` remains the reference. After the 2026-12-19 split,
  `examples/ch32v208-cp-gatt --features hogp` builds/links (binary)
  (`codegen-units = 1`, flash ends `0x6C108`, 16,120 B free). Board not
  verified. HOGP scans for fixture name `wch208-h1`; in-tree HID advertises
  `wch208-hid`.
- [x] **CP dual-role example (2026-12-16; split 2026-12-19).** Dual-role now
  lives in `examples/ch32v208-cp-gatt` (single-link peripheral stays in
  `examples/ch32v208-trouble-gatt`). Ported from CH585, with V208
  HAL/clock/radio/flash adaptations and `CONNECT_OFFSET_US=120` initiate.
  Outbound GATT vs Mac `wch208-c1`/`FFF1` is **board-verified**
  (read/subscribe/write/notify) on the 2026-12-16 combined image
  (`--features cp`). Combined `secure,privacy,cp` linked then. The 2026-12-19
  split (`examples/ch32v208-cp-gatt --features privacy`) links with
  `codegen-units = 1` (flash ends `0x6A124`, 24,284 B free). Default 16 CGUs
  overflowed the bond store by 16 B after unused peripheral `host::run` left
  the dual-role crate. The split has not been re-run on the board.
- [x] **Multi-link 1P+3C on V208 — SRAM-limited (2026-12-16).**
  `examples/ch32v208-cp-gatt --features multi-link` + `tools/multi_link_run.py`
  (Mac+Android+CH585 peers). SoftRunner (4 bridges) ~32 KiB BSS;
  `LinkTable<CpLink,4>` ~10.8 KiB; stack free ~26 KiB with a shortened TRACE.
  Board: Host stays ADVERTISING, `hci_log_len=1`, `rx_arm=0` despite peers
  advertising — not peer-limited. `cp_loop` now places `LinkTable` in `.bss`
  via `new_in_place`. Do not claim 1P+3C board parity on 64 KiB until
  SoftRunner/Host fit with real RF. Evidence:
  `local-docs/results/ch32v208-parity-20261216/multi-link/`. The 2026-12-19
  crate split has not been re-run on the board.
- [x] **Phase 5 profiles** (HRS/CSC/RSC/HID mouse/consumer/touch/ANCS/SpeedTest)
  stay **absent** on both chips; inventory honesty only (see
  `docs/ble-capability-parity.md`). Not a V208-specific gap.
- [x] **Host privacy / RPA / FAL board round on V208** (2026-12-16;
  re-run 2026-12-20).
  `examples/ch32v208-hid-keyboard` privacy images publish encrypted
  `1000`/`1001` for `android-pair`, omit live HOGP so Android releases the ACL,
  and `tools/privacy_run.py` gates the same `evaluate_privacy` /
  `evaluate_fal` helpers as CH585. Board PASS: `privacy_rotation_ok` under
  `secure,privacy,rpa-fast`; FAL refuse + bonded reconnect under
  `secure,privacy,fal-filter` (probe `7E238F0602BE`, CPH2411). The 2026-12-20
  re-run used images built after the `9d0056f` privacy CCCD snapshot fix and
  the review `hot-low.x` memcpy/memset placement. Evidence under
  `local-docs/results/ch32v208-parity-20261216/privacy/`, `fal/`, and
  `local-docs/results/ch32v208-pr61-review-20261220/`.

## Explicitly outside this milestone

Multiple connections, Coded PHY and product profiles beyond HOGP are not
implemented or accepted by the current peripheral or central examples. DLE and
CSA #2 have since moved out of this list (X1 implementation above; its hardware
round is still open); LE 2M moved out for the single peripheral link only (X1b
subset above). They are future scope decisions, not compatibility claims.
Pairing/encryption (S2/S3) and long attributes (X4a) moved out earlier with the
evidence above.
