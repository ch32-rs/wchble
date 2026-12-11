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

use core::cell::Cell;

use ch5xx_hal as hal;
use hal::{rcc, time::Hertz};
use qingke_rt::entry;
use static_cell::StaticCell;
use wchble::hci::transport::{self, PacketKind};
use wchble::hci::SoftRunner;
use wchble::ll::scan;
use wchble::rf::family::ch585::{Ch585Radio, BB_BASE, LLE_BASE};
use wchble::rf::regs::{self, bb, bb_irq, lle};
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, PhyMode, Radio};
use wchble::time::{ExtendingTicks, InstantUs, TickRate};
use {panic_halt as _, portable_atomic as _};

const RUN_SECONDS: u32 = 30;
const CHANNELS: [u8; 3] = [37, 38, 39];
/// LLE WINDOW count above 0x7FFF is not established on this part.
const MAX_WINDOW_HALF_US: u32 = 30_000;
const AUX_WINDOW_HALF_US: u32 = 4_000;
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
static mut STATS: [u32; 48] = [0; 48];
#[no_mangle]
static mut EVENT_DATA: [u8; 240] = [0; 240];
#[no_mangle]
static mut REPORT_DATA: [u8; REPORT_DATA_MAX] = [0; REPORT_DATA_MAX];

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
    ticks: Cell<ExtendingTicks>,
    rate: TickRate,
}
impl InstantUs for Clock {
    fn now_us(&self) -> u32 {
        let mut ticks = self.ticks.get();
        let elapsed = ticks.sample(hal::pac::SYSTICK.cntl().read().cntl());
        self.ticks.set(ticks);
        self.rate.micros(elapsed)
    }
    fn delay_us(&self, us: u32) {
        let start = self.now_us();
        while self.now_us().wrapping_sub(start) < us {
            core::hint::spin_loop();
        }
    }
}

/// Shut the engine and wait for an acknowledged idle command.
fn stop(radio: &mut Ch585Radio, clock: &Clock) -> bool {
    radio.shut();
    let start = clock.now_us();
    while reg(LLE_BASE, lle::CMD) & 3 != 0 {
        if clock.now_us().wrapping_sub(start) >= 100 {
            inc(STOP_FAIL);
            put(STAGE, STAGE_STOP_FAIL);
            return false;
        }
    }
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack));
    }
    true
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
    radio: &mut Ch585Radio,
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
        if reg(LLE_BASE, lle::IRQSTAT) & 5 != 0 {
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
            tx_power: header.tx_power,
        }
    }

    fn to_header(self) -> scan::ExtHeader<'static> {
        scan::ExtHeader {
            adv_mode: self.adv_mode,
            tx_add: self.tx_add,
            rx_add: self.rx_add,
            adv_a: self.adv_a,
            target_a: self.target_a,
            adi: self.adi,
            aux_ptr: self.aux_ptr,
            sync_info: None,
            tx_power: self.tx_power,
            acad: &[],
            data: &[],
        }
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
    radio: &mut Ch585Radio,
    clock: &Clock,
    primary: &scan::ExtHeader<'_>,
    reference_us: u32,
    aux_rx: &mut DmaBuf<RX_DMA_MIN>,
    chain_rx: &mut DmaBuf<RX_DMA_MIN>,
) -> Option<(usize, u8, Option<scan::ExtHeader<'static>>, u8)> {
    let data = report_data_mut();
    let mut reference_us = reference_us;
    let mut data_len = 0usize;
    let mut truncated = false;
    let mut aux_ptr = primary.aux_ptr?;
    let mut secondary: Option<scan::ExtHeader<'static>> = None;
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
                    AUX_WINDOW_HALF_US,
                    lead + margin,
                )
            } else {
                receive(
                    radio,
                    clock,
                    &mut *chain_rx,
                    aux_ptr.channel,
                    AUX_WINDOW_HALF_US,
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
            // ADI identifies the advertising set; a hop that carries it must
            // match the primary's. ADI is optional in AUX_CHAIN_IND.
            if let (Some(primary_adi), Some(hop_adi)) = (primary.adi, header.adi) {
                if primary_adi != hop_adi {
                    if hops == 0 && attempt + 1 < AUX_ATTEMPTS {
                        inc(AUX_RETRIES);
                    }
                    continue;
                }
            }
            let copy = header.data.len().min(REPORT_DATA_MAX - data_len);
            data[data_len..data_len + copy].copy_from_slice(&header.data[..copy]);
            data_len += copy;
            truncated |= copy < header.data.len();
            put(LAST_RSSI, u32::from(window.rssi as u8));
            reference_us = window.captured_at;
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
            secondary = Some(identity.to_header());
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
    secondary.map(|header| (data_len, secondary_phy, Some(header), status))
}

/// Scan one primary channel, follow AuxPtr and queue one extended report.
#[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
#[inline(never)]
fn scan_window(
    radio: &mut Ch585Radio,
    clock: &Clock,
    soft: &mut SoftRunner,
    primary_rx: &mut DmaBuf<RX_DMA_MIN>,
    aux_rx: &mut DmaBuf<RX_DMA_MIN>,
    chain_rx: &mut DmaBuf<RX_DMA_MIN>,
    channel: u8,
    window_us: u32,
) {
    let window_half_us = (window_us * 2).min(MAX_WINDOW_HALF_US);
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
    put(LAST_RSSI, u32::from(window.rssi as u8));
    put(LAST_PRIMARY_PHY, 1);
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
    let report = scan::ExtReport {
        primary,
        secondary,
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
            if packet.kind == PacketKind::Event
                && payload.len() >= 6
                && payload[0] == 0x0e
                && u16::from_le_bytes([payload[3], payload[4]]) == opcode
            {
                return payload[5] == 0;
            }
        }
    }
    false
}

