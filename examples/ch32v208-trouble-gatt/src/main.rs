//! CH32V208 dual-role GATT (CP) with Trouble Host.
//!
//! V208 HAL/clock/radio plumbing from ch32v208-hid-keyboard; CP Host modules
//! and RF loop from ch585-trouble-gatt.
#![no_std]
#![no_main]

#[cfg(feature = "secure")]
use crate::flash::V208Flash;
use ch32_hal as hal;
use ch32_hal::adc::{Adc, Pga, SampleTime, Temperature};
use ch32_hal::rcc::{
    AHBPrescaler, APBPrescaler, Config as RccConfig, HsPllSource, Hse, HseMode, LsConfig, Pll,
    PllMul, PllPreDiv, PllSource, Sysclk,
};
use ch32_hal::time::Hertz;
use core::cell::UnsafeCell;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Waker};
use panic_halt as _;
use qingke_rt::entry;
use static_cell::StaticCell;
use wchble::crypto::Aes128;
use wchble::hci::connection::{ConnectionInfo, RadioRequest};
#[cfg(feature = "cp")]
use wchble::hci::transport::MAX_LINKS;
use wchble::hci::SoftRunner;
use wchble::ll::conn::ConnectParams;
#[cfg(feature = "secure")]
use wchble::ll::ctrl::FEATURE_LE_ENCRYPTION;
use wchble::ll::ctrl::{feature_bits, FEATURE_LE_CSA2, FEATURE_LE_DATA_LENGTH_EXTENSION};
use wchble::ll::link::X1Snapshot;
use wchble::rf::family::ch32v208::{Ch32v208Radio, LLE_BASE};
use wchble::rf::regs::{self, lle};
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, LinkRadio, PhyMode, Radio};
#[cfg(feature = "secure")]
use wchble::storage::bond::{decode_bonds, encode_bonds, PersistedBond, MAX_BONDS, MAX_PAYLOAD};
#[cfg(feature = "secure")]
use wchble::storage::DualCopyStore;
use wchble::time::InstantUs;

#[cfg(all(feature = "multi-link", feature = "hogp"))]
compile_error!("`multi-link` drives three plain Central links; HOGP runs one HID cycle");

#[cfg(feature = "secure")]
mod bond;
#[cfg(feature = "secure")]
mod client_att;
#[cfg(feature = "cp")]
mod cp;
#[cfg(feature = "secure")]
mod flash;
#[cfg(feature = "hogp")]
mod hogp;
mod host;
#[cfg(feature = "privacy")]
mod privacy;
#[cfg(feature = "secure")]
mod rng;
mod time_driver;

#[cfg(feature = "secure")]
use embassy_crypto_rustcrypto as _;

static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static RX: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static ADV: StaticCell<DmaBuf<64>> = StaticCell::new();
static RSP: StaticCell<DmaBuf<64>> = StaticCell::new();
static DATA: StaticCell<DmaBuf<MAX_PDU>> = StaticCell::new();
static SOFT: StaticCell<SoftRunner> = StaticCell::new();
/// Two CONNECT_IND variants (ChSel 0/1), built once per pending request.
#[cfg(feature = "cp")]
#[repr(align(32))]
struct CpConnInd(DmaBuf<128>);
#[cfg(feature = "cp")]
static CP_CONN_IND: StaticCell<CpConnInd> = StaticCell::new();

#[no_mangle]
#[used]
pub static RUN_SECONDS: u32 = if cfg!(feature = "long-run") {
    360
} else if cfg!(feature = "secure") {
    60
} else {
    25
};
#[cfg_attr(feature = "cp", allow(dead_code))]
const RPA_TIMEOUT_SECS: u32 = if cfg!(feature = "rpa-fast") { 5 } else { 900 };
#[no_mangle]
static mut STATS: [u32; 64] = [0; 64];
/// Multi-link scan evidence: per target index, peer address and matched UUID.
#[cfg(feature = "multi-link")]
#[no_mangle]
static mut SCAN_MATCH: [u32; 12] = [0; 12];
#[no_mangle]
static mut HOST_STATS: [u32; host::HOST_STATS_WORDS] = [0; host::HOST_STATS_WORDS];
/// Multi-link BSS already owns SoftRunner + 4×CpLink; keep the ring short.
#[cfg(feature = "multi-link")]
#[no_mangle]
static mut TRACE: [u32; 16 * 8] = [0; 16 * 8];
#[cfg(not(feature = "multi-link"))]
#[no_mangle]
static mut TRACE: [u32; 128 * 8] = [0; 128 * 8];
#[no_mangle]
static mut SECURE_STATS: [u32; 16] = [0; 16];

const SEC_MAGIC: u32 = 0x5332_3538;
#[cfg(feature = "secure")]
const LOCAL_FEATURES: [u8; 8] = feature_bits(&[
    FEATURE_LE_ENCRYPTION,
    FEATURE_LE_DATA_LENGTH_EXTENSION,
    FEATURE_LE_CSA2,
]);
#[cfg(not(feature = "secure"))]
const LOCAL_FEATURES: [u8; 8] = feature_bits(&[FEATURE_LE_DATA_LENGTH_EXTENSION, FEATURE_LE_CSA2]);

fn put(i: usize, v: u32) {
    unsafe {
        core::ptr::addr_of_mut!(STATS)
            .cast::<u32>()
            .add(i)
            .write_volatile(v)
    }
}
fn get(i: usize) -> u32 {
    unsafe {
        core::ptr::addr_of!(STATS)
            .cast::<u32>()
            .add(i)
            .read_volatile()
    }
}
fn inc(i: usize) {
    put(i, get(i).wrapping_add(1));
}
fn sec_put(i: usize, v: u32) {
    unsafe {
        core::ptr::addr_of_mut!(SECURE_STATS)
            .cast::<u32>()
            .add(i)
            .write_volatile(v)
    }
}
fn sec_inc(i: usize) {
    let current = unsafe {
        core::ptr::addr_of!(SECURE_STATS)
            .cast::<u32>()
            .add(i)
            .read_volatile()
    };
    sec_put(i, current.wrapping_add(1));
}

#[no_mangle]
static mut SEC_DIAG: [u32; DIAG_WORDS] = [0; DIAG_WORDS];

const DIAG_RX_BASE: usize = 2;
const DIAG_TX_BASE: usize = 18;
const DIAG_DISCONNECT_REASON: usize = 34;
const DIAG_DISCONNECT_COUNT: usize = 35;
const DIAG_SLOW_POLLS: usize = 36;
const DIAG_SKIPPED_EVENTS: usize = 37;
const DIAG_START_REQ_QUEUED: usize = 38;
const DIAG_START_RSP_QUEUED: usize = 39;
const DIAG_HCI_FAILURE: usize = 40;
const DIAG_HCI_LOG: usize = 41;
const DIAG_HCI_LOG_LEN: usize = 49;
const DIAG_HCI_SENT: usize = 50;
const DIAG_HCI_SENT_LEN: usize = 58;
const DIAG_BAD_PDU: usize = 63;
const DIAG_WORDS: usize = 64;

#[no_mangle]
static mut PERIPHERAL_ADDRESS: [u32; 2] = [0; 2];

fn set_peripheral_address(address: &[u8; 6]) {
    let words = [
        u32::from_le_bytes([address[0], address[1], address[2], address[3]]),
        u32::from_le_bytes([address[4], address[5], 0, 0]),
    ];
    unsafe {
        let dst = core::ptr::addr_of_mut!(PERIPHERAL_ADDRESS).cast::<u32>();
        dst.add(0).write_volatile(words[0]);
        dst.add(1).write_volatile(words[1]);
    }
}

#[no_mangle]
static mut SEC_OPCODES: [u32; 96] = [0; 96];

fn opcode_get(i: usize) -> u32 {
    unsafe {
        core::ptr::addr_of!(SEC_OPCODES)
            .cast::<u32>()
            .add(i)
            .read_volatile()
    }
}
fn opcode_inc(i: usize) {
    unsafe {
        core::ptr::addr_of_mut!(SEC_OPCODES)
            .cast::<u32>()
            .add(i)
            .write_volatile(opcode_get(i).wrapping_add(1))
    }
}

fn diag_get(i: usize) -> u32 {
    unsafe {
        core::ptr::addr_of!(SEC_DIAG)
            .cast::<u32>()
            .add(i)
            .read_volatile()
    }
}
fn diag_put(i: usize, v: u32) {
    unsafe {
        core::ptr::addr_of_mut!(SEC_DIAG)
            .cast::<u32>()
            .add(i)
            .write_volatile(v)
    }
}

fn note_bad_pdu(header: u8, len: usize) {
    if diag_get(DIAG_BAD_PDU) == 0 {
        diag_put(
            DIAG_BAD_PDU,
            1 | (u32::from(header) << 8) | ((len as u32) << 16),
        );
    }
}

fn diag_acl(rx: bool, llid: u8, payload: &[u8]) {
    let (seq_index, base) = if rx {
        (0, DIAG_RX_BASE)
    } else {
        (1, DIAG_TX_BASE)
    };
    let seq = diag_get(seq_index);
    diag_put(seq_index, seq.wrapping_add(1));
    let (cid, opcode) = match llid {
        2 => (
            payload.get(2).copied().unwrap_or(0),
            payload.get(4).copied().unwrap_or(0),
        ),
        1 => (0xff, 0),
        _ => (0, payload.first().copied().unwrap_or(0)),
    };
    if llid == 2 {
        let slot = match cid {
            6 => Some(if rx { 0 } else { 16 } + usize::from(opcode & 0x0f)),
            4 => Some(if rx { 32 } else { 64 } + usize::from(opcode & 0x1f)),
            _ => None,
        };
        if let Some(slot) = slot {
            opcode_inc(slot);
        }
    }
    let entry =
        ((seq & 0xff) << 24) | (u32::from(llid) << 16) | (u32::from(cid) << 8) | u32::from(opcode);
    diag_put(base + (seq as usize & 0x0f), entry);
}

