//! CH585 extended scanner: raw-HCI `LE Set Extended Scan Parameters/Enable`,
//! primary `ADV_EXT_IND` reception, AuxPtr following and `LE Extended
//! Advertising Report` events.
//!
//! This is the Phase 2 example, not a conformance claim. It scans one primary
//! channel per interval, arms a fresh window on the AuxPtr channel, follows at
//! most [`CHAIN_DEPTH`] `AUX_CHAIN_IND` hops, and reports what it received.
//! AUX reception is best-effort: the follow window opens as soon as the primary
//! has been parsed, so a follow that misses the auxiliary packet is counted,
//! not retried indefinitely.
#![no_std]
#![no_main]

use core::cell::UnsafeCell;

use ch32_hal as hal;
use ch32_hal::interrupt;
use ch32_hal::rcc::{
    AHBPrescaler, APBPrescaler, Config as RccConfig, HsPllSource, Hse, HseMode, LsConfig, Pll,
    PllMul, PllPreDiv, PllSource, Sysclk,
};
use ch32_hal::time::Hertz;
use static_cell::StaticCell;
use wchble::hci::transport::{self, PacketKind};
use wchble::hci::SoftRunner;
use wchble::ll::scan;
use wchble::rf::family::ch32v208::{Ch32v208Radio, BB_BASE, LLE_BASE};
use wchble::rf::regs::{self, bb, bb_irq, lle, lle_irq};
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, LinkRadio, PhyMode, Radio};
use wchble::time::InstantUs;
use {ch32_hal as _, panic_halt as _};

const RCC_AHB_BLE_CRC: u32 = 0x0003_0040;
const RCC_AHBPCENR: *mut u32 = 0x4002_1014 as *mut u32;
const OSC_HSE_CAL_CTRL: *mut u32 = 0x4002_202C as *mut u32;

const RUN_SECONDS: u32 = 30;
const CHANNELS: [u8; 3] = [37, 38, 39];
/// LLE WINDOW count above 0x7FFF is not established on this part.
const MAX_WINDOW_HALF_US: u32 = 30_000;
const AUX_WINDOW_HALF_US: u32 = 4_000;
/// How late after a periodic due time `SyncReceiver::catch_up` may still try
/// the event (real µs, not LLE half-µs). Sized above the on-time post-due LLE
/// window so a deferred poll does not skip a still-receivable packet.
#[cfg(feature = "sync")]
const PERIODIC_CATCH_UP_GRACE_US: u32 = 4_000;
/// Arm this long before the AuxPtr instant to cover the arm path.
const AUX_ARM_LEAD_US: u32 = 400;
/// Extra search time after the expected packet start.
const AUX_SEARCH_MARGIN_US: u32 = 800;
const NO_CAPTURE_MARGIN_US: u32 = 1_000;
const POST_CAPTURE_US: u32 = 2_500;
const AUX_ATTEMPTS: usize = 3;
const CHAIN_DEPTH: usize = 3;
const REPORT_DATA_MAX: usize = 512;

static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static PRIMARY_RX: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static AUX_RX: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static CHAIN_RX: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();

#[no_mangle]
#[used]
pub static RUN_SECONDS_SYM: u32 = RUN_SECONDS;
#[no_mangle]
static mut STATS: [u32; 52] = [0; 52];
#[no_mangle]
static mut EVENT_DATA: [u8; 240] = [0; 240];
#[no_mangle]
static mut REPORT_DATA: [u8; REPORT_DATA_MAX] = [0; REPORT_DATA_MAX];
#[cfg(feature = "sync")]
#[no_mangle]
static mut SYNC_DATA: [u8; 240] = [0; 240];
/// SyncInfo found by the scan: bytes, capture anchor, SID and AdvA.
#[cfg(feature = "sync")]
static mut SYNC_INFO: [u8; 18] = [0; 18];
#[cfg(feature = "sync")]
static mut SYNC_ANCHOR: u32 = 0;
#[cfg(feature = "sync")]
static mut SYNC_ADDR: [u8; 6] = [0; 6];
#[cfg(feature = "sync")]
static mut SYNC_ADDR_RANDOM: bool = false;
#[cfg(feature = "sync")]
static mut SYNC_SID_VALUE: u8 = 0;
#[cfg(feature = "sync")]
static mut SYNC_INFO_VALID: bool = false;
#[cfg(feature = "sync")]
static mut SYNC_PHY_VALUE: u8 = 1;

