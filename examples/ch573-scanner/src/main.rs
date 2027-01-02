//! CH573 P3b active scanner: hop 37/38/39 with one RX window per channel,
//! answer scannable advertisements with `SCAN_REQ`, and record the `SCAN_RSP`.
//!
//! Finite experiment, polling path (no BLE ISR). The request uses the same
//! software deadline as the CH585/CH573 responder paths; the response window is
//! the counted listen chained onto the request's air end. See README.md for the
//! timing model, the target filter and the non-claims.

#![no_std]
#![no_main]

use ch5xx_hal as hal;
use hal::rcc;
use qingke_rt::entry;
use wchble::ll::scan::{self, Pdu, PduType};
use wchble::rf::family::ch573::{arm_end_ticks, tx_exit_ticks, Ch573Radio, RxPoll, LLE_BASE};
use wchble::rf::regs::{self, lle};
use wchble::rf::txrx::RX_DMA_MIN;
use wchble::rf::{new_radio_with_dma, LinkRadio, PhyMode, Radio};
use wchble::time::InstantUs;
use {panic_halt as _, portable_atomic as _};

const RUN_SECONDS: u32 = 30;
const CHANNELS: [u8; 3] = [37, 38, 39];
/// 15 ms window = 30,000 half-µs; keeps the LLE window below bit 15.
const WINDOW_HALF_US: u32 = 30_000;
const WINDOW_US: u32 = 15_000;
/// Host-side bound over the passive window; the LLE count normally ends it.
const WATCHDOG_US: u32 = WINDOW_US + 5_000;
/// Engine settle after `shut()` before a buffer is reused.
const STOP_DELAY_US: u32 = 5_000;
/// Software deadline from the polled RX `Done` to the `SCAN_REQ`. With no
/// advertising pre-arm the air starts at the deadline plus the TX ramp; the
/// peer's 500 us listen window still provides margin, so the request does not
/// need an exact T_IFS.
const SCAN_REQ_OFFSET_US: u32 = 108;
/// Post-request listen: counted window chained onto the TX air end.
const RSP_WINDOW_HALF_US: u32 = 4_000;
const RSP_WINDOW_US: u32 = 2_000;
/// Host-side bound; the LLE count ends the window first in practice.
const RSP_WATCHDOG_US: u32 = RSP_WINDOW_US + 1_000;

const ADV_AA: u32 = 0x8e89_bed6;
const ADV_CRC_INIT: u32 = 0x55_5555;

/// ScanA printed as C1:FF:EE:00:00:31 (random, TxAdd=1).
const SCAN_ADDR: [u8; 6] = [0x31, 0x00, 0x00, 0xee, 0xff, 0xc1];
const SCAN_RANDOM: bool = true;

/// Answer only this AdvA (air order), the CH585 scannable peer; `None`
/// answers every scannable advertisement.
const TARGET_ADDR: Option<[u8; 6]> = Some([0x12, 0x00, 0x00, 0xee, 0xff, 0xc1]);
/// The peer keeps its exact name out of the advertisement and in the response.
const RSP_NAME: &[u8] = b"wch585-p2";

const RAW: usize = 40;

// STATS layout: README and tools/read_stats.py must agree.
const MAGIC: usize = 0;
const VERSION: usize = 1;
const STAGE: usize = 2;
const RUN_US: usize = 3;
const RX_WINDOW_STAT: usize = 4;
const RUN_SECONDS_STAT: usize = 5;
const WINDOWS: usize = 6;
const ARM_ERR: usize = 7;
const COMPLETIONS: usize = 8;
const TIMEOUTS: usize = 9;
const CRC_OK: usize = 10;
const CRC_ERR: usize = 11;
const BAD_LENGTH: usize = 12;
const PARSED: usize = 13;
const PDU_ADV_IND: usize = 14;
const PDU_ADV_SCAN_IND: usize = 15;
const PDU_ADV_NONCONN_IND: usize = 16;
const PDU_OTHER: usize = 17;
const ADV_A_TARGET: usize = 18;
const ATTEMPTS: usize = 19;
const SENT: usize = 20;
const LATE: usize = 21;
const REQ_ERR: usize = 22;
const RSP_WINDOWS: usize = 23;
const RSP_COMPLETIONS: usize = 24;
const RSP_TIMEOUTS: usize = 25;
const RSP_CRC_OK: usize = 26;
const RSP_CRC_ERR: usize = 27;
const RSP_ACCEPTED: usize = 28;
const RSP_REJECT_TYPE: usize = 29;
const RSP_REJECT_ADV_A: usize = 30;
const RSP_NAME_MATCH: usize = 31;
const LAST_ADV_LEN: usize = 32;
const LAST_RSP_LEN: usize = 33;
const LAST_ADV_RSSI: usize = 34;
const LAST_RSP_RSSI: usize = 35;
const LAST_TX_ENTRY: usize = 36;
const LAST_TX_RETURN: usize = 37;
const LAST_MARGIN: usize = 38;
const MIN_MARGIN: usize = 39;
const LAST_DONE_AFTER_ARM: usize = 40;
const LAST_RSP_LATENCY: usize = 41;
const MAX_RSP_LATENCY: usize = 42;
const CH_ADV_MASK: usize = 43;
const CH_RSP_MASK: usize = 44;
/// Response windows the software bound had to close.
const RSP_WATCHDOG: usize = 45;
const FINAL_CMD: usize = 46;
const FINAL_MODE: usize = 47;
const CLOCK_HZ: usize = 48;
const SCAN_REQ_OFFSET_STAT: usize = 49;
const TARGET_LO: usize = 50;
const TARGET_HI: usize = 51;
const LAST_CHANNEL: usize = 52;
/// `finish_chained_rx` end minus the bit9 TX-exit sample, in µs.
const LAST_ARM_US: usize = 53;
const MAX_ARM_US: usize = 54;
const RSP_WINDOW_STAT: usize = 55;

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

