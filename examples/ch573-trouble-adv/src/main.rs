//! Minimal CH573 P5 Host: SoftRunner + Trouble advertising, connection, GATT.
//!
//! Single unencrypted link; one custom service (`0xFFF0` / `0xFFF1`) with
//! read, write and notify. No SMP, 2M, DLE or multi-connection.

#![no_std]
#![no_main]

#[cfg(feature = "host-self-test")]
mod self_test;

// Local to this firmware. Staging a Host ACL copies a whole TxAcl, even
// for a short ATT reply. The flash memcpy pushed response preparation
// past 200 us at 60 MHz. Keep both aligned and byte copies in SRAM.
// SAFETY: RV32 C memcpy ABI. a0 returns the original destination. Only
// caller-saved registers are clobbered. Word accesses require both
// pointers aligned and four bytes remaining. No reads beyond the source.
core::arch::global_asm!(
    r#"
    .pushsection .highcode, "ax"
    .balign 4
    .global memcpy
    .type memcpy, @function
memcpy:
    mv   t0, a0
    or   t1, a0, a1
    andi t1, t1, 3
    bnez t1, 3f
    li   t1, 4
    bltu a2, t1, 3f
2:
    lw   t2, 0(a1)
    sw   t2, 0(t0)
    addi a2, a2, -4
    addi a1, a1, 4
    addi t0, t0, 4
    bgeu a2, t1, 2b
3:
    beqz a2, 5f
4:
    lbu  t2, 0(a1)
    sb   t2, 0(t0)
    addi a2, a2, -1
    addi a1, a1, 1
    addi t0, t0, 1
    bnez a2, 4b
5:
    ret
    .size memcpy, . - memcpy
    .popsection
"#
);

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

use ch5xx_hal as hal;
use ch5xx_hal::rcc;
use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Instant, Timer};
use qingke_rt as _;
use static_cell::StaticCell;
use trouble_host::advertise::{Advertisement, AdvertisementParameters};
use trouble_host::prelude::*;
use wchble::crypto::Aes128;
use wchble::hci::link::{LinkExtras, RunnerHost};
use wchble::hci::SoftRunner;
use wchble::ll::conn::ConnectParams;
use wchble::ll::link::{self, Control, Session, X1Snapshot};
use wchble::rf::family::ch573::{
    link_done_lag_ticks, link_stop_max_us, link_stop_timeout_cmd, Ch573Radio, RxPoll,
};
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::{LinkRadio, PhyMode, Radio};
use wchble::time::InstantUs;

/// Disconnect reason reported when the radio did not confirm idle.
const UNCONFIRMED_STOP_REASON: u8 = 0x1f;
/// HCI status for a Reset the RF owner could not carry out.
const HCI_HARDWARE_FAILURE: u8 = 0x03;
/// 5 ms ticks (about 2 s) before a stalled Host queue is flagged.
const FLUSH_TICKS: u16 = 400;

const ADV_AA: u32 = 0x8e89_bed6;
const ADV_CRC_INIT: u32 = 0x55_5555;

/// Static random address C2:FF:EE:00:00:75 (two MSBs of the last octet = 11).
const RAND_ADDR: [u8; 6] = [0x75, 0x00, 0x00, 0xEE, 0xFF, 0xC2];

/// Optional pull-back from the RX_DONE poll stamp (V208-style). Mac A/B on
/// 2026-12-17 held ~8 s with 0 and with 30; keep 0 until a peer needs it.
const CONNECT_IND_POLL_LAG_US: u32 = 0;
/// Pull-back applied to the SCAN_RSP poll stamp before `SCAN_RSP_IFS_OFFSET_US`.
/// Kept at 0: the measured T_IFS correction lives entirely in that offset.
const SCAN_RSP_POLL_LAG_US: u32 = 0;
/// SCAN_RSP software deadline from the poll stamp less `SCAN_RSP_POLL_LAG_US`.
/// Like data responses, timestamp RX_DONE in SRAM before reading metadata.
const SCAN_RSP_IFS_OFFSET_US: u32 = 120;

/// Readable so a halted dump shows which lag this image used.
#[no_mangle]
#[used]
pub static CONNECT_IND_POLL_LAG: u32 = CONNECT_IND_POLL_LAG_US;
#[no_mangle]
#[used]
pub static SCAN_RSP_POLL_LAG: u32 = SCAN_RSP_POLL_LAG_US;
#[no_mangle]
#[used]
pub static SCAN_RSP_IFS_OFFSET: u32 = SCAN_RSP_IFS_OFFSET_US;

/// Custom GATT service (16-bit) and value characteristic for the P5 milestone.
const P5_SERVICE_UUID: u16 = 0xfff0;
const P5_VALUE_UUID: u16 = 0xfff1;

/// GATT counters: 0 reads, 1 writes, 2 notifications queued, 3 other ATT,
/// 4 last written u32, 5 disconnect events, 6 GATT attaches, 7 last four Host
/// disconnect reasons, newest in the low byte.
#[no_mangle]
#[used]
pub static GATTSTATS: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