// STATS layout (README and tools/run.py must agree).
const MAGIC: u32 = 0x4558_5331;
const STAGE: usize = 2;
const RUN_US: usize = 3;
const RUN_SECONDS_STAT: usize = 4;
const WINDOWS: usize = 5;
const ARM_ERRORS: usize = 6;
const TIMEOUTS: usize = 7;
const COMPLETIONS: usize = 8;
const CRC_ERR: usize = 9;
const PRIMARY_SEEN: usize = 10;
const PRIMARY_EXT: usize = 11;
const PRIMARY_NO_AUX: usize = 12;
const AUX_OK: usize = 13;
const AUX_FAIL: usize = 14;
const AUX_RETRIES: usize = 15;
const CHAIN_OK: usize = 16;
const CHAIN_FAIL: usize = 17;
const REPORTS: usize = 18;
const REPORTS_DROPPED: usize = 19;
const LAST_DATA_LEN: usize = 20;
const LAST_SID: usize = 21;
const LAST_PRIMARY_PHY: usize = 22;
const LAST_SECONDARY_PHY: usize = 23;
const LAST_EVENT_TYPE: usize = 24;
const LAST_AUX_CHANNEL: usize = 25;
const LAST_AUX_OFFSET_US: usize = 26;
const SCAN_ENABLED: usize = 27;
const SCAN_TIMEOUT: usize = 28;
const LAST_RSSI: usize = 29;
const LAST_PDU_TYPE: usize = 30;
const LAST_LEN: usize = 31;
const STOP_FAIL: usize = 32;
const COMMAND_FAIL: usize = 33;
const EVENTS: usize = 34;
#[cfg(feature = "sync")]
const SYNC_STATE: usize = 35;
#[cfg(feature = "sync")]
const SYNC_EVENTS: usize = 36;
#[cfg(feature = "sync")]
const SYNC_MISSES: usize = 37;
#[cfg(feature = "sync")]
const SYNC_DATA_LEN: usize = 38;
#[cfg(feature = "sync")]
const SYNC_SID: usize = 39;
#[cfg(feature = "sync")]
const SYNC_INTERVAL: usize = 40;
#[cfg(feature = "sync")]
const SYNC_RSSI: usize = 41;
#[cfg(feature = "sync")]
const SYNC_CONFIRMED: usize = 42;
#[cfg(feature = "sync")]
const SYNC_PHY: usize = 43;
const PRIMARY_EXT_CH: usize = 44;
#[cfg(feature = "sync")]
const SYNC_INFO_SEEN: usize = 47;
/// Periodic_Advertising_Interval from the last HCI 0x0d (1.25 ms units).
const LAST_PERIODIC_INTERVAL: usize = 48;

