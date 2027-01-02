//! CH32V208 BLE peripheral: SoftRunner + Trouble Host drive the shared link
//! engine over `Ch32v208Radio`. No GATT services in this image.

#![no_std]
#![no_main]

use core::cell::UnsafeCell;
#[cfg(feature = "secure")]
use core::future::pending;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU32, Ordering};

use ch32_hal as hal;
#[cfg(feature = "secure")]
use ch32_hal::adc::{Adc, Pga, SampleTime, Temperature};
#[cfg(feature = "secure")]
use ch32_hal::flash::Flash;
use ch32_hal::interrupt;
use ch32_hal::rcc::{
    AHBPrescaler, APBPrescaler, Config as RccConfig, HsPllSource, Hse, HseMode, LsConfig, Pll,
    PllMul, PllPreDiv, PllSource, Sysclk,
};
use ch32_hal::time::Hertz;
use ch32_hal::try_println as println;
use embassy_executor::Spawner;
#[cfg(feature = "secure")]
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Instant, Timer};
use heapless::Vec;
use qingke_rt as _;
use static_cell::StaticCell;
use trouble_host::advertise::{Advertisement, AdvertisementParameters};
use trouble_host::prelude::*;
use wchble::crypto::Aes128;
use wchble::hci::link::{LinkExtras, RunnerHost};
use wchble::hci::SoftRunner;
#[cfg(feature = "x2-ext-adv-beacon")]
use wchble::ll::adv::{ExtAdvState, PeriodicAdvState};
use wchble::ll::conn::ConnectParams;
#[cfg(feature = "2m")]
use wchble::ll::ctrl::FEATURE_LE_2M_PHY;
use wchble::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ;
use wchble::ll::ctrl::FEATURE_LE_CSA2;
#[cfg(feature = "dle")]
use wchble::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION;
#[cfg(feature = "secure")]
use wchble::ll::ctrl::FEATURE_LE_ENCRYPTION;
use wchble::ll::link::{self, Control, RxResult, Session, X1Snapshot};
use wchble::rf::family::ch32v208::Ch32v208Radio;
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::{LinkRadio, PhyMode, Radio};
use wchble::time::InstantUs;

/// `RCC_AHBPeriph_BLE_CRC` — AHBPCENR bits 17/18 (BLE) + bit 6 (CRC).
const RCC_AHB_BLE_CRC: u32 = 0x0003_0040;
const RCC_AHBPCENR: *mut u32 = 0x4002_1014 as *mut u32;
/// `OSC->HSE_CAL_CTRL` (AHBPERIPH_BASE + 0x202C).
const OSC_HSE_CAL_CTRL: *mut u32 = 0x4002_202C as *mut u32;

const ADV_AA: u32 = 0x8e89_bed6;
const ADV_CRC_INIT: u32 = 0x55_5555;

/// Nordic UART Service: the Android probe writes RX and subscribes to TX.
const NUS_SERVICE_UUID: Uuid =
    Uuid::new_long(0x6e400001_b5a3_f393_e0a9_e50e24dcca9eu128.to_le_bytes());
const NUS_RX_UUID: Uuid = Uuid::new_long(0x6e400002_b5a3_f393_e0a9_e50e24dcca9eu128.to_le_bytes());
const NUS_TX_UUID: Uuid = Uuid::new_long(0x6e400003_b5a3_f393_e0a9_e50e24dcca9eu128.to_le_bytes());

/// Static random address C1:FF:EE:00:00:42 (last octet bits 7..6 = 11).
const RAND_ADDR: [u8; 6] = [0x42, 0x00, 0x00, 0xEE, 0xFF, 0xC1];

/// Listen window after an ADV_IND: 150 µs T_IFS + 352 µs CONNECT_IND + 98 µs margin.
const LISTEN_US: u32 = 150 + 352 + 98;
/// Capture-to-completion allowance for an advertising-channel PDU.
const CAPTURE_US: u32 = 500;
/// Hard cap on one connection, counted from acceptance.
const BUDGET_US: u32 = 30 * 60 * 1_000_000;

/// NUS RX is readable/writable only after encryption in secure builds.
#[cfg(feature = "secure")]
const VALUE_PERMISSION: PermissionLevel = PermissionLevel::EncryptionRequired;
#[cfg(not(feature = "secure"))]
const VALUE_PERMISSION: PermissionLevel = PermissionLevel::Allowed;

/// Delay the Peripheral Security Request so the central's own pairing flow
/// starts first (Android's GATT client has no SMP idle callback).
#[cfg(feature = "secure")]
const SECURITY_REQUEST_DELAY_MS: u64 = 2_000;

/// CSA #2 is always offered; encryption and the optional LL procedures only
/// when their feature is built.
const LOCAL_FEATURES: [u8; 8] = {
    let mut out = [0u8; 8];
    out[(FEATURE_LE_CSA2 / 8) as usize] |= 1 << (FEATURE_LE_CSA2 % 8);
    // P1: the Peripheral runs the Connection Parameters Request procedure
    // instead of the Central-only LL_CONNECTION_UPDATE_IND.
    out[(FEATURE_LE_CONNECTION_PARAM_REQ / 8) as usize] |=
        1 << (FEATURE_LE_CONNECTION_PARAM_REQ % 8);
    #[cfg(feature = "dle")]
    {
        out[(FEATURE_LE_DATA_LENGTH_EXTENSION / 8) as usize] |=
            1 << (FEATURE_LE_DATA_LENGTH_EXTENSION % 8);
    }
    #[cfg(feature = "2m")]
    {
        out[(FEATURE_LE_2M_PHY / 8) as usize] |= 1 << (FEATURE_LE_2M_PHY % 8);
    }
    #[cfg(feature = "secure")]
    {
        out[(FEATURE_LE_ENCRYPTION / 8) as usize] |= 1 << (FEATURE_LE_ENCRYPTION % 8);
    }
    out
};

type BleStack = Stack<'static, wchble::hci::SoftController, DefaultPacketPool>;

/// One connection, ATT + LE signaling channels, and a bond table sized to the
/// persisted list. Without `secure` the bond storage is not compiled in.
#[cfg(feature = "secure")]
type Resources = HostResources<DefaultPacketPool, 1, 2, 1, { wchble::storage::bond::MAX_BONDS }>;
#[cfg(not(feature = "secure"))]
type Resources = HostResources<DefaultPacketPool, 1, 1>;

