# Core Diagnostic & Verification Methods

Standard, reproducible diagnostic procedures used in `wchble` to isolate RF timing, link-layer backpressure, SRAM/stack limits, and cross-chip regressions.

For known failure modes and fixes indexed by symptom, see [engineering pitfalls](pitfalls.md).

## Diagnostic method decision matrix

| Question / symptom | Method ID | Primary tool / artifact | Key signal |
| --- | --- | --- | --- |
| Did packets actually radiate, and what happened on air? | [DIAG-01](#diag-01) | nRF BLE Sniffer / Wireshark | `T_IFS` 150 ± 2 µs, SN/NESN poll repeats, LL payload length |
| Why did a link stall, retry, or drop? | [DIAG-02](#diag-02) | Post-run SRAM readout (`STATS`, `HOST_STATS`, etc.) | `TX_LATE`, `RX_BACKPRESSURE`, `DUP`, `RETX`, `SUPV`, `BRIDGE_FAIL` |
| Will firmware overflow SRAM or stack at runtime? | [DIAG-03](#diag-03) | `ram-mem.x` + watermark + `-Zemit-stack-sizes` | `_stack_start - _ebss`, watermark, nested call-path sum |
| Did a refactor move hot code out of `.highcode` or break DMA? | [DIAG-04](#diag-04) | `llvm-objdump -h` / `llvm-nm` | `.highcode` symbols, CH573 `0x2000_4000..0x2000_8000` DMA bounds |
| Does an LL/HCI change hold across all chip feature combinations? | [DIAG-05](#diag-05) | `Harness` + `FakeRadio` + `cargo test --lib` | Determinism at timer wrap (`u32::MAX`) & full chip matrix |
| Does the build survive repeated connects and 30-min holds? | [DIAG-06](#diag-06) | `short-run` / `long-run` / `long-run-1800` + BlueZ / dual-board | 10/10 reconnects, 1,800 s hold, `SUPV = 0`, `errors = 0` |
| Is poor RSSI / RX sensitivity our RF driver or the board? | [DIAG-07](#diag-07) | Same-board vendor EVT library A/B | Focus RSSI delta (e.g., −89 dBm vs −60 dBm) |
| Do bonds and connections recover from faults? | [DIAG-08](#diag-08) | `bond-fault` / `FakeRadio` | Bond reload, disconnect reasons, no rearm until RF stop is confirmed |

---

## DIAG-01
**On-air sniffer verification**

**When to use**: Any RF bring-up, `T_IFS` tuning, DLE payload length check, LE 2M update, CSA #2, or disconnect/supervision failure ([PIT-RF-01](pitfalls.md#pit-rf-01), [PIT-RF-04](pitfalls.md#pit-rf-04), [PIT-RF-05](pitfalls.md#pit-rf-05), [PIT-LL-04](pitfalls.md#pit-ll-04)).

**Procedure**:
1. Never treat `TX_DONE` or a local timeout as proof of radiation; capture on air with an nRF BLE Sniffer (or second receiver).
2. Measure `T_IFS` from the end of one packet to the start of the reply for `SCAN_RSP`, empty replies and long ATT responses. Core 5.4 Vol 6 Part B §4.2.1 specifies **150 ± 2 µs**. Historical sniffer readings span 147–152 µs. Recheck outliers such as 147 µs with a calibrated timebase and report measurement uncertainty before judging compliance.
3. Check **SN/NESN** on consecutive Central polls:
   - If an empty poll repeats with unchanged SN/NESN before a long response, check `TX_LATE` and capture gaps before attributing the retry to RF loss.
4. Check **on-air LL payload lengths**:
   - Check individual LL Data PDUs in each direction. Large GATT transfers can still use 27-byte fragments. The largest observed payload gives a lower bound on the effective octet limit.
   - For nonempty encrypted Data PDUs, subtract the 4-byte MIC from the cleartext LL Length field to recover payload size. Decode encrypted LL control opcodes only with a decrypted capture.
   - Verify effective TX and RX octet **and time** limits from the [HCI LE Data Length Change event](../src/hci/connection.rs) or controller state. Cross-check both peers' `LL_LENGTH_REQ/RSP` fields when visible and account for the active PHY ([PIT-LL-05](pitfalls.md#pit-ll-05)).
5. Check control procedures (`LL_PHY_REQ/RSP`, `LL_LENGTH_REQ/RSP`, `LL_TERMINATE_IND` ACK) and channel sequence (CSA #2 hopping vs CSA #1).
6. **Sniffer tooling caveats**:
   - `nrfutil-ble-sniffer --follow-by-name` resolves the name only once at startup; prefer `--follow <addr> random` and wait for `Sending follow request`.
   - The sniffer may skip events or show `state=Idle`. Use firmware counters (`DIAG-02`) for packet counts and the sniffer for `T_IFS` / sequence checks.
   - In `tshark`, `nordic_ble.event_counter` is also populated (`0`) on advertising frames; filter connection frames by non-empty `nordic_ble.direction` and check the PDU type before excluding frames. The first connection event can also have counter zero.
   - Do not trust sniffer-decoded `CONNECT_IND` `ChSel` or channel map fields; verify CSA #2 by computing the channel identifier from the connection AA and comparing expected hops per event counter.

---

## DIAG-02
**SRAM telemetry & link counter triage**

**When to use**: After any finite board run (`short-run`, `long-run`, `long-run-1800`) or when diagnosing stalls, retries, or intermittent disconnects ([PIT-RF-04](pitfalls.md#pit-rf-04), [PIT-LL-01](pitfalls.md#pit-ll-01), [PIT-LL-04](pitfalls.md#pit-ll-04)).

**Procedure**:
1. **Avoid debug probe reads during an active RF run**: `wlink dump/regs/status` and `probe-rs read` halt the core, break live RF timing, drift microsecond timers, and can return torn/inconsistent `RUN_US` or `stage` words. Wait for the full run window, take one dump and verify the parked stage defined by that firmware before resetting. For example, CH585 Trouble GATT uses stage 9. (Note: `wlink reset` clears `.bss` counters, and `wlink flash -e` may leave erased readback until power-cycle on some targets.)
   - **CH592 readback sanity check** (2026-12-31). A bulk reader reported a successful SRAM read at `0x2000_0000` yet the entire 26 KiB snapshot matched the first 26 KiB of the programmed Flash binary byte for byte. Compare against `llvm-objcopy -O binary` output if stage and counters look like instructions. Reject an aliased dump, including its apparent watermark. Use a reader with CH59X SRAM via DMI (verified with local wlink source revision `f358b36`, also labeled 0.1.3). Check the exact ELF, parked stage, elapsed time and paint pattern on a fresh finite run. A version string or a successful transfer alone cannot establish which memory was read.
2. Before claiming a new diagnostic word in `STATS[n]`, grep all `put(` / `diag_put(` calls (including multi-line calls) so you do not collide with an existing writer (e.g., channel-map words reading `0xFFFF_FFFF`).
3. Once parked, read the telemetry symbols in SRAM with the target’s debug probe (`STATS`, `HOST_STATS`, `X1_STATS`, `PHY_STATS`, `SECURE_STATS`, `PRIVACY_STATS` as exposed by the example):

| Counter | Interpretation & triage rule |
| --- | --- |
| `TX_LATE` | Response missed radio start deadline. Check `.highcode` placement (`DIAG-04`), Flash XIP stalls, or pre-RX ACL staging (`PIT-RF-04`, `PIT-RF-06`). |
| `RX_BACKPRESSURE` | Link layer dropped/NACKed RX frame due to busy control/RX path. Check `control_fifo_2` and deferred RX copy (`PIT-LL-01`). |
| `DUP` / `RETX` | Always compare against `TX_LATE` and sniffer captures (`DIAG-01`): every `TX_LATE` also increments `RETX` when the next event retries (`PIT-LL-04`). |
| `SUPV` / `BRIDGE_FAIL` | Supervision timeouts or soft-HCI bridge failures. Target `0` on acceptance runs; investigate `tx_done_timeout_us` (`PIT-RF-05`) or missed control instants (`PIT-LL-02`). |
| `HOST_STATS` | Verify `connections == disconnects`, expected GATT `reads`/`writes`/`value`, and `errors == 0`. |

---

## DIAG-03
**Three-layer stack & call-path auditing**

**When to use**: Any change to 18 KiB CH573 or 32 KiB CH582 firmware, crypto/SMP, HCI buffer capacities, or `Cargo.toml` release profiles ([PIT-MEM-01](pitfalls.md#pit-mem-01), [PIT-MEM-02](pitfalls.md#pit-mem-02), [PIT-MEM-03](pitfalls.md#pit-mem-03)).

**Three-layer check**:

1. **Link-time static gap & `ASSERT`**:
   - Keep `ASSERT(_stack_start - _ebss >= ...)` in the example's `ram-mem.x` (e.g. `14,500 B` for CH582 `ch582-trouble-gatt`).
2. **Runtime stack-paint watermark**:
   - Use the example’s stack-paint routine only where supported. Protect active frames and mask interrupts while painting unused space. Read the watermark after stress and compare the measured margin with the example’s budget.
3. **Static call-path audit (`-Zemit-stack-sizes`)**:
   - Inspect frame sizes and call edges before flashing. For a diagnostic build, run from the example directory with `BIN` set to its binary name and `ELF` to the output path. Preserve all required flags and feature selections.
     ```sh
     cargo +nightly rustc --locked --release --bin "${BIN:?}" -- -Zemit-stack-sizes
     llvm-readelf --stack-sizes --demangle "${ELF:?}" | sort -rn -k2 | head -n 40
     llvm-objdump -d -C "${ELF:?}"
     ```
   - Cross-check `llvm-readelf --stack-sizes` with `llvm-objdump -d -C` along the deepest non-tail call chain (especially async task `poll` frames + crypto/CMAC callees, plus executor and interrupt overhead). Remember that global `opt-level = "z"` can shrink one large outer frame while pushing stack into callees ([PIT-MEM-02](pitfalls.md#pit-mem-02)).

---

## DIAG-04
**`.highcode` section, binary size & DMA window auditing**

**When to use**: After refactors touching `src/ll/`, `src/hci/`, `src/rf/`, `build.rs`, or example `Cargo.toml` features ([PIT-RF-02](pitfalls.md#pit-rf-02), [PIT-RF-04](pitfalls.md#pit-rf-04), [PIT-MEM-04](pitfalls.md#pit-mem-04)).

**Procedure**:
1. Set `ELF` to the firmware path and inspect `.highcode`, `.highcode_mem` and `.bss` sizes.
   ```sh
   llvm-objdump -h "${ELF:?}"
   llvm-nm --print-size --size-sort --demangle "${ELF:?}" | tail -n 40
   ```
2. Verify hot-path symbols (`respond`, `finish_rx`, `stage_next_host_acl`, `ch573` RX poll loop, `memcpy`/`memset` in `.highcode_mem`) remain in `.highcode*` rather than falling back to `.text` (Flash XIP).
3. **CH573 DMA check**: Verify the full extent of every radio TX/RX/ADV DMA buffer lies within `0x2000_4000..0x2000_8000` (14-bit addressable high 16 KiB; [PIT-RF-02](pitfalls.md#pit-rf-02)).

---

## DIAG-05
**Deterministic host `Harness` & multi-feature matrix testing**

**When to use**: Before pushing any change to `src/ll/`, `src/hci/`, `crates/wchble-trouble`, or `build.rs` ([PIT-LL-02](pitfalls.md#pit-ll-02), [PIT-LL-03](pitfalls.md#pit-ll-03), [PIT-HOST-02](pitfalls.md#pit-host-02)).

**Procedure**:
1. Write deterministic LL regressions in `src/ll/link/tests.rs` using `Harness` and `FakeRadio`, including timer-wrap boundaries (`Harness::new_at(u32::MAX - 500)`), missed RX, bad CRC, ACK ownership, and short idle guards.
2. For any new HCI command or LE Meta event in `src/hci/`, round-trip the serialized bytes through `bt_hci::FromHciBytes::from_hci_bytes_complete` in unit tests instead of relying solely on hand-written byte-offset assertions.
3. Use the [CI matrix](../.github/workflows/ci.yml) for the current feature sets and sibling dependency revisions. A local subset follows.
   ```sh
   cargo test --locked --lib --features controller
   cargo test --locked --lib --features ch583,controller,small-ram
   cargo test --locked --lib --features ch583,controller,small-ram,hci-packet-128
   cargo test --locked --lib --features ch573,controller,small-ram
   cargo test --locked --lib --features ch573,controller,small-ram,ch573-dle
   cargo test --locked --lib --features ch573,controller,small-ram,ch573-legacy-ll
   cargo test --locked --lib --features ch585,controller
   cargo test --locked --lib --features ch592,controller
   cargo test --locked --manifest-path crates/wchble-trouble/Cargo.toml --lib --features aes-ch583,rng,time-driver,client-att,hogp,bond-manager
   cargo fmt --check
   ```

---

## DIAG-06
**Finite-run automated board & dual-board verification**

**When to use**: Promoting any capability to `board-verified` or validating `T_IFS`/stability fixes on hardware ([PIT-SEC-03](pitfalls.md#pit-sec-03)).

**Procedure**:
1. Choose a finite run supported by the example. Check the duration and final stage in the selected build before reading SRAM ([DIAG-02](#diag-02)).
2. **Linux / macOS peer checks**:
   - Linux BlueZ: when checking for **no notification** after a rejected write, `StartNotify` can echo a subsequent read into the same callback. With Bleak 3, use `bluez={"use_start_notify": False}` on a characteristic supporting `AcquireNotify`. Expect an ATT error for a rejected Write Request and silence for a rejected Write Command ([PIT-HOST-03](pitfalls.md#pit-host-03)). Check unchanged read-back and firmware notification counts. Count `0x1B` notifications on a plaintext or decrypted trace. At MTU 247 BlueZ sends a 245-byte write using Prepare Write, so a server without queued writes may return `0x06` before the characteristic sees the value.
   - Linux BlueZ: multi-cycle connect, GATT read/write/notify, bonded reconnect (e.g., 10/10 cycles), and 1,800 s sustained connection holds.
   - macOS CoreBluetooth: always run peer scripts in the foreground or inside `tmux` (never under `nohup` or backgrounded shells, which suppress `didDiscover` callbacks silently), and rotate static identity addresses when changing GATT layouts so OS caching does not hide new characteristics.
3. **Dual-board & TX-only fixture checks**:
   - Central ↔ Peripheral interoperability (`ch582-central` / `ch573-central` against Trouble GATT peripheral).
   - Bidirectional DTM (`ch573-dtm` ↔ `ch582-dtm` on 1M; `ch582-dtm` ↔ `ch585` on 1M/2M).
   - When bringing up a new RX path (e.g., extended/periodic scan) before a full peer Host exists, drive a second board with a minimal TX-only fixture using the shared PDU builder and scheduled `tx_basic`.

---

## DIAG-07
**Same-board vendor library A/B isolation**

**When to use**: Unexplained RF failure where register init, RSSI, or baseband behavior diverges wildly from expected link budgets ([PIT-RF-03](pitfalls.md#pit-rf-03)).

**Procedure**:
1. Link the official WCH EVT `.a` library into a temporary diagnostic-only harness on the *same* physical board and antenna, compare RSSI / channel / baseband register state against the pure-Rust driver, and diff the init masks (`BB_DevInit`, `RFCTRL.SHUT`, TX power tables). Keep vendor-linked diagnostics strictly out of production crates.
2. When recovering constants from RISC-V disassembly, decode the full `lui` + `addi`/`ori` immediate as a 32-bit shifted value or mask (e.g., `lui a3, 5` is `0x0000_5000`, not `5`), and confirm the effect via calibration readback on silicon.

---

## DIAG-08
**Fault injection & recovery verification**

**When to use**: Validating DataFlash bond persistence and link-layer/host recovery paths ([PIT-LL-08](pitfalls.md#pit-ll-08), [PIT-SEC-02](pitfalls.md#pit-sec-02)).

**Procedure**:
1. **Truncated bond write (`bond-fault`)**: Use a dedicated test board with isolated bond storage. Enable `bond-fault` on `examples/ch582-trouble-gatt`, trigger a torn write via the control characteristic, reboot, and verify `BondManager` cleanly recovers the intact copy and completes bonded reconnect.
2. **Supervision timeout**. Establish a link, then stop peer traffic. When supervision expires first, expect one disconnect with `0x08`. Check advertising recovery separately if the application enables it.
3. **Unacknowledged local termination**. Queue `LL_TERMINATE_IND` and withhold its ACK. Expect `0x22` if `T_terminate` expires before or at the supervision deadline. If supervision expires first on an established link, expect `0x08`.
4. **Unconfirmed RF stop**. In the [link tests](../src/ll/link/tests.rs), force a close with `FakeRadio.stop_ok = false`. Expect `Control::StopTimeout` with no disconnect, radio rearm or advertising restart. Set `stop_ok = true` and retry. Verify exactly one close after the radio confirms idle.
5. **LL response timeout**. Run `cargo test --locked --lib --features ch585,controller procedure_timeout`. Keep acknowledging packets with valid Empty PDUs while withholding the required control response. Expect one HCI Disconnection Complete with reason `0x22` at 40 s, with no local `LL_TERMINATE_IND`. Verify that a new connection has no pending deadline.

### Procedure timing

[Core 5.4 Vol 6 Part B §§5.1–5.2](https://www.bluetooth.com/wp-content/uploads/Files/Specification/HTML/Core-54/out/en/low-energy-controller/link-layer-specification.html) defines the procedure response timer (`T_PRT`). Both roles use the [same per-link state](../src/ll/ctrl.rs). A fresh LL control PDU queued for transmission restarts a running timer. Repeated TX attempts, ACKs, received Empty PDUs and Host queue activity leave it unchanged. For encrypted TX, track the plaintext opcode through prefetch and start timing when the frame enters the TX sequence.

| Exchange | Start or restart | Completion |
|---|---|---|
| Feature exchange | Queue `LL_FEATURE_REQ` (Central) or `LL_PERIPHERAL_FEATURE_REQ` (Peripheral) | Receive `LL_FEATURE_RSP`. A crossed feature request does not satisfy the local request. |
| Data length update | Queue `LL_LENGTH_REQ` in either role | Receive a valid `LL_LENGTH_RSP`. A peer request updates limits separately. |
| Encryption start, Central | Queue `LL_ENC_REQ`, then restart when queuing the encrypted `LL_START_ENC_RSP` | Authenticate the Peripheral's `LL_START_ENC_RSP` or receive a matching rejection. `LL_ENC_RSP` alone leaves the timer running. |
| Encryption start, Peripheral | Accept `LL_ENC_REQ`, restart on queuing `LL_ENC_RSP` and `LL_START_ENC_REQ` | Authenticate the Central's `LL_START_ENC_RSP`. A missing-key rejection waits for its ACK. |

A matching `LL_UNKNOWN_RSP` ends the unsupported procedure. A response sent to a peer's feature or length request does not start a new wait. Connection Update and Channel Map Update are exempt. The Peripheral stops waiting for a PHY update on a valid `LL_PHY_UPDATE_IND`, even if its Instant is later. The Host's 30 s connection-parameter request limit is separate from `T_PRT`.

Compare the earliest deadline across supervision, `T_terminate` and `T_PRT` using wrapping microsecond arithmetic. In the scheduler, `CloseCause::ProcedureTimeout` distinguishes a missing control response from an unacknowledged local termination. Both yield [LL Response Timeout (0x22)](https://www.bluetooth.com/wp-content/uploads/Files/Specification/HTML/Core-54/out/en/architecture,-mixing,-and-conventions/controller-error-codes.html).

The [link layer](../src/ll/link.rs) can report `0x1f` for an HCI bridge failure. Keep that fault separate from the timeout and RF stop cases.

---

## Pre-PR verification & privacy checklist

Check locally before submitting and review CI results before merging.
- [ ] Host unit-test matrix (`DIAG-05`) and `cargo fmt --check` pass locally and the relevant CI jobs pass before merge.
- [ ] Any tight-SRAM build checks `ram-mem.x` assertions and stack-size / watermark evidence (`DIAG-03`).
- [ ] Documentation (`README.md`, `FAMILIES.md`, `docs/support-matrix.md`, `docs/ble-capability-parity.md`, `BACKLOG.md`, example READMEs) matches actual measured scope — unverified or `SRAM-limited` items are marked honestly.
- [ ] **Privacy hygiene**: `git diff origin/main..HEAD` and PR descriptions contain zero local/private hardware identifiers (no host Bluetooth/Wi-Fi MACs, debug probe serial numbers, hostnames, local home directory paths, or serial-port paths); use generic labels such as `CH582M board`, `CH573 board`, `Linux BlueZ`.