fn diag_disconnect(reason: u8) {
    diag_put(DIAG_DISCONNECT_REASON, u32::from(reason));
    diag_put(
        DIAG_DISCONNECT_COUNT,
        diag_get(DIAG_DISCONNECT_COUNT).wrapping_add(1),
    );
}
fn reg(base: usize, offset: usize) -> u32 {
    unsafe { regs::read(base, offset) }
}
fn park() -> ! {
    loop {
        core::hint::spin_loop();
    }
}
fn reached(now: u32, deadline: u32) -> bool {
    now.wrapping_sub(deadline) as i32 >= 0
}
fn earlier(a: u32, b: u32) -> u32 {
    if reached(a, b) {
        b
    } else {
        a
    }
}

const RCC_AHB_BLE_CRC: u32 = 0x0003_0040;
const RCC_AHBPCENR: *mut u32 = 0x4002_1014 as *mut u32;
const OSC_HSE_CAL_CTRL: *mut u32 = 0x4002_202C as *mut u32;

fn enable_ble_clock_and_hse_trim() {
    unsafe {
        let ahb = core::ptr::read_volatile(RCC_AHBPCENR);
        core::ptr::write_volatile(RCC_AHBPCENR, ahb | RCC_AHB_BLE_CRC);
        let mut cal = core::ptr::read_volatile(OSC_HSE_CAL_CTRL);
        cal &= !(0x07 << 28);
        cal |= 0x03 << 28;
        cal |= 3 << 24;
        core::ptr::write_volatile(OSC_HSE_CAL_CTRL, cal);
    }
}

struct Clock {
    state: UnsafeCell<ClockState>,
}
struct ClockState {
    last: u32,
    elapsed: u64,
    micros_q32: u32,
}
unsafe impl Sync for Clock {}
fn raw_ticks() -> u32 {
    hal::pac::SYSTICK.cntl().read()
}
fn start_systick() {
    let r = &hal::pac::SYSTICK;
    r.ctlr().write(|w| {
        w.set_init(true);
        w.set_ste(true);
    });
    r.cmph().write_value(0);
    r.cmpl().write_value(0);
    r.sr().write(|w| w.set_cntif(false));
    r.ctlr().modify(|w| {
        w.set_mode(hal::pac::systick::vals::Mode::UPCOUNT);
        w.set_stre(false);
        w.set_stclk(hal::pac::systick::vals::Stclk::HCLK_DIV8);
    });
}

impl Clock {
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
        let st = unsafe { &mut *self.state.get() };
        st.last = raw_ticks();
        st.elapsed = 0;
        st.micros_q32 = ((1_000_000u64 << 32) / u64::from(hz)) as u32;
    }
}
impl InstantUs for Clock {
    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    fn now_us(&self) -> u32 {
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

fn trace(now_us: u32, kind: u32, event: u16, channel: u8, header: u8, len: u8, a: u32, b: u32) {
    const TRACE_ROWS: usize = if cfg!(feature = "multi-link") { 16 } else { 128 };
    let count = get(39) as usize;
    let row = if count < TRACE_ROWS {
        count
    } else {
        (TRACE_ROWS / 2) + (count - TRACE_ROWS) % (TRACE_ROWS / 2).max(1)
    };
    let words = [
        now_us,
        kind,
        u32::from(event),
        u32::from(channel),
        u32::from(header),
        u32::from(len),
        a,
        b,
    ];
    for (i, word) in words.into_iter().enumerate() {
        unsafe {
            core::ptr::addr_of_mut!(TRACE)
                .cast::<u32>()
                .add(row * 8 + i)
                .write_volatile(word)
        }
    }
    put(39, (count + 1) as u32);
    if count >= TRACE_ROWS {
        inc(40);
    }
}

fn stop(radio: &mut Ch32v208Radio, clock: &Clock) {
    if !LinkRadio::stop(radio, clock) {
        inc(22);
        put(2, 0xee);
        park();
    }
}

type Session = wchble::ll::link::Session<Aes128>;

struct Extra<'a, F: Future> {
    app: Pin<&'a mut F>,
    app_stats: &'a host::HostStats,
    clock: &'a Clock,
    #[cfg(feature = "secure")]
    store: &'a mut DualCopyStore<V208Flash>,
    #[cfg(feature = "secure")]
    att_store: &'a mut DualCopyStore<V208Flash>,
}

impl<'a, F: Future> wchble::hci::link::LinkExtras for Extra<'a, F> {
    type Aes = Aes128;

    fn local_features(&self) -> [u8; 8] {
        LOCAL_FEATURES
    }

    fn stat_inc(&mut self, slot: usize) {
        inc(slot);
    }
    fn stat_put(&mut self, slot: usize, value: u32) {
        put(slot, value);
    }
    fn stat_get(&self, slot: usize) -> u32 {
        get(slot)
    }
    fn sec_inc(&mut self, slot: usize) {
        sec_inc(slot);
    }
    fn sec_put(&mut self, slot: usize, value: u32) {
        sec_put(slot, value);
    }

    fn trace(
        &mut self,
        now_us: u32,
        kind: u32,
        event: u16,
        channel: u8,
        header: u8,
        len: u8,
        a: u32,
        b: u32,
    ) {
        trace(now_us, kind, event, channel, header, len, a, b);
    }

    fn diag_acl_raw(&mut self, llid: u8, payload: &[u8], _ciphertext: bool) {
        diag_acl(true, llid, payload);
    }
    fn diag_acl_plain(&mut self, _llid: u8, _payload: &[u8]) {}
    fn diag_control_opcode(&mut self, _opcode: u8) {}
    fn note_bad_pdu(&mut self, header: u8, len: usize) {
        note_bad_pdu(header, len);
    }
    fn note_rx_frame(&mut self, _len: usize) {}
    fn note_rx_oversize(&mut self) {}
    fn note_start_req_queued(&mut self) {
        diag_put(
            DIAG_START_REQ_QUEUED,
            diag_get(DIAG_START_REQ_QUEUED).wrapping_add(1),
        );
    }
    fn note_start_rsp_queued(&mut self) {
        diag_put(
            DIAG_START_RSP_QUEUED,
            diag_get(DIAG_START_RSP_QUEUED).wrapping_add(1),
        );
    }
    fn diag_skipped_event(&mut self) {
        diag_put(
            DIAG_SKIPPED_EVENTS,
            diag_get(DIAG_SKIPPED_EVENTS).wrapping_add(1),
        );
    }

    fn resolve_peer(&mut self, soft: &mut SoftRunner, info: &mut ConnectionInfo) {
        #[cfg(feature = "privacy")]
        if info.peer_address_type != 0 && wchble::ll::privacy::is_resolvable(info.peer_address) {
            info.peer_rpa = Some(info.peer_address);
            let started = self.clock.now_us();
            info.peer_identity = soft.resolve_pending_peer();
            privacy::note_resolve(self.clock.now_us().wrapping_sub(started));
        }
        #[cfg(not(feature = "privacy"))]
        let _ = (soft, info);
    }
    fn published_connection(&mut self, soft: &mut SoftRunner) {
        #[cfg(feature = "privacy")]
        privacy::note_connection(soft);
        #[cfg(not(feature = "privacy"))]
        let _ = soft;
    }

    fn publish_x1(&mut self, snapshot: &X1Snapshot) {
        publish_x1(snapshot);
    }