const STAGE_INIT: u32 = 1;
const STAGE_RUNNING: u32 = 2;
const STAGE_DONE: u32 = 3;
const STAGE_INIT_FAIL: u32 = 0xe1;
const STAGE_STOP_FAIL: u32 = 0xee;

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
fn reg(base: usize, offset: usize) -> u32 {
    unsafe { regs::read(base, offset) }
}
fn park() -> ! {
    loop {
        core::hint::spin_loop();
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
// SAFETY: single-threaded polling loop; no interrupt touches the clock.
unsafe impl Sync for Clock {}
fn raw_ticks() -> u32 {
    hal::pac::SYSTICK.cntl().read()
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
        // SAFETY: called once before the clock is shared.
        let st = unsafe { &mut *self.state.get() };
        st.last = raw_ticks();
        st.elapsed = 0;
        st.micros_q32 = ((1_000_000u64 << 32) / u64::from(hz)) as u32;
    }
}
impl InstantUs for Clock {
    fn now_us(&self) -> u32 {
        // SAFETY: see `start`.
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
static CLOCK: Clock = Clock::new();

/// Shut the engine and wait for an acknowledged idle command.
fn stop(radio: &mut Ch32v208Radio, clock: &Clock) -> bool {
    if LinkRadio::stop(radio, clock) {
        true
    } else {
        inc(STOP_FAIL);
        put(STAGE, STAGE_STOP_FAIL);
        false
    }
}

struct RxWindow {
    completed: bool,
    crc_ok: bool,
    rssi: i8,
    /// Clock reading at the BB capture of the packet start (0 = no capture).
    captured_at: u32,
}

/// One arm/capture/stop cycle. The DMA buffer is untouched until stop.
#[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
#[inline(never)]
fn receive(
    radio: &mut Ch32v208Radio,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    channel: u8,
    window_half_us: u32,
    wait_us: u32,
) -> Option<RxWindow> {
    unsafe {
        regs::write(BB_BASE, bb::IRQSTAT, 0xf0);
    }
    if radio.set_channel(channel).is_err() {
        inc(ARM_ERRORS);
        return None;
    }
    // SAFETY: the window is stopped on every path below, so the static DMA
    // buffer is never reused while armed.
    if unsafe { radio.rx_basic(clock, &mut rx.0, window_half_us) }.is_err() {
        inc(ARM_ERRORS);
        if !stop(radio, clock) {
            park();
        }
        return None;
    }
    inc(WINDOWS);
    let armed = clock.now_us();
    let mut capture_at = 0u32;
    let mut completed = false;
    loop {
        if reg(LLE_BASE, lle::IRQSTAT) & lle_irq::RX_DONE != 0 {
            completed = true;
            break;
        }
        let now = clock.now_us();
        if capture_at == 0 && reg(BB_BASE, bb::IRQSTAT) & bb_irq::CLKCAP != 0 {
            // Extend the window to a full-PDU budget for the packet that just
            // started; without this, a late capture would be cut short.
            radio.note_anchor_us(now);
            radio.bb_isr();
            capture_at = now;
        }
        let expired = if capture_at != 0 {
            now.wrapping_sub(capture_at) >= POST_CAPTURE_US
        } else {
            now.wrapping_sub(armed) >= wait_us
        };
        if expired {
            break;
        }
    }
    let crc_ok = reg(BB_BASE, bb::IRQSTAT) & bb_irq::CRC_ERR == 0;
    let rssi = radio.rssi();
    if !stop(radio, clock) {
        park();
    }
    Some(RxWindow {
        completed,
        crc_ok,
        rssi,
        captured_at: capture_at,
    })
}

fn phy_kind(phy: u8) -> Option<(PhyMode, u8)> {
    match phy {
        0 => Some((PhyMode::Rate1m, 1)),
        1 => Some((PhyMode::Rate2m, 2)),
        _ => None,
    }
}

fn report_data_mut() -> &'static mut [u8; REPORT_DATA_MAX] {
    // SAFETY: only the single scan loop touches this buffer.
    unsafe { &mut *core::ptr::addr_of_mut!(REPORT_DATA) }
}

fn report_data() -> &'static [u8; REPORT_DATA_MAX] {
    // SAFETY: the scan loop has finished writing before this is read.
    unsafe { &*core::ptr::addr_of!(REPORT_DATA) }
}

/// Header-side observations; the report bytes themselves are read back from
/// the HCI event in [`drain_events`].
fn record_header(header: &scan::ExtHeader<'_>, secondary_phy: u8) {
    put(LAST_SID, u32::from(header.adv_sid().unwrap_or(0xff)));
    put(
        LAST_AUX_CHANNEL,
        u32::from(header.aux_ptr.map(|a| a.channel).unwrap_or(0xff)),
    );
    put(
        LAST_AUX_OFFSET_US,
        header.aux_ptr.map(|a| a.offset_us()).unwrap_or(0),
    );
    put(LAST_SECONDARY_PHY, u32::from(secondary_phy));
}

/// Identity fields kept after the DMA buffer is reused for the next hop.
#[derive(Clone, Copy)]
struct AuxIdentity {
    adv_mode: u8,
    tx_add: bool,
    rx_add: bool,
    adv_a: Option<[u8; 6]>,
    target_a: Option<[u8; 6]>,
    adi: Option<u16>,
    aux_ptr: Option<scan::AuxPtr>,
    sync_info: Option<[u8; 18]>,
    tx_power: Option<i8>,
}

impl AuxIdentity {
    fn from(header: &scan::ExtHeader<'_>) -> Self {
        Self {
            adv_mode: header.adv_mode,
            tx_add: header.tx_add,
            rx_add: header.rx_add,
            adv_a: header.adv_a,
            target_a: header.target_a,
            adi: header.adi,
            aux_ptr: header.aux_ptr,
            sync_info: header.sync_info.copied(),
            tx_power: header.tx_power,
        }
    }

    fn to_header<'a>(&'a self, sync_info: Option<&'a [u8; 18]>) -> scan::ExtHeader<'a> {
        scan::ExtHeader {
            adv_mode: self.adv_mode,
            tx_add: self.tx_add,
            rx_add: self.rx_add,
            adv_a: self.adv_a,
            target_a: self.target_a,
            adi: self.adi,
            aux_ptr: self.aux_ptr,
            sync_info,
            tx_power: self.tx_power,
            acad: &[],
            data: &[],
        }
    }
}

/// Record the first SyncInfo seen so the main loop can create sync.
#[cfg(feature = "sync")]
fn publish_sync_info(info: &[u8; 18], anchor: u32, phy: u8, header: &scan::ExtHeader<'_>) {
    inc(SYNC_INFO_SEEN);
    if unsafe { SYNC_INFO_VALID } {
        return;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(
            info.as_ptr(),
            core::ptr::addr_of_mut!(SYNC_INFO).cast(),
            18,
        );
        SYNC_ANCHOR = anchor;
        SYNC_ADDR = header.adv_a.unwrap_or([0; 6]);
        SYNC_ADDR_RANDOM = header.tx_add;
        SYNC_SID_VALUE = header.adv_sid().unwrap_or(0xff);
        SYNC_PHY_VALUE = phy;
        SYNC_INFO_VALID = true;
    }
}

#[cfg(feature = "sync")]
fn sync_info_snapshot() -> Option<(wchble::ll::sync::SyncInfo, u32, u8, [u8; 6], bool, u8)> {
    unsafe {
        if !SYNC_INFO_VALID {
            return None;
        }
        let mut bytes = [0u8; 18];
        core::ptr::copy_nonoverlapping(
            core::ptr::addr_of!(SYNC_INFO).cast(),
            bytes.as_mut_ptr(),
            18,
        );
        Some((
            wchble::ll::sync::SyncInfo::parse(&bytes),
            SYNC_ANCHOR,
            SYNC_SID_VALUE,
            SYNC_ADDR,
            SYNC_ADDR_RANDOM,
            SYNC_PHY_VALUE,
        ))
    }
}

/// Arm lead and search margin for one AuxPtr hop, allowing 500 ppm drift.
fn aux_search(aux: &scan::AuxPtr) -> (u32, u32) {
    let drift = aux.offset_us() / 2_000;
    (AUX_ARM_LEAD_US + drift, AUX_SEARCH_MARGIN_US + drift)
}

/// Follow AuxPtr hops, appending each packet's AdvData.
///
/// `reference_us` is the capture time of the packet that carried the first
/// AuxPtr. Returns the accumulated length, the last accepted identity and the
/// data status, or `None` if the first AUX was never received.
#[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
#[inline(never)]
fn follow_aux(
    radio: &mut Ch32v208Radio,
    clock: &Clock,
    primary: &scan::ExtHeader<'_>,
    reference_us: u32,
    aux_rx: &mut DmaBuf<RX_DMA_MIN>,
    chain_rx: &mut DmaBuf<RX_DMA_MIN>,
) -> Option<(usize, u8, Option<AuxIdentity>, u8)> {
    let data = report_data_mut();
    let mut reference_us = reference_us;
    let mut data_len = 0usize;
    let mut truncated = false;
    let mut aux_ptr = primary.aux_ptr?;
    let mut secondary: Option<AuxIdentity> = None;
    let mut secondary_phy = 0u8;
    let mut hops = 0usize;
    let mut complete = false;
    while hops < CHAIN_DEPTH {
        let Some((mode, phy)) = phy_kind(aux_ptr.phy) else {
            inc(AUX_FAIL);
            break;
        };
        radio.set_phy(mode, mode);
        let (lead, margin) = aux_search(&aux_ptr);
        // Hardware window must cover the entire lead+margin search span so
        // long AuxPtr offsets do not time out before the late drift bound.
        let window_half_us = (lead + margin)
            .saturating_mul(2)
            .clamp(AUX_WINDOW_HALF_US, MAX_WINDOW_HALF_US);
        let mut accepted = None;
        for attempt in 0..AUX_ATTEMPTS {
            if attempt == 0 {
                // AuxPtr Offset counts from the start of the packet carrying
                // it (Core §2.3.4.7); open the window just before that point.
                let due = reference_us.wrapping_add(aux_ptr.offset_us());
                let until = due.wrapping_sub(clock.now_us()) as i32;
                if until > lead as i32 {
                    clock.delay_us(until as u32 - lead);
                }
            }
            let window = if hops == 0 {
                receive(
                    radio,
                    clock,
                    &mut *aux_rx,
                    aux_ptr.channel,
                    window_half_us,
                    lead + margin,
                )
            } else {
                receive(
                    radio,
                    clock,
                    &mut *chain_rx,
                    aux_ptr.channel,
                    window_half_us,
                    lead + margin,
                )
            };
            let Some(window) = window else {
                break;
            };
            if !window.completed || !window.crc_ok {
                continue;
            }
            let raw = if hops == 0 { &aux_rx.0 } else { &chain_rx.0 };
            let len = usize::from(raw[1]);
            if len + 2 > raw.len() {
                continue;
            }
            let Some(pdu) = scan::Pdu::parse(&raw[..len + 2], true) else {
                continue;
            };
            if pdu.pdu_type() != scan::PduType::AdvExtInd {
                continue;
            }
            let Some(header) = pdu.ext_header() else {
                continue;
            };
            // First AUX_ADV_IND must carry ADI matching ADV_EXT_IND (Core
            // §2.3.4.2). Subsequent AUX_CHAIN_IND hops may omit ADI, but if
            // present it must match the advertising set's ADI.
            let adi_ok = if hops == 0 {
                matches!((primary.adi, header.adi), (Some(a), Some(b)) if a == b)
            } else {
                match (primary.adi, header.adi) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                }
            };
            if !adi_ok {
                if hops == 0 && attempt + 1 < AUX_ATTEMPTS {
                    inc(AUX_RETRIES);
                }
                continue;
            }
            let copy = header.data.len().min(REPORT_DATA_MAX - data_len);
            data[data_len..data_len + copy].copy_from_slice(&header.data[..copy]);
            data_len += copy;
            truncated |= copy < header.data.len();
            put(LAST_RSSI, u32::from(window.rssi as u8));
            reference_us = window.captured_at;
            #[cfg(feature = "sync")]
            if hops == 0 {
                if let Some(info) = header.sync_info {
                    publish_sync_info(info, window.captured_at, phy, &header);
                }
            }
            accepted = Some(AuxIdentity::from(&header));
            break;
        }
        let Some(identity) = accepted else {
            if hops == 0 {
                inc(AUX_FAIL);
            }
            break;
        };
        hops += 1;
        if hops == 1 {
            inc(AUX_OK);
            secondary_phy = phy;
            secondary = Some(identity);
        } else {
            inc(CHAIN_OK);
        }
        match identity.aux_ptr {
            Some(next) if hops < CHAIN_DEPTH => aux_ptr = next,
            Some(_) => {
                inc(CHAIN_FAIL);
                break;
            }
            None => {
                complete = true;
                break;
            }
        }
    }
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    // No continuation report follows an abandoned or truncated chain, so the
    // Host must see "truncated", never "more data to come".
    let status = if complete && !truncated { 0 } else { 2 };
    secondary.map(|identity| (data_len, secondary_phy, Some(identity), status))
}