fn park() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// CPU writer only; never touched by the DMA engine.
#[no_mangle]
static mut STATS: [u32; 64] = [0; 64];

#[repr(align(4))]
struct DmaCell<const N: usize>(core::cell::UnsafeCell<[u8; N]>);

// SAFETY: single-threaded firmware; each buffer is used only from `main`.
unsafe impl<const N: usize> Sync for DmaCell<N> {}

impl<const N: usize> DmaCell<N> {
    const fn new() -> Self {
        Self(core::cell::UnsafeCell::new([0; N]))
    }
}

/// Scratch owned by the driver (DMA init seeds its pointers from it, and TX
/// bounces unaligned frames through it).
#[link_section = ".dma_buffer"]
static RX_SCRATCH: DmaCell<RX_DMA_MIN> = DmaCell::new();
/// Buffer for the passive advertising-channel window.
#[link_section = ".dma_buffer"]
static RX_ADV: DmaCell<RX_DMA_MIN> = DmaCell::new();
/// Buffer for the post-request response window.
#[link_section = ".dma_buffer"]
static RX_RSP: DmaCell<RX_DMA_MIN> = DmaCell::new();

struct UsClock {
    ticks_per_us: u32,
}

impl UsClock {
    fn start() -> Self {
        let hz = rcc::clocks().sysclk.0.max(1_000_000);
        Self {
            ticks_per_us: (hz / 1_000_000).max(1),
        }
    }
}

impl InstantUs for UsClock {
    fn now_us(&self) -> u32 {
        let raw = hal::pac::SYSTICK.cntl().read().cntl();
        (u32::MAX - raw) / self.ticks_per_us
    }
    fn delay_us(&self, us: u32) {
        let start = self.now_us();
        while self.now_us().wrapping_sub(start) < us {}
    }
}

