//! Minimal CH592 Host slice: SoftRunner + Trouble Host drives legacy ADV_IND.
//!
//! The Host owns advertising through HCI; the radio task executes the
//! controller's TX requests, listens for CONNECT_IND after each ADV_IND, and
//! runs the shared link engine until the peer disconnects. GATT is the next
//! P5 slice, not part of this image.

#![no_std]
#![no_main]

use core::cell::UnsafeCell;
use portable_atomic::{AtomicU32, Ordering};

use ch5xx_hal as hal;
use ch5xx_hal::rcc;
use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Instant, Timer};
use portable_atomic as _;
use qingke_rt as _;
use static_cell::StaticCell;
use trouble_host::advertise::{Advertisement, AdvertisementParameters};
use trouble_host::prelude::*;
use wchble::crypto::Aes128;
use wchble::hci::link::{LinkExtras, RunnerHost};
use wchble::hci::SoftRunner;
use wchble::ll::conn::ConnectParams;
use wchble::ll::link::{self, Control, Session, X1Snapshot};
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, Backend, LinkRadio, PhyMode, Radio};
use wchble::time::InstantUs;

const ADV_AA: u32 = 0x8e89_bed6;
const ADV_CRC_INIT: u32 = 0x55_5555;

/// Static random address C2:FF:EE:00:00:92 (two MSBs of the last octet = 11).
const RAND_ADDR: [u8; 6] = [0x92, 0x00, 0x00, 0xEE, 0xFF, 0xC2];

type BleStack = Stack<'static, wchble::hci::SoftController, DefaultPacketPool>;