/// Scan one primary channel, follow AuxPtr and queue one extended report.
#[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
#[inline(never)]
fn scan_window(
    radio: &mut Ch32v208Radio,
    clock: &Clock,
    soft: &mut SoftRunner,
    primary_rx: &mut DmaBuf<RX_DMA_MIN>,
    aux_rx: &mut DmaBuf<RX_DMA_MIN>,
    chain_rx: &mut DmaBuf<RX_DMA_MIN>,
    channel: u8,
    window_us: u32,
) {
    let window_half_us = (window_us * 2).min(MAX_WINDOW_HALF_US);
    // Primary advertising PDUs are always LE 1M.
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    let Some(window) = receive(
        radio,
        clock,
        primary_rx,
        channel,
        window_half_us,
        window_half_us / 2 + NO_CAPTURE_MARGIN_US,
    ) else {
        return;
    };
    if !window.completed {
        inc(TIMEOUTS);
        return;
    }
    inc(COMPLETIONS);
    if !window.crc_ok {
        inc(CRC_ERR);
        return;
    }
    let len = usize::from(primary_rx.0[1]);
    if len + 2 > primary_rx.0.len() {
        return;
    }
    let Some(pdu) = scan::Pdu::parse(&primary_rx.0[..len + 2], true) else {
        return;
    };
    inc(PRIMARY_SEEN);
    put(LAST_LEN, len as u32);
    put(LAST_PDU_TYPE, u32::from(pdu.pdu_type().code()));
    if pdu.pdu_type() != scan::PduType::AdvExtInd {
        return;
    }
    let Some(primary) = pdu.ext_header() else {
        return;
    };
    inc(PRIMARY_EXT);
    inc(PRIMARY_EXT_CH + usize::from(channel - 37));
    put(LAST_RSSI, u32::from(window.rssi as u8));
    put(LAST_PRIMARY_PHY, 1);
    #[cfg(feature = "sync")]
    if let Some(info) = primary.sync_info {
        publish_sync_info(info, window.captured_at, 1, &primary);
    }
    if primary.aux_ptr.is_none() {
        inc(PRIMARY_NO_AUX);
        let report = scan::ExtReport {
            primary,
            secondary: None,
            data: primary.data,
            primary_phy: 1,
            secondary_phy: 0,
            data_status: 0,
            rssi: window.rssi,
        };
        if soft.push_ext_adv_report(&report) {
            inc(REPORTS);
            record_header(&primary, 0);
        } else {
            inc(REPORTS_DROPPED);
        }
        return;
    }
    let Some((data_len, secondary_phy, secondary, data_status)) =
        follow_aux(radio, clock, &primary, window.captured_at, aux_rx, chain_rx)
    else {
        return;
    };
    let data = &report_data()[..data_len];
    // Keep owned SyncInfo alive for the ExtHeader borrow used by the report.
    let sync_owned = secondary.and_then(|identity| identity.sync_info);
    let secondary_header = secondary
        .as_ref()
        .map(|identity| identity.to_header(sync_owned.as_ref()));
    let report = scan::ExtReport {
        primary,
        secondary: secondary_header,
        data,
        primary_phy: 1,
        secondary_phy,
        data_status,
        rssi: window.rssi,
    };
    if soft.push_ext_adv_report(&report) {
        inc(REPORTS);
        record_header(&primary, secondary_phy);
    } else {
        inc(REPORTS_DROPPED);
    }
}