/// DMA-visible buffers must stay inside `0x2000_4000..0x2000_8000`.
fn check_dma(ptr: usize, len: usize) {
    if !wchble::rf::family::ch573::CAPS.contains_dma(ptr, len) {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
}

/// Copy the completed PDU out of the DMA buffer; the window may still be
/// counting and a second frame could overwrite it.
fn copy_pdu(rx: &[u8; RX_DMA_MIN], len: u8) -> ([u8; RAW], usize) {
    let mut raw = [0u8; RAW];
    let n = usize::from(len).saturating_add(2).min(RAW);
    raw[..n].copy_from_slice(&rx[..n]);
    (raw, n)
}

#[entry]
fn main() -> ! {
    let _p = hal::init(rcc::Config::PLL_60MHZ.into());
    let clock = UsClock::start();
    let hz = rcc::clocks().sysclk.0;

    for i in 0..64 {
        put(i, 0);
    }
    put(MAGIC, 0x5335_3734);
    put(VERSION, 2);
    put(STAGE, STAGE_INIT);
    put(RX_WINDOW_STAT, WINDOW_HALF_US);
    put(RSP_WINDOW_STAT, RSP_WINDOW_HALF_US);
    put(RUN_SECONDS_STAT, RUN_SECONDS);
    put(CLOCK_HZ, hz);
    put(SCAN_REQ_OFFSET_STAT, SCAN_REQ_OFFSET_US);
    put(MIN_MARGIN, 0xffff_ffff);
    match TARGET_ADDR {
        Some(a) => {
            put(TARGET_LO, u32::from_le_bytes([a[0], a[1], a[2], a[3]]));
            put(TARGET_HI, u32::from_le_bytes([a[4], a[5], 0, 0]));
        }
        None => {
            put(TARGET_LO, 0xffff_ffff);
            put(TARGET_HI, 0xffff_ffff);
        }
    }

    // SAFETY: single-threaded; the buffers are used only here.
    let scratch: &mut [u8] = unsafe { &mut *RX_SCRATCH.0.get() };
    let rx_adv: &mut [u8; RX_DMA_MIN] = unsafe { &mut *RX_ADV.0.get() };
    let rx_rsp: &mut [u8; RX_DMA_MIN] = unsafe { &mut *RX_RSP.0.get() };
    check_dma(scratch.as_ptr() as usize, scratch.len());
    check_dma(rx_adv.as_ptr() as usize, rx_adv.len());
    check_dma(rx_rsp.as_ptr() as usize, rx_rsp.len());

    let mut radio: Ch573Radio = match new_radio_with_dma(scratch) {
        Ok(r) => r,
        Err(_) => {
            put(STAGE, STAGE_INIT_FAIL);
            park();
        }
    };
    if radio.init(&clock).is_err() {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);

    // No `install_ble_irq`: every window is serviced with `rx_poll`.
    put(STAGE, STAGE_RUNNING);
    let run_start = clock.now_us();
    let mut channel_index = 0usize;
    let mut req_buf = [0u8; 16];

    while clock.now_us().wrapping_sub(run_start) < RUN_SECONDS * 1_000_000 {
        let ch = CHANNELS[channel_index];
        channel_index = (channel_index + 1) % CHANNELS.len();
        put(LAST_CHANNEL, u32::from(ch));
        if radio.set_channel(ch).is_err() {
            inc(ARM_ERR);
            radio.shut();
            clock.delay_us(STOP_DELAY_US);
            continue;
        }

        // ---- passive listen window on this channel ----
        // SAFETY: every path below stops the engine before returning; the
        // DMA buffers are static and reused only after the stop.
        if unsafe { radio.rx_basic(&clock, &mut rx_adv[..], WINDOW_HALF_US) }.is_err() {
            inc(ARM_ERR);
            radio.shut();
            clock.delay_us(STOP_DELAY_US);
            continue;
        }
        inc(WINDOWS);
        let armed = clock.now_us();
        let mut adv_seen = None;
        loop {
            match unsafe { radio.rx_poll() } {
                RxPoll::Armed => {
                    if clock.now_us().wrapping_sub(armed) >= WATCHDOG_US {
                        break;
                    }
                }
                RxPoll::Timeout => {
                    inc(TIMEOUTS);
                    break;
                }
                RxPoll::Done { len, rssi, crc_ok } => {
                    // Timestamp at detection: the request deadline is relative
                    // to this `Done`, not to the poll loop's next iteration.
                    adv_seen = Some((clock.now_us(), len, rssi, crc_ok));
                    break;
                }
            }
        }
        let Some((done, len, rssi, crc_ok)) = adv_seen else {
            radio.shut();
            clock.delay_us(STOP_DELAY_US);
            continue;
        };
        inc(COMPLETIONS);
        put(LAST_DONE_AFTER_ARM, done.wrapping_sub(armed));
        put(LAST_ADV_LEN, u32::from(len));
        put(LAST_ADV_RSSI, rssi as u32);
        let (raw, n) = copy_pdu(rx_adv, len);
        if !crc_ok {
            inc(CRC_ERR);
            radio.shut();
            clock.delay_us(STOP_DELAY_US);
            continue;
        }
        inc(CRC_OK);
        let Some(pdu) = Pdu::parse(&raw[..n], true) else {
            inc(BAD_LENGTH);
            radio.shut();
            clock.delay_us(STOP_DELAY_US);
            continue;
        };
        inc(PARSED);
        match pdu.pdu_type() {
            PduType::AdvInd => inc(PDU_ADV_IND),
            PduType::AdvScanInd => inc(PDU_ADV_SCAN_IND),
            PduType::AdvNonconnInd => inc(PDU_ADV_NONCONN_IND),
            _ => inc(PDU_OTHER),
        }
        if !pdu.pdu_type().is_scannable() {
            radio.shut();
            clock.delay_us(STOP_DELAY_US);
            continue;
        }
        let Some(adv_a) = pdu.adv_a().copied() else {
            radio.shut();
            clock.delay_us(STOP_DELAY_US);
            continue;
        };
        if let Some(target) = TARGET_ADDR {
            if adv_a != target {
                radio.shut();
                clock.delay_us(STOP_DELAY_US);
                continue;
            }
        }
        inc(ADV_A_TARGET);
        put(CH_ADV_MASK, get(CH_ADV_MASK) | (1 << (ch - 37)));

        // ---- SCAN_REQ at the software deadline, then chained listen ----
        let Some(req_len) =
            scan::build_scan_req(&mut req_buf, &SCAN_ADDR, SCAN_RANDOM, &adv_a, pdu.tx_add())
        else {
            inc(ATTEMPTS);
            inc(REQ_ERR);
            radio.shut();
            clock.delay_us(STOP_DELAY_US);
            continue;
        };
        let deadline = done.wrapping_add(SCAN_REQ_OFFSET_US);
        let entry = clock.now_us();
        // SAFETY: keep the request and RX buffer in place through the
        // counted listen or until a failed arm is confirmed idle.
        let result = unsafe {
            radio.tx_then_listen_counted(
                &clock,
                &req_buf[..req_len],
                Some(deadline),
                &mut rx_rsp[..],
                RSP_WINDOW_HALF_US,
            )
        };
        let tx_return = clock.now_us();
        put(LAST_TX_ENTRY, entry.wrapping_sub(done));
        put(LAST_TX_RETURN, tx_return.wrapping_sub(done));
        let margin = deadline.wrapping_sub(entry);
        if margin < 0x8000_0000 {
            put(LAST_MARGIN, margin);
            if margin < get(MIN_MARGIN) {
                put(MIN_MARGIN, margin);
            }
        } else {
            put(LAST_MARGIN, 0);
            put(MIN_MARGIN, 0);
        }
        inc(ATTEMPTS);
        if let Err(error) = result {
            match error {
                wchble::Error::Late => inc(LATE),
                _ => inc(REQ_ERR),
            }
            if !radio.stop(&clock) {
                put(STAGE, STAGE_STOP_FAIL);
                park();
            }
            clock.delay_us(STOP_DELAY_US);
            continue;
        }
        inc(SENT);
        inc(RSP_WINDOWS);
        // TX exit → listen armed; SYSTICK counts down at HCLK.
        let arm_ticks = tx_exit_ticks().wrapping_sub(arm_end_ticks());
        let arm_us = arm_ticks / clock.ticks_per_us;
        put(LAST_ARM_US, arm_us);
        if arm_us > get(MAX_ARM_US) {
            put(MAX_ARM_US, arm_us);
        }

        // ---- response window ----
        let armed = clock.now_us();
        let mut rsp_seen = None;
        loop {
            match unsafe { radio.rx_poll() } {
                RxPoll::Armed => {
                    if clock.now_us().wrapping_sub(armed) >= RSP_WATCHDOG_US {
                        inc(RSP_WATCHDOG);
                        break;
                    }
                }
                RxPoll::Timeout => {
                    inc(RSP_TIMEOUTS);
                    break;
                }
                RxPoll::Done { len, rssi, crc_ok } => {
                    rsp_seen = Some((clock.now_us(), len, rssi, crc_ok));
                    break;
                }
            }
        }
        let Some((rsp_done, rsp_len, rsp_rssi, rsp_crc_ok)) = rsp_seen else {
            radio.shut();
            clock.delay_us(STOP_DELAY_US);
            continue;
        };
        inc(RSP_COMPLETIONS);
        let latency = rsp_done.wrapping_sub(tx_return);
        put(LAST_RSP_LATENCY, latency);
        if latency > get(MAX_RSP_LATENCY) {
            put(MAX_RSP_LATENCY, latency);
        }
        let (rsp_raw, rsp_n) = copy_pdu(rx_rsp, rsp_len);
        radio.shut();
        put(LAST_RSP_LEN, u32::from(rsp_len));
        put(LAST_RSP_RSSI, rsp_rssi as u32);
        if !rsp_crc_ok {
            inc(RSP_CRC_ERR);
            clock.delay_us(STOP_DELAY_US);
            continue;
        }
        inc(RSP_CRC_OK);
        match Pdu::parse(&rsp_raw[..rsp_n], true) {
            None => inc(RSP_REJECT_TYPE),
            Some(p) if p.pdu_type() != PduType::ScanRsp => inc(RSP_REJECT_TYPE),
            Some(p) if p.adv_a() != Some(&adv_a) => inc(RSP_REJECT_ADV_A),
            Some(p) => {
                inc(RSP_ACCEPTED);
                put(CH_RSP_MASK, get(CH_RSP_MASK) | (1 << (ch - 37)));
                if p.local_name() == Some(RSP_NAME) {
                    inc(RSP_NAME_MATCH);
                }
            }
        }
        clock.delay_us(STOP_DELAY_US);
    }

    radio.shut();
    put(RUN_US, clock.now_us().wrapping_sub(run_start));
    put(FINAL_CMD, unsafe { regs::read(LLE_BASE, lle::CMD) });
    put(FINAL_MODE, unsafe { regs::read(LLE_BASE, lle::MODE) });
    put(STAGE, STAGE_DONE);
    park();
}