    fn idle_gap(&mut self, soft: &mut SoftRunner, deadline: u32, until: u32) {
        #[cfg(feature = "secure")]
        flush_bonds(self.store, self.att_store, self.clock, Some(deadline));
        #[cfg(not(feature = "secure"))]
        let _ = deadline;
        idle(soft, self.app.as_mut(), self.app_stats, self.clock, until);
    }
    fn after_close(&mut self, soft: &mut SoftRunner) {
        #[cfg(not(feature = "privacy"))]
        let _ = &soft;
        #[cfg(feature = "privacy")]
        privacy::snapshot(soft);
        #[cfg(feature = "secure")]
        flush_bonds(self.store, self.att_store, self.clock, None);
    }
    fn on_disconnect_request(&mut self, reason: u8) {
        diag_disconnect(reason);
    }
    fn pre_iteration(&mut self) {
        time_driver::advance(self.clock.now_us());
    }
}

fn publish_x1(x: &X1Snapshot) {
    use host::{
        x1_put, X1_ADV_CHSEL, X1_ALGORITHM, X1_EVENT_COUNTER, X1_FEATURE_EXCHANGE,
        X1_HOST_FRAGMENTS, X1_HOST_PACKETS_SEGMENTED, X1_INIT_CHSEL, X1_LAST_ERROR,
        X1_LENGTH_REQ_RX, X1_LENGTH_REQ_TX, X1_LENGTH_RSP_RX, X1_LENGTH_RSP_TX, X1_MAGIC,
        X1_MAGIC_INDEX, X1_MAX_RX_PDU, X1_MAX_TX_PDU, X1_RX_OCTETS, X1_RX_OVER_27, X1_RX_PDUS,
        X1_RX_TIME, X1_TX_OCTETS, X1_TX_OVER_27, X1_TX_PDUS, X1_TX_TIME, X1_VERSION,
        X1_VERSION_INDEX,
    };
    x1_put(X1_MAGIC_INDEX, X1_MAGIC);
    x1_put(X1_VERSION_INDEX, X1_VERSION);
    x1_put(X1_ALGORITHM, u32::from(x.algorithm));
    x1_put(X1_EVENT_COUNTER, u32::from(x.event_counter));
    x1_put(X1_ADV_CHSEL, u32::from(x.adv_chsel));
    x1_put(X1_INIT_CHSEL, u32::from(x.init_chsel));
    x1_put(X1_LENGTH_REQ_RX, x.length_req_rx);
    x1_put(X1_LENGTH_RSP_RX, x.length_rsp_rx);
    x1_put(X1_LENGTH_REQ_TX, x.length_req_tx);
    x1_put(X1_LENGTH_RSP_TX, x.length_rsp_tx);
    x1_put(X1_TX_OCTETS, u32::from(x.tx_octets));
    x1_put(X1_RX_OCTETS, u32::from(x.rx_octets));
    x1_put(X1_TX_TIME, u32::from(x.tx_time));
    x1_put(X1_RX_TIME, u32::from(x.rx_time));
    x1_put(X1_MAX_TX_PDU, u32::from(x.max_tx_pdu));
    x1_put(X1_MAX_RX_PDU, u32::from(x.max_rx_pdu));
    x1_put(X1_RX_OVER_27, x.rx_over_27);
    x1_put(X1_TX_OVER_27, x.tx_over_27);
    x1_put(X1_HOST_PACKETS_SEGMENTED, x.host_packets_segmented);
    x1_put(X1_HOST_FRAGMENTS, x.host_fragments);
    x1_put(X1_TX_PDUS, x.tx_pdus);
    x1_put(X1_RX_PDUS, x.rx_pdus);
    x1_put(X1_FEATURE_EXCHANGE, u32::from(x.feature_exchange));
    x1_put(X1_LAST_ERROR, x.last_error);
}

fn host_snapshot(stats: &host::HostStats) {
    for i in 0..host::HOST_STATS_WORDS {
        unsafe {
            core::ptr::addr_of_mut!(HOST_STATS)
                .cast::<u32>()
                .add(i)
                .write_volatile(stats.word(i));
        }
    }
}

#[cfg(feature = "secure")]
fn save_guard_us() -> u32 {
    let observed = bond::value(bond::STAT_MAX_SAVE_US) + 2_000;
    if observed < 8_000 {
        8_000
    } else {
        observed
    }
}

#[cfg(feature = "secure")]
fn record_save_time(clock: &Clock, started: u32) {
    let took = clock.now_us().wrapping_sub(started);
    bond::set(bond::STAT_LAST_SAVE_US, took);
    bond::observe_max(bond::STAT_MAX_SAVE_US, took);
}

#[cfg(feature = "privacy")]
fn persist_irk(
    store: &mut DualCopyStore<V208Flash>,
    irk: &[u8; 16],
    bonds: &[PersistedBond],
) -> bool {
    let mut payload = [0u8; MAX_PAYLOAD];
    let Ok(len) = encode_bonds(&bond::local_identity(), irk, bonds, &mut payload) else {
        return false;
    };
    for _ in 0..2 {
        bond::bump(bond::STAT_SAVE_ATTEMPTS);
        if store.save(&payload[..len]).is_ok() {
            bond::bump(bond::STAT_SAVE_OK);
            return true;
        }
        bond::bump(bond::STAT_SAVE_FAIL);
    }
    false
}

#[cfg(feature = "secure")]
fn flush_bonds(
    store: &mut DualCopyStore<V208Flash>,
    att_store: &mut DualCopyStore<V208Flash>,
    clock: &Clock,
    deadline: Option<u32>,
) {
    let signals = bond::signals();
    let att_signals = client_att::signals();
    if signals.writes_blocked.get() || signals.wipe_pending_restart.get() {
        if signals.take_pending().is_some() {
            bond::bump(bond::STAT_BLOCKED_SAVES);
        }
        att_signals.discard_pending();
    }
    if let Some(deadline) = deadline {
        if reached(clock.now_us().wrapping_add(save_guard_us()), deadline) {
            bond::bump(bond::STAT_DEFERRED);
            return;
        }
    }
    if att_signals.wipe.take() {
        att_signals.discard_pending();
        let started = clock.now_us();
        match att_store.erase_all() {
            Ok(()) => client_att::bump(client_att::STAT_SAVE_OK),
            Err(_) => {
                client_att::bump(client_att::STAT_SAVE_FAIL);
                client_att::set(client_att::STAT_LAST_ERROR, 1);
            }
        }
        record_save_time(clock, started);
        return;
    }
    if att_signals.delete.take() {
        att_signals.discard_pending();
        let started = clock.now_us();
        match att_store.clear() {
            Ok(()) => client_att::bump(client_att::STAT_SAVE_OK),
            Err(_) => {
                client_att::bump(client_att::STAT_SAVE_FAIL);
                client_att::set(client_att::STAT_LAST_ERROR, 2);
            }
        }
        record_save_time(clock, started);
        return;
    }
    if signals.wipe.take() {
        signals.discard_pending();
        let started = clock.now_us();
        bond::bump(bond::STAT_CLEAR_REQUESTS);
        match store.erase_all() {
            Ok(()) => {
                bond::bump(bond::STAT_CLEAR_OK);
                signals.wipe_pending_restart.set(true);
                bond::set_local_irk(&[0; 16]);
                #[cfg(feature = "privacy")]
                privacy::set_flag(privacy::FLAG_WIPE_PENDING);
            }
            Err(_) => {
                bond::bump(bond::STAT_CLEAR_FAIL);
                bond::set(bond::STAT_LAST_ERROR, 1);
            }
        }
        record_save_time(clock, started);
        att_signals.wipe.set(true);
        return;
    }
    if signals.delete.take() {
        signals.discard_pending();
        let started = clock.now_us();
        bond::bump(bond::STAT_CLEAR_REQUESTS);
        match store.clear() {
            Ok(()) => bond::bump(bond::STAT_CLEAR_OK),
            Err(_) => {
                bond::bump(bond::STAT_CLEAR_FAIL);
                bond::set(bond::STAT_LAST_ERROR, 1);
            }
        }
        record_save_time(clock, started);
        att_signals.delete.set(true);
        return;
    }
    if signals.fault.take() {
        #[cfg(feature = "bond-fault")]
        {
            let mut payload = [0u8; MAX_PAYLOAD];
            let started = clock.now_us();
            match store.load(&mut payload) {
                Ok(Some(len)) => match store.save_with_fault(&payload[..len], len / 2) {
                    Err(wchble::storage::StoreError::Injected) => {
                        bond::bump(bond::STAT_FAULT_INJECTED)
                    }
                    _ => bond::bump(bond::STAT_SAVE_FAIL),
                },
                _ => bond::bump(bond::STAT_SAVE_FAIL),
            }
            record_save_time(clock, started);
        }
        #[cfg(not(feature = "bond-fault"))]
        bond::bump(bond::STAT_SAVE_FAIL);
        return;
    }
    if let Some(snapshot) = signals.take_pending() {
        let mut records = [PersistedBond::empty(); MAX_BONDS];
        let mut count = 0usize;
        for entry in &snapshot {
            if count == MAX_BONDS {
                break;
            }
            records[count] = bond::from_bond(entry);
            count += 1;
        }
        let mut payload = [0u8; MAX_PAYLOAD];
        let len = match encode_bonds(
            &bond::local_identity(),
            &bond::local_irk(),
            &records[..count],
            &mut payload,
        ) {
            Ok(len) => len,
            Err(_) => {
                bond::bump(bond::STAT_SAVE_FAIL);
                bond::set(bond::STAT_LAST_ERROR, 2);
                return;
            }
        };
        bond::bump(bond::STAT_SAVE_ATTEMPTS);
        let started = clock.now_us();
        match store.save(&payload[..len]) {
            Ok(()) => {
                bond::bump(bond::STAT_SAVE_OK);
                if deadline.is_none() {
                    bond::bump(bond::STAT_SAVE_ON_DISCONNECT);
                }
            }
            Err(_) => {
                bond::bump(bond::STAT_SAVE_FAIL);
                bond::set(bond::STAT_LAST_ERROR, 3);
            }
        }
        record_save_time(clock, started);
        return;
    }
    let Some(snapshot) = att_signals.take_pending() else {
        return;
    };
    let mut records = [client_att::ClientAttRecord::empty(); client_att::MAX_CLIENT_ATT];
    let mut count = 0usize;
    for record in &snapshot {
        if count == client_att::MAX_CLIENT_ATT {
            break;
        }
        records[count] = *record;
        count += 1;
    }
    let mut payload = [0u8; client_att::MAX_PAYLOAD];
    let len = match client_att::encode_client_att(
        &bond::local_identity(),
        &records[..count],
        &mut payload,
    ) {
        Ok(len) => len,
        Err(_) => {
            client_att::bump(client_att::STAT_SAVE_FAIL);
            client_att::set(client_att::STAT_LAST_ERROR, 3);
            return;
        }
    };
    client_att::bump(client_att::STAT_SAVE_ATTEMPTS);
    let started = clock.now_us();
    match att_store.save(&payload[..len]) {
        Ok(()) => client_att::bump(client_att::STAT_SAVE_OK),
        Err(_) => {
            client_att::bump(client_att::STAT_SAVE_FAIL);
            client_att::set(client_att::STAT_LAST_ERROR, 4);
        }
    }
    record_save_time(clock, started);
}

fn idle<F: Future>(
    soft: &mut SoftRunner,
    mut future: Pin<&mut F>,
    stats: &host::HostStats,
    clock: &Clock,
    until: u32,
) {
    for _ in 0..4 {
        time_driver::advance(clock.now_us());
        let before = clock.now_us();
        if reached(before.wrapping_add(2000), until) {
            break;
        }
        soft.pump_once();
        if let Some(failure) = soft.last_command_failure() {
            diag_put(DIAG_HCI_FAILURE, failure);
        }
        for (i, entry) in soft.command_log().into_iter().enumerate() {
            diag_put(DIAG_HCI_LOG + i, entry);
        }
        diag_put(DIAG_HCI_LOG_LEN, soft.command_log_len());
        for (i, entry) in soft.sent_log().into_iter().enumerate() {
            diag_put(DIAG_HCI_SENT + i, entry);
        }
        diag_put(DIAG_HCI_SENT_LEN, soft.sent_log_len());
        let mut cx = Context::from_waker(Waker::noop());
        if future.as_mut().poll(&mut cx).is_ready() {
            inc(63);
        }
        let took = clock.now_us().wrapping_sub(before);
        if took > get(61) {
            put(61, took);
        }
        if took > 100_000 {
            diag_put(DIAG_SLOW_POLLS, diag_get(DIAG_SLOW_POLLS).wrapping_add(1));
        }
        if reached(clock.now_us(), until) {
            inc(62);
            break;
        }
    }
    host_snapshot(stats);
}

#[inline(never)]
fn init_soft() -> &'static mut SoftRunner {
    let dst = SOFT.uninit().as_mut_ptr();
    unsafe {
        SoftRunner::new_in_place(dst);
        &mut *dst
    }
}