static RX_DMA: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
// TX storage is static: a stop that cannot confirm idle must not free a frame
// the LLE may still be reading (see `Radio::tx_basic`).
static ADV_BUF: StaticCell<DmaBuf<64>> = StaticCell::new();
#[cfg(feature = "x2-ext-adv-beacon")]
static AUX_BUF: StaticCell<DmaBuf<257>> = StaticCell::new();
#[cfg(feature = "x2-ext-adv-beacon")]
static SYNC_BUF: StaticCell<DmaBuf<257>> = StaticCell::new();
static RSP_BUF: StaticCell<[u8; 16]> = StaticCell::new();
static TX_BUF: StaticCell<DmaBuf<MAX_PDU>> = StaticCell::new();
static RADIO: StaticCell<Ch32v208Radio> = StaticCell::new();
static RESOURCES: StaticCell<Resources> = StaticCell::new();
static SOFT: StaticCell<SoftRunner> = StaticCell::new();
static STACK: StaticCell<BleStack> = StaticCell::new();

// RAM-readable counters; the slot map is in README.md. `wlink dump` the symbol
// after halting, then reset before the next run.
#[no_mangle]
#[used]
pub static V208STATS: [AtomicU32; 76] = [const { AtomicU32::new(0) }; 76];

/// Anchor of the event the engine is about to serve, for trace offsets.
static STEP_ANCHOR: AtomicU32 = AtomicU32::new(0);

/// SCAN_RSP answers sent; failures are counted per error kind in `V208STATS`.
#[no_mangle]
#[used]
static SCAN_RSP_TX: AtomicU32 = AtomicU32::new(0);

/// GATT counters; the slot map is in README.md.
#[no_mangle]
#[used]
pub static GATTSTATS: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

/// Phase 2 test fixture counters (built with `x2-ext-adv-beacon`):
/// 0 stage (1 = running), 1 rounds, 2 primary TX ok, 3 AUX TX ok,
/// 4 primary errors, 5 AUX errors, 6 last AUX channel, 7 last AUX PHY.
#[cfg(feature = "x2-ext-adv-beacon")]
#[no_mangle]
#[used]
pub static X2STATS: [AtomicU32; 12] = [const { AtomicU32::new(0) }; 12];

#[cfg(feature = "secure")]
use embassy_crypto_rustcrypto as _;
#[cfg(feature = "secure")]
mod bond_store;
#[cfg(feature = "secure")]
use wchble_trouble::rng;

/// Bonding and connection-update counters; the slot map is in README.md.
#[cfg(feature = "secure")]
#[no_mangle]
#[used]
pub static BONDSTATS: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];

/// Diagnostic: the 128 ADC values and their co-sampled SysTick ticks, so the
/// entropy estimate can be computed from the raw samples.
#[cfg(all(feature = "secure", feature = "entropy-raw"))]
#[no_mangle]
#[used]
pub static ENTROPY_RAW: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];

#[cfg(feature = "secure")]
fn bond_set(slot: usize, value: u32) {
    BONDSTATS[slot].store(value, Ordering::Relaxed);
}

#[cfg(feature = "secure")]
fn bond_inc(slot: usize) {
    BONDSTATS[slot].fetch_add(1, Ordering::Relaxed);
}

fn gatt_inc(slot: usize) {
    GATTSTATS[slot].fetch_add(1, Ordering::Relaxed);
}

fn gatt_set(slot: usize, value: u32) {
    GATTSTATS[slot].store(value, Ordering::Relaxed);
}

fn stat(slot: usize, value: u32) {
    V208STATS[slot].store(value, Ordering::Relaxed);
}

fn stat_add(slot: usize) {
    V208STATS[slot].fetch_add(1, Ordering::Relaxed);
}

fn lstat(slot: usize, value: u32) {
    LINKSTATS[slot].store(value, Ordering::Relaxed);
}

fn lstat_add(slot: usize) {
    LINKSTATS[slot].fetch_add(1, Ordering::Relaxed);
}

fn lstat_or(slot: usize, bits: u32) {
    LINKSTATS[slot].fetch_or(bits, Ordering::Relaxed);
}

/// Save failures are rare; keep the reason readable from the counter dump.
#[cfg(feature = "secure")]
fn note_store_error(error: wchble::storage::StoreError) {
    use wchble::storage::{FlashError, StoreError};
    let code = match error {
        StoreError::Flash(FlashError::OutOfRange) => 1,
        StoreError::Flash(FlashError::Busy) => 2,
        StoreError::Flash(FlashError::Timeout) => 3,
        StoreError::Flash(FlashError::Verify) => 4,
        StoreError::PayloadTooLarge { .. } => 5,
        StoreError::BufferTooSmall { .. } => 6,
        StoreError::Injected => 7,
        StoreError::BadFormat => 8,
    };
    lstat(14, code);
    lstat(
        39,
        crate::bond_store::LAST_FLASH_ERROR.load(Ordering::Relaxed),
    );
}

/// Current stack pointer, for locating the controller task's high-water mark.
fn sp() -> u32 {
    let v: u32;
    // SAFETY: `sp` is a plain integer read; no memory is touched.
    unsafe { core::arch::asm!("mv {}, sp", out(reg) v) };
    v
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    V208STATS[29].store(sp(), Ordering::Relaxed);
    if let Some(loc) = info.location() {
        V208STATS[18].store(loc.line(), Ordering::Relaxed);
        V208STATS[19].store(loc.column(), Ordering::Relaxed);
        let file = loc.file().as_bytes();
        for (i, chunk) in file.chunks(4).take(4).enumerate() {
            let mut word = [0u8; 4];
            word[..chunk.len()].copy_from_slice(chunk);
            V208STATS[20 + i].store(u32::from_le_bytes(word), Ordering::Relaxed);
        }
    }
    V208STATS[17].store(0xdead_0001, Ordering::Relaxed);
    loop {
        core::hint::spin_loop();
    }
}

/// Shared-link engine counters, separate from the example's stage slots.
#[no_mangle]
#[used]
static LINKSTATS: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];

/// Shared-link security counters (SEC_* slots), incl. `SEC_LAST_ERROR`.
#[no_mangle]
#[used]
pub static SECSTATS: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];

/// Example-side hooks for the shared Peripheral engine: timers, counters and
/// radio glue. Secure builds add the RNG, bond store and persistence around it.
struct Extras;

impl LinkExtras for Extras {
    type Aes = Aes128;