static RX_DMA: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
// TX storage is static: a stop that cannot confirm idle must not free a frame
// the LLE may still be reading (see `Radio::tx_basic`).
static ADV_BUF: StaticCell<DmaBuf<64>> = StaticCell::new();
static RSP_BUF: StaticCell<DmaBuf<64>> = StaticCell::new();
static TX_BUF: StaticCell<DmaBuf<MAX_PDU>> = StaticCell::new();
static RADIO: StaticCell<Backend> = StaticCell::new();
static RESOURCES: StaticCell<HostResources<DefaultPacketPool, 1, 1>> = StaticCell::new();
static SOFT: StaticCell<SoftRunner> = StaticCell::new();
static STACK: StaticCell<BleStack> = StaticCell::new();
/// Built from `main` into BSS. The CH585 client looks for this service.
type GattServer = AttributeServer<'static, NoopRawMutex, DefaultPacketPool, 12, 1>;
static GATT_STORAGE: StaticCell<[u8; 4]> = StaticCell::new();
static GATT_SERVER: StaticCell<GattServer> = StaticCell::new();
static GATT_VALUE: StaticCell<Characteristic<u32>> = StaticCell::new();
static GAP_NAME: [u8; 10] = *b"ch592-host";
static GAP_APPEARANCE: [u8; 2] = [0, 0];
/// 128-bit service the local CH585 central discovers.
const SERVICE_UUID: Uuid = Uuid::new_long(0x00001000_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
const VALUE_UUID: Uuid = Uuid::new_long(0x00001001_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
/// GATT counters: 0 reads, 1 writes, 2 notifies, 3 other ATT, 4 last write.
#[no_mangle]
#[used]
pub static GATTSTATS: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

fn gatt_add(slot: usize) {
    if let Some(s) = GATTSTATS.get(slot) {
        s.fetch_add(1, Ordering::Relaxed);
    }
}

fn gatt_stat(slot: usize, value: u32) {
    if let Some(s) = GATTSTATS.get(slot) {
        s.store(value, Ordering::Relaxed);
    }
}

// RAM-readable diagnostics: probe-rs read the symbol after halting.
// 0 stage, 1 poll iters, 2 adv_enabled, 3 pdu len, 4 tx ok, 5 tx err,
// 6 bursts, 7 last HCI failure, 8..16 newest HCI commands, 16 host state.
// 17 panic marker, 18..22 panic location, 23..29 stack-pointer probes,
// 37..39 task spawn failures, 50..58 CONNECT_IND facts, 59 map[4],
// 60/61 event-0 arm and post-arm offset from the anchor (us, signed),
// 62 executor wake lateness (us, signed), 63 miss time offset from anchor.
// Slot 16 is rewritten when advertising restarts. Slot 22 is the panic _ebss.
// Slot 64 counts Host accepts and survives a later return to advertising.
#[no_mangle]
#[used]
pub static P5STATS: [AtomicU32; 65] = [const { AtomicU32::new(0) }; 65];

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
/// Slots above the array are dropped by `Extras`; no engine logic depends on
/// a high slot, only diagnostics.
static LINKSTATS: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];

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
        _channel: u8,
        _header: u8,
        _len: u8,
        a: u32,
        b: u32,
    ) {
        // Kind 8 is the missed first exchange: `a` is the receive entry time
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
        self.stat_inc(63);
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
    // CH592 SysTick counts up. The CH573 clock this was copied from counts down.
    hal::pac::SYSTICK.cntl().read().cntl()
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

#[embassy_executor::task]
async fn controller_task(
    soft: &'static mut SoftRunner,
    radio: &'static mut Backend,
    clock: &'static EmbassyClock,
    rx: &'static mut DmaBuf<RX_DMA_MIN>,
    adv_buf: &'static mut DmaBuf<64>,
    rsp_buf: &'static mut DmaBuf<64>,
    tx_buf: &'static mut DmaBuf<MAX_PDU>,
) -> ! {
    let mut next_tx = Instant::now();
    let mut was_enabled = false;
    let mut adv_len = 0usize;
    let mut session: Option<Session<Aes128>> = None;
    // The single-link milestone runs for at most 30 minutes per connection.
    let mut finish = 0u32;

    loop {
        stat_add(1);
        let _ = soft.pump_once();
        stat(7, soft.last_command_failure().unwrap_or(0));
        for (i, cmd) in soft.command_log().iter().enumerate() {
            stat(8 + i, *cmd);
        }

        if let Some(s) = session.as_mut() {
            stat(30, 1);
            stat_add(46);
            STEP_ANCHOR.store(s.event_start_us(), Ordering::Relaxed);
            let control = {
                let mut host = RunnerHost::new(soft, Extras);
                // SAFETY: rx/tx are static cells and this task parks on StopTimeout.
                unsafe { link::step(s, &mut host, radio, clock, rx, tx_buf, finish) }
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
                    // The per-connection budget expired: run the shared close so
                    // the Host publishes Disconnection Complete (local host,
                    // 0x16) and can advertise again.
                    let closed = {
                        let mut host = RunnerHost::new(soft, Extras);
                        link::close_session(&mut host, radio, clock, s, 0x16)
                    };
                    if closed {
                        stat(31, 0x16);
                        session = None;
                        was_enabled = false;
                        adv_len = 0;
                    }
                }
                Control::StopTimeout => {
                    // Unconfirmed stop: park with the radio and buffers untouched.
                    stat(31, 0xfffc);
                    core::future::pending::<()>().await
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
        if !was_enabled {
            was_enabled = true;
            next_tx = Instant::now();
            if let Some(n) = soft.build_adv_pdu(&mut adv_buf.0) {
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
            // Build before TX so the window can open within T_IFS. Prime after
            // TX, because TX points the DMA at the advertisement.
            let rsp_len = soft.ll.adv.build_scan_rsp(&mut rsp_buf.0).unwrap_or(0);
            // CH592 has no chained TX-then-listen helper. Send the
            // advertisement, prime the scan response, then open the RX window.
            // SAFETY: `adv_buf` stays alive for the call.
            let sent = unsafe { radio.tx_basic(clock, &adv_buf.0[..adv_len], 0, None) };
            if sent.is_err() {
                stat_add(5);
                if !radio.stop(clock) {
                    stat(31, 0xfffc);
                    core::future::pending::<()>().await
                }
                radio.shut();
                continue;
            }
            stat_add(4);
            if rsp_len >= 2 {
                // SAFETY: `rsp_buf` stays the DMA source until `respond` or `stop`.
                unsafe { radio.prime_response(&rsp_buf.0[..rsp_len]) };
            }
            stat(40, 4);
            stat(41, clock.now_us());

            let mut hit = None;
            let mut timed_out = false;
            let mut capture_at = None;
            radio.clear_rx_status();
            let window_half_us = 600 * 2;
            // SAFETY: `rx` stays the DMA target until `stop`.
            if unsafe { radio.rx_basic(clock, &mut rx.0, window_half_us) }.is_ok() {
                // Keep the no-capture window at the length that previously saw CONNECT_IND.
                let deadline = clock.now_us().wrapping_add(700);
                loop {
                    let state = radio.rx_state();
                    let now = clock.now_us();
                    if state.done {
                        let len = (usize::from(rx.0[1]) + 2).min(rx.0.len());
                        hit = Some((len, state.crc_ok, now));
                        break;
                    }
                    // Reload the window on address capture, same as link::receive.
                    if capture_at.is_none() && state.captured {
                        radio.note_capture(now);
                        capture_at = Some(now);
                    }
                    let expired = match capture_at {
                        Some(at) => now.wrapping_sub(at) >= 700,
                        None => (now.wrapping_sub(deadline) as i32) >= 0,
                    };
                    if expired {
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
                                connected = Some((params, end));
                            }
                            Err(_) => stat_add(34),
                        }
                    } else if !pdu.is_empty() && pdu[0] & 0x0f == 0x03 {
                        stat_add(35);
                        // A scannable advertiser answers SCAN_REQ with a
                        // SCAN_RSP one T_IFS after the request completes.
                        if soft.ll.adv.validate_scan_req(pdu, crc_ok) && rsp_len >= 2 {
                            // SAFETY: the primed buffer stays at this address.
                            let sent =
                                unsafe { radio.respond(clock, &rsp_buf.0[..rsp_len], end) }.is_ok();
                            if sent {
                                SCAN_RSP_TX.fetch_add(1, Ordering::Relaxed);
                            } else {
                                SCAN_RSP_ERR.fetch_add(1, Ordering::Relaxed);
                            }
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
                stat(31, 0xfffc);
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
            let chsel = soft.ll.adv.chsel;
            // `end` is the CONNECT_IND completion time the anchor is built
            // from; the budget starts at acceptance, not at task startup.
            let s = Session::new(params, chsel, end, end, [0u8; 12], [0u8; 8]);
            finish = clock.now_us().wrapping_add(30 * 60 * 1_000_000);
            stat(50, 0);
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

#[embassy_executor::task]
async fn host_task(stack: &'static BleStack) -> ! {
    let mut runner = stack.runner();
    let _ = runner.run().await;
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
        0x0b, 0x09, b'c', b'h', b'5', b'9', b'2', b'-', b'h', b'o', b's', b't',
    ];

    let mut params = AdvertisementParameters::default();
    params.interval_min = Duration::from_millis(100);
    params.interval_max = Duration::from_millis(100);
    params.own_addr_kind = Some(AddrKind::RANDOM);

    loop {
        match peripheral
            .advertise(
                &params,
                Advertisement::ConnectableScannableUndirected {
                    adv_data: &adv_data,
                    scan_data: &[],
                },
            )
            .await
        {
            Ok(advertiser) => {
                stat(16, 2);
                match advertiser.accept().await {
                    Ok(connection) => {
                        P5STATS[64].fetch_add(1, Ordering::Relaxed);
                        stat(16, 3);
                        let Ok(gatt) = connection.with_attribute_server(server) else {
                            stat(16, 5);
                            Timer::after(Duration::from_millis(100)).await;
                            continue;
                        };
                        loop {
                            match gatt.next().await {
                                GattConnectionEvent::Disconnected { .. } => {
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
                                        GattEvent::Write(write) if write.handle() == value.handle => {
                                            pending_write = Some((
                                                write.validate(0, 4).is_ok(),
                                                write.value(value).ok(),
                                            ));
                                        }
                                        _ => {}
                                    }
                                    match event.accept() {
                                        Ok(reply) => {
                                            let _ = reply.send().await;
                                            if pending_read {
                                                gatt_add(0);
                                            } else if let Some((true, Some(v))) = pending_write {
                                                gatt_add(1);
                                                gatt_stat(4, v);
                                            } else {
                                                gatt_add(3);
                                            }
                                        }
                                        Err(_) => {
                                            gatt_add(3);
                                            gatt_add(5);
                                            break;
                                        }
                                    }
                                }
                                GattConnectionEvent::RequestConnectionParams(request) => {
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
        // Let the controller retire the link before re-arming advertising.
        Timer::after(Duration::from_millis(100)).await;
    }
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
    // The CH585 client reads 0x2a before it writes 0x2b.
    let storage = GATT_STORAGE.init(0x2au32.to_le_bytes());
    let mut table: AttributeTable<'static, NoopRawMutex, 12> = AttributeTable::new();
    let mut gap = table.add_service(Service::new(0x1800u16));
    let _ = gap.add_characteristic_ro(0x2a00u16, &GAP_NAME);
    let _ = gap.add_characteristic_ro(0x2a01u16, &GAP_APPEARANCE);
    gap.build();
    table.add_service(Service::new(0x1801u16)).build();
    let mut vendor = table.add_service(Service::new(SERVICE_UUID));
    let value = vendor
        .add_characteristic(
            VALUE_UUID,
            &[
                CharacteristicProp::Read,
                CharacteristicProp::Write,
                CharacteristicProp::Notify,
            ],
            0x2au32,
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
    // CH592 is QingKe V4C. The HAL selects the V3C runtime, which writes
    // CORECFGR 0x25; with that value a CSR 0x800 mask leaves mstatus.MIE set.
    // Vendor startup writes 0x1f, and then the same mask clears MIE.
    unsafe {
        core::arch::asm!("csrw 0xbc0, {0}", in(reg) 0x1fu32);
    }
    // The time driver owns TMR0; this slice uses no other singleton.
    drop(hal::init(
        rcc::Config::hse_nearest(ch5xx_hal::time::Hertz(60_000_000)).into(),
    ));
    CLOCK.start();
    ADV_RAND.store(raw_ticks() | 1, Ordering::Relaxed);

    // The radio's seeded RX scratch is separate from the link's RX buffer, so
    // the radio can keep its `'static` borrow and the link engine still owns
    // the receive window buffer.
    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let rx = RX_DMA.init(DmaBuf::zeroed());
    let radio = match new_radio_with_dma(&mut scratch.0) {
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
    stat(0, 8);

    let adv_buf = ADV_BUF.init(DmaBuf::zeroed());
    let rsp_buf = RSP_BUF.init(DmaBuf::zeroed());
    let tx_buf = TX_BUF.init(DmaBuf::zeroed());
    match controller_task(soft, radio, &CLOCK, rx, adv_buf, rsp_buf, tx_buf) {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(37, 2),
    }
    match host_task(stack) {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(38, 2),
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