// --- CP helpers (advertising and scanning) adapted for V208 radio ---

/// Advertising fragment result.
#[cfg(feature = "cp")]
enum PpAdv {
    Idle,
    Connect(ConnectParams, u32),
    #[cfg(feature = "privacy")]
    Rejected,
    Finished,
}

/// One advertising channel: ADV_IND, then a bounded scan-request window.
#[cfg(feature = "cp")]
#[allow(clippy::too_many_arguments)]
fn pp_adv_fragment<F: Future>(
    radio: &mut Ch32v208Radio,
    clock: &Clock,
    soft: &mut SoftRunner,
    channel: u8,
    adv_buf: &mut DmaBuf<64>,
    rsp_buf: &mut DmaBuf<64>,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    mut app: Pin<&mut F>,
    app_stats: &host::HostStats,
    #[cfg(feature = "secure")] store: &mut DualCopyStore<V208Flash>,
    #[cfg(feature = "secure")] att_store: &mut DualCopyStore<V208Flash>,
    finish: u32,
) -> PpAdv {
    if reached(clock.now_us(), finish) {
        return PpAdv::Finished;
    }
    radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
    #[cfg(feature = "privacy")]
    soft.poll_privacy(clock.now_us());
    let Some(adv_len) = soft.build_adv_pdu(&mut adv_buf.0) else {
        return PpAdv::Idle;
    };
    let Some(rsp_len) = soft.ll.adv.build_scan_rsp(&mut rsp_buf.0) else {
        inc(63);
        return PpAdv::Finished;
    };
    radio.set_channel(channel).unwrap();
    inc(3);
    if unsafe { radio.tx_basic(clock, &adv_buf.0[..adv_len], 0, None) }.is_err() {
        inc(5);
        stop(radio, clock);
        return PpAdv::Idle;
    }
    inc(4);
    let packet = {
        let mut host = wchble::hci::link::RunnerHost::for_slot(
            0,
            soft,
            Extra {
                app: app.as_mut(),
                app_stats,
                clock,
                #[cfg(feature = "secure")]
                store,
                #[cfg(feature = "secure")]
                att_store,
            },
        );
        unsafe {
            wchble::ll::link::receive(
                radio,
                clock,
                &mut host,
                rx,
                clock.now_us().wrapping_add(600),
                finish,
                700,
                &mut [0; 2],
            )
        }
    };
    let packet = match packet {
        wchble::ll::link::RxResult::Packet(packet) => packet,
        wchble::ll::link::RxResult::Missed => return PpAdv::Idle,
        wchble::ll::link::RxResult::Stopped => {
            inc(22);
            put(2, 0xee);
            park();
        }
    };
    let pdu = &rx.0[..packet.len];
    if soft.ll.adv.validate_scan_req(pdu, packet.crc_ok) {
        let scanner = [pdu[2], pdu[3], pdu[4], pdu[5], pdu[6], pdu[7]];
        if soft.scan_request_allowed(scanner, pdu[0] & 0x40 != 0) {
            inc(10);
            match unsafe {
                radio.tx_basic(
                    clock,
                    &rsp_buf.0[..rsp_len],
                    0,
                    Some(packet.end.wrapping_add(120)),
                )
            } {
                Ok(()) => inc(11),
                Err(wchble::Error::Late) => inc(12),
                Err(_) => inc(5),
            }
            stop(radio, clock);
        }
        return PpAdv::Idle;
    }
    if pdu[0] & 0x0f != 5 {
        inc(9);
        return PpAdv::Idle;
    }
    inc(13);
    match ConnectParams::parse(
        pdu,
        packet.crc_ok,
        soft.ll.adv.own_addr,
        soft.ll.adv.random_addr,
    ) {
        Ok(params) => {
            #[cfg(feature = "privacy")]
            {
                let started = clock.now_us();
                let accepted = soft.admit_connection(params.peer_addr, params.peer_random);
                privacy::note_admit(clock.now_us().wrapping_sub(started));
                if !accepted {
                    return PpAdv::Rejected;
                }
            }
            inc(14);
            PpAdv::Connect(params, packet.end)
        }
        Err(_) => {
            inc(9);
            PpAdv::Idle
        }
    }
}

/// Next advertising channel that the current map allows.
#[cfg(feature = "cp")]
fn pp_adv_channel(soft: &SoftRunner, index: &mut u8) -> u8 {
    for _ in 0..3 {
        let channel = 37 + *index;
        *index = (*index + 1) % 3;
        if soft.ll.adv.channel_map & (1 << (channel - 37)) != 0 {
            return channel;
        }
    }
    37
}

// --- CP initiator infrastructure ---

#[cfg(feature = "cp")]
struct CpInitiator {
    request: wchble::hci::runner::CreateConnRequest,
    params: ConnectParams,
    ind_len: usize,
    deadline_us: u32,
    accept_list: bool,
    fal: [(u8, [u8; 6]); CP_FAL_MAX],
    fal_len: usize,
    resolved: Option<([u8; 6], u8, [u8; 6])>,
}

#[cfg(feature = "cp")]
enum CpScan {
    Idle,
    Connect(ConnectParams, u32),
}

#[cfg(feature = "cp")]
struct CpScanPacket {
    len: usize,
    crc_ok: bool,
    peer_chsel: bool,
    peer_addr: [u8; 6],
    peer_random: bool,
    connect_done: Option<u32>,
}

#[cfg(feature = "cp")]
const CP_SCAN_WINDOW_US: u32 = 6_000;
#[cfg(feature = "cp")]
#[no_mangle]
static mut INIT_DIAG: [u32; 18] = [0; 18];

#[cfg(feature = "cp")]
fn init_get(index: usize) -> u32 {
    unsafe {
        core::ptr::addr_of!(INIT_DIAG)
            .cast::<u32>()
            .add(index)
            .read_volatile()
    }
}

#[cfg(feature = "cp")]
fn init_put(index: usize, value: u32) {
    unsafe {
        core::ptr::addr_of_mut!(INIT_DIAG)
            .cast::<u32>()
            .add(index)
            .write_volatile(value)
    }
}

#[cfg(feature = "cp")]
fn init_inc(index: usize) {
    let current = unsafe {
        core::ptr::addr_of!(INIT_DIAG)
            .cast::<u32>()
            .add(index)
            .read_volatile()
    };
    init_put(index, current.wrapping_add(1));
}
#[cfg(feature = "cp")]
const CP_SCAN_CAPTURE_US: u32 = 700;
#[cfg(feature = "cp")]
const CP_INITIATOR_TIMEOUT_US: u32 = 6_000_000;
#[cfg(feature = "cp")]
const CP_CONN_IND_CSEL_OFFSET: usize = 64;
#[cfg(feature = "cp")]
const CP_FAL_MAX: usize = wchble::ll::privacy::MAX_FILTER_ACCEPT_LIST;
#[cfg(feature = "cp")]
const CP_WIN_SIZE: u8 = 8;
#[cfg(feature = "cp")]
const CP_WIN_OFFSET: u16 = 0;
/// V208 cannot auto-TIFS initiate; schedule CONNECT_IND at RX_DONE + this.
#[cfg(feature = "cp")]
const CONNECT_OFFSET_US: u32 = 120;
#[cfg(feature = "cp")]
const CP_CONNECT_CHM: [u8; 5] = [0xff, 0xff, 0xff, 0xff, 0x1f];
#[cfg(feature = "cp")]
const CP_CONNECT_HOP: u8 = 5;
#[cfg(feature = "cp")]
const CP_CONNECT_SCA: u8 = 0;
#[cfg(feature = "cp")]
const CP_AAS: [(u32, u32); 4] = [
    (0x1234_5678, 0x0055_5555),
    (0x1a2b_3c4d, 0x0065_4321),
    (0x2b3c_4d5e, 0x0067_89ab),
    (0x3c4d_5e6f, 0x0079_abcd),
];

#[cfg(feature = "cp")]
fn cp_accept_identity(
    accept: &[(u8, [u8; 6])],
    cached: Option<([u8; 6], u8, [u8; 6])>,
    address: [u8; 6],
) -> bool {
    match cached {
        Some((rpa, kind, identity)) if rpa == address => accept
            .iter()
            .any(|&(k, a)| a == identity && k & 1 == kind & 1),
        _ => false,
    }
}

#[cfg(feature = "secure")]
fn resolve_accept_identity(address: [u8; 6]) -> Option<(u8, [u8; 6])> {
    crate::bond::resolve_identity(address).or_else(|| crate::bond::resolve_identity_boot(address))
}

#[cfg(all(feature = "cp", not(feature = "secure")))]
fn resolve_accept_identity(address: [u8; 6]) -> Option<(u8, [u8; 6])> {
    let _ = address;
    None
}