fn gatt_stat(slot: usize, value: u32) {
    if let Some(s) = GATTSTATS.get(slot) {
        s.store(value, Ordering::Relaxed);
    }
}

fn gatt_add(slot: usize) {
    if let Some(s) = GATTSTATS.get(slot) {
        s.fetch_add(1, Ordering::Relaxed);
    }
}

type BleStack = Stack<'static, wchble::hci::SoftController, DefaultPacketPool>;

static RX_DMA: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
// TX storage is static: a stop that cannot confirm idle must not free a frame
// the LLE may still be reading (see `Radio::tx_basic`).
// The link and advertiser never own the radio together. During advertising
// reserve two disjoint, word-aligned regions for ADV_IND and SCAN_RSP.
const ADV_BYTES: usize = 40;
static TX_BUF: StaticCell<DmaBuf<MAX_PDU>> = StaticCell::new();
static RADIO: StaticCell<Ch573Radio> = StaticCell::new();
static RESOURCES: StaticCell<HostResources<DefaultPacketPool, 1, 1>> = StaticCell::new();
static SOFT: StaticCell<SoftRunner> = StaticCell::new();
static STACK: StaticCell<BleStack> = StaticCell::new();
/// Built from `main` into BSS: constructing on the advertise-task poll frame
/// overflowed the CH573 executor stack.
type GattServer = AttributeServer<'static, NoopRawMutex, DefaultPacketPool, 10, 1>;
static GATT_STORAGE: StaticCell<[u8; 4]> = StaticCell::new();
static GATT_SERVER: StaticCell<GattServer> = StaticCell::new();
static GATT_VALUE: StaticCell<Characteristic<u32>> = StaticCell::new();
static GAP_NAME: [u8; 8] = *b"ch573-p5";
static GAP_APPEARANCE: [u8; 2] = [0, 0];

// RAM-readable diagnostics: probe-rs read the symbol after halting.
// 0 stage, 1 poll iters, 2 adv_enabled, 3 pdu len, 4 tx ok, 5 tx err,
// 6 bursts, 7 last HCI failure, 8..15 newest HCI commands, 16 host state.
// 17 panic marker, 18..22 panic location, 23..29 stack-pointer probes,
// 37/39 controller/advertise spawn failures, 46/47 session loop/continue,
// 50..58 CONNECT_IND facts, 59 map[4],
// 60/61 event-0 arm and post-arm offset from the anchor (us, signed),
// 62 executor wake lateness (us, signed), 63 miss time offset from anchor.
// 64..66 host control/rx/tx spawn failures, 67..69 host task state
// (1=entered, 2=run returned), 70 SCAN_REQ validate fail, 71 SCAN_RSP build miss.
// 38 unconfirmed-stop Host notice flushed (1) or still queued (0).
// CONNECT_IND_POLL_LAG is a separate symbol (µs subtracted from poll end).
#[no_mangle]
#[used]
pub static P5STATS: [AtomicU32; 72] = [const { AtomicU32::new(0) }; 72];

/// Anchor of the event the engine is about to serve, for trace offsets.
static STEP_ANCHOR: AtomicU32 = AtomicU32::new(0);

/// SCAN_REQ answers: sent, and failed (late or engine error).
static SCAN_RSP_TX: AtomicU32 = AtomicU32::new(0);
static SCAN_RSP_ERR: AtomicU32 = AtomicU32::new(0);

fn stat(slot: usize, value: u32) {
    P5STATS[slot].store(value, Ordering::Relaxed);
}

/// Current stack pointer, for locating the init-time stack high-water mark.
fn sp() -> u32 {
    let v: u32;
    // SAFETY: `sp` is a plain integer read; no memory is touched.
    unsafe { core::arch::asm!("mv {}, sp", out(reg) v) };
    v
}

fn stat_add(slot: usize) {
    P5STATS[slot].fetch_add(1, Ordering::Relaxed);
}

/// Shared-link engine counters, separate from the example's own stage slots.
/// Keep through RX backpressure (31). Local slots 0..5 record skipped events,
/// max successful stop (µs), timed-out CMD bits, last RX event/channel/header,
/// recent SN/NESN pairs and the close event counter.
#[no_mangle]
#[used]
pub static LINKSTATS: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];

/// Example-side extras for the shared Peripheral engine. No security, no
/// persistence, no app future: the Host runs as a separate embassy task.
struct Extras;

impl LinkExtras for Extras {
    type Aes = Aes128;

    fn local_features(&self) -> [u8; 8] {
        [0; 8]
    }