fn command(soft: &mut SoftRunner, opcode: u16, params: &[u8]) -> bool {
    let Some(packet) = transport::command_packet(opcode, params) else {
        return false;
    };
    if transport::try_send_host_packet(packet).is_err() {
        return false;
    }
    for _ in 0..16 {
        soft.pump_once();
        while let Some(packet) = transport::try_receive_controller_packet() {
            let payload = packet.payload();
            if packet.kind != PacketKind::Event || payload.len() < 6 {
                continue;
            }
            if payload[0] == 0x0e && u16::from_le_bytes([payload[3], payload[4]]) == opcode {
                return payload[5] == 0;
            }
            if payload[0] == 0x0f && u16::from_le_bytes([payload[4], payload[5]]) == opcode {
                return payload[2] == 0;
            }
        }
    }
    false
}

/// Flush queued events and record extended/periodic reports handed to the Host.
fn drain_events(soft: &mut SoftRunner) {
    for _ in 0..8 {
        if !soft.pump_once() {
            break;
        }
    }
    while let Some(packet) = transport::try_receive_controller_packet() {
        if packet.kind != PacketKind::Event {
            continue;
        }
        let payload = packet.payload();
        if payload.len() >= 3 && payload[0] == 0x3e {
            inc(EVENTS);
            // One report: subevent, count, 24 fixed bytes, Data_Length, data.
            if payload[2] == 0x0d && payload.len() >= 28 && payload[3] != 0 {
                put(
                    LAST_EVENT_TYPE,
                    u32::from(u16::from_le_bytes([payload[4], payload[5]])),
                );
                // Fixed 0x0d prefix: count@3, report@4; Periodic_Advertising_Interval@18.
                if payload.len() >= 20 {
                    put(
                        LAST_PERIODIC_INTERVAL,
                        u32::from(u16::from_le_bytes([payload[18], payload[19]])),
                    );
                }
                let len = usize::from(payload[27]).min(payload.len() - 28).min(240);
                put(LAST_DATA_LEN, len as u32);
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        payload[28..].as_ptr(),
                        core::ptr::addr_of_mut!(EVENT_DATA).cast::<u8>(),
                        len,
                    );
                }
            }
            // Capture periodic sync metadata and payload from the actual HCI
            // 0x0e/0x0f/0x10 events so the runner verifies the wire format.
            #[cfg(feature = "sync")]
            if payload[2] == 0x0e && payload.len() >= 18 {
                if payload[3] == 0 {
                    put(SYNC_CONFIRMED, 1);
                    put(SYNC_STATE, 2);
                    put(SYNC_SID, u32::from(payload[6]));
                    put(SYNC_PHY, u32::from(payload[14]));
                    put(
                        SYNC_INTERVAL,
                        u32::from(u16::from_le_bytes([payload[15], payload[16]])),
                    );
                } else {
                    put(SYNC_STATE, 0);
                }
            } else if payload[2] == 0x0f && payload.len() >= 10 {
                let len = usize::from(payload[9]).min(payload.len() - 10).min(240);
                put(SYNC_RSSI, u32::from(payload[6]));
                put(SYNC_DATA_LEN, len as u32);
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        payload[10..].as_ptr(),
                        core::ptr::addr_of_mut!(SYNC_DATA).cast::<u8>(),
                        len,
                    );
                }
                inc(SYNC_EVENTS);
            } else if payload[2] == 0x10 && payload.len() >= 5 {
                put(SYNC_STATE, 3);
            }
        }
    }
}