#[cfg(feature = "cp")]
fn cp_prepare_initiator(
    soft: &mut SoftRunner,
    conn_buf: &mut CpConnInd,
    used: &[u32],
    request: wchble::hci::runner::CreateConnRequest,
) -> Option<CpInitiator> {
    let (access_addr, crc_init) = CP_AAS
        .iter()
        .copied()
        .find(|(aa, _)| !used.contains(aa))
        .unwrap_or(CP_AAS[0]);
    let mut params = ConnectParams {
        peer_addr: request.peer_addr,
        peer_random: request.peer_random,
        chsel: false,
        access_addr,
        crc_init,
        win_size: CP_WIN_SIZE,
        win_offset: CP_WIN_OFFSET,
        interval: request.interval_min,
        latency: request.latency,
        timeout: request.timeout,
        channel_map: CP_CONNECT_CHM,
        hop: CP_CONNECT_HOP,
        sca: CP_CONNECT_SCA,
    };
    let (own_addr, own_random) = soft.initiator_addr(&request);
    let Some(ind_len) = params.build_connect_ind(&mut conn_buf.0 .0, own_addr, own_random) else {
        let _ = soft.connection_failed(0x12);
        soft.clear_pending_connect();
        return None;
    };
    params.chsel = true;
    if params.build_connect_ind(
        &mut conn_buf.0 .0[CP_CONN_IND_CSEL_OFFSET..],
        own_addr,
        own_random,
    ) != Some(ind_len)
    {
        let _ = soft.connection_failed(0x12);
        soft.clear_pending_connect();
        return None;
    }
    params.chsel = false;
    let mut fal = [(0u8, [0u8; 6]); CP_FAL_MAX];
    let mut fal_len = 0;
    if request.use_accept_list {
        for index in 0..CP_FAL_MAX {
            if let Some(entry) = soft.filter_accept_entry(index) {
                fal[fal_len] = entry;
                fal_len += 1;
            }
        }
    }
    init_put(0, 0x3149_4e49);
    init_inc(1);
    init_put(2, fal_len as u32);
    if let Some(&(kind, address)) = fal[..fal_len].first() {
        let lo = u32::from(address[0])
            | u32::from(address[1]) << 8
            | u32::from(address[2]) << 16
            | u32::from(address[3]) << 24;
        let hi = u32::from(address[4]) | u32::from(address[5]) << 8 | u32::from(kind) << 16;
        init_put(10, lo);
        init_put(11, hi);
        if init_get(12) == 0 && init_get(13) == 0 {
            init_put(12, lo);
            init_put(13, hi);
        }
    }
    Some(CpInitiator {
        request,
        params,
        ind_len,
        deadline_us: 0,
        accept_list: request.use_accept_list,
        fal,
        fal_len,
        resolved: None,
    })
}

/// One scan window on V208 radio.
#[cfg(feature = "cp")]
#[link_section = ".highcode"]
#[inline(never)]
fn cp_receive_scan(
    radio: &mut Ch32v208Radio,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    conn_buf: &mut CpConnInd,
    until: u32,
    expires: u32,
    mut initiator: Option<&mut CpInitiator>,
) -> Option<CpScanPacket> {
    radio.clear_rx_status();
    let now = clock.now_us();
    if reached(now, until) || reached(now, expires) {
        return None;
    }
    let window = until.wrapping_sub(now).saturating_mul(2);
    if unsafe { radio.rx_basic(clock, &mut rx.0, window) }.is_err() {
        if !LinkRadio::stop(radio, clock) {
            park();
        }
        return None;
    }
    let mut capture = None;
    // Stamp RX_DONE immediately; V208 CONNECT_IND is scheduled from this.
    let (end, crc_ok) = loop {
        let status = radio.rx_state();
        let now = clock.now_us();
        if reached(now, expires) {
            if !LinkRadio::stop(radio, clock) {
                park();
            }
            return None;
        }
        if status.done {
            break (now, status.crc_ok);
        }
        if capture.is_none() && status.captured {
            radio.note_capture(now);
            capture = Some(now);
        }
        let expired = match capture {
            Some(at) => now.wrapping_sub(at) >= CP_SCAN_CAPTURE_US,
            None => reached(now, until),
        };
        if expired {
            if !LinkRadio::stop(radio, clock) {
                park();
            }
            return None;
        }
    };
    let len = usize::from(rx.0[1]) + 2;
    let mut packet = CpScanPacket {
        len: if crc_ok && len <= 40 { len } else { 0 },
        crc_ok,
        peer_chsel: false,
        peer_addr: [0; 6],
        peer_random: false,
        connect_done: None,
    };
    let mut late_resolve = None;
    if crc_ok && len <= 40 {
        if let Some(init) = initiator.as_deref_mut() {
            let header = rx.0[0];
            let adv_random = header & 0x40 != 0;
            let mut adv_addr = [0u8; 6];
            adv_addr.copy_from_slice(&rx.0[2..8]);
            if header & 0x0f == 0 {
                init_inc(3);
            }
            let matched = if init.accept_list {
                let kind = u8::from(adv_random);
                let accept = &init.fal[..init.fal_len];
                if accept.iter().any(|&(k, a)| k & 1 == kind && a == adv_addr) {
                    true
                } else if adv_random {
                    if cp_accept_identity(accept, init.resolved, adv_addr) {
                        true
                    } else {
                        late_resolve = Some(adv_addr);
                        false
                    }
                } else {
                    false
                }
            } else {
                adv_random == init.request.peer_random && adv_addr == init.request.peer_addr
            };
            // Arm CONNECT_IND before any slow diag; offset matches ch32v208-central.
            if header & 0x0f == 0 && matched {
                packet.peer_chsel = header & 0x20 != 0;
                packet.peer_addr = adv_addr;
                packet.peer_random = adv_random;
                if init.accept_list {
                    for ind in [0, CP_CONN_IND_CSEL_OFFSET] {
                        conn_buf.0 .0[ind + 8..ind + 14].copy_from_slice(&adv_addr);
                        if adv_random {
                            conn_buf.0 .0[ind] |= 0x80;
                        } else {
                            conn_buf.0 .0[ind] &= !0x80;
                        }
                    }
                }
                let ind = if packet.peer_chsel {
                    CP_CONN_IND_CSEL_OFFSET
                } else {
                    0
                };
                init_inc(4);
                match radio.initiate_tx(
                    clock,
                    &conn_buf.0 .0[ind..ind + init.ind_len],
                    end.wrapping_add(CONNECT_OFFSET_US),
                ) {
                    Ok(done) => {
                        init_inc(5);
                        packet.connect_done = Some(done);
                    }
                    Err(_) => {
                        init_inc(6);
                        inc(45);
                    }
                }
            }
            init_put(7, u32::from(header));
            init_put(
                8,
                u32::from(adv_addr[0])
                    | u32::from(adv_addr[1]) << 8
                    | u32::from(adv_addr[2]) << 16
                    | u32::from(adv_addr[3]) << 24,
            );
            init_put(
                9,
                u32::from(adv_addr[4]) | u32::from(adv_addr[5]) << 8 | u32::from(adv_random) << 16,
            );
        }
    }
    if !LinkRadio::stop(radio, clock) {
        park();
    }
    if let (Some(init), Some(address)) = (initiator, late_resolve) {
        if let Some((kind, identity)) = resolve_accept_identity(address) {
            init.resolved = Some((address, kind, identity));
        }
    }
    Some(packet)
}

#[cfg(feature = "cp")]
fn cp_scan_channel(index: &mut u8) -> u8 {
    let channel = 37 + *index;
    *index = (*index + 1) % 3;
    channel
}

#[cfg(feature = "cp")]
#[allow(clippy::too_many_arguments)]
fn cp_scan_fragment<F: Future>(
    radio: &mut Ch32v208Radio,
    clock: &Clock,
    soft: &mut SoftRunner,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    conn_buf: &mut CpConnInd,
    scan_channel: u8,
    window_us: u32,
    used: &[u32],
    initiator: &mut Option<CpInitiator>,
    mut app: Pin<&mut F>,
    app_stats: &host::HostStats,
    finish: u32,
) -> CpScan {
    if reached(clock.now_us(), finish) {
        return CpScan::Idle;
    }
    radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
    if initiator.is_some() && soft.pending_connect().is_none() {
        *initiator = None;
    }
    if initiator.is_none() {
        if let Some(request) = soft.pending_connect() {
            if let Some(mut prepared) = cp_prepare_initiator(soft, conn_buf, used, request) {
                prepared.deadline_us = clock.now_us().wrapping_add(CP_INITIATOR_TIMEOUT_US);
                *initiator = Some(prepared);
                put(2, 4);
            }
        }
    }
    if let Some(init) = initiator.as_ref() {
        if reached(clock.now_us(), init.deadline_us) {
            inc(45);
            init_put(14, init_get(10));
            init_put(15, init_get(11));
            init_put(16, init_get(8));
            init_put(17, init_get(9));
            let _ = soft.connection_failed(0x3e);
            soft.clear_pending_connect();
            *initiator = None;
        }
    }
    radio.set_channel(scan_channel).unwrap();
    let now = clock.now_us();
    let until = now.wrapping_add(window_us);
    let expires = earlier(finish, until.wrapping_add(CP_SCAN_CAPTURE_US));
    let mut out = CpScan::Idle;
    if let Some(packet) = cp_receive_scan(
        radio,
        clock,
        rx,
        conn_buf,
        until,
        expires,
        initiator.as_mut(),
    ) {
        if packet.crc_ok && packet.len >= 8 && soft.scan_state().enabled {
            if let Some(pdu) = wchble::ll::scan::Pdu::parse(&rx.0[..packet.len], true) {
                if soft.push_adv_report(&pdu, 0) {
                    put(50, get(50).wrapping_add(1));
                }
            }
        }
        if let (Some(init), Some(connect_done)) = (initiator.as_ref(), packet.connect_done) {
            let mut params = init.params;
            params.chsel = packet.peer_chsel;
            params.peer_addr = packet.peer_addr;
            params.peer_random = packet.peer_random;
            out = CpScan::Connect(params, connect_done);
        }
    }
    if matches!(out, CpScan::Idle) {
        let until = clock.now_us().wrapping_add(1500);
        idle(soft, app.as_mut(), app_stats, clock, earlier(finish, until));
    }
    out
}