    fn stat_inc(&mut self, slot: usize) {
        if let Some(s) = LINKSTATS.get(slot) {
            s.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn stat_put(&mut self, slot: usize, value: u32) {
        if let Some(s) = LINKSTATS.get(slot) {
            s.store(value, Ordering::Relaxed);
        }
    }
    fn stat_get(&self, slot: usize) -> u32 {
        LINKSTATS.get(slot).map_or(0, |s| s.load(Ordering::Relaxed))
    }
    fn sec_inc(&mut self, _slot: usize) {}
    fn sec_put(&mut self, _slot: usize, _value: u32) {}

    fn trace(
        &mut self,
        now_us: u32,
        kind: u32,
        event: u16,
        channel: u8,
        header: u8,
        _len: u8,
        a: u32,
        b: u32,
    ) {
        // Kind 3 runs after the timed reply. Save the last eight exchanges
        // so a sniffer losing the channel map does not erase all ACK history.
        if kind == 3 {
            LINKSTATS[3].store(
                u32::from(event) | (u32::from(channel) << 16) | (u32::from(header) << 24),
                Ordering::Relaxed,
            );
            let history = LINKSTATS[4].load(Ordering::Relaxed);
            let pair = u32::from((header >> 2) & 3) | (b & 0x0c);
            LINKSTATS[4].store((history << 4) | pair, Ordering::Relaxed);
        } else if kind == 6 {
            LINKSTATS[1].store(link_stop_max_us(), Ordering::Relaxed);
            LINKSTATS[5].store(u32::from(event), Ordering::Relaxed);
        }
        // Kind 8 reports the first exchange. `a` is the receive entry time
        // and `b` the post-arm time. Offsets from the predicted anchor show
        // whether the event window opened on time.
        if kind == 8 {
            let anchor = STEP_ANCHOR.load(Ordering::Relaxed);
            if event == 0 {
                P5STATS[60].store(a.wrapping_sub(anchor), Ordering::Relaxed);
                P5STATS[61].store(b.wrapping_sub(anchor), Ordering::Relaxed);
            }
            P5STATS[63].store(now_us.wrapping_sub(anchor), Ordering::Relaxed);
        }
    }

    fn diag_acl_raw(&mut self, _llid: u8, _payload: &[u8], _ciphertext: bool) {}
    fn diag_acl_plain(&mut self, _llid: u8, _payload: &[u8]) {}
    fn diag_control_opcode(&mut self, _opcode: u8) {}
    fn note_bad_pdu(&mut self, _header: u8, _len: usize) {}
    fn note_rx_frame(&mut self, _len: usize) {}
    fn note_rx_oversize(&mut self) {}
    fn note_start_req_queued(&mut self) {}
    fn note_start_rsp_queued(&mut self) {}
    fn diag_skipped_event(&mut self) {
        self.stat_inc(0); // Skipped events, distinct from shared slot 63 (bridge failure).
    }

    fn publish_x1(&mut self, _snapshot: &X1Snapshot) {}

    fn idle_gap(&mut self, _soft: &mut SoftRunner, _deadline: u32, _until: u32) {
        // Return to the async loop so the Host task can run between events.
    }
    fn after_close(&mut self, _soft: &mut SoftRunner) {}
    fn on_disconnect_request(&mut self, reason: u8) {
        P5STATS[31].store(u32::from(reason), Ordering::Relaxed);
    }
    fn pre_iteration(&mut self) {}
}

extern "C" {
    static _ebss: u8;
}

/// µs clock over the free-running SysTick counter.
///
/// The HAL time driver owns TMR0, so SysTick is free. Going through embassy's
/// `Instant` costs tens of microseconds per call (two 64-bit divisions and a
/// mutex), which pushed the first connection-event arm past the central's
/// first packet. This path is one MMIO read plus a 64-bit multiply.
struct EmbassyClock {
    state: UnsafeCell<ClockState>,
}

struct ClockState {
    last: u32,
    elapsed: u64,
    micros_q32: u32,
}

// SAFETY: the executor is single-threaded, all callers run in thread mode,
// and no interrupt touches this clock.
unsafe impl Sync for EmbassyClock {}

fn raw_ticks() -> u32 {
    // SysTick counts down; flip it so differences stay positive.
    u32::MAX - hal::pac::SYSTICK.cntl().read().cntl()
}

impl EmbassyClock {
    const fn new() -> Self {
        Self {
            state: UnsafeCell::new(ClockState {
                last: 0,
                elapsed: 0,
                micros_q32: 1,
            }),
        }
    }

    fn start(&self) {
        let hz = rcc::clocks().sysclk.0.max(1_000_000);
        // SAFETY: called once from `main` before the clock is shared.
        let st = unsafe { &mut *self.state.get() };
        st.last = raw_ticks();
        st.elapsed = 0;
        st.micros_q32 = ((1_000_000u64 << 32) / u64::from(hz)) as u32;
    }
}

impl InstantUs for EmbassyClock {
    // Keep the RX polling loop and the TX deadline on the same SRAM clock
    // path. Inlining duplicates it into both flash and SRAM.
    #[link_section = ".highcode"]
    #[inline(never)]
    fn now_us(&self) -> u32 {
        // SAFETY: same single-threaded contract as `start`.
        let st = unsafe { &mut *self.state.get() };
        let raw = raw_ticks();
        st.elapsed = st
            .elapsed
            .wrapping_add(u64::from(raw.wrapping_sub(st.last)));
        st.last = raw;
        (st.elapsed.wrapping_mul(u64::from(st.micros_q32)) >> 32) as u32
    }

    fn delay_us(&self, us: u32) {
        let start = self.now_us();
        while self.now_us().wrapping_sub(start) < us {
            core::hint::spin_loop();
        }
    }
}

static CLOCK: EmbassyClock = EmbassyClock::new();

/// xorshift32 for the 0-10 ms advertising delay; reseeded from SysTick.
static ADV_RAND: AtomicU32 = AtomicU32::new(0x2545_f491);

fn adv_delay_us() -> u32 {
    let mut x = ADV_RAND.load(Ordering::Relaxed);
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    ADV_RAND.store(x, Ordering::Relaxed);
    (x >> 8) % 10_001
}

// Only enter after rx_poll has serviced the payload event and reloaded
// the counted window. Keep the final RX_DONE poll in SRAM so flash layout
// and bookkeeping in rx_poll do not shift the scan response.
#[link_section = ".highcode"]
#[inline(never)]
fn wait_rx_done(radio: &mut Ch573Radio, clock: &EmbassyClock, deadline: u32) -> u32 {
    loop {
        let done = radio.rx_state().done;
        let now = clock.now_us();
        if done || now.wrapping_sub(deadline) as i32 >= 0 {
            return now;
        }
    }
}

#[embassy_executor::task]
async fn controller_task(
    soft: &'static mut SoftRunner,
    radio: &'static mut Ch573Radio,
    clock: &'static EmbassyClock,
    rx: &'static mut DmaBuf<RX_DMA_MIN>,
    tx_buf: &'static mut DmaBuf<MAX_PDU>,
) -> ! {
    let mut next_tx = Instant::now();
    let mut was_enabled = false;
    let mut adv_len = 0usize;
    let mut session: Option<Session<Aes128>> = None;
    // Per-connection budget; `P5_BUDGET_SECS` allows a 31-minute hold budget.
    let mut finish = 0u32;
    // Terminate starts one supervision window before `finish`, so the peer
    // sees LL_TERMINATE_IND instead of waiting out its own timeout.
    let mut terminate_at = 0u32;
    let mut terminating = false;
    // Some while an unconfirmed stop is being flushed to the Host: ticks left
    // before the diagnostic flags a stalled Host queue.
    let mut flush: Option<u16> = None;

    loop {
        stat_add(1);
        let _ = soft.pump_once();
        if let Some(ticks) = flush {
            // Park only once the Host has the events; a full queue keeps pumping.
            if !soft.host_event_pending() {
                stat(38, 1);
                loop {
                    core::future::pending::<()>().await;
                }
            }
            if ticks == 0 {
                stat(38, 2);
            }
            flush = Some(ticks.saturating_sub(1));
            Timer::after(Duration::from_millis(5)).await;
            continue;
        }
        stat(7, soft.last_command_failure().unwrap_or(0));
        for (i, cmd) in soft.command_log().iter().enumerate() {
            stat(8 + i, *cmd);
        }

        if let Some(s) = session.as_mut() {
            stat(30, 1);
            stat_add(46);
            STEP_ANCHOR.store(s.event_start_us(), Ordering::Relaxed);
            let now = clock.now_us();
            if !terminating && now.wrapping_sub(terminate_at) as i32 >= 0 {
                let mut host = RunnerHost::new(soft, Extras);
                // 0x13 on air; the local Host sees 0x16. A Host disconnect that
                // was accepted first keeps its own reason.
                s.request_owner_terminate(&mut host, now);
                terminating = true;
            }
            let control = {
                let mut host = RunnerHost::new(soft, Extras);
                // SAFETY: rx/tx are static cells and this task parks on StopTimeout.
                unsafe { link::step_budget(s, &mut host, radio, clock, rx, tx_buf, finish) }
            };
            let next_anchor = s.event_start_us();
            if s.take_event_served() {
                stat_add(48);
            }
            match control {
                Control::Continue => stat_add(47),
                Control::Closed(reason) => {
                    stat(31, u32::from(reason));
                    session = None;
                    was_enabled = false;
                    adv_len = 0;
                }
                Control::Finish => {
                    // Cap reached before any terminate PDU was queued: close
                    // locally (0x16). A running T_terminate ends via Closed.
                    let closed = {
                        let mut host = RunnerHost::new(soft, Extras);
                        link::close_session(&mut host, radio, clock, s, 0x16)
                    };
                    if closed {
                        stat(31, 0x16);
                        session = None;
                        was_enabled = false;
                        adv_len = 0;
                    } else {
                        flush = Some(queue_unconfirmed_stop(soft));
                    }
                }
                Control::StopTimeout => {
                    // Unconfirmed stop: the shared close did not run. Fail a
                    // pending HCI Reset, tell the Host the link ended, then park
                    // with the radio and buffers untouched.
                    flush = Some(queue_unconfirmed_stop(soft));
                }
                other => {
                    let code = match other {
                        Control::Reset => 0xfffe,
                        _ => 0xfffb,
                    };
                    stat(31, code);
                    session = None;
                    was_enabled = false;
                    adv_len = 0;
                }
            }
            // Sleep until shortly before the next anchor, then let `step`
            // spin into its prepare point. A fixed 100 us yield lets the
            // executor oversleep past the window, which reads as a deaf link.
            if session.is_some() {
                let now = clock.now_us();
                let wake = next_anchor.wrapping_sub(2_000);
                let delta = wake.wrapping_sub(now) as i32;
                let wait = if delta > 100 { delta as u64 } else { 100 };
                Timer::after(Duration::from_micros(wait)).await;
                stat(62, clock.now_us().wrapping_sub(wake));
            }
            continue;
        }

        stat(30, 0);
        if !soft.adv_enabled() {
            was_enabled = false;
            adv_len = 0;
            Timer::after(Duration::from_millis(5)).await;
            continue;
        }

        stat(2, 1);
        // Substitute a peer before arming RF and finish through the
        // regular unconfirmed-stop notification and park path.
        if cfg!(feature = "host-self-test") {
            #[cfg(feature = "host-self-test")]
            self_test::exercise(soft).await;
            flush = Some(queue_unconfirmed_stop(soft));
            continue;
        }

        // Each advertising exchange confirms stop before we reuse these
        // bytes for the link. StopTimeout parks without touching the buffer.
        let (adv_buf, rsp_buf) = tx_buf.0.split_at_mut(ADV_BYTES);
        if !was_enabled {
            was_enabled = true;
            next_tx = Instant::now();
            if let Some(n) = soft.build_adv_pdu(adv_buf) {
                adv_len = n;
            }
            stat(3, adv_len as u32);
        }

        if adv_len == 0 || Instant::now() < next_tx {
            Timer::after(Duration::from_millis(1)).await;
            continue;
        }

        stat(40, 1);
        stat(41, clock.now_us());
        // The advertising interval is start-to-start; capture the event start
        // before the channels are serviced, not the time this loop resumes.
        let event_start = Instant::now();
        radio.shut();
        stat(40, 2);
        let mut channels = [0u8; 3];
        let mut channel_count = 0usize;
        for ch in soft.adv_channels() {
            if channel_count < channels.len() {
                channels[channel_count] = ch;
                channel_count += 1;
            }
        }

        let mut connected = None;
        for &ch in &channels[..channel_count] {
            stat(44, u32::from(ch));
            stat(42, sp());
            if radio.set_channel(ch).is_err() {
                continue;
            }
            radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
            stat(40, 3);
            stat(41, clock.now_us());
            // The CONNECT_IND arrives one T_IFS after the advertisement, so the
            // RX window must be chained to the TX; arming after TX returns is
            // already too late on this part.
            // SAFETY: `adv_buf` and `rx` stay alive and unchanged for the call;
            // the call either arms one counted window or stops the engine.
            let armed = unsafe {
                radio.tx_then_listen_counted(clock, &adv_buf[..adv_len], None, &mut rx.0, 4_000)
            };
            if armed.is_err() {
                stat_add(5);
                // The failed arm may have left TX/RX DMA active.
                if !radio.stop(clock) {
                    record_unconfirmed_stop();
                    core::future::pending::<()>().await
                }
                radio.shut();
                continue;
            }
            stat_add(4);
            stat(40, 4);
            stat(41, clock.now_us());

            let poll_deadline = clock.now_us().wrapping_add(3_000);
            let mut hit = None;
            let mut timed_out = false;
            let mut done_at = None;
            while (clock.now_us().wrapping_sub(poll_deadline) as i32) < 0 {
                // SAFETY: the window was armed above and is serviced here.
                match unsafe { radio.rx_poll() } {
                    RxPoll::Armed if radio.rx_payload_reloaded() => {
                        done_at = Some(wait_rx_done(radio, clock, poll_deadline));
                    }
                    RxPoll::Armed => {}
                    RxPoll::Done { len, crc_ok, .. } => {
                        let end = done_at.unwrap_or_else(|| clock.now_us());
                        hit = Some((usize::from(len) + 2, crc_ok, end));
                        break;
                    }
                    RxPoll::Timeout => {
                        timed_out = true;
                        break;
                    }
                }
            }
            stat(40, 5);
            stat(41, clock.now_us());
            stat(
                43,
                if hit.is_some() {
                    1
                } else if timed_out {
                    2
                } else {
                    3
                },
            );
            match hit {
                Some((len, crc_ok, end)) => {
                    let pdu = &rx.0[..len];
                    if !pdu.is_empty() && pdu[0] & 0x0f == 0x05 {
                        stat_add(32);
                        let own = soft.ll.adv.own_addr;
                        let random = soft.ll.adv.random_addr;
                        match ConnectParams::parse(pdu, crc_ok, own, random) {
                            Ok(params) => {
                                stat_add(33);
                                stat(
                                    49,
                                    u32::from_le_bytes([
                                        params.channel_map[0],
                                        params.channel_map[1],
                                        params.channel_map[2],
                                        params.channel_map[3],
                                    ]),
                                );
                                stat(59, u32::from(params.channel_map[4]));
                                // The link engine expects the radio to carry
                                // the connection AA/CRC from the first event.
                                radio.set_aa_crc(params.access_addr, params.crc_init);
                                // Poll Done lags the air end; schedule from the
                                // corrected stamp (V208-style fixed offset).
                                let air_end = end.wrapping_sub(CONNECT_IND_POLL_LAG_US);
                                connected = Some((params, air_end));
                            }
                            Err(_) => stat_add(34),
                        }
                    } else if !pdu.is_empty() && pdu[0] & 0x0f == 0x03 {
                        stat_add(35);
                        // Scheduled SCAN_RSP at corrected_end + T_IFS, not a
                        // computed deadline after further poll work.
                        if soft.ll.adv.validate_scan_req(pdu, crc_ok) {
                            if let Some(n) = soft.ll.adv.build_scan_rsp(rsp_buf) {
                                let air_end = end.wrapping_sub(SCAN_RSP_POLL_LAG_US);
                                let sent = unsafe {
                                    radio.tx_basic(
                                        clock,
                                        &rsp_buf[..n],
                                        0,
                                        Some(air_end.wrapping_add(SCAN_RSP_IFS_OFFSET_US)),
                                    )
                                }
                                .is_ok();
                                if sent {
                                    SCAN_RSP_TX.fetch_add(1, Ordering::Relaxed);
                                } else {
                                    SCAN_RSP_ERR.fetch_add(1, Ordering::Relaxed);
                                }
                            } else {
                                stat_add(71); // build_scan_rsp None
                            }
                        } else {
                            stat_add(70); // SCAN_REQ failed validate
                        }
                    } else {
                        // Any other advertising-channel PDU.
                        stat_add(35);
                    }
                }
                None => stat_add(36),
            }
            // SCAN_RSP or the listen window may still own the DMA.
            if !radio.stop(clock) {
                record_unconfirmed_stop();
                core::future::pending::<()>().await
            }
            radio.shut();
            if connected.is_some() {
                break;
            }
            clock.delay_us(500);
        }

        if let Some((params, end)) = connected {
            stat(40, 7);
            for slot in &LINKSTATS[3..6] {
                slot.store(0, Ordering::Relaxed);
            }
            let chsel = soft.ll.adv.chsel;
            // `end` is already poll_stamp − CONNECT_IND_POLL_LAG_US.
            // Budget starts at acceptance, not at task startup.
            let s = Session::new(params, chsel, end, end, [0u8; 12], [0u8; 8]);
            // A budget shorter than one T_terminate is stretched so the
            // handshake is never cut off by the hard cap.
            (terminate_at, finish) = link::budget_schedule(
                clock.now_us(),
                // Keep the diagnostic budget a data-only change. Folding
                // the value here changes the flash polling loop layout.
                *core::hint::black_box(&CONNECTION_BUDGET_US),
                params.timeout,
                params.interval,
            );
            terminating = false;
            stat(50, link_done_lag_ticks());
            stat(51, s.event_start_us().wrapping_sub(end));
            stat(52, u32::from(params.interval));
            stat(
                53,
                u32::from(params.win_offset) | (u32::from(params.win_size) << 16),
            );
            stat(54, params.access_addr);
            stat(55, params.crc_init);
            stat(56, u32::from(params.hop));
            stat(57, u32::from(params.chsel));
            stat(58, u32::from(params.timeout));
            session = Some(s);
            continue;
        }

        stat_add(6);
        stat(40, 6);
        stat(41, clock.now_us());
        // Start-to-start: the requested interval plus a fresh 0-10 ms advDelay,
        // anchored at the event start (not at the end of the last channel).
        let interval_us = soft.adv_interval_us().clamp(20_000, 200_000) + adv_delay_us();
        stat(45, interval_us);
        next_tx = event_start + Duration::from_micros(u64::from(interval_us));
    }
}

// `Runner::run` select3's rx/control/tx in one future. On CH573 that
// overflowed the ~4 KiB executor stack during HCI init (no-LTO panic at
// `host.rs:1346`). Split like the Trouble API intends so each leg is a
// smaller task.
#[embassy_executor::task]
async fn host_control_task(
    mut control: ControlRunner<'static, wchble::hci::SoftController, DefaultPacketPool>,
) -> ! {
    // Slot 67: 1=entered, 2=run returned (should not).
    stat(67, 1);
    let _ = control.run().await;
    stat(67, 2);
    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}

#[embassy_executor::task]
async fn host_rx_task(
    mut rx: RxRunner<'static, wchble::hci::SoftController, DefaultPacketPool>,
) -> ! {
    stat(68, 1);
    let _ = rx.run().await;
    stat(68, 2);
    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}

#[embassy_executor::task]
async fn host_tx_task(
    mut tx: TxRunner<'static, wchble::hci::SoftController, DefaultPacketPool>,
) -> ! {
    stat(69, 1);
    let _ = tx.run().await;
    stat(69, 2);
    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}

#[embassy_executor::task]
async fn advertise_task(
    stack: &'static BleStack,
    server: &'static GattServer,
    value: &'static Characteristic<u32>,
) -> ! {
    let mut peripheral = stack.peripheral();
    let adv_data = [
        0x02, 0x01, 0x06, // Flags: LE General Discoverable + BR/EDR Not Supported
        0x09, 0x09, b'c', b'h', b'5', b'7', b'3', b'-', b'p', b'5',
    ];
    // Non-empty SCAN_RSP so active scanners (incl. Android reassembly) get a
    // complete name after SCAN_REQ; timing still has to hit ~150 µs T_IFS.
    let scan_data = [0x09, 0x09, b'c', b'h', b'5', b'7', b'3', b'-', b'p', b'5'];

    let mut params = AdvertisementParameters::default();
    // Requested 50 ms; the radio task then adds 0-10 ms advDelay (about
    // 50-60 ms). Denser than 100 ms for Android LOW_LATENCY scan windows.
    params.interval_min = Duration::from_millis(50);
    params.interval_max = Duration::from_millis(50);
    params.own_addr_kind = Some(AddrKind::RANDOM);

    loop {
        match peripheral
            .advertise(
                &params,
                Advertisement::ConnectableScannableUndirected {
                    adv_data: &adv_data,
                    scan_data: &scan_data,
                },
            )
            .await
        {
            Ok(advertiser) => {
                stat(16, 2);
                match advertiser.accept().await {
                    Ok(connection) => {
                        stat(16, 3);
                        let Ok(gatt) = connection.with_attribute_server(server) else {
                            // Dropping `connection` disconnects.
                            stat(16, 5);
                            Timer::after(Duration::from_millis(100)).await;
                            continue;
                        };
                        gatt_add(6);
                        loop {
                            match gatt.next().await {
                                GattConnectionEvent::Disconnected { reason } => {
                                    stat(16, 6);
                                    let history = GATTSTATS[7].load(Ordering::Relaxed);
                                    gatt_stat(7, (history << 8) | u32::from(reason.into_inner()));
                                    gatt_add(5);
                                    break;
                                }
                                GattConnectionEvent::Gatt { event } => {
                                    let mut pending_read = false;
                                    let mut pending_write = None;
                                    match &event {
                                        GattEvent::Read(read) if read.handle() == value.handle => {
                                            pending_read = true;
                                        }
                                        GattEvent::Write(write)
                                            if write.handle() == value.handle =>
                                        {
                                            pending_write = Some((
                                                write.validate(0, 4).is_ok(),
                                                write.value(value).ok(),
                                            ));
                                        }
                                        _ => {}
                                    }
                                    match event.accept() {
                                        Ok(reply) => {
                                            reply.send().await;
                                            if pending_read {
                                                gatt_add(0);
                                            } else if let Some((true, Some(v))) = pending_write {
                                                gatt_add(1);
                                                gatt_stat(4, v);
                                                // Trouble also returns Ok for an unsubscribed peer.
                                                if value.should_notify(&gatt)
                                                    && value.notify(&gatt, &v, false).await.is_ok()
                                                {
                                                    gatt_add(2);
                                                }
                                            } else {
                                                gatt_add(3);
                                            }
                                        }
                                        Err(_) => {
                                            // Like the other Host examples,
                                            // treat a failed accept as fatal:
                                            // leave the session so the link drops.
                                            gatt_add(3);
                                            break;
                                        }
                                    }
                                }
                                GattConnectionEvent::RequestConnectionParams(request) => {
                                    // Peripheral-only: `accept` needs `central`
                                    // or `connection-params-update`.
                                    let _ = request.reject(&stack).await;
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(_) => stat(16, 4),
                }
            }
            Err(_) => stat(16, 1),
        }
        Timer::after(Duration::from_millis(100)).await;
    }
}

/// Per-connection budget in µs; readable from a halted dump.
#[no_mangle]
#[used]
pub static CONNECTION_BUDGET_US: u32 = parse_budget_secs(option_env!("P5_BUDGET_SECS")) * 1_000_000;

/// `P5_BUDGET_SECS` at build time, else the 30-minute milestone budget.
const fn parse_budget_secs(value: Option<&str>) -> u32 {
    let Some(text) = value else {
        return 30 * 60;
    };
    let bytes = text.as_bytes();
    let mut secs = 0u32;
    let mut i = 0;
    while i < bytes.len() {
        assert!(bytes[i] >= b'0' && bytes[i] <= b'9', "P5_BUDGET_SECS");
        secs = secs * 10 + (bytes[i] - b'0') as u32;
        i += 1;
    }
    assert!(secs > 0 && secs <= 31 * 60, "P5_BUDGET_SECS range");
    secs
}

fn record_unconfirmed_stop() {
    LINKSTATS[1].store(link_stop_max_us(), Ordering::Relaxed);
    LINKSTATS[2].store(link_stop_timeout_cmd(), Ordering::Relaxed);
    stat(31, 0xfffc);
}

/// Queues Disconnection Complete. The controller loop pumps it out, then parks.
fn queue_unconfirmed_stop(soft: &mut SoftRunner) -> u16 {
    record_unconfirmed_stop();
    // A pending or later HCI_Reset fails while the radio may still run.
    soft.unconfirmed_stop(UNCONFIRMED_STOP_REASON, HCI_HARDWARE_FAILURE);
    FLUSH_TICKS
}

/// Built out of line: constructing `SoftRunner` on the poll frame costs more
/// stack than the CH573 has, so keep that temporary in its own frame.
#[inline(never)]
fn init_soft() -> &'static mut SoftRunner {
    let dst = SOFT.uninit().as_mut_ptr();
    // SAFETY: `uninit()` handed out uninitialized, writable storage.
    let soft = unsafe {
        SoftRunner::new_in_place(dst);
        &mut *dst
    };
    soft.set_bd_addr([0x00, 0x00, 0x00, 0xC2, 0xFF, 0xEE]);
    soft.set_random_addr(RAND_ADDR);
    soft
}

#[inline(never)]
fn init_resources() -> &'static mut HostResources<DefaultPacketPool, 1, 1> {
    RESOURCES.init_with(HostResources::new)
}

#[inline(never)]
fn init_gatt() -> (&'static GattServer, &'static Characteristic<u32>) {
    let storage = GATT_STORAGE.init([0u8; 4]);
    let mut table: AttributeTable<'static, NoopRawMutex, 10> = AttributeTable::new();
    let mut gap = table.add_service(Service::new(0x1800u16));
    let _ = gap.add_characteristic_ro(0x2a00u16, &GAP_NAME);
    let _ = gap.add_characteristic_ro(0x2a01u16, &GAP_APPEARANCE);
    gap.build();
    table.add_service(Service::new(0x1801u16)).build();
    let mut vendor = table.add_service(Service::new(P5_SERVICE_UUID));
    let value = vendor
        .add_characteristic(
            P5_VALUE_UUID,
            &[
                CharacteristicProp::Read,
                CharacteristicProp::Write,
                CharacteristicProp::Notify,
            ],
            0u32,
            storage,
        )
        .build();
    vendor.build();
    let server = GATT_SERVER.init(AttributeServer::new(table));
    let value = GATT_VALUE.init(value);
    (server, value)
}

#[embassy_executor::main(entry = "ch5xx_hal::entry")]
async fn main(spawner: Spawner) -> ! {
    stat(23, sp());
    // The time driver owns TMR0; this slice uses no other singleton.
    drop(hal::init(rcc::Config::PLL_60MHZ.into()));
    CLOCK.start();
    ADV_RAND.store(raw_ticks() | 1, Ordering::Relaxed);

    // The radio's seeded RX scratch is separate from the link's RX buffer, so
    // the radio can keep its `'static` borrow and the link engine still owns
    // the receive window buffer.
    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let rx = RX_DMA.init(DmaBuf::zeroed());
    let radio = match Ch573Radio::new(&mut scratch.0) {
        Ok(r) => RADIO.init(r),
        Err(_) => {
            stat(0, 9);
            loop {
                Timer::after(Duration::from_secs(1)).await;
            }
        }
    };
    if radio.init(&CLOCK).is_err() {
        stat(0, 10);
        loop {
            Timer::after(Duration::from_secs(1)).await;
        }
    }
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    stat(0, 2);
    stat(24, sp());

    let controller = wchble::hci::new();
    stat(0, 3);
    let soft = init_soft();
    stat(0, 4);
    stat(25, sp());

    let address = Address::random(RAND_ADDR);
    stat(26, sp());
    let resources = init_resources();
    stat(0, 5);
    stat(27, sp());
    let stack = STACK.init_with(|| {
        trouble_host::new(controller, resources)
            .set_random_address(address)
            .build()
    });
    let stack: &'static BleStack = stack;
    stat(0, 6);
    stat(28, sp());
    let (gatt_server, gatt_value) = init_gatt();
    #[cfg(feature = "host-self-test")]
    self_test::set_handles(gatt_value);
    stat(0, 8);

    let tx_buf = TX_BUF.init(DmaBuf::zeroed());
    match controller_task(soft, radio, &CLOCK, rx, tx_buf) {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(37, 2),
    }
    let (host_rx, host_control, host_tx) = stack.runner().split();
    match host_control_task(host_control) {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(64, 1),
    }
    match host_rx_task(host_rx) {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(65, 1),
    }
    match host_tx_task(host_tx) {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(66, 1),
    }
    match advertise_task(stack, gatt_server, gatt_value) {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(39, 2),
    }
    stat(0, 7);

    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    P5STATS[29].store(sp(), Ordering::Relaxed);
    if let Some(loc) = info.location() {
        P5STATS[18].store(loc.line(), Ordering::Relaxed);
        P5STATS[19].store(loc.column(), Ordering::Relaxed);
        let file = loc.file().as_bytes();
        P5STATS[20].store(file.as_ptr() as usize as u32, Ordering::Relaxed);
        P5STATS[21].store(file.len() as u32, Ordering::Relaxed);
    }
    P5STATS[17].store(0xdead_0001, Ordering::Relaxed);
    let ebss = core::ptr::addr_of!(_ebss) as usize;
    P5STATS[22].store(ebss as u32, Ordering::Relaxed);
    loop {
        core::hint::spin_loop();
    }
}