/// Receive one periodic event at `due_us` on `channel` with the train's AA/CRC.
#[cfg(feature = "sync")]
fn receive_periodic(
    radio: &mut Ch32v208Radio,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    info: &wchble::ll::sync::SyncInfo,
    channel: u8,
    phy: u8,
    due_us: u32,
) -> Option<RxWindow> {
    const LEAD_US: u32 = 400;
    let until = due_us.wrapping_sub(clock.now_us()) as i32;
    if until > LEAD_US as i32 {
        clock.delay_us(until as u32 - LEAD_US);
    }
    let mode = if phy == 2 {
        PhyMode::Rate2m
    } else {
        PhyMode::Rate1m
    };
    radio.set_phy(mode, mode);
    radio.set_aa_crc(info.access_addr, info.crc_init);
    let window = receive(radio, clock, rx, channel, AUX_WINDOW_HALF_US, LEAD_US + 900);
    radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
    window
}

/// Scan until SyncInfo is found, create sync, then receive the train.
#[cfg(feature = "sync")]
fn run_sync_loop(
    radio: &mut Ch32v208Radio,
    clock: &Clock,
    soft: &mut SoftRunner,
    primary_rx: &mut DmaBuf<RX_DMA_MIN>,
    aux_rx: &mut DmaBuf<RX_DMA_MIN>,
    chain_rx: &mut DmaBuf<RX_DMA_MIN>,
    run_start: u32,
    run_seconds: u32,
) {
    use wchble::ll::sync::SyncReceiver;
    const HANDLE: u16 = 0x0041;
    let mut requested = false;
    let mut requested_at = 0u32;
    let mut request = None;
    let mut receiver: Option<SyncReceiver> = None;
    let mut sync_phy = 1u8;
    let mut established = false;
    let mut last_rx = 0u32;
    loop {
        let now = clock.now_us();
        if now.wrapping_sub(run_start) >= run_seconds * 1_000_000 {
            break;
        }
        if !soft.poll_ext_scan(now) {
            inc(SCAN_TIMEOUT);
            break;
        }
        if !requested {
            if let Some((_, _, sid, addr, random, _)) = sync_info_snapshot() {
                let mut params = [0u8; 14];
                params[0] = 0x00; // reports enabled, no duplicate filtering
                params[1] = sid;
                params[2] = u8::from(random);
                params[3..9].copy_from_slice(&addr);
                params[11..13].copy_from_slice(&0x01f4u16.to_le_bytes()); // 5 s
                if command(soft, 0x2044, &params) {
                    requested = true;
                    requested_at = clock.now_us();
                    put(SYNC_STATE, 1);
                } else {
                    inc(COMMAND_FAIL);
                }
            }
        } else if receiver.is_none() {
            if request.is_none() {
                request = soft.pending_create_sync();
            }
            if let Some(req) = request {
                let timeout = u32::from(req.timeout_10ms) * 10_000;
                if timeout != 0 && clock.now_us().wrapping_sub(requested_at) >= timeout {
                    let _ = soft.sync_established(0x3e, 0, &req, 0, 0, 0, None);
                    request = None;
                    requested = false;
                    unsafe {
                        SYNC_INFO_VALID = false;
                    }
                    drain_events(soft);
                    continue;
                }
                if let Some((info, anchor, _, _, _, phy)) = sync_info_snapshot() {
                    // Same grace as the steady-state catch-up below.
                    if let Some(rx) = SyncReceiver::new(
                        info,
                        HANDLE,
                        anchor,
                        req.timeout_10ms,
                        clock.now_us(),
                        PERIODIC_CATCH_UP_GRACE_US,
                    ) {
                        sync_phy = phy;
                        receiver = Some(rx);
                    }
                } else {
                    let _ = command(soft, 0x2045, &[]);
                    requested = false;
                    request = None;
                }
            }
        }
        if let Some(rx) = receiver.as_mut() {
            // Keep a just-due event receivable: receive_periodic arms up to LEAD_US
            // early with a ~2 ms LLE window, so a poll a few ms after due can still
            // hear the packet. This value is real microseconds, not LLE half-µs.
            rx.catch_up(clock.now_us(), PERIODIC_CATCH_UP_GRACE_US);
            let Some((due, channel, _counter)) = rx.next_event() else {
                break;
            };
            // Absolute Create Sync deadline: compare wall time, never due-vs-request
            // (that wrap-sub fired early when due was slightly behind requested_at).
            if !established {
                if let Some(req) = request {
                    let timeout = u32::from(req.timeout_10ms) * 10_000;
                    let now = clock.now_us();
                    if timeout != 0 && now.wrapping_sub(requested_at) >= timeout {
                        let _ = soft.sync_established(0x3e, 0, &req, 0, 0, 0, None);
                        receiver = None;
                        request = None;
                        requested = false;
                        unsafe {
                            SYNC_INFO_VALID = false;
                        }
                        drain_events(soft);
                        continue;
                    }
                    // Cap the wait so a far-future due cannot overrun Create Sync.
                    if timeout != 0 {
                        let deadline = requested_at.wrapping_add(timeout);
                        let until_due = due.wrapping_sub(now) as i32;
                        let until_deadline = deadline.wrapping_sub(now) as i32;
                        if until_due > until_deadline && until_deadline > 0 {
                            clock.delay_us(until_deadline as u32);
                            let _ = soft.sync_established(0x3e, 0, &req, 0, 0, 0, None);
                            receiver = None;
                            request = None;
                            requested = false;
                            unsafe {
                                SYNC_INFO_VALID = false;
                            }
                            drain_events(soft);
                            continue;
                        }
                    }
                }
            }
            let window = receive_periodic(radio, clock, aux_rx, &rx.info, channel, sync_phy, due);
            radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
            let mut accepted = false;
            if let Some(w) = window {
                if w.completed && w.crc_ok {
                    let len = usize::from(aux_rx.0[1]);
                    if len + 2 <= aux_rx.0.len() {
                        if let Some(pdu) = scan::Pdu::parse(&aux_rx.0[..len + 2], true) {
                            if let Some(header) = pdu.ext_header() {
                                if w.captured_at != 0 {
                                    rx.resync(w.captured_at);
                                }
                                if !established {
                                    if let Some(req) = request {
                                        let matched = Some((req.addr_kind, req.addr, req.adv_sid));
                                        let _ = soft.sync_established(
                                            0,
                                            HANDLE,
                                            &req,
                                            sync_phy,
                                            rx.info.interval_slots,
                                            rx.info.sca,
                                            matched,
                                        );
                                    }
                                    established = true;
                                }
                                let tx_power = header.tx_power.unwrap_or(0x7f);
                                if !soft.push_periodic_report(
                                    tx_power,
                                    w.rssi,
                                    0xff, // No CTE
                                    0,
                                    header.data,
                                ) {
                                    inc(REPORTS_DROPPED);
                                }
                                last_rx = clock.now_us();
                                accepted = true;
                            }
                        }
                    }
                }
            }
            if !accepted {
                inc(SYNC_MISSES);
                if !established {
                    let timeout = request
                        .map(|req| u32::from(req.timeout_10ms) * 10_000)
                        .unwrap_or(0);
                    if timeout != 0 && clock.now_us().wrapping_sub(requested_at) >= timeout {
                        if let Some(req) = request {
                            let _ = soft.sync_established(0x3e, 0, &req, 0, 0, 0, None);
                        }
                        receiver = None;
                        request = None;
                        requested = false;
                        unsafe {
                            SYNC_INFO_VALID = false;
                        }
                        drain_events(soft);
                        continue;
                    }
                } else if rx.expired(last_rx, clock.now_us()) {
                    let _ = soft.sync_lost(HANDLE);
                    drain_events(soft);
                    break;
                }
            }
            rx.advance();
            drain_events(soft);
            continue;
        }
        // Still scanning for SyncInfo: one window per primary channel.
        let state = soft.ext_scan_state();
        let window_us = u32::from(state.window_slots).saturating_mul(625).max(2_000);
        let interval_us = u32::from(state.interval_slots)
            .saturating_mul(625)
            .max(1_000);
        for channel in CHANNELS {
            let started = clock.now_us();
            scan_window(
                radio, clock, soft, primary_rx, aux_rx, chain_rx, channel, window_us,
            );
            drain_events(soft);
            let deadline = started.wrapping_add(interval_us);
            while clock.now_us().wrapping_sub(deadline) >= 1 << 31
                && clock.now_us().wrapping_sub(run_start) < run_seconds * 1_000_000
            {
                core::hint::spin_loop();
            }
            if sync_info_snapshot().is_some() {
                break;
            }
        }
    }
    drain_events(soft);
}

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