/// Acknowledge Reset on every bridge.
#[cfg(feature = "cp")]
fn cp_finish_reset(soft: &mut SoftRunner) {
    soft.bridge.reset_finished();
    for slot in 1..MAX_LINKS {
        if let Some(bridge) = soft.link_bridge_mut(slot as u8) {
            bridge.reset_finished();
        }
    }
}

/// First pending radio request across every link slot.
#[cfg(feature = "cp")]
fn cp_take_radio_request(soft: &mut SoftRunner) -> Option<RadioRequest> {
    if let Some(request) = soft.bridge.take_radio_request() {
        return Some(request);
    }
    for slot in 1..MAX_LINKS {
        if let Some(request) = soft
            .link_bridge_mut(slot as u8)
            .and_then(|bridge| bridge.take_radio_request())
        {
            return Some(request);
        }
    }
    None
}

// --- CP RF loop ---

#[cfg(feature = "cp")]
#[allow(clippy::too_many_arguments)]
fn cp_loop<F: Future>(
    radio: &mut Ch32v208Radio,
    clock: &Clock,
    soft: &mut SoftRunner,
    adv_buf: &mut DmaBuf<64>,
    rsp_buf: &mut DmaBuf<64>,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    conn_buf: &mut CpConnInd,
    mut app: Pin<&mut F>,
    app_stats: &host::HostStats,
    #[cfg(feature = "secure")] store: &mut DualCopyStore<V208Flash>,
    #[cfg(feature = "secure")] att_store: &mut DualCopyStore<V208Flash>,
    started: u32,
    finish: u32,
) {
    use wchble::ll::link::central::CentralLink;
    use wchble::ll::link::cp::CpLink;
    use wchble::ll::sched::{
        BackgroundKind, BackgroundWindow, CompleteResult, Decision, EventOutcome, LinkId,
        LinkTable, WorkId,
    };
    const ADV_SPAN_US: u32 = 900;
    const ADV_EXIT_US: u32 = 160;
    const SCAN_EXIT_US: u32 = 160;
    const SWITCH_GUARD_US: u32 = 300;

    let mut links: LinkTable<CpLink<Aes128>, MAX_LINKS> = LinkTable::new(SWITCH_GUARD_US);
    let mut live: [Option<(LinkId, u32)>; MAX_LINKS] = [None; MAX_LINKS];
    let mut bg_work: Option<WorkId> = None;
    let mut bg_is_scan = false;
    let mut scan_bias = false;
    let mut adv_channel = 0u8;
    let mut scan_channel = 0u8;
    let mut next_adv = started;
    let mut next_scan = started;
    let mut initiator: Option<CpInitiator> = None;
    while !reached(clock.now_us(), finish) {
        if bg_work.is_none() {
            let now = clock.now_us();
            let scan_state = soft.scan_state();
            let want_scan =
                scan_state.enabled || soft.pending_connect().is_some() || initiator.is_some();
            let want_adv = soft.ll.adv.enabled && links.len() < MAX_LINKS;
            let scan_due = want_scan && reached(now, next_scan);
            let adv_due = want_adv && reached(now, next_adv);
            let scan = match (adv_due, scan_due) {
                (_, false) => false,
                (false, true) => true,
                (true, true) => {
                    scan_bias = !scan_bias;
                    scan_bias
                }
            };
            if scan_due || adv_due {
                let start_us = now;
                let window = if scan {
                    let span = u32::from(scan_state.window_slots)
                        .saturating_mul(625)
                        .max(CP_SCAN_WINDOW_US)
                        .saturating_add(CP_SCAN_CAPTURE_US + 100);
                    BackgroundWindow {
                        kind: BackgroundKind::Scanning,
                        start_us,
                        end_us: start_us.wrapping_add(span),
                        exit_us: SCAN_EXIT_US,
                        priority: 0,
                    }
                } else {
                    BackgroundWindow {
                        kind: BackgroundKind::Advertising,
                        start_us,
                        end_us: start_us.wrapping_add(ADV_SPAN_US),
                        exit_us: ADV_EXIT_US,
                        priority: 0,
                    }
                };
                match links.insert_background(window, now) {
                    Ok(id) => {
                        bg_work = Some(id);
                        bg_is_scan = scan;
                    }
                    Err(_) => {
                        inc(45);
                        next_scan = now.wrapping_add(1_000);
                        next_adv = now.wrapping_add(1_000);
                    }
                }
            }
        }
        let now = clock.now_us();
        match links.select(now, finish) {
            Decision::Run { ticket, .. } => {
                if links.begin(ticket, now).is_err() {
                    let _ = links.cancel(ticket);
                    continue;
                }
                let slot = ticket.id().slot();
                let (control, served, idle_at) = {
                    let link = links.link_mut(ticket.id()).expect("dispatched link");
                    let mut host = wchble::hci::link::RunnerHost::for_slot(
                        slot,
                        soft,
                        Extra {
                            app: app.as_mut(),
                            app_stats,
                            clock,
                            #[cfg(feature = "secure")]
                            store,
                            #[cfg(feature = "secure")]
                            att_store,
                        },
                    );
                    let control =
                        unsafe { link.step(&mut host, radio, clock, rx, tx, ticket.hard_end_us()) };
                    let served = link.take_event_served();
                    (control, served, clock.now_us())
                };
                let outcome = EventOutcome::Done {
                    consumed_event: served,
                    idle_at_us: idle_at,
                };
                match control {
                    wchble::ll::link::Control::Continue => {
                        let _ = links.complete(ticket, outcome);
                    }
                    wchble::ll::link::Control::Closed(_) => {
                        let _ = links.complete(ticket, outcome);
                        let _ = links.remove(ticket.id());
                        live[usize::from(slot)] = None;
                        put(2, 2);
                        next_scan = clock.now_us();
                        next_adv = clock.now_us();
                    }
                    wchble::ll::link::Control::Reset => {
                        let _ = links.complete(ticket, outcome);
                        stop(radio, clock);
                        let _ = links.reset();
                        live = [None; MAX_LINKS];
                        initiator = None;
                        soft.clear_pending_connect();
                        cp_finish_reset(soft);
                        soft.reset_radio_stopped();
                        put(2, 2);
                        next_scan = clock.now_us();
                        next_adv = clock.now_us();
                    }
                    wchble::ll::link::Control::Finish => break,
                    wchble::ll::link::Control::StopTimeout => {
                        let _ = links.complete(ticket, EventOutcome::StopUnconfirmed);
                        inc(22);
                        put(2, 0xee);
                        park();
                    }
                }
            }
            Decision::RunBackground { ticket, .. } => {
                if links.begin_background(ticket, now).is_err() {
                    let _ = links.cancel_background(ticket);
                    bg_work = None;
                    inc(45);
                    next_scan = clock.now_us().wrapping_add(1_000);
                    next_adv = clock.now_us().wrapping_add(1_000);
                    continue;
                }
                let mut connected = None;
                if bg_is_scan {
                    let channel = cp_scan_channel(&mut scan_channel);
                    let scan_window_us = u32::from(soft.scan_state().window_slots)
                        .saturating_mul(625)
                        .max(CP_SCAN_WINDOW_US);
                    if let CpScan::Connect(params, end) = cp_scan_fragment(
                        radio,
                        clock,
                        soft,
                        rx,
                        conn_buf,
                        channel,
                        scan_window_us,
                        &core::array::from_fn::<u32, MAX_LINKS, _>(|i| {
                            live[i].map_or(0, |(_, aa)| aa)
                        }),
                        &mut initiator,
                        app.as_mut(),
                        app_stats,
                        finish,
                    ) {
                        connected = Some((params, end));
                    }
                } else {
                    let channel = pp_adv_channel(soft, &mut adv_channel);
                    match pp_adv_fragment(
                        radio,
                        clock,
                        soft,
                        channel,
                        adv_buf,
                        rsp_buf,
                        rx,
                        app.as_mut(),
                        app_stats,
                        #[cfg(feature = "secure")]
                        store,
                        #[cfg(feature = "secure")]
                        att_store,
                        finish,
                    ) {
                        PpAdv::Connect(params, end) => connected = Some((params, end)),
                        PpAdv::Finished => break,
                        _ => {}
                    }
                }
                let idle_at = clock.now_us();
                if let Ok(CompleteResult::Overrun { .. }) = links.complete_background(
                    ticket,
                    EventOutcome::Done {
                        consumed_event: false,
                        idle_at_us: idle_at,
                    },
                ) {
                    inc(34);
                }
                bg_work = None;
                if bg_is_scan {
                    put(48, get(48).wrapping_add(1));
                } else {
                    put(43, get(43).wrapping_add(1));
                }
                inc(46);
                if bg_is_scan {
                    let interval = u32::from(soft.scan_state().interval_slots)
                        .saturating_mul(625)
                        .max(1_000);
                    next_scan = clock.now_us().wrapping_add(interval);
                } else {
                    let interval_us = soft.adv_interval_us();
                    next_adv = clock.now_us().wrapping_add(interval_us);
                }
                if let Some((params, end)) = connected {
                    if bg_is_scan {
                        soft.clear_pending_connect();
                        initiator = None;
                        radio.set_aa_crc(params.access_addr, params.crc_init);
                        let central = CentralLink::new(params, end, clock.now_us(), LOCAL_FEATURES);
                        match links.insert(CpLink::central(central)) {
                            Ok(id) => {
                                live[usize::from(id.slot())] = Some((id, params.access_addr));
                                put(2, 3);
                            }
                            Err(_) => {
                                inc(33);
                                let _ = soft.connection_failed(0x3e);
                                put(2, 2);
                            }
                        }
                    } else {
                        let mut enc_rsp_random = [0u8; 12];
                        soft.fill_random(&mut enc_rsp_random);
                        let mut s = Session::new(
                            params,
                            soft.ll.adv.chsel,
                            end,
                            clock.now_us(),
                            enc_rsp_random,
                            LOCAL_FEATURES,
                        );
                        if let Some((octets, time)) = soft.suggested_data_length_explicit() {
                            s.set_suggested_data_length(octets, time);
                        }
                        put(49, s.event_start_us());
                        radio.set_aa_crc(params.access_addr, params.crc_init);
                        match links.insert(CpLink::peripheral(s)) {
                            Ok(id) => {
                                live[usize::from(id.slot())] = Some((id, params.access_addr));
                                put(2, 3);
                            }
                            Err(_) => {
                                inc(33);
                                put(2, 2);
                            }
                        }
                    }
                }
            }
            Decision::Skipped { .. } => {
                inc(47);
            }
            Decision::BackgroundMissed { .. } => {
                bg_work = None;
                inc(45);
                next_scan = clock.now_us().wrapping_add(1_000);
                next_adv = clock.now_us().wrapping_add(1_000);
            }
            Decision::Close { id, reason, .. } => {
                stop(radio, clock);
                let _ = links.remove(id);
                live[usize::from(id.slot())] = None;
                soft.close_link_slot(id.slot(), reason);
                #[cfg(feature = "secure")]
                flush_bonds(store, att_store, clock, None);
                put(2, 2);
                next_scan = clock.now_us();
                next_adv = clock.now_us();
            }
            Decision::Invalid { id, .. } => {
                stop(radio, clock);
                let _ = links.remove(id);
                live[usize::from(id.slot())] = None;
                soft.close_link_slot(id.slot(), 0x3e);
                #[cfg(feature = "secure")]
                flush_bonds(store, att_store, clock, None);
                put(2, 2);
            }
            Decision::Busy { .. } => {
                idle(
                    soft,
                    app.as_mut(),
                    app_stats,
                    clock,
                    clock.now_us().wrapping_add(100),
                );
            }
            Decision::Idle { until_us } => {
                #[cfg(feature = "secure")]
                flush_bonds(store, att_store, clock, None);
                idle(
                    soft,
                    app.as_mut(),
                    app_stats,
                    clock,
                    earlier(finish, until_us),
                );
            }
            Decision::Budget => break,
            Decision::Faulted => {
                inc(22);
                put(2, 0xee);
                park();
            }
            Decision::Exhausted => break,
        }
        if links.is_empty() {
            let request = cp_take_radio_request(soft);
            if let Some(request) = request {
                match request {
                    RadioRequest::Reset => {
                        stop(radio, clock);
                        cp_finish_reset(soft);
                        soft.reset_radio_stopped();
                        live = [None; MAX_LINKS];
                        initiator = None;
                        soft.clear_pending_connect();
                        put(2, 2);
                        next_scan = clock.now_us();
                        next_adv = clock.now_us();
                    }
                    RadioRequest::Disconnect { reason } => diag_disconnect(reason),
                }
            }
        }
    }
}