/// Flush queued events and count extended reports handed to the Host.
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
        }
    }
}

#[entry]
fn main() -> ! {
    let _p = hal::init(rcc::Config::hse_nearest(Hertz(60_000_000)).into());
    let hz = hal::rcc::clocks().sysclk.0;
    let clock = Clock {
        ticks: Cell::new(ExtendingTicks::new(hal::pac::SYSTICK.cntl().read().cntl())),
        rate: TickRate::new(hz).unwrap(),
    };
    for i in 0..48 {
        put(i, 0);
    }
    unsafe {
        core::ptr::write_bytes(core::ptr::addr_of_mut!(EVENT_DATA).cast::<u8>(), 0, 240);
        core::ptr::write_bytes(
            core::ptr::addr_of_mut!(REPORT_DATA).cast::<u8>(),
            0,
            REPORT_DATA_MAX,
        );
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
    if radio.init(&clock).is_err() {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
    radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    if !stop(&mut radio, &clock) {
        park();
    }
    clock.delay_us(500_000);

    let mut soft = SoftRunner::new();
    // Extended Advertising Report (subevent 13) and LE Scan Timeout (17).
    let ok = command(&mut soft, 0x2001, &[0x00, 0x10, 0x01, 0, 0, 0, 0, 0])
        && command(&mut soft, 0x2041, &[0, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00])
        && command(&mut soft, 0x2042, &[1, 0, 0, 0, 0, 0]);
    if !ok {
        inc(COMMAND_FAIL);
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }

    put(STAGE, STAGE_RUNNING);
    let run_start = clock.now_us();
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
                &mut radio, &clock, &mut soft, primary_rx, aux_rx, chain_rx, channel, window_us,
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
    if !stop(&mut radio, &clock) {
        park();
    }
    put(RUN_US, clock.now_us().wrapping_sub(run_start));
    put(SCAN_ENABLED, u32::from(soft.ext_scan_state().enabled));
    put(STAGE, STAGE_DONE);
    park();
}