    fn local_features(&self) -> [u8; 8] {
        LOCAL_FEATURES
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
    fn sec_inc(&mut self, slot: usize) {
        if let Some(s) = SECSTATS.get(slot) {
            s.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn sec_put(&mut self, slot: usize, value: u32) {
        if let Some(s) = SECSTATS.get(slot) {
            s.store(value, Ordering::Relaxed);
        }
    }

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
        // Kind 8 is the missed first exchange: `a` is the receive entry time and
        // `b` the post-arm time, both relative to the predicted anchor.
        if kind == 8 {
            let anchor = STEP_ANCHOR.load(Ordering::Relaxed);
            V208STATS[63].store(now_us.wrapping_sub(anchor), Ordering::Relaxed);
            if event == 0 {
                V208STATS[42].store(a.wrapping_sub(anchor), Ordering::Relaxed);
                V208STATS[43].store(b.wrapping_sub(anchor), Ordering::Relaxed);
            }
        }
    }

    fn diag_acl_raw(&mut self, _llid: u8, payload: &[u8], ciphertext: bool) {
        if ciphertext || payload.len() < 5 {
            return;
        }
        match u16::from_le_bytes([payload[2], payload[3]]) {
            0x0006 => {
                // Slot 44 belongs to the shared engine, so SMP counts live at
                // 50/45; the bitmasks keep the opcode sequence per run.
                lstat_add(50);
                lstat(45, u32::from(payload[4]));
                lstat_or(53, 1 << payload[4].min(31));
            }
            0x0004 => lstat_add(48),
            _ => {}
        }
    }
    fn diag_acl_plain(&mut self, _llid: u8, _payload: &[u8]) {
        lstat_add(13);
    }
    fn diag_acl_tx(&mut self, _llid: u8, payload: &[u8]) {
        lstat_add(61);
        if payload.len() < 5 {
            return;
        }
        match u16::from_le_bytes([payload[2], payload[3]]) {
            0x0006 => {
                lstat_add(46);
                lstat(47, u32::from(payload[4]));
                lstat_or(22, 1 << payload[4].min(31));
            }
            0x0004 => lstat_add(49),
            _ => {}
        }
    }
    fn diag_control_opcode(&mut self, opcode: u8) {
        // Received control-opcode mask (LINKSTATS 5): tells which
        // parameter procedure the peer used (0x00 update vs 0x0F request).
        if opcode < 32 {
            lstat_or(5, 1 << opcode);
        }
    }
    fn note_bad_pdu(&mut self, _header: u8, _len: usize) {}
    fn note_rx_frame(&mut self, _len: usize) {}
    fn note_rx_oversize(&mut self) {}
    fn note_start_req_queued(&mut self) {}
    fn note_start_rsp_queued(&mut self) {}
    fn diag_skipped_event(&mut self) {}

    fn publish_x1(&mut self, _snapshot: &X1Snapshot) {}

    fn idle_gap(&mut self, _soft: &mut SoftRunner, _deadline: u32, _until: u32) {
        // Return to the async loop so the Host task can run between events.
    }
    fn after_close(&mut self, _soft: &mut SoftRunner) {}
    fn on_disconnect_request(&mut self, reason: u8) {
        V208STATS[31].store(u32::from(reason), Ordering::Relaxed);
    }
    fn pre_iteration(&mut self) {}
}

/// µs clock over the free-running SysTick counter: one MMIO read plus a
/// multiply, which the polled link loop pays on every iteration.
struct FastClock {
    state: UnsafeCell<ClockState>,
}

struct ClockState {
    last: u32,
    elapsed: u64,
    micros_q32: u32,
}

// SAFETY: the executor is single-threaded, all callers run in thread mode,
// and no interrupt touches this clock.
unsafe impl Sync for FastClock {}

fn raw_ticks() -> u32 {
    hal::pac::SYSTICK.cntl().read()
}

impl FastClock {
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
        let hz = (hal::rcc::clocks().hclk.0 / 8).max(1_000_000);
        // SAFETY: called once from `main` before the clock is shared.
        let st = unsafe { &mut *self.state.get() };
        st.last = raw_ticks();
        st.elapsed = 0;
        st.micros_q32 = ((1_000_000u64 << 32) / u64::from(hz)) as u32;
    }
}

impl InstantUs for FastClock {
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

static CLOCK: FastClock = FastClock::new();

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

/// Phase 2 fixture: the X2a marker, one 128-byte manufacturer AD structure.
#[cfg(feature = "x2-ext-adv-beacon")]
fn x2_marker() -> [u8; 128] {
    let mut data = [0u8; 128];
    data[0] = 127;
    data[1] = 0xff;
    data[2] = b'W';
    data[3] = b'C';
    for (i, slot) in data.iter_mut().enumerate().take(124).skip(4) {
        *slot = (i * 7 + 5) as u8;
    }
    let mut crc = !0u32;
    for &byte in &data[..124] {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = u32::from(crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    data[124..128].copy_from_slice(&(!crc).to_le_bytes());
    data
}

#[cfg(feature = "x2-ext-adv-beacon")]
fn x2_stat(slot: usize, value: u32) {
    X2STATS[slot].store(value, Ordering::Relaxed);
}

#[cfg(feature = "x2-ext-adv-beacon")]
fn x2_add(slot: usize) {
    X2STATS[slot].fetch_add(1, Ordering::Relaxed);
}

/// One extended advertising round: ADV_EXT_IND on each primary channel with
/// its AUX_ADV_IND 600 µs later. Kept in `.highcode` so the AUX programming
/// fits before the scheduled start.
#[cfg(feature = "x2-ext-adv-beacon")]
#[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
#[inline(never)]
fn x2_adv_round(
    radio: &mut Ch32v208Radio,
    clock: &FastClock,
    ext: &ExtAdvState,
    #[cfg(feature = "x2-periodic-beacon")] periodic: &mut PeriodicAdvState,
    round: &mut u32,
    adv_buf: &mut [u8],
    aux_buf: &mut [u8],
    #[cfg(feature = "x2-periodic-beacon")] sync_buf: &mut [u8],
) -> Result<(), ()> {
    const PRIMARY_PREP_US: u32 = 300;
    const AUX_OFFSET_US: u32 = 600;
    // The primary advertising channel is always LE 1M; do not inherit the
    // AUX PHY from the previous round.
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    let aux_phy = if ext.aux_phy & 0x02 != 0 {
        PhyMode::Rate2m
    } else {
        PhyMode::Rate1m
    };
    // The periodic train is announced by the AUX of the last primary channel
    // only: one AUX_SYNC_IND per 160 ms round keeps SyncInfo timing consistent.
    let last_channel = [39u8, 38, 37]
        .into_iter()
        .find(|channel| ext.channel_map & (1 << (channel - 37)) != 0);
    let mut periodic_anchor: Option<u32> = None;
    for channel in [37u8, 38, 39] {
        if ext.channel_map & (1 << (channel - 37)) == 0 {
            continue;
        }
        let aux_channel = ExtAdvState::aux_channel(*round);
        let Some(adv_len) = ext.build_adv_ext_ind(adv_buf, aux_channel) else {
            return Ok(());
        };
        // The previous iteration's AUX left the radio on the secondary PHY;
        // every primary advertising PDU is LE 1M.
        radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
        if radio.set_channel(channel).is_err() {
            continue;
        }
        let primary_start = clock.now_us().wrapping_add(PRIMARY_PREP_US);
        // SAFETY: both buffers are static and are not touched until the DMA
        // reports completion; on error `stop` confirms idle before reuse.
        if unsafe { radio.tx_basic(clock, &adv_buf[..adv_len], 0, Some(primary_start)) }.is_err() {
            x2_add(4);
            radio.stop(clock).then_some(()).ok_or(())?;
            continue;
        }
        x2_add(2);
        let aux_start = primary_start.wrapping_add(AUX_OFFSET_US);
        #[cfg(feature = "x2-periodic-beacon")]
        let sync_info = if Some(channel) == last_channel {
            periodic.sync_info()
        } else {
            None
        };
        #[cfg(not(feature = "x2-periodic-beacon"))]
        let sync_info: Option<[u8; 18]> = None;
        let Some(aux_len) = ext.build_aux_adv_ind_with_sync(aux_buf, sync_info.as_ref()) else {
            return Ok(());
        };
        if radio.set_channel(aux_channel).is_err() {
            continue;
        }
        radio.set_phy(aux_phy, aux_phy);
        match unsafe { radio.tx_basic(clock, &aux_buf[..aux_len], 0, Some(aux_start)) } {
            Ok(()) => x2_add(3),
            Err(_) => {
                x2_add(5);
                radio.stop(clock).then_some(()).ok_or(())?;
            }
        }
        #[cfg(feature = "x2-periodic-beacon")]
        if Some(channel) == last_channel {
            periodic_anchor = Some(aux_start);
        }
        x2_stat(6, u32::from(aux_channel));
        x2_stat(
            7,
            if matches!(aux_phy, PhyMode::Rate2m) {
                2
            } else {
                1
            },
        );
    }
    #[cfg(feature = "x2-periodic-beacon")]
    {
        if let Some(anchor) = periodic_anchor {
            // SyncInfo Offset counts from the AUX_ADV_IND start (anchor).
            let offset_us = periodic
                .sync_info()
                .map(|bytes| wchble::ll::sync::SyncInfo::parse(&bytes).offset_us())
                .unwrap_or(0);
            let counter = periodic.event_counter;
            if let Some(sync_len) = periodic.build_aux_sync_ind(sync_buf) {
                if let Some(sync_channel) = periodic.channel(counter) {
                    if radio.set_channel(sync_channel).is_ok() {
                        radio.set_aa_crc(periodic.access_addr, periodic.crc_init);
                        match unsafe {
                            radio.tx_basic(
                                clock,
                                &sync_buf[..sync_len],
                                0,
                                Some(anchor.wrapping_add(offset_us)),
                            )
                        } {
                            Ok(()) => {
                                x2_add(8);
                                x2_stat(9, u32::from(sync_channel));
                                x2_stat(10, u32::from(counter));
                            }
                            Err(error) => {
                                x2_stat(
                                    11,
                                    match error {
                                        wchble::Error::Busy => 1,
                                        wchble::Error::Late => 2,
                                        wchble::Error::Timeout => 3,
                                        wchble::Error::InvalidState => 4,
                                        wchble::Error::Unsupported => 5,
                                    },
                                );
                                radio.stop(clock).then_some(()).ok_or(())?;
                            }
                        }
                        radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
                    }
                }
            }
        }
        // Always advance once per 160 ms round so a missed primary/SYNC TX does
        // not desynchronise the scanner's CSA #2 event counter.
        periodic.packet_sent();
    }
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    *round = round.wrapping_add(1);
    Ok(())
}

/// Test fixture entry: park in the beacon loop so the scanner has a peer.
#[cfg(feature = "x2-ext-adv-beacon")]
async fn run_x2_beacon(radio: &'static mut Ch32v208Radio, clock: &'static FastClock) -> ! {
    let adv_buf = ADV_BUF.init(DmaBuf::zeroed());
    let aux_buf = AUX_BUF.init(DmaBuf::zeroed());
    #[cfg(feature = "x2-periodic-beacon")]
    let sync_buf = SYNC_BUF.init(DmaBuf::zeroed());
    let mut ext = ExtAdvState {
        configured: true,
        enabled: true,
        random_addr: true,
        own_addr: [0xC2, 0x00, 0x00, 0x00, 0x05, 0xC1],
        adv_sid: 0,
        did: 0,
        aux_phy: if cfg!(feature = "x2-ext-adv-beacon-2m") {
            0x02
        } else {
            0x01
        },
        ..ExtAdvState::default()
    };
    let data = x2_marker();
    ext.data_len = data.len();
    ext.data[..data.len()].copy_from_slice(&data);
    #[cfg(feature = "x2-periodic-beacon")]
    let mut periodic = PeriodicAdvState {
        configured: true,
        enabled: true,
        // One periodic event per 160 ms round.
        interval_slots: 128,
        adv_sid: ext.adv_sid,
        did: 0,
        own_addr: ext.own_addr,
        random_addr: ext.random_addr,
        data_len: data.len(),
        ..PeriodicAdvState::default()
    };
    #[cfg(feature = "x2-periodic-beacon")]
    periodic.data[..data.len()].copy_from_slice(&data);
    let mut round = 0u32;
    let mut next = clock.now_us();
    x2_stat(0, 1);
    loop {
        if x2_adv_round(
            radio,
            clock,
            &ext,
            #[cfg(feature = "x2-periodic-beacon")]
            &mut periodic,
            &mut round,
            &mut adv_buf.0,
            &mut aux_buf.0,
            #[cfg(feature = "x2-periodic-beacon")]
            &mut sync_buf.0,
        )
        .is_err()
        {
            park(8).await;
        }
        x2_add(1);
        // 160 ms start-to-start, matching the CH585 X2a image.
        next = next.wrapping_add(160_000);
        let now = clock.now_us();
        if (now.wrapping_sub(next) as i32) >= 0 {
            // Keep the 160 ms phase; count skipped intervals as sent so the
            // periodic event counter stays aligned with the scanner's view.
            let skipped = now.wrapping_sub(next) / 160_000 + 1;
            next = next.wrapping_add(skipped * 160_000);
            #[cfg(feature = "x2-periodic-beacon")]
            for _ in 0..skipped {
                periodic.packet_sent();
            }
        }
        // Always wait for the (possibly adjusted) phase before the next round.
        let remain = next.wrapping_sub(clock.now_us());
        if (remain as i32) > 0 {
            clock.delay_us(remain);
        }
    }
}

/// Park the controller after a stop that did not confirm idle: the session and
/// the DMA buffers stay owned and nothing re-arms the radio until a reset.
async fn park(site: u32) -> ! {
    stat(0, 8);
    stat(65, site);
    println!("parked: radio not idle (site {})", site);
    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}

fn enable_ble_clock_and_hse_trim() {
    unsafe {
        let ahb = read_volatile(RCC_AHBPCENR);
        write_volatile(RCC_AHBPCENR, ahb | RCC_AHB_BLE_CRC);

        let mut cal = read_volatile(OSC_HSE_CAL_CTRL);
        cal &= !(0x07 << 28);
        cal |= 0x03 << 28;
        cal |= 3 << 24;
        write_volatile(OSC_HSE_CAL_CTRL, cal);
    }
}

/// Diagnostic only: queue one connection update on the controller so the
/// Peripheral runs the Connection Parameters Request procedure. This is the
/// same entry the HCI runner uses after `LE Connection Update`; calling it
/// directly avoids a command packet the Host never reserved.
#[cfg(feature = "cp-trigger")]
fn inject_connection_update(soft: &mut SoftRunner, handle: u16) -> bool {
    // Distinctive values so the resulting update is traceable: 25 ms
    // interval, 0 latency, 4 s supervision.
    soft.link_bridge_mut(0)
        .is_some_and(|b| b.request_connection_update(handle, 0x14, 0x14, 0x00, 0x0190) == 0)
}

#[embassy_executor::task]
async fn controller_task(
    soft: &'static mut SoftRunner,
    radio: &'static mut Ch32v208Radio,
    clock: &'static FastClock,
    rx: &'static mut DmaBuf<RX_DMA_MIN>,
    adv_buf: &'static mut DmaBuf<64>,
    rsp_buf: &'static mut [u8; 16],
    tx_buf: &'static mut DmaBuf<MAX_PDU>,
) -> ! {
    let mut next_tx = Instant::now();
    let mut was_enabled = false;
    let mut adv_len = 0usize;
    let mut session: Option<Session<Aes128>> = None;
    #[cfg(feature = "cp-trigger")]
    let mut cp_start: Option<u32> = None;
    #[cfg(feature = "cp-trigger")]
    let mut cp_sent = false;
    // Hard cap on a connection; the engine reports `Finish` once it is reached.
    let mut finish = 0u32;
    let mut terminate_at = 0u32;
    let mut terminating = false;
    let mut sp_min = u32::MAX;

    loop {
        stat_add(1);
        stat(24, clock.now_us());
        sp_min = sp_min.min(sp());
        stat(26, sp_min);
        let _ = soft.pump_once();
        // Diagnostic: does the Host ever hand ACL data to the controller?
        lstat(10, u32::from(soft.ll.adv.chsel));
        if soft.link_bridge(0).is_some_and(|b| b.has_tx_acl()) {
            lstat_add(62);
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
            #[cfg(feature = "cp-trigger")]
            if !cp_sent {
                if let Some(start) = cp_start {
                    if now.wrapping_sub(start) > 6_000_000 {
                        let handle = soft.link_bridge(0).and_then(|b| b.handle());
                        if let Some(handle) = handle {
                            if inject_connection_update(soft, handle) {
                                cp_sent = true;
                                lstat(32, 1);
                            }
                        }
                    }
                }
            }
            if !terminating && now.wrapping_sub(terminate_at) as i32 >= 0 {
                // Budget: let the engine send LL_TERMINATE_IND so the peer sees
                // the link end instead of waiting for its supervision timeout.
                let mut host = RunnerHost::new(soft, Extras);
                s.request_owner_terminate(&mut host, now);
                terminating = true;
                stat(64, 1);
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
                    println!("link closed reason={:02x}", reason);
                    session = None;
                    #[cfg(feature = "cp-trigger")]
                    {
                        cp_start = None;
                        cp_sent = false;
                    }
                    was_enabled = false;
                    adv_len = 0;
                }
                Control::Finish => {
                    // Hard cap: the terminate handshake did not finish, so close
                    // locally (0x16) without a PDU the peer could act on.
                    let closed = {
                        let mut host = RunnerHost::new(soft, Extras);
                        link::close_session(&mut host, radio, clock, s, 0x16)
                    };
                    if !closed {
                        park(7).await;
                    }
                    stat(31, 0x16);
                    println!("link finished (budget)");
                    session = None;
                    #[cfg(feature = "cp-trigger")]
                    {
                        cp_start = None;
                        cp_sent = false;
                    }
                    was_enabled = false;
                    adv_len = 0;
                }
                Control::Reset => {
                    stat(31, 0xfffe);
                    println!("link reset");
                    session = None;
                    #[cfg(feature = "cp-trigger")]
                    {
                        cp_start = None;
                        cp_sent = false;
                    }
                    was_enabled = false;
                    adv_len = 0;
                }
                Control::StopTimeout => park(1).await,
            }
            // Sleep until shortly before the next anchor, then let `step` spin
            // into its prepare point; a fixed 100 us yield reads as a deaf link.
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
        if !was_enabled || adv_len == 0 {
            was_enabled = true;
            if let Some(n) = soft.build_adv_pdu(&mut adv_buf.0) {
                adv_len = n;
                next_tx = Instant::now();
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
            if radio.set_channel(ch).is_err() {
                continue;
            }
            radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
            stat(40, 3);
            stat(41, clock.now_us());
            // SAFETY: `adv_buf` stays alive and unchanged for the call.
            let sent = match unsafe { radio.tx_basic(clock, &adv_buf.0[..adv_len], 0, None) } {
                Ok(()) => true,
                Err(wchble::Error::Busy) => {
                    stat_add(38);
                    false
                }
                Err(wchble::Error::Timeout) => {
                    stat_add(39);
                    false
                }
                Err(wchble::Error::Late) => {
                    stat_add(50);
                    false
                }
                Err(_) => false,
            };
            if !sent {
                stat_add(5);
                // A failed TX only requests a stop; re-arming needs idle confirmed.
                if !radio.stop(clock) {
                    park(2).await;
                }
                continue;
            }
            stat_add(4);
            let tx_end = clock.now_us();
            // CONNECT_IND / SCAN_REQ arrive one T_IFS after the advertisement,
            // so the listen window has to be armed straight behind the TX.
            let stopped = radio.stop(clock);
            stat(61, clock.now_us().wrapping_sub(tx_end));
            if !stopped {
                stat_add(27);
                stat_add(5);
                park(3).await;
            }
            stat(40, 4);
            stat(41, clock.now_us());

            let until = tx_end.wrapping_add(LISTEN_US);
            let expires = until.wrapping_add(50);
            let mut arm_times = [0u32; 2];
            let result = {
                let mut host = RunnerHost::new(soft, Extras);
                // SAFETY: rx is a static cell and this task parks on Stopped.
                unsafe {
                    link::receive(
                        radio,
                        clock,
                        &mut host,
                        rx,
                        until,
                        expires,
                        CAPTURE_US,
                        &mut arm_times,
                    )
                }
            };
            // 0 is the engine's "not armed" sentinel; an arm time of exactly 0 is skipped.
            if arm_times[1] != 0 {
                stat(60, arm_times[1].wrapping_sub(tx_end));
            }
            stat(40, 5);
            stat(41, clock.now_us());

            match result {
                RxResult::Packet(pkt) => {
                    let pdu = &rx.0[..pkt.len];
                    if !pdu.is_empty() && pdu[0] & 0x0f == 0x05 {
                        stat_add(32);
                        let own = soft.ll.adv.own_addr;
                        let random = soft.ll.adv.random_addr;
                        match ConnectParams::parse(pdu, pkt.crc_ok, own, random) {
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
                                connected = Some((params, pkt.end));
                            }
                            Err(_) => stat_add(34),
                        }
                    } else if !pdu.is_empty() && pdu[0] & 0x0f == 0x03 {
                        // A scannable advertiser answers SCAN_REQ with a
                        // SCAN_RSP one T_IFS after the request completes.
                        if soft.ll.adv.validate_scan_req(pdu, pkt.crc_ok) {
                            if let Some(n) = soft.ll.adv.build_scan_rsp(&mut rsp_buf[..]) {
                                let result = unsafe {
                                    radio.tx_basic(
                                        clock,
                                        &rsp_buf[..n],
                                        0,
                                        Some(pkt.end.wrapping_add(120)),
                                    )
                                };
                                if !radio.stop(clock) {
                                    park(5).await;
                                }
                                match result {
                                    Ok(()) => {
                                        SCAN_RSP_TX.fetch_add(1, Ordering::Relaxed);
                                    }
                                    Err(wchble::Error::Busy) => stat_add(37),
                                    Err(wchble::Error::Timeout) => stat_add(25),
                                    Err(wchble::Error::Late) => stat_add(22),
                                    Err(_) => stat_add(23),
                                }
                            }
                        }
                    } else {
                        stat_add(35);
                    }
                }
                RxResult::Missed => stat_add(36),
                RxResult::Stopped => {
                    stat_add(28);
                    park(4).await;
                }
            }
            if !radio.stop(clock) {
                park(6).await;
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
            let s = Session::new(params, chsel, end, end, [0u8; 12], LOCAL_FEATURES);
            #[cfg(feature = "cp-trigger")]
            {
                cp_start = Some(clock.now_us());
                cp_sent = false;
            }
            // The terminate starts a full T_terminate before the hard cap.
            (terminate_at, finish) = link::budget_schedule(
                clock.now_us(),
                BUDGET_US,
                params.timeout,
                params.interval,
            );
            terminating = false;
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
        // Start-to-start, anchored at the event start. The clamp keeps the HCI
        // range (0x0020-0x4000 slots) instead of overriding the Host.
        let interval_us = soft.adv_interval_us().clamp(20_000, 10_240_000) + adv_delay_us();
        stat(45, interval_us);
        next_tx = event_start + Duration::from_micros(u64::from(interval_us));
    }
}

#[embassy_executor::task]
async fn host_task(stack: &'static BleStack) -> ! {
    let mut runner = stack.runner();
    lstat(11, 1);
    match runner.run().await {
        Ok(()) => lstat(12, 1),
        Err(_) => lstat(12, 2),
    }
    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}

#[embassy_executor::task]
async fn advertise_task(
    stack: &'static BleStack,
    #[cfg(feature = "secure")] mut bonds: bond_store::BondStore,
) -> ! {
    let mut peripheral = stack.peripheral();
    let adv_data = [
        0x02, 0x01, 0x06, // Flags: LE General Discoverable + BR/EDR Not Supported
        0x09, 0x09, b'c', b'h', b'3', b'2', b'v', b'2', b'0', b'8',
    ];

    let mut params = AdvertisementParameters::default();
    params.interval_min = Duration::from_millis(100);
    params.interval_max = Duration::from_millis(100);
    params.own_addr_kind = Some(AddrKind::RANDOM);

    // Minimal GATT database: GAP, GATT and a Nordic UART write/notify pipe.
    const RX_CAPACITY: usize = 64;
    let mut rx_storage = [0u8; RX_CAPACITY];
    let mut tx_storage = [0u8; 64];
    let mut table: AttributeTable<'_, NoopRawMutex, 12> = AttributeTable::new();
    let mut gap = table.add_service(Service::new(0x1800u16));
    gap.add_characteristic_ro(0x2a00u16, b"ch32v208-gatt");
    gap.build();
    table.add_service(Service::new(0x1801u16)).build();
    let mut nus = table.add_service(Service::new(NUS_SERVICE_UUID));
    let rx: Characteristic<Vec<u8, 64>> = nus
        .add_characteristic(
            NUS_RX_UUID,
            &[CharacteristicProp::Read, CharacteristicProp::Write],
            Vec::new(),
            &mut rx_storage,
        )
        .read_permission(VALUE_PERMISSION)
        .write_permission(VALUE_PERMISSION)
        .build();
    let tx: Characteristic<Vec<u8, 64>> = nus
        .add_characteristic(
            NUS_TX_UUID,
            &[CharacteristicProp::Notify],
            Vec::new(),
            &mut tx_storage,
        )
        .build();
    nus.build();
    let server = AttributeServer::<NoopRawMutex, DefaultPacketPool, 12, 1>::new(table);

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
                        stat(16, 3);
                        gatt_inc(0);
                        // Without the bonding bit Android's SMP takes its
                        // non-bonding path and never follows LL_ENC_RSP.
                        #[cfg(feature = "secure")]
                        if connection.set_bondable(true).is_err() {
                            stat(16, 5);
                            continue;
                        }
                        let connection = match connection.with_attribute_server(&server) {
                            Ok(connection) => connection,
                            Err(_) => {
                                stat(16, 5);
                                continue;
                            }
                        };
                        #[cfg(feature = "dle")]
                        if connection
                            .raw()
                            .update_data_length(stack, 251, 2120)
                            .await
                            .is_err()
                        {
                            stat_add(74);
                        }
                        #[cfg(feature = "2m")]
                        if connection
                            .raw()
                            .set_phy(stack, PhyKind::Le2M)
                            .await
                            .is_err()
                        {
                            stat_add(70);
                        }
                        #[cfg(feature = "secure")]
                        let mut security_deadline =
                            Some(Instant::now() + Duration::from_millis(SECURITY_REQUEST_DELAY_MS));
                        #[cfg(feature = "secure")]
                        let mut bond_dirty = false;
                        loop {
                            #[cfg(feature = "secure")]
                            let event = {
                                let timer = async {
                                    match security_deadline {
                                        Some(deadline) => Timer::at(deadline).await,
                                        None => pending::<()>().await,
                                    }
                                };
                                // Timer first: a ready connection event must
                                // not starve the deadline every poll.
                                match select(timer, connection.next()).await {
                                    Either::First(()) => None,
                                    Either::Second(event) => Some(event),
                                }
                            };
                            #[cfg(not(feature = "secure"))]
                            let event = Some(connection.next().await);
                            let Some(event) = event else {
                                #[cfg(feature = "secure")]
                                {
                                    security_deadline = None;
                                    if matches!(
                                        connection.raw().security_level(),
                                        Ok(SecurityLevel::NoEncryption)
                                    ) {
                                        if connection.raw().request_security().is_ok() {
                                            bond_inc(13);
                                        } else {
                                            bond_inc(14);
                                        }
                                    }
                                }
                                continue;
                            };
                            match event {
                                GattConnectionEvent::Disconnected { .. } => {
                                    stat(16, 2);
                                    #[cfg(feature = "secure")]
                                    {
                                        bond_dirty = true;
                                    }
                                    break;
                                }
                                GattConnectionEvent::Gatt { event } => {
                                    // Trouble answers an over-long write with an ATT
                                    // error; only a committed write may be echoed.
                                    let (read, write) = match &event {
                                        GattEvent::Read(r) if r.handle() == rx.handle => {
                                            (true, false)
                                        }
                                        GattEvent::Write(w) if w.handle() == rx.handle => {
                                            (false, w.validate(0, RX_CAPACITY).is_ok())
                                        }
                                        _ => (false, false),
                                    };
                                    match event.accept() {
                                        Ok(reply) => reply.send().await,
                                        Err(_) => {
                                            stat(16, 5);
                                            break;
                                        }
                                    }
                                    gatt_set(6, u32::from(connection.raw().att_mtu()));
                                    if read {
                                        gatt_inc(1);
                                    }
                                    if write {
                                        let bytes = match connection.get(&rx) {
                                            Ok(bytes) => bytes,
                                            Err(_) => {
                                                stat(16, 5);
                                                break;
                                            }
                                        };
                                        gatt_inc(2);
                                        gatt_set(5, bytes.len() as u32);
                                        if tx.should_notify(&connection) {
                                            if tx.notify(&connection, &bytes, false).await.is_ok() {
                                                gatt_inc(3);
                                            } else {
                                                gatt_inc(7);
                                            }
                                        } else {
                                            gatt_inc(4);
                                        }
                                    }
                                }
                                GattConnectionEvent::RequestConnectionParams(request) => {
                                    #[cfg(feature = "secure")]
                                    bond_inc(9);
                                    // P1: accept the phone's L2CAP request. The
                                    // Peripheral then runs the Connection
                                    // Parameters Request procedure; the Central
                                    // applies the update at its Instant.
                                    match request.accept(None, &stack).await {
                                        Ok(()) => {
                                            #[cfg(feature = "secure")]
                                            bond_inc(10);
                                        }
                                        Err(_) => {
                                            #[cfg(feature = "secure")]
                                            bond_inc(11);
                                        }
                                    }
                                }
                                #[cfg(feature = "secure")]
                                GattConnectionEvent::PairingComplete {
                                    bond,
                                    security_level,
                                } => {
                                    bond_dirty = true;
                                    bond_inc(6);
                                    bond_set(
                                        7,
                                        match security_level {
                                            SecurityLevel::NoEncryption => 0,
                                            SecurityLevel::Encrypted => 1,
                                            SecurityLevel::EncryptedAuthenticated => 2,
                                        },
                                    );
                                    // Persist the key material now; a link
                                    // drop is not guaranteed before a reset.
                                    if bond.is_some() {
                                        match bonds.save(stack) {
                                            Ok(_) => bond_inc(4),
                                            Err(error) => {
                                                bond_inc(5);
                                                note_store_error(error);
                                            }
                                        }
                                    }
                                }
                                #[cfg(feature = "secure")]
                                GattConnectionEvent::PairingFailed(_) => bond_inc(8),
                                #[cfg(feature = "dle")]
                                GattConnectionEvent::DataLengthUpdated { .. } => stat_add(71),
                                // The negotiated PHY codes, so a 2M run is
                                // verifiable from the counters alone.
                                GattConnectionEvent::PhyUpdated { tx_phy, rx_phy } => {
                                    stat_add(69);
                                    stat(72, tx_phy as u32);
                                    stat(73, rx_phy as u32);
                                }
                                GattConnectionEvent::PhyUpdateFailed { status } => {
                                    stat_add(70);
                                    stat(75, u32::from(status.into_inner()));
                                }
                                _ => {}
                            }
                        }
                        #[cfg(feature = "secure")]
                        if bond_dirty {
                            match bonds.save(stack) {
                                Ok(_) => bond_inc(4),
                                Err(error) => {
                                    bond_inc(5);
                                    note_store_error(error);
                                }
                            }
                        }
                        // Release the Host's client slot before re-advertising.
                        drop(connection);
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

async fn halt(msg: &str) -> ! {
    println!("{}", msg);
    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}

#[embassy_executor::main(entry = "ch32_hal::entry")]
async fn main(spawner: Spawner) -> ! {
    hal::debug::SDIPrint::enable();
    let p = hal::init(hal::Config {
        rcc: RccConfig {
            hse: Some(Hse {
                freq: Hertz(32_000_000),
                mode: HseMode::Oscillator,
            }),
            sys: Sysclk::PLL,
            pll_src: PllSource::HSE,
            pll: Some(Pll {
                prediv: PllPreDiv::DIV4,
                mul: PllMul::MUL12,
            }),
            pllx: None,
            ahb_pre: AHBPrescaler::DIV1,
            apb1_pre: APBPrescaler::DIV2,
            apb2_pre: APBPrescaler::DIV1,
            ls: LsConfig::default(),
            hspll_src: HsPllSource::HSI,
            hspll: None,
        },
        dma_interrupt_priority: interrupt::Priority::P0,
        release_swd_pins: false,
    });
    unsafe { hal::embassy::init() };
    CLOCK.start();
    ADV_RAND.store(raw_ticks() | 1, Ordering::Relaxed);
    stat(0, 1);

    println!("wchble ch32v208 ble framework");
    println!("chip {}", hal::signature::chip_id().name());

    enable_ble_clock_and_hse_trim();

    let hclk = hal::rcc::clocks().hclk.0;
    println!("hclk={} Hz", hclk);

    // The radio keeps its seeded RX scratch; the link engine owns the receive
    // window buffer, so both borrows stay `'static`.
    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let rx = RX_DMA.init(DmaBuf::zeroed());
    let radio = match Ch32v208Radio::new(&mut scratch.0) {
        Ok(r) => RADIO.init(r),
        Err(_) => halt("radio new err").await,
    };
    if radio.init(&CLOCK).is_err() {
        halt("rf init err").await;
    }
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    println!("rf init ok");
    stat(0, 2);

    // Capability-parity Phase 2 fixture: this image is a signal source for the
    // CH585 scanner, not a BLE role.
    #[cfg(feature = "x2-ext-adv-beacon")]
    {
        let _ = (&spawner, &p, &rx);
        run_x2_beacon(radio, &CLOCK).await;
    }

    #[cfg_attr(feature = "x2-ext-adv-beacon", allow(unreachable_code))]
    let controller = wchble::hci::new();
    let soft = SOFT.init(SoftRunner::new());
    soft.set_le_features(LOCAL_FEATURES);
    soft.set_bd_addr([0x00, 0x00, 0x00, 0xC1, 0xFF, 0xEE]);
    // Trouble sends HCI 0x2005 after Reset for this address; seeding
    // SoftRunner is a HAL fallback. Both sides use the same bytes.
    soft.set_random_addr(RAND_ADDR);
    // Both the ADV_IND ChSel bit and the initiator's CONNECT_IND ChSel must be
    // set; the Session falls back to CSA #1 otherwise.
    soft.ll.adv.chsel = true;
    lstat(10, u32::from(soft.ll.adv.chsel));

    #[cfg(feature = "secure")]
    {
        // No TRNG on this part: condition the internal temperature channel and
        // the free-running SysTick, then refuse to pair from a stuck stream.
        use wchble::rand::EntropyPool;
        let mut pool = EntropyPool::new();
        let mut adc = Adc::new(p.ADC1, Default::default());
        let mut temperature = Temperature;
        let mut values = [0u32; 32];
        let mut distinct = 0usize;
        let mut count = 0u32;
        let mut min = u32::MAX;
        let mut max = 0u32;
        for _ in 0..128 {
            let value = u32::from(adc.convert(&mut temperature, SampleTime::CYCLES239_5, Pga::X1));
            let tick = raw_ticks();
            pool.add_sample(value);
            pool.add_sample(tick);
            #[cfg(feature = "entropy-raw")]
            {
                ENTROPY_RAW[count as usize].store(value, Ordering::Relaxed);
                ENTROPY_RAW[128 + count as usize].store(tick, Ordering::Relaxed);
            }
            count += 1;
            min = min.min(value);
            max = max.max(value);
            if distinct < values.len() && !values[..distinct].contains(&value) {
                values[distinct] = value;
                distinct += 1;
            }
            // Entropy evidence: progress plus the value range, so a stuck
            // conversion (count 0) is distinguishable from a quiet channel.
            lstat(0, min);
            lstat(1, max);
            lstat(2, distinct as u32);
            lstat(3, count);
        }
        let entropy_ok = count >= 64 && max.wrapping_sub(min) >= 2 && distinct >= 4;
        bond_set(1, u32::from(entropy_ok));
        if !entropy_ok {
            halt("entropy err").await;
        }
        let seed = pool.seed();
        let _ = soft.set_entropy_seed(&seed);
        // Advance the controller stream, then seed the Host from fresh output.
        let mut host_seed = [0u8; 32];
        soft.fill_random(&mut host_seed);
        rng::seed(&host_seed);
        bond_set(0, u32::from(rng::seeded() && soft.entropy_seeded()));
    }
    #[cfg(not(feature = "secure"))]
    let _ = &p;
    stat(0, 3);

    let address = Address::random(RAND_ADDR);
    let resources = RESOURCES.init_with(Resources::new);
    let stack: &'static BleStack = STACK.init_with(|| {
        let builder = trouble_host::new(controller, resources).set_random_address(address);
        #[cfg(feature = "secure")]
        let builder = builder.set_io_capabilities(IoCapabilities::NoInputNoOutput);
        builder.build()
    });
    println!("hci host up");

    #[cfg(feature = "secure")]
    let bonds = {
        let mut store = bond_store::BondStore::new(Flash::new_blocking(p.FLASH));
        let (loaded, outcome) = store.load();
        bond_set(2, outcome);
        bond_set(3, loaded.len() as u32);
        for record in &loaded {
            bond_inc(
                if stack
                    .add_bond_information(bond_store::to_bond(record))
                    .is_ok()
                {
                    12
                } else {
                    15
                },
            );
        }
        store
    };
    stat(0, 4);

    let adv_buf = ADV_BUF.init(DmaBuf::zeroed());
    let rsp_buf = RSP_BUF.init([0u8; 16]);
    let tx_buf = TX_BUF.init(DmaBuf::zeroed());
    match controller_task(soft, radio, &CLOCK, rx, adv_buf, rsp_buf, tx_buf) {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(66, 2),
    }
    match host_task(stack) {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(67, 2),
    }
    #[cfg(feature = "secure")]
    let advertised = advertise_task(stack, bonds);
    #[cfg(not(feature = "secure"))]
    let advertised = advertise_task(stack);
    match advertised {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(68, 2),
    }
    stat(0, 7);

    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}