// --- Entry point ---

#[entry]
#[link_section = ".highcode"]
fn main() -> ! {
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
        dma_interrupt_priority: hal::interrupt::Priority::P0,
        release_swd_pins: false,
    });
    enable_ble_clock_and_hse_trim();
    start_systick();
    let clock = Clock::new();
    clock.start();
    let hz = hal::rcc::clocks().hclk.0;
    put(0, 0x5032_3038);
    put(1, 1);
    put(2, 1);
    put(35, hz);
    sec_put(0, SEC_MAGIC);
    sec_put(1, 1);
    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let rx = RX.init(DmaBuf::zeroed());
    let adv_buf = ADV.init(DmaBuf::zeroed());
    let rsp_buf = RSP.init(DmaBuf::zeroed());
    let data = DATA.init(DmaBuf::zeroed());
    let mut radio = new_radio_with_dma(&mut scratch.0).unwrap();
    if radio.init(&clock).is_err() {
        put(2, 0xe1);
        park();
    }
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    // Scheduled CONNECT_IND path; keep initiator RX disarmed like ch32v208-central.
    #[cfg(feature = "cp")]
    radio.set_initiator_rx(false);
    stop(&mut radio, &clock);
    let controller = wchble::hci::new();
    let soft = init_soft();
    // CP: advertise half the physical credit pool.
    #[cfg(feature = "cp")]
    soft.set_acl_credits_report(2);
    #[cfg(feature = "cp")]
    let peripheral_address = host::PP_RANDOM_ADDRESS;
    #[cfg(not(feature = "cp"))]
    let peripheral_address = host::RANDOM_ADDRESS;
    #[cfg(feature = "secure")]
    {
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
            pool.add_sample(value);
            pool.add_sample(raw_ticks());
            count += 1;
            min = min.min(value);
            max = max.max(value);
            if !values[..distinct].contains(&value) && distinct < values.len() {
                values[distinct] = value;
                distinct += 1;
            }
        }
        let entropy_ok = count >= 64 && max.wrapping_sub(min) >= 2 && distinct >= 4;
        if !entropy_ok {
            put(2, 0xe2);
            park();
        }
        let seed = pool.seed();
        let _ = soft.set_entropy_seed(&seed);
        let mut host_seed = [0u8; 32];
        soft.fill_random(&mut host_seed);
        rng::seed(&host_seed);
        sec_put(
            1,
            1 | (1 << 8)
                | (u32::from(rng::seeded()) << 9)
                | (u32::from(soft.entropy_seeded()) << 10),
        );
    }
    #[cfg(not(feature = "secure"))]
    let _ = &p;
    soft.set_le_features(LOCAL_FEATURES);
    soft.ll.adv.chsel = true;
    #[allow(unused_mut, unused_variables)]
    let mut privacy_irk: Option<[u8; 16]> = None;
    #[cfg(feature = "secure")]
    flash::install(p.FLASH);
    #[cfg(feature = "secure")]
    let mut store = DualCopyStore::new(V208Flash::new(), flash::BOND_SLOTS);
    #[cfg(feature = "secure")]
    let mut att_store = DualCopyStore::new(V208Flash::new(), flash::CLIENT_ATT_SLOTS);
    #[cfg(feature = "secure")]
    {
        bond::set(0, bond::BOND_MAGIC);
        bond::set(1, 1);
        client_att::set(client_att::STAT_MAGIC, client_att::CATT_MAGIC);
        client_att::set(client_att::STAT_VERSION, client_att::CATT_VERSION);
        let mut boot_bonds = [PersistedBond::empty(); MAX_BONDS];
        let mut local_irk = [0u8; 16];
        let mut payload = [0u8; MAX_PAYLOAD];
        let read_started = clock.now_us();
        match store.load(&mut payload) {
            Ok(Some(len)) => {
                match decode_bonds(&payload[..len], &bond::local_identity(), &mut boot_bonds) {
                    Ok(Some(decoded)) => {
                        local_irk = decoded.local_irk;
                        bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_VALID);
                        bond::set(bond::STAT_RECORDS_LOADED, decoded.bonds.len() as u32);
                        bond::set(
                            bond::STAT_WINNER_SLOT,
                            store.active_slot().unwrap_or(0) as u32,
                        );
                        bond::set(bond::STAT_WINNER_SEQ, store.seq());
                        bond::set_boot_bonds(decoded.bonds);
                    }
                    Ok(None) => {
                        bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_FOREIGN);
                        bond::bump(bond::STAT_IDENTITY_MISMATCH);
                    }
                    Err(_) => bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_CORRUPT),
                }
            }
            Ok(None) => bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_NONE),
            Err(_) => {
                bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_IO);
                bond::set(bond::STAT_LAST_ERROR, 4);
            }
        }
        let mut boot_att = [client_att::ClientAttRecord::empty(); client_att::MAX_CLIENT_ATT];
        let mut att_payload = [0u8; client_att::MAX_PAYLOAD];
        match att_store.load(&mut att_payload) {
            Ok(Some(len)) => match client_att::decode_client_att(
                &att_payload[..len],
                &bond::local_identity(),
                &mut boot_att,
            ) {
                Ok(Some(count)) => {
                    client_att::set(client_att::STAT_LOAD_RESULT, client_att::LOAD_VALID);
                    client_att::set(client_att::STAT_RECORDS_LOADED, count as u32);
                    client_att::set_boot_records(&boot_att[..count]);
                }
                Ok(None) => {
                    client_att::set(client_att::STAT_LOAD_RESULT, client_att::LOAD_FOREIGN);
                    client_att::bump(client_att::STAT_IDENTITY_MISMATCH);
                }
                Err(_) => client_att::set(client_att::STAT_LOAD_RESULT, client_att::LOAD_CORRUPT),
            },
            Ok(None) => client_att::set(client_att::STAT_LOAD_RESULT, client_att::LOAD_NONE),
            Err(_) => {
                client_att::set(client_att::STAT_LOAD_RESULT, client_att::LOAD_IO);
                client_att::set(client_att::STAT_LAST_ERROR, 5);
            }
        }
        bond::set(
            bond::STAT_BOOT_READ_US,
            clock.now_us().wrapping_sub(read_started),
        );
        #[cfg(feature = "privacy")]
        {
            let load = bond::value(bond::STAT_LOAD_RESULT);
            let records = bond::value(bond::STAT_RECORDS_LOADED);
            if matches!(
                load,
                bond::LOAD_IO | bond::LOAD_CORRUPT | bond::LOAD_FOREIGN
            ) {
                bond::signals().writes_blocked.set(true);
                privacy::set_flag(privacy::FLAG_WRITES_BLOCKED);
                local_irk = [0; 16];
            } else if load == bond::LOAD_VALID && local_irk != [0; 16] {
                // Same identity key across the reboot.
            } else {
                if load == bond::LOAD_VALID && records > 0 {
                    privacy::set_flag(privacy::FLAG_IRK_MISSING);
                }
                let mut fresh = [0u8; 16];
                rng::fill(&mut fresh);
                local_irk = fresh;
                if !persist_irk(&mut store, &local_irk, bond::boot_bonds()) {
                    privacy::set_flag(privacy::FLAG_IRK_UNPERSISTED);
                    local_irk = [0; 16];
                    bond::set(bond::STAT_LAST_ERROR, 6);
                }
            }
            bond::set_rl_expected(bond::boot_bonds());
            #[cfg(not(feature = "cp"))]
            if local_irk != [0; 16] {
                privacy_irk = Some(local_irk);
            }
        }
        bond::set_local_irk(&local_irk);
    }
    let app_stats = host::HostStats::new();
    #[cfg(feature = "hogp")]
    hogp::init();
    set_peripheral_address(&peripheral_address);
    #[cfg(feature = "cp")]
    let mut app = core::pin::pin!(cp::run(controller, &app_stats));
    #[cfg(not(feature = "cp"))]
    let mut app = core::pin::pin!(host::run(
        controller,
        &app_stats,
        peripheral_address,
        privacy_irk,
        RPA_TIMEOUT_SECS,
    ));
    let started = clock.now_us();
    let budget = *core::hint::black_box(&RUN_SECONDS) * 1_000_000;
    let finish = started.wrapping_add(budget);
    #[cfg(not(feature = "cp"))]
    let mut session: Option<Session> = None;
    #[cfg(not(feature = "cp"))]
    let mut next_adv = started;
    put(2, 2);
    #[cfg(feature = "cp")]
    {
        let conn_buf = CP_CONN_IND.init(CpConnInd(DmaBuf::zeroed()));
        cp_loop(
            &mut radio,
            &clock,
            &mut *soft,
            adv_buf,
            rsp_buf,
            rx,
            data,
            conn_buf,
            app.as_mut(),
            &app_stats,
            #[cfg(feature = "secure")]
            &mut store,
            #[cfg(feature = "secure")]
            &mut att_store,
            started,
            finish,
        );
    }
    #[cfg(not(feature = "cp"))]
    while !reached(clock.now_us(), finish) {
        if let Some(s) = session.as_mut() {
            let mut host = wchble::hci::link::RunnerHost::new(
                &mut *soft,
                Extra {
                    app: app.as_mut(),
                    app_stats: &app_stats,
                    clock: &clock,
                    #[cfg(feature = "secure")]
                    store: &mut store,
                    #[cfg(feature = "secure")]
                    att_store: &mut att_store,
                },
            );
            match unsafe {
                wchble::ll::link::step(s, &mut host, &mut radio, &clock, rx, data, finish)
            } {
                wchble::ll::link::Control::Continue => continue,
                wchble::ll::link::Control::Closed(_) => {
                    session = None;
                    put(2, 2);
                    next_adv = clock.now_us();
                    continue;
                }
                wchble::ll::link::Control::Reset => {
                    session = None;
                    put(2, 2);
                    continue;
                }
                wchble::ll::link::Control::Finish => break,
                wchble::ll::link::Control::StopTimeout => {
                    inc(22);
                    put(2, 0xee);
                    park();
                }
            }
        }
        if let Some(request) = soft.bridge.take_radio_request() {
            match request {
                RadioRequest::Reset => {
                    stop(&mut radio, &clock);
                    soft.bridge.reset_finished();
                    soft.reset_radio_stopped();
                    put(2, 2);
                }
                RadioRequest::Disconnect { reason } => diag_disconnect(reason),
            }
        }
        let now = clock.now_us();
        #[cfg(feature = "secure")]
        flush_bonds(&mut store, &mut att_store, &clock, None);
        #[cfg(feature = "privacy")]
        bond::signals().rl_ready.set(
            bond::rl_expected()
                .iter()
                .all(|&(kind, address, irk)| soft.privacy_has_peer(kind, address, &irk)),
        );
        let idle_until = if soft.adv_enabled() && !reached(now, next_adv) {
            next_adv
        } else {
            now.wrapping_add(3000)
        };
        idle(
            &mut *soft,
            app.as_mut(),
            &app_stats,
            &clock,
            earlier(finish, idle_until),
        );
        if !soft.adv_enabled() || !reached(clock.now_us(), next_adv) {
            continue;
        }
        radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
        #[cfg(feature = "privacy")]
        soft.poll_privacy(clock.now_us());
        let Some(adv_len) = soft.build_adv_pdu(&mut adv_buf.0) else {
            continue;
        };
        let Some(rsp_len) = soft.ll.adv.build_scan_rsp(&mut rsp_buf.0) else {
            inc(63);
            break;
        };
        for channel in [37u8, 38, 39] {
            if soft.ll.adv.channel_map & (1 << (channel - 37)) == 0 {
                continue;
            }
            if reached(clock.now_us(), finish) {
                break;
            }
            radio.set_channel(channel).unwrap();
            inc(3);
            if unsafe { radio.tx_basic(&clock, &adv_buf.0[..adv_len], 0, None) }.is_err() {
                inc(5);
                stop(&mut radio, &clock);
                continue;
            }
            inc(4);
            let packet = {
                let mut host = wchble::hci::link::RunnerHost::new(
                    &mut *soft,
                    Extra {
                        app: app.as_mut(),
                        app_stats: &app_stats,
                        clock: &clock,
                        #[cfg(feature = "secure")]
                        store: &mut store,
                        #[cfg(feature = "secure")]
                        att_store: &mut att_store,
                    },
                );
                unsafe {
                    wchble::ll::link::receive(
                        &mut radio,
                        &clock,
                        &mut host,
                        rx,
                        clock.now_us().wrapping_add(600),
                        finish,
                        700,
                        &mut [0; 2],
                    )
                }
            };
            let packet = match packet {
                wchble::ll::link::RxResult::Packet(packet) => packet,
                wchble::ll::link::RxResult::Missed => continue,
                wchble::ll::link::RxResult::Stopped => {
                    inc(22);
                    put(2, 0xee);
                    park();
                }
            };
            let pdu = &rx.0[..packet.len];
            if soft.ll.adv.validate_scan_req(pdu, packet.crc_ok) {
                let scanner = [pdu[2], pdu[3], pdu[4], pdu[5], pdu[6], pdu[7]];
                if soft.scan_request_allowed(scanner, pdu[0] & 0x40 != 0) {
                    inc(10);
                    match unsafe {
                        radio.tx_basic(
                            &clock,
                            &rsp_buf.0[..rsp_len],
                            0,
                            Some(packet.end.wrapping_add(120)),
                        )
                    } {
                        Ok(()) => inc(11),
                        Err(wchble::Error::Late) => inc(12),
                        Err(_) => inc(5),
                    }
                    stop(&mut radio, &clock);
                }
            } else if pdu[0] & 0x0f == 5 {
                inc(13);
                match ConnectParams::parse(
                    pdu,
                    packet.crc_ok,
                    soft.ll.adv.own_addr,
                    soft.ll.adv.random_addr,
                ) {
                    Ok(params) => {
                        #[cfg(feature = "privacy")]
                        {
                            let started = clock.now_us();
                            let accepted =
                                soft.admit_connection(params.peer_addr, params.peer_random);
                            privacy::note_admit(clock.now_us().wrapping_sub(started));
                            if !accepted {
                                break;
                            }
                        }
                        inc(14);
                        put(45, u32::from(params.interval));
                        put(46, u32::from(params.hop));
                        put(
                            47,
                            u32::from_le_bytes(params.channel_map[..4].try_into().unwrap()),
                        );
                        put(48, u32::from(params.channel_map[4]));
                        let mut enc_rsp_random = [0u8; 12];
                        soft.fill_random(&mut enc_rsp_random);
                        let mut s = Session::new(
                            params,
                            soft.ll.adv.chsel,
                            packet.end,
                            clock.now_us(),
                            enc_rsp_random,
                            LOCAL_FEATURES,
                        );
                        #[cfg(feature = "privacy")]
                        {
                            if soft.ll.adv.random_addr
                                && wchble::ll::privacy::is_resolvable(soft.ll.adv.own_addr)
                            {
                                s.set_own_rpa(soft.ll.adv.own_addr);
                            }
                        }
                        if let Some((octets, time)) = soft.suggested_data_length_explicit() {
                            s.set_suggested_data_length(octets, time);
                        }
                        put(49, s.event_start_us());
                        put(50, u32::from(params.win_size) * 1250);
                        put(53, u32::from(s.channel()));
                        trace(
                            clock.now_us(),
                            1,
                            0,
                            channel,
                            pdu[0],
                            pdu[1],
                            params.access_addr,
                            packet.end,
                        );
                        trace(
                            clock.now_us(),
                            7,
                            0,
                            channel,
                            u8::from(params.peer_random),
                            6,
                            u32::from_le_bytes(params.peer_addr[..4].try_into().unwrap()),
                            u32::from(u16::from_le_bytes([
                                params.peer_addr[4],
                                params.peer_addr[5],
                            ])),
                        );
                        radio.set_aa_crc(params.access_addr, params.crc_init);
                        session = Some(s);
                        put(2, 3);
                        break;
                    }
                    Err(_) => inc(9),
                }
            } else {
                inc(9);
            }
        }
        next_adv = clock.now_us().wrapping_add(soft.adv_interval_us());
    }
    stop(&mut radio, &clock);
    #[cfg(feature = "secure")]
    flush_bonds(&mut store, &mut att_store, &clock, None);
    host_snapshot(&app_stats);
    #[cfg(feature = "privacy")]
    privacy::publish(&*soft);
    put(32, clock.now_us().wrapping_sub(started));
    put(33, reg(LLE_BASE, lle::CMD));
    put(34, reg(LLE_BASE, lle::MODE));
    put(2, 9);
    park();
}