#[qingke_rt::entry]
fn main() -> ! {
    hal::debug::SDIPrint::enable();
    let _p = hal::init(hal::Config {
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
    enable_ble_clock_and_hse_trim();
    CLOCK.start();
    let clock = &CLOCK;
    for i in 0..52 {
        put(i, 0);
    }
    unsafe {
        core::ptr::write_bytes(core::ptr::addr_of_mut!(EVENT_DATA).cast::<u8>(), 0, 240);
        core::ptr::write_bytes(
            core::ptr::addr_of_mut!(REPORT_DATA).cast::<u8>(),
            0,
            REPORT_DATA_MAX,
        );
        #[cfg(feature = "sync")]
        core::ptr::write_bytes(core::ptr::addr_of_mut!(SYNC_DATA).cast::<u8>(), 0, 240);
    }
    let run_seconds = *core::hint::black_box(&RUN_SECONDS_SYM);
    put(0, MAGIC);
    put(1, 1);
    put(STAGE, STAGE_INIT);
    put(RUN_SECONDS_STAT, run_seconds);

    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let primary_rx = PRIMARY_RX.init(DmaBuf::zeroed());
    let aux_rx = AUX_RX.init(DmaBuf::zeroed());
    let chain_rx = CHAIN_RX.init(DmaBuf::zeroed());
    let mut radio = match new_radio_with_dma(&mut scratch.0) {
        Ok(radio) => radio,
        Err(_) => {
            put(STAGE, STAGE_INIT_FAIL);
            park();
        }
    };
    if radio.init(clock).is_err() {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
    radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    if !stop(&mut radio, clock) {
        park();
    }
    clock.delay_us(500_000);

    let mut soft = SoftRunner::new();
    // Subevent 13 (ext report) and 17 (scan timeout); sync also needs 14-16.
    #[cfg(feature = "sync")]
    let event_mask = [0x00, 0xf0, 0x01, 0, 0, 0, 0, 0];
    #[cfg(not(feature = "sync"))]
    let event_mask = [0x00, 0x10, 0x01, 0, 0, 0, 0, 0];
    let ok = command(&mut soft, 0x2001, &event_mask)
        && command(&mut soft, 0x2041, &[0, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00])
        && command(&mut soft, 0x2042, &[1, 0, 0, 0, 0, 0]);
    if !ok {
        inc(COMMAND_FAIL);
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }

    put(STAGE, STAGE_RUNNING);
    let run_start = clock.now_us();
    #[cfg(feature = "sync")]
    run_sync_loop(
        &mut radio,
        clock,
        &mut soft,
        primary_rx,
        aux_rx,
        chain_rx,
        run_start,
        run_seconds,
    );
    #[cfg(not(feature = "sync"))]
    while clock.now_us().wrapping_sub(run_start) < run_seconds * 1_000_000 {
        let now = clock.now_us();
        let active = soft.poll_ext_scan(now);
        put(SCAN_ENABLED, u32::from(soft.ext_scan_state().enabled));
        if !active {
            inc(SCAN_TIMEOUT);
            break;
        }
        let state = soft.ext_scan_state();
        let window_us = u32::from(state.window_slots).saturating_mul(625).max(2_000);
        let interval_us = u32::from(state.interval_slots)
            .saturating_mul(625)
            .max(1_000);
        for channel in CHANNELS {
            let started = clock.now_us();
            scan_window(
                &mut radio, clock, &mut soft, primary_rx, aux_rx, chain_rx, channel, window_us,
            );
            drain_events(&mut soft);
            let deadline = started.wrapping_add(interval_us);
            while clock.now_us().wrapping_sub(deadline) >= 1 << 31
                && clock.now_us().wrapping_sub(run_start) < run_seconds * 1_000_000
            {
                core::hint::spin_loop();
            }
        }
    }
    if !stop(&mut radio, clock) {
        park();
    }
    put(RUN_US, clock.now_us().wrapping_sub(run_start));
    put(SCAN_ENABLED, u32::from(soft.ext_scan_state().enabled));
    put(STAGE, STAGE_DONE);
    park();
}
