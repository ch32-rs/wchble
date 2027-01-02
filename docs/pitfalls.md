# Engineering Pitfalls & Lessons Learned

Searchable, traceable catalog of hard-won hardware, link-layer, memory, security, and cross-chip pitfalls encountered during `wchble` bring-up across CH32V208, CH573, CH582M (`ch583`), CH585, and CH592.

For step-by-step investigation workflows and exact commands, see [diagnostic methods](diagnostics.md).

## Quick-lookup symptom index

| Symptom / failure mode | Chips | ID | Primary fix / guardrail |
| --- | --- | --- | --- |
| TX reports success (`TX_DONE`) but nothing appears on air | All | [PIT-RF-01](#pit-rf-01) | Clear sticky W1C `TX_DONE` before every TX; verify on air ([DIAG-01](diagnostics.md#diag-01)) |
| CH573 DMA reads/writes garbage or aliases buffers | CH573 | [PIT-RF-02](#pit-rf-02) | Keep all radio DMA buffers in `0x2000_4000..0x2000_8000` (high 16 KiB) |
| CH573 RX RSSI ~−89 dBm instead of ~−60 dBm | CH573 | [PIT-RF-03](#pit-rf-03) | Preserve `RFCTRL.SHUT` in channel program; apply `BB_DevInit \| 0x0100_8000` |
| `TX_LATE`, missed `SCAN_RSP`, or missed ACL replies at 150 µs `T_IFS` | CH573, CH582, CH32V208 | [PIT-RF-04](#pit-rf-04) | Keep `T_IFS` hot path in `.highcode`, defer RX copy, use zero-copy `respond()` |
| >37-octet LE 1M DLE payloads cut off mid-air (bad CRC + `SUPV`) | CH573 | [PIT-RF-05](#pit-rf-05) | Use length-dependent `tx_done_timeout_us` (+8 µs/octet above 37) |
| Bounded CH573 DLE misses `T_IFS` before long read responses / notifies | CH573 | [PIT-RF-06](#pit-rf-06) | Stage queued Host ACL before RX when idle guard > 100 µs and unencrypted |
| CH592 `tx_basic` returns `Busy` after first TX (`IRQSTAT` W1C ignored) | CH592 | [PIT-RF-07](#pit-rf-07) | Clear `LLE+0x0C` `CLEAR_ARM` bit 17 (`!CLEAR_ARM = 0xfffd_ffff`) with `fence.i` |
| CH32V208 >128 KiB Flash slows 20× or scheduled TX misses `T_IFS` by ~5 µs | CH32V208 | [PIT-RF-08](#pit-rf-08) | Place `.highcode` + `memcpy`/`memset` `< 0x20000` (`hot-low.x`); calibrate `TX_AIR_LEAD_US` |
| Connection-event arming shifts hundreds of µs late (`Instant::now()`) | CH573, All | [PIT-RF-09](#pit-rf-09) | Read hardware counter directly in `InstantUs::now_us()` (never async `Instant::now()`) |
| 2M extended/periodic adv only seen on ch37 (ch38/39 missing `SyncInfo`) | CH32V208, CH585 | [PIT-RF-10](#pit-rf-10) | Explicitly restore LE 1M before every primary channel (37/38/39) in the adv loop |
| Whole-array copies (`Option::take()`, `[0; N]`) stall `T_IFS` via Flash `memcpy` | CH32V208, All | [PIT-RF-11](#pit-rf-11) | Copy only valid lengths in-place; place `memcpy`/`memset` in `.highcode_mem` / `< 0x20000` |
| High `RX_BACKPRESSURE` / control-queue drops during feature/PHY/DLE bursts | CH582, CH585, CH32V208 | [PIT-LL-01](#pit-ll-01) | Enable 2-slot control FIFO (`control_fifo_2`) where RAM permits |
| Missed Host connection-update events, `0x7fff` wrap bugs, or spurious anchor-move events | All | [PIT-LL-02](#pit-ll-02) | Use `validate_instant()`, handle `instant == event_counter`, report only param changes |
| `DataLength::new()` advertises 247 B RX under `hci-packet-128` | All | [PIT-LL-03](#pit-ll-03) | Cap `local_rx_octets` to `HCI_PACKET_CAPACITY - 4`; derive test expectations |
| `TX_LATE` increments `RETX` and causes repeated empty polls on air | All | [PIT-LL-04](#pit-ll-04) | Distinguish late starts from RF CRC loss via sniffer ([DIAG-01](diagnostics.md#diag-01)) + `TX_LATE` ([DIAG-02](diagnostics.md#diag-02)) |
| Encrypted ACL >27 B refused (`MaxTxOctets + 4` MIC) or truncated mid-packet | All | [PIT-LL-05](#pit-ll-05) | Keep pre-DLE RX >=31 B, add 4 B MIC, cap by `MaxTxTime`, return HCI credit after final ACK |
| CSA #2 channel hopping passes event 0 then diverges | All | [PIT-LL-06](#pit-ll-06) | Reverse bits per byte in `perm()` (not 16-bit); check Vol 6 Part C vectors |
| Central `0x0F` / `AuxPtr` / `Filter_Duplicates` / `ADV_IND` spec violations | All | [PIT-LL-07](#pit-ll-07) | Check Central responses, AUX timing, ADI-aware filtering and TX-only PDU type |
| Shared `Packet` metadata breaks pairing or late ACK drops `LL_TERMINATE_IND` | All | [PIT-LL-08](#pit-ll-08) | Keep metadata off `bt_hci::Packet`; persist `remote_terminate`; close Central on ACK TX |
| Link-time `_stack_start - _ebss` passes while runtime stack overflows | CH573, CH582 | [PIT-MEM-01](#pit-mem-01) | Pair `ram-mem.x` `ASSERT` with stack-paint watermark and `-Zemit-stack-sizes` ([DIAG-03](diagnostics.md#diag-03)) |
| Trouble SMP pairing overflows CH573 18 KiB SRAM | CH573 | [PIT-MEM-02](#pit-mem-02) | Keep linker guard enabled; document `SRAM-limited` with call-path sums |
| Software P-256 ECDH overflows CH582 32 KiB stack when combined with 251 B DLE | CH582 | [PIT-MEM-03](#pit-mem-03) | Use `crates/p256-min` + hardware AES instead of heavy pure-Rust P-256 |
| Refactors silently move `.highcode` functions back to Flash or bloat `.highcode` | CH573, CH582 | [PIT-MEM-04](#pit-mem-04) | Centralize placement cfgs in `build.rs`; audit ELF sections ([DIAG-04](diagnostics.md#diag-04)) |
| Raw `MaybeUninit` TX staging risks undefined behavior on partial paths | All | [PIT-MEM-05](#pit-mem-05) | Encapsulate init state in `TxAclSlot` / `PendingHostSlot` |
| Custom `memory.x` ignored or `AttributeTable<MAX>` panic points to caller | All | [PIT-MEM-06](#pit-mem-06) | Track `memory.x` in `build.rs`; raise `MAX`/`ATT_MAX` for every service/char/CCCD |
| Single-task Trouble runner or in-task `AttributeServer` blows tight SRAM stack | CH573, All | [PIT-MEM-07](#pit-mem-07) | `.split()` Host runner; put `AttributeServer` in `StaticCell` in `main` |
| DataFlash busy-wait hangs or leaves flash unlocked on early error return | CH582 | [PIT-SEC-01](#pit-sec-01) | Enforce busy-wait timeout and RAII cleanup guard |
| Power loss / truncated write corrupts bond record | CH582, CH585 | [PIT-SEC-02](#pit-sec-02) | Use dual-copy pages (`BondManager`) and test with `bond-fault` ([DIAG-08](diagnostics.md#diag-08)) |
| RPA never rotates while peer holds ACL open | CH32V208, CH582 | [PIT-SEC-03](#pit-sec-03) | Test RPA rotation separately from live HOGP or force explicit disconnect + `rpa-fast` |
| Leftover / cross-example bond causes `PairingFailed 0x0b` (DHKey Check Failed) | CH582, CH585 | [PIT-SEC-04](#pit-sec-04) | Use isolated test bonds and check the peer GATT cache after Android error `133` |
| Shared `PeripheralRunner` refactor drops `.highcode` or stops LED/idle updates | All | [PIT-HOST-01](#pit-host-01) | Preserve hot-path section attributes and `IdleHook` polling parity |
| New unit test passes on one chip feature set and fails on another | All | [PIT-HOST-02](#pit-host-02) | Run full cross-family `cargo test --lib` matrix before merge ([DIAG-05](diagnostics.md#diag-05)) |
| BlueZ disconnects after an invalid Write Command or a rejected write changes the value | Trouble GATT | [PIT-HOST-03](#pit-host-03) | Distinguish commands from requests before validating or rejecting |

---

## 1. RF & hardware timing

### PIT-RF-01
**Stale sticky W1C `TX_DONE` reports false TX success**

- **Scope / Tags**: `all-chips`, `rf`, `tx`, `w1c`, `false-positive`
- **Symptom**: Firmware logs TX completion or `Done` without errors, yet an external receiver / nRF Sniffer sees zero frames on air.
- **Root cause**: The radio completion status bit is sticky write-1-to-clear (W1C). If it is not cleared before arming a new TX, polling immediately sees the previous completion bit.
- **Fix & Guardrail**: Always clear sticky W1C completion flags before starting a new TX, and never treat a local TX completion or timeout alone as proof of radiation — verify on air with a second receiver ([DIAG-01](diagnostics.md#diag-01)).
- **Trace**: [README.md](../README.md), `src/rf/family/*`.

### PIT-RF-02
**CH573 14-bit DMA window aliases low-SRAM buffers**

- **Scope / Tags**: `ch573`, `rf`, `dma`, `sram`, `aliasing`
- **Symptom**: Radio TX transmits corrupted bytes or RX returns garbage despite valid register programming.
- **Root cause**: CH573 SRAM spans `0x2000_3800..0x2000_8000` (18 KiB), but the BLE DMA pointer registers retain only the low 14 bits. Any buffer placed in the low 2 KiB (`0x2000_3800..0x2000_3FFF`) wraps/aliases and reads back garbage.
- **Fix & Guardrail**: Place all TX/RX/ADV DMA buffers in the high 16 KiB (`0x2000_4000..0x2000_8000`) and verify symbol addresses in the built ELF ([DIAG-04](diagnostics.md#diag-04)).
- **Trace**: [src/rf/family/ch573.rs](../src/rf/family/ch573.rs), [examples/ch573-trouble-adv/README.md](../examples/ch573-trouble-adv/README.md).

### PIT-RF-03
**CH573 RX sensitivity loss from `RFCTRL.SHUT` and `BB_DevInit` mask**

- **Scope / Tags**: `ch573`, `rf`, `rx`, `rssi`, `sensitivity`
- **Symptom**: RX only works at point-blank range (~−89 dBm RSSI) compared to ~−60 dBm on vendor firmware / sniffer.
- **Root cause**: Overwriting `RFCTRL.SHUT` during channel programming and omitting `0x0100_8000` in `BB_DevInit` degraded the RX front-end / baseband path.
- **Fix & Guardrail**: Preserve `RFCTRL.SHUT` in the channel program and OR `0x0100_8000` into `BB_DevInit`. Use same-board vendor A/B comparison ([DIAG-07](diagnostics.md#diag-07)) whenever RSSI diverges by >10 dB from a sniffer.
- **Trace**: [README.md](../README.md), [src/rf/family/ch573.rs](../src/rf/family/ch573.rs).

### PIT-RF-04
**Flash XIP wait states blow 150 µs `T_IFS` (`TX_LATE` / missed `SCAN_RSP`)**

- **Scope / Tags**: `ch573`, `ch582`, `ch32v208`, `t_ifs`, `highcode`, `tx_late`, `flash-xip`
- **Symptom**: `TX_LATE` counter climbs during connections, `SCAN_RSP` misses the 150 µs window, or sniffer shows repeated empty polls from the peer before long/encrypted replies.
- **Root cause**: Executing the RX-to-TX turnaround (`finish_rx` + PDU copy/encryption + `respond()`) from Flash XIP incurs cache/prefetch stalls. Conversely, placing *too much* non-hot code into `.highcode` exhausts tight SRAM (especially on 18 KiB CH573 and 32 KiB CH582).
- **Fix & Guardrail**:
  - Centralize placement cfgs in [build.rs](../build.rs) (`highcode_hot_ll`, `highcode_tifs`, `highcode_tifs_non_ch573`, `ch573_poll_ram`).
  - Defer RX frame copying until after `respond()` / turnaround (`ch583` zero-copy `.highcode` `respond()` in PR #81; `T_IFS` hot-path port in PR #92).
  - Copy compiler `memcpy`/`memset` into `.highcode_mem` via linker script (e.g. [examples/ch582-trouble-gatt/ram-mem.x](../examples/ch582-trouble-gatt/ram-mem.x)) when PDU copies sit on the `T_IFS` deadline.
  - On CH573, isolate the tight RX polling loop (`ch573_poll_ram`) into `.highcode` without pulling unrelated link-layer code into SRAM (PR #98, PR #99).
- **Trace**: PR #81 (`4d0515e`), PR #83 (`23db502`), PR #92 (`4bdab38`), PR #97 (`62072ed`), PR #98 (`a070a51`), PR #99 (`671b477`), [build.rs](../build.rs).

### PIT-RF-05
**Fixed 500 µs TX completion timeout truncates LE 1M DLE packets**

- **Scope / Tags**: `ch573`, `dle`, `tx_done_timeout_us`, `bad-crc`, `supervision-timeout`
- **Symptom**: Short 27-octet packets succeed, but 122-octet LE 1M DLE responses trigger `TX` errors, bad-CRC verdicts, and supervision timeout.
- **Root cause**: A 122-byte LL payload on LE 1M takes ~1,056 µs on air, exceeding a fixed 500 µs TX completion wait.
- **Fix & Guardrail**: Compute a length-dependent timeout via `Ch573Radio::tx_done_timeout_us(payload_len)` (adding 8 µs per octet above 37). Always test DLE with payloads >50 octets and confirm full LL lengths on sniffer.
- **Trace**: PR #103 (`038a7f1`), [src/rf/family/ch573.rs](../src/rf/family/ch573.rs), [examples/ch573-trouble-adv/README.md](../examples/ch573-trouble-adv/README.md).

### PIT-RF-06
**Post-RX ACL staging misses `T_IFS` on bounded CH573 DLE**

- **Scope / Tags**: `ch573`, `dle`, `tx_late`, `prefetch`, `t_ifs`
- **Symptom**: After fixing `tx_done_timeout_us`, bounded 124 B DLE still logs `TX_LATE` before long ATT read responses and notifications, with sniffer showing a repeated Central poll before each long reply.
- **Root cause**: Staging the queued Host ACL and copying up to 124 bytes after RX exceeded the remaining `T_IFS` margin on 60 MHz CH573.
- **Fix & Guardrail**: In `ll::link::connection_event` (`ch573-dle`), pre-stage one queued Host ACL into `pending_host` *before* RX when `tx_max_payload() > LL_LEGACY_PAYLOAD`, `!encryption_supported(s)`, `!s.pending_host.is_active()`, and at least 100 µs remain before `prepare` / `expires`. Leave fragmentation, SN/NESN, control priority, and credit ACK on the normal post-RX path.
- **Trace**: PR #104 (`83de93a`), [src/ll/link.rs](../src/ll/link.rs), [examples/ch573-trouble-adv/README.md](../examples/ch573-trouble-adv/README.md#dle-response-timing).

### PIT-RF-07
**CH592 W1C `IRQSTAT` is silently dropped while `LLE+0x0C` bit 17 (`CLEAR_ARM`) is set**

- **Scope / Tags**: `ch592`, `rf`, `irqstat`, `w1c`, `fence.i`
- **Symptom**: After the first TX, `tx_basic` sees `LLE+0x00` still holding `2` and returns `Busy`; writing `IRQSTAT` appears to do nothing.
- **Root cause**: `LLE+0x0C` bit 17 shadows `IRQSTAT`'s `CLEAR_ARM` position; while bit 17 is set, W1C writes are silently ignored.
- **Fix & Guardrail**: Clear the guard with `!CLEAR_ARM` (`0xfffd_ffff`), never CH32V208's bits 12..16 (`0xfffe_0fff`), restore it after clearing `IRQSTAT`, and place `fence.i` between the guard write and `IRQSTAT` write.
- **Trace**: [src/rf/family/ch592.rs](../src/rf/family/ch592.rs).

### PIT-RF-08
**CH32V208 >128 KiB Flash boundary (~20× slower) and 35 µs TX lead**

- **Scope / Tags**: `ch32v208`, `flash-xip`, `highcode`, `t_ifs`, `tx_air_lead_us`, `qingke-rt`
- **Symptom**: Enabling DLE/secure grows firmware past `0x20000` (128 KiB), causing 56+ B ATT replies to fail `T_IFS` (`TX_LATE`), or scheduled TX lands at `155 µs` instead of `150 µs` on air; enabling `qingke-rt`'s `highcode` RAM vector table crashes on first waker `poll`.
- **Root cause**: Code linked above `0x20000` on CH32V208 executes ~20× slower, and default linker scripts place `.highcode` after `.text`. Separately, CH32V208 has a 35 µs trigger-to-air delay (`TX_AIR_LEAD_US = 5` above a 30 µs baseline).
- **Fix & Guardrail**: Use `INSERT BEFORE .text` (`hot-low.x`) to keep `.highcode` and `memcpy`/`memset` below `0x20000` instead of `qingke-rt` RAM `highcode`, calibrate `TX_AIR_LEAD_US` per chip/PHY with a sniffer ([DIAG-01](diagnostics.md#diag-01)), and use signed comparison for `now - start` late checks.
- **Trace**: `examples/ch32v208-ble/hot-low.x`.

### PIT-RF-09
**Embassy `Instant::now()` in the link loop shifts arming by hundreds of µs**

- **Scope / Tags**: `ch573`, `all-chips`, `timing`, `systick`, `instant`
- **Symptom**: Connection event 0 arms late (`+179 µs` after anchor), missing all `CONNECT_IND` windows on air.
- **Root cause**: Calling `embassy_time::Instant::now()` (64-bit division + critical section) from Flash XIP inside the `prepare` spin loop adds tens of µs per poll.
- **Fix & Guardrail**: `InstantUs::now_us()` must read the hardware timer (e.g., SysTick) directly using fixed-point scaling, never general async `Instant::now()`.
- **Trace**: [Timer abstractions](../src/time.rs).

### PIT-RF-10
**Multi-channel extended/periodic advertising must restore LE 1M before every primary channel**

- **Scope / Tags**: `ch32v208`, `ch585`, `ext-adv`, `2m`, `phy`
- **Symptom**: During 2M secondary extended/periodic advertising, scanners only receive channel 37; channels 38 and 39 stay at 0, starving scanners of `SyncInfo`.
- **Root cause**: Switching to LE 2M to send `AUX_ADV_IND` after channel 37 left the radio in 2M for channels 38 and 39 when PHY restoration happened only at the end of the round.
- **Fix & Guardrail**: Explicitly call `radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m)` before every primary-channel (`37`/`38`/`39`) `ADV_EXT_IND` transmission.
- **Trace**: [CH585 extended advertising](../examples/ch585-ext-adv/src/main.rs).

### PIT-RF-11
**Whole-array copies (`Option::take()`, `[0; N]`) in hot paths emit slow Flash `memcpy`/`memset`**

- **Scope / Tags**: `ch32v208`, `all-chips`, `t_ifs`, `memcpy`, `memset`, `highcode`
- **Symptom**: Even with `connection_event` in `.highcode`, large encrypted/DLE images still log `TX_LATE` because `jalr` jumps to `compiler_builtins` `memcpy`/`memset` in slow Flash.
- **Root cause**: `Option::take()`, `[0; N]` full-buffer zeroing, and whole-struct assignments on 251 B PDU slots compile to `memcpy`/`memset` calls.
- **Fix & Guardrail**: Copy only the active payload length in-place, avoid `[0; N]` / `Option::take()` in connection events, and place `memcpy`/`memset` in `.highcode_mem` (e.g., [examples/ch582-trouble-gatt/ram-mem.x](../examples/ch582-trouble-gatt/ram-mem.x)) or `< 0x20000` (`hot-low.x`).
- **Trace**: PR #92 (`4bdab38`), [examples/ch582-trouble-gatt/ram-mem.x](../examples/ch582-trouble-gatt/ram-mem.x).

---

## 2. Link layer & protocol edge cases

### PIT-LL-01
**`RX_BACKPRESSURE` under single-slot control queue saturation**

- **Scope / Tags**: `ch582`, `ch585`, `ch32v208`, `rx_backpressure`, `control_fifo_2`, `ll`
- **Symptom**: High `RX_BACKPRESSURE`, `DUP`, and `RETX` counters during connection setup, PHY/DLE/feature negotiation bursts, or dual-link operation.
- **Root cause**: A 1-slot control queue stalls incoming LL control PDUs while waiting for the previous control transaction or Host ACK, forcing the link layer to drop/NACK RX frames with `RxStatus::Backpressure`.
- **Fix & Guardrail**: Enable the 2-slot control FIFO (`control_fifo_2` derived in [build.rs](../build.rs)) on devices with sufficient RAM, while gating it off non-`small-ram` CH573/CH592 profiles where memory or feature assumptions differ.
- **Trace**: PR #79 (`9a6d5c7`), PR #81 (`c6abb40`, `9b15472`), PR #83 (`23db502`), [build.rs](../build.rs), [src/ll/link.rs](../src/ll/link.rs).

### PIT-LL-02
**Deferred LL control (`deferrable_control`) instant & Host-notification bugs**

- **Scope / Tags**: `all-chips`, `ll`, `connection-update`, `instant`, `anchor-move`
- **Symptom**:
  1. Host never receives `LE Connection Update Complete` when `instant == event_counter`, and residual `update_instant` blocks future updates.
  2. `0x7fff` instant boundary misclassified as past/future.
  3. Pure anchor-point move (only `WinOffset` changes, interval/latency/timeout unchanged) spuriously notifies Host.
  4. Deferred control processing misses an instant if handled after `event_counter` advances.
- **Root cause**: Instant arithmetic, deferred-queue draining order, and Host-notification predicates were split across `conn.rs` and `link.rs`.
- **Fix & Guardrail**:
  - Use `validate_instant(event_counter, instant)` consistently.
  - Drain deferrable control *before* advancing `event_counter` and backfill skipped-event notifications.
  - Handle `instant == event_counter` immediately upon acceptance and emit `update_report` only when interval, latency, or supervision timeout actually changed (while still tracking anchor-move instants to block overlapping updates).
- **Trace**: PR #92 (`4bdab38`), [src/ll/link.rs](../src/ll/link.rs), [src/ll/conn.rs](../src/ll/conn.rs), [src/ll/link/tests.rs](../src/ll/link/tests.rs).

### PIT-LL-03
**`DataLength::new()` advertising 247 B RX under `hci-packet-128`**

- **Scope / Tags**: `all-chips`, `dle`, `hci-packet-128`, `unit-tests`
- **Symptom**: Host library CI job with `small-ram,hci-packet-128` fails 6 DLE unit tests expecting `247` instead of `124`.
- **Root cause**: `DataLength::new()` correctly caps `local_rx_octets` to `HCI_PACKET_CAPACITY - 4` (`124` under `hci-packet-128`), but legacy tests hardcoded `247`.
- **Fix & Guardrail**: Derive expected local RX octets in unit tests from `DataLength::new().local_params().max_rx_octets` (or `HCI_PACKET_CAPACITY - 4`) rather than magic constants.
- **Trace**: PR #74 (`5583854`), [src/ll/dle.rs](../src/ll/dle.rs), [src/ll/ctrl.rs](../src/ll/ctrl.rs).

### PIT-LL-04
**Radio-never-started `TX_LATE` still increments `RETX` and triggers empty polls**

- **Scope / Tags**: `all-chips`, `tx_late`, `retx`, `triage`
- **Symptom**: `RETX` matches `TX_LATE` or increases without RF CRC errors on air; sniffer shows the Central repeating an empty poll with unchanged SN/NESN.
- **Root cause**: When `respond()` aborts on `TX_LATE`, the outstanding PDU was never transmitted on air, so the next connection event retries it and increments `RETX`.
- **Fix & Guardrail**: Never diagnose `RETX` as RF interference or CRC failure until checking `TX_LATE` ([DIAG-02](diagnostics.md#diag-02)) and SN/NESN poll repeats in the sniffer ([DIAG-01](diagnostics.md#diag-01)).
- **Trace**: PR #104 (`83de93a`), [examples/ch573-trouble-adv/README.md](../examples/ch573-trouble-adv/README.md#dle-response-timing).

### PIT-LL-05
**Budget for the MIC on encrypted data and retain HCI credit through the final fragment**

- **Scope / Tags**: `all-chips`, `dle`, `encryption`, `mic`, `fragmentation`, `supervision-timeout`
- **Symptom**: Large encrypted GATT writes fail with supervision timeout or status 133 while `tx_err = 0`; or ATT replies truncate silently mid-packet.
- **Root cause**: The `LL_LENGTH` octet limits count plaintext payload. For nonempty encrypted Data PDUs, the LL Length field includes a 4-byte MIC. A 24 B payload therefore has Length 28. A receiver that refuses the PDU leaves it unacknowledged and the peer may retry until supervision expires. Returning HCI credit before the last LL fragment can truncate multi-fragment ATT replies.
- **Fix & Guardrail**:
  - Keep pre-DLE RX ceiling >= 31 B (`27 + 4` MIC) and recompute RX/TX ceilings whenever encryption toggles.
  - Apply the negotiated octet and time limits separately in each direction. Include the MIC in the on-air time budget and recompute the ceiling for the active PHY after an update (PR #114).
  - Size the RX window for the full packet plus timing margin. On LE 1M, airtime is `80 + 8 × Length` µs. For 251 B of plaintext, allow 2,088 µs without encryption or **2,120 µs** with encryption (Length 255 including the MIC).
  - Return the HCI `acl_tag` credit only when the final LL fragment is ACKed.
- **Trace**: `src/ll/dle.rs`, `src/ll/link.rs`.

### PIT-LL-06
**CSA #2 `perm()` reverses bits per byte, not across 16 bits**

- **Scope / Tags**: `all-chips`, `csa2`, `channel-selection`
- **Symptom**: CSA #2 channel hopping matches on event 0 then diverges from BlueZ/Android/sniffer on event 1+.
- **Root cause**: Using 16-bit reversal instead of per-byte `reverse_bits()` inside the three `(17 * x + id) mod 65536` `perm()` rounds.
- **Fix & Guardrail**: Apply `reverse_bits()` per octet and verify against Bluetooth Core Vol 6 Part C test vectors (`0x8E89BED6` → `25, 20, 6, 21`).
- **Trace**: [src/ll/conn.rs](../src/ll/conn.rs).

### PIT-LL-07
**Spec edge cases: Central `0x0F`, `AuxPtr` scheduling, `Filter_Duplicates`, and `ADV_IND`**

- **Scope / Tags**: `all-chips`, `central`, `ext-scan`, `filtering`, `advertising`
- **Symptom**: Central replies `LL_CONNECTION_PARAM_RSP` (`0x10`) to `0x0F`; large `AuxPtr` offsets miss AUX windows; `Filter_Duplicates` misses or duplicates rotating payloads; Android active scan hides TX-only `ADV_IND` beacons.
- **Root cause**:
  - Core Vol 6 Part B §5.1.7.2 requires Central to respond to `LL_CONNECTION_PARAM_REQ` (`0x0F`) with `LL_CONNECTION_UPDATE_IND` or `LL_REJECT_EXT_IND`, never `0x10`.
  - `AuxPtr` offset is relative to the *capture timestamp* of the primary PDU (`ref_time + offset`), not end-of-parse.
  - Core 5.4 Vol 6 Part B §4.4.3.5 defines duplicates by device address while the Link Layer stays in the Scanning state for legacy PDUs and `ADV_EXT_IND` without ADI. Payload changes alone do not reset this window.
  - With ADI, compare the DID with the previous DID for the same address and SID. A new SID or changed DID warrants a new report. Treat anonymous advertising as one distinct device for this comparison. Allow a more complete report after an incomplete one.
  - The [current scanner](../src/hci/runner/scan.rs) keys legacy reports by address type and address, using the identity when resolved. Extended reports also use SID when available. The scanner skips anonymous deduplication and does not track DID, so it can suppress a changed DID within one SID.
  - TX-only `ADV_IND` without `SCAN_RSP` can be held/dropped by active-scanning reassemblers (e.g., Android).
- **Fix & Guardrail**: Dispatch `on_central_pdu` separately for `0x0F`. Schedule AUX RX at `capture_time + offset` minus ~400 µs + 500 ppm margin. Test same-address reports with different SIDs and with a changed DID on one SID. Use `ADV_NONCONN_IND` for TX-only smoke tests.
- **Trace**: `src/ll/link/central.rs`, `src/hci/runner/mod.rs`.

### PIT-LL-08
**Keep metadata off shared `bt_hci::Packet` and persist `remote_terminate` across late ACK / missed RX**

- **Scope / Tags**: `all-chips`, `hci`, `ll`, `terminate`, `epoch`
- **Symptom**: Adding a 4-byte `epoch` field to shared `bt_hci::transport::Packet` broke first-time pairing (`SEC_DIAG.tx_total = 0`); or remote `LL_TERMINATE_IND` falls through to supervision timeout `0x08` when the ACK TX is late or Central sees `RxResult::Missed`.
- **Root cause**: Event-local `remote_terminate` is lost when `!sent` returns early, and duplicate re-RX bypasses `control.on_pdu`. On Central, encrypted terminate ACK goes out on TX, and if the peer closes immediately without sending another packet, waiting for RX hits `Missed`.
- **Fix & Guardrail**: Keep connection metadata out of shared `bt_hci::Packet`; persist `Session::remote_terminate` until the ACK transmits; on Central, close encrypted terminate immediately once the ACK TX succeeds without waiting for another RX.
- **Trace**: `src/ll/link.rs`, `src/ll/link/central.rs`.

---

## 3. SRAM, stack & linker guardrails

### PIT-MEM-01
**Link-time static stack gap is not runtime peak stack headroom**

- **Scope / Tags**: `ch573`, `ch582`, `sram`, `stack`, `linker`
- **Symptom**: Firmware links cleanly with >14 KiB between `_ebss` and `_stack_start`, yet crashes, corrupts `.bss`, or silently resets under LESC pairing or GATT stress.
- **Root cause**: `_stack_start - _ebss` only measures static headroom before async task polls, crypto frames, and nested interrupts run.
- **Fix & Guardrail**: Combine three layers ([DIAG-03](diagnostics.md#diag-03)):
  1. Link-time `ASSERT(_stack_start - _ebss >= ...)` in `ram-mem.x` / `build.rs`.
  2. Runtime stack-paint watermark measurement after stress runs.
  3. Compiler `-Zemit-stack-sizes` + disassembly call-path verification before flashing tight-SRAM builds.
- **Trace**: PR #74 (`d0e1d91`), PR #92 (`4bdab38`), PR #94 (`ce906b8`), PR #103 (`038a7f1`), PR #104 (`83de93a`), [examples/ch582-trouble-gatt/ram-mem.x](../examples/ch582-trouble-gatt/ram-mem.x).

### PIT-MEM-02
**Trouble SMP pairing overflows CH573 18 KiB SRAM**

- **Scope / Tags**: `ch573`, `smp`, `lesc`, `legacy-pairing`, `sram-limited`, `stack-sizes`
- **Symptom**: Adding Trouble LESC or Legacy-enabled SMP to CH573 (`18 KiB` SRAM) exceeds available stack headroom even with DataFlash disabled.
- **Root cause**: At `opt-level = "s"`, `Pairing::handle_input` alone takes `5,568 B` (LESC) / `5,680 B` (Legacy). Global `opt-level = "z"` + `codegen-units = 1` shrinks that single frame to `1,936 B`, but pushes work into callees: the full nested SC path (`Host RX poll -> handle_l2cap_command -> handle_input -> handle_dhkey_ea -> DHKey::f5 -> Aes128Cmac::finalize -> software Aes128::new`) consumes `6,224 B` / `6,448 B` against `4,232 B` / `4,184 B` gaps (still short by `872 B` / `1,144 B` even with GATT removed and diagnostics stripped; pinned Embassy `Aes128Cmac` reserves `432 B` on RV32).
- **Fix & Guardrail**: Keep the normal linker guard enabled, never flash an overflowing SMP image, and mark CH573 SMP / persistent bonding `SRAM-limited` unless upstream Trouble / CMAC stack usage is reduced.
- **Trace**: PR #103 (`038a7f1`), PR #104 (`83de93a`), [examples/ch573-trouble-adv/README.md](../examples/ch573-trouble-adv/README.md#smp-stack-audit).

### PIT-MEM-03
**Heavy software P-256 ECDH blows CH582 32 KiB stack under 251 B DLE**

- **Scope / Tags**: `ch582`, `lesc`, `p256-min`, `aes`, `dle`, `sram`
- **Symptom**: Enabling LESC + DataFlash bonding + 251-byte DLE on 32 KiB CH582 overflows the stack or forces dropping `hci-packet-128` compromises.
- **Root cause**: General-purpose P-256 ECDH crates allocate large multi-kilobyte stack temporaries.
- **Fix & Guardrail**: Use the low-stack `crates/p256-min` backend + CH582 hardware AES acceleration, paired with `lto = "thin"` and `ram-mem.x` `ASSERT(_stack_start - _ebss >= 14500)` (leaving `3,239 B` measured headroom above the `12,064 B` pairing peak on PR #74).
- **Trace**: PR #74 (`87b2cd3`, `d0e1d91`), [crates/p256-min](../crates/p256-min), [examples/ch582-trouble-gatt/ram-mem.x](../examples/ch582-trouble-gatt/ram-mem.x).

### PIT-MEM-04
**Refactors silently evict `.highcode` functions back to Flash**

- **Scope / Tags**: `ch573`, `ch582`, `highcode`, `build.rs`, `refactor`
- **Symptom**: After a clean-looking refactor (moving helpers to another crate/module or changing Cargo features), `TX_LATE` or `SCAN_RSP` misses reappear even though CI compiles.
- **Root cause**: Helper functions lose `#[cfg_attr(..., link_section = ".highcode")]`, or an example enables `small-ram` without `small-ram-highcode` (e.g., PR #94 initially dropped `receive_adv` out of `.highcode`, shrinking `.highcode` by ~372 B).
- **Fix & Guardrail**: Drive section placement from centralized `build.rs` cfgs (`highcode_hot_ll`, `highcode_tifs`, `ch573_poll_ram`) and verify `.highcode` / `.highcode_mem` section sizes and symbols before/after refactors ([DIAG-04](diagnostics.md#diag-04)).
- **Trace**: PR #83 (`23db502`), PR #92 (`4bdab38`), PR #94 (`ce906b8`), PR #97 (`62072ed`), [build.rs](../build.rs).

### PIT-MEM-05
**Raw `MaybeUninit` TX staging risks undefined behavior**

- **Scope / Tags**: `all-chips`, `safety`, `maybeuninit`, `acl`, `ll`
- **Symptom**: Review flags soundness/UB risk when staging ACL buffers across multiple call paths using raw `MaybeUninit` booleans.
- **Root cause**: Tracking initialization state in separate flags allows double-write leaks or reading uninitialized bytes if an early return is missed.
- **Fix & Guardrail**: Encapsulate buffer initialization state inside `TxAclSlot` and `PendingHostSlot` ([src/hci/connection.rs](../src/hci/connection.rs), [src/ll/link.rs](../src/ll/link.rs)) rather than exposing raw `MaybeUninit` invariants to callers.
- **Trace**: PR #92 (`4bdab38`).

### PIT-MEM-06
**Track custom `memory.x` in `build.rs` and check `AttributeTable<MAX>` on strange panics**

- **Scope / Tags**: `all-chips`, `linker`, `build.rs`, `trouble`, `gatt`
- **Symptom**: Editing `memory.x` has no effect until `cargo clean`; or adding one GATT characteristic causes a panic whose file/line points to an unrelated `Instant::now()` call.
- **Root cause**: Cargo does not re-link when `memory.x` changes unless `println!("cargo::rerun-if-changed=memory.x")` is emitted. Separately, Trouble's `AttributeTable<MAX>` `.unwrap()` panic gets attributed to the caller's inlined location when every service, characteristic, and CCCD consumes a slot.
- **Fix & Guardrail**: Emit `rerun-if-changed` for every custom linker script in `build.rs`, and check `ATT_MAX` / `AttributeTable<MAX>` first whenever a GATT-table edit produces an off-site panic.
- **Trace**: [CH585 GATT build script](../examples/ch585-trouble-gatt/build.rs).

### PIT-MEM-07
**Always `.split()` Trouble Host runner and allocate `AttributeServer` in `StaticCell` in `main`**

- **Scope / Tags**: `ch573`, `all-chips`, `sram`, `stack`, `trouble`
- **Symptom**: Combining `runner` in a single `select3` task or constructing `AttributeServer` inside an async advertise task overflows the stack on initial `poll` in 18 KiB SRAM.
- **Root cause**: Unsplit runner futures and in-task `AttributeServer` construction stack-allocate large temporary structs inside the executor frame.
- **Fix & Guardrail**: Call `runner.split()` into dedicated RX/TX/control tasks and initialize `AttributeServer` into a `StaticCell` in `main` before spawning tasks.
- **Trace**: [examples/ch573-trouble-adv/README.md](../examples/ch573-trouble-adv/README.md).

---

## 4. Security, DataFlash & privacy

### PIT-SEC-01
**DataFlash busy-wait hangs and leaked state on error paths**

- **Scope / Tags**: `ch582`, `dataflash`, `raii`, `timeout`
- **Symptom**: Flash write/erase hangs indefinitely on hardware fault, or an early `Err` leaves DataFlash registers/locks in an unsafe state.
- **Root cause**: Unbounded busy-wait loops and manual unlock/lock cleanup missing early-return paths.
- **Fix & Guardrail**: Always bound DataFlash busy-waits with a finite timeout and restore flash/protection state via an RAII drop guard.
- **Trace**: PR #74 (`d0e1d91`), PR #92 (`4bdab38`), [src/rf/family/ch583.rs](../src/rf/family/ch583.rs).

### PIT-SEC-02
**Truncated flash writes corrupt persistent bond storage**

- **Scope / Tags**: `ch582`, `ch585`, `bonding`, `dataflash`, `fault-injection`
- **Symptom**: Power loss or reset mid-bond-write invalidates stored LTK/IRK, breaking bonded reconnects.
- **Root cause**: Single-page in-place updates cannot survive a torn write.
- **Fix & Guardrail**: Use dual-copy pages via `BondManager` / `BondIdleHook` (`crates/wchble-trouble/src/bond_manager.rs`) and validate recovery using the `bond-fault` feature ([DIAG-08](diagnostics.md#diag-08)).
- **Trace**: PR #74 (`d0e1d91`), PR #91 (`c139d67`), [crates/wchble-trouble/src/bond_manager.rs](../crates/wchble-trouble/src/bond_manager.rs), [examples/ch582-trouble-gatt/README.md](../examples/ch582-trouble-gatt/README.md).

### PIT-SEC-03
**Open peer ACL blocks RPA rotation**

- **Scope / Tags**: `ch32v208`, `ch582`, `ch585`, `privacy`, `rpa`, `hogp`
- **Symptom**: RPA rotation never triggers during automated privacy tests with Android/BlueZ peers.
- **Root cause**: While a bonded Central (especially HOGP/HID) holds the ACL connection open, the controller cannot rotate the advertising RPA until disconnect.
- **Fix & Guardrail**: For automated privacy verification, test RPA rotation with `rpa-fast` in a non-HOGP build or explicitly terminate the ACL between rotation windows.
- **Trace**: [docs/ble-capability-parity.md](ble-capability-parity.md).

### PIT-SEC-04
**Leftover or cross-example DataFlash bond causes `PairingFailed 0x0b` (DHKey Check Failed)**

- **Scope / Tags**: `ch582`, `ch585`, `lesc`, `bonding`, `dataflash`, `android`
- **Symptom**: Fresh pairing fails with `PairingFailed 0x0b` (`SMP_DHKEY_CHK_FAIL`) even though all SMP PDUs look valid; or an A/B comparison falsely passes right after a GATT `133` failure.
- **Root cause**: A leftover DataFlash bond (or a bond written by another example sharing the same peer identity) causes Trouble to substitute the stored identity for `A1`/`A2`, whereas the unpaired peer uses its on-air RPA (`01 || RPA`), breaking the LESC `Ea` check. On Android, a GATT `133` failure flushes its GATT cache, turning the next run into a full discovery + fresh pair instead of an apples-to-apples hot-cache test.
- **Fix & Guardrail**: Use isolated storage and a dedicated test peer. Clear only the test bond on both sides for a fresh pairing. Record the peer bond state, board `load_result` and peer GATT cache state. Run a baseline to warm the cache before comparing images.
- **Trace**: `crates/wchble-trouble/src/bond_manager.rs`.

---

## 5. Host, refactoring & cross-chip isolation

### PIT-HOST-01
**Shared `PeripheralRunner` extraction drops hot-path sections or idle behavior**

- **Scope / Tags**: `all-chips`, `hci`, `refactor`, `peripheral-runner`, `idle-hook`
- **Symptom**: Migrating an example to `BleResources` + `PeripheralRunner` + `IdleHook` causes subtle timing regressions or freezes the status LED after connection.
- **Root cause**: Moving the runner into `src/hci/peripheral.rs` omitted `.highcode` attributes on hot paths (fixed in PR #97), and example migration removed periodic `IdleHook` LED refresh after connect (caught in PR #94 review).
- **Fix & Guardrail**: Keep `.highcode` parity on `PeripheralRunner` hot paths and ensure `IdleHook` runs on every tick rather than only on state transitions.
- **Trace**: PR #90 (`ac6368f`), PR #94 (`ce906b8`), PR #95 (`b77f6d2`), PR #96 (`70ed723`), PR #97 (`62072ed`), [src/hci/peripheral.rs](../src/hci/peripheral.rs).

### PIT-HOST-02
**Single-chip test assumptions fail on other chip feature matrices**

- **Scope / Tags**: `all-chips`, `ci`, `testing`, `control_fifo_2`
- **Symptom**: A unit test passes locally on `ch583,controller,small-ram` but fails on `ch592,controller` (e.g., PR #92 test pre-occupied `pending_control`, failing on 1-slot CH592 and taking the wrong branch on 2-slot configs).
- **Root cause**: Test setup assumed 2-slot control FIFO semantics or missed how `control_fifo_2` interacts with `encryption_idle()`.
- **Fix & Guardrail**: Split tests cleanly by queue capacity (1-slot backpressure vs 2-slot deferred instant) and run the full multi-chip `cargo test --lib` matrix before pushing ([DIAG-05](diagnostics.md#diag-05)).
- **Trace**: PR #92 (`4bdab38`), [src/ll/link/tests.rs](../src/ll/link/tests.rs).

### PIT-HOST-03
**Trouble may send an error for a Write Command or commit an unhandled event**

Trouble `3aa6fd27` checks write permission before dispatch. Allowed Write
Commands and Write Requests reach `GattEvent::Write`. A permission failure
produces `GattEvent::NotAllowed`. Dropping that event can send an Error
Response even for a command. An nRF capture on CH592 showed `0x52` followed
by `0x01` with request opcode `0x52` on the earlier image.

Inspect `event.payload().incoming()` before dispatching the event. For an
unsupported or denied Write Command, consume it silently with
`drop(event.into_payload())`. The [CH592 secure example](../examples/ch592-secure/src/main.rs)
uses this pattern for all commands it receives. If the application supports
commands, preserve its valid write path. Within `GattEvent::Write`,
`write.accept_unprocessed()` also consumes an unsupported command. Dropping
a pending `WriteEvent` can commit it, and dropping a `Reply` can transmit it.

For a Write Request, return the appropriate error. Distinguish application
size policy (e.g. `0x80` for an incomplete whole-value update) from capacity
overflow (`0x0D`). Validate the raw size before Trouble pads short arrays
during typed decoding.

Invert the old value for negative tests. Exercise both an unsupported
command and a permission-denied command. Verify silence on air, unchanged
read-back and counters, then a successful full write to a writable attribute.
Use a small attribute to exercise ordinary overflow without triggering
Prepare Write. See PR #106 (`b15c012`) and [DIAG-06](diagnostics.md#diag-06).
