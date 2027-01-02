//! CH573 P3b scannable advertiser: `ADV_SCAN_IND` -> `SCAN_REQ` -> `SCAN_RSP`.
//!
//! Finite experiment, polling path (no BLE ISR). The response uses the same
//! software deadline mechanism as the CH585 examples. See README.md for the
//! timing model, the calibrated offset and what the counters do not claim.

#![no_std]
#![no_main]

#[path = "../../ch58x-common/probe_tx.rs"]
mod probe_tx;
use probe_tx::ProbeTx;

use ch5xx_hal as hal;
use hal::rcc;
use qingke_rt::entry;
use wchble::ll::adv::AdvState;
use wchble::rf::family::ch573::{
    install_ble_irq, rx_done_ticks, rx_isr_take, tx_kick_count, tx_kick_ticks, Ch573Radio, RxPoll,
};
use wchble::rf::regs;
use wchble::rf::txrx::RX_DMA_MIN;
use wchble::rf::{new_radio_with_dma, LinkRadio, PhyMode, Radio};
use wchble::time::InstantUs;
use {panic_halt as _, portable_atomic as _};

const RUN_SECONDS: u32 = 60;
const CHANNELS: [u8; 3] = [37, 38, 39];
/// Listen window after each advertisement (half-µs): 500 µs.
const RX_WINDOW_HALF_US: u32 = 20_000;
/// Slice handed to `rx_basic` (storage is still a full `RX_DMA_MIN` buffer).
/// The BB payload-event reload follows this length, not the storage size; the
/// 32-byte slice keeps the post-`Done` TX gate near one SCAN_REQ airtime.
const RX_SLICE: usize = 272;
/// Poll watchdog, independent of the LLE window.
const WATCHDOG_US: u32 = 15_000;
/// Software TX deadline measured from the polled RX `Done`. Calibrated with
/// the CH585 exchange-trace observer: 147-152 us REQ end -> RSP start.
const RSP_OFFSET_US: u32 = 108;
const ADV_AA: u32 = 0x8e89_bed6;
const ADV_CRC_INIT: u32 = 0x55_5555;
/// Diagnostic switches for the RX-only / post-TX-state experiment.
const DO_ADV: bool = true;
const POST_TX_SHUT: bool = false;
/// Diagnostic: serve windows from the PFIC BLE interrupt instead of polling.
const USE_ISR: bool = true;

/// AdvA printed as C1:FF:EE:00:00:73 (PDU bytes are air order).
const OWN_ADDR: [u8; 6] = [0x73, 0x00, 0x00, 0xee, 0xff, 0xc1];
/// Manufacturer AD markers match the CH585 O2 test source so the CH585 active
/// scanner can run with `--features target-src`.
const ADV_DATA: [u8; 13] = [
    2, 0x01, 0x06, // Flags: LE General Discoverable, BR/EDR not supported
    9, 0xff, 0xff, 0xff, b'O', b'2', b'A', b'D', b'V', 0x01,
];
const SCAN_RSP: [u8; 10] = [9, 0xff, 0xff, 0xff, b'O', b'2', b'R', b'S', b'P', 0x01];

// STATS layout: README and tools/read_stats.py must agree.
const STAGE: usize = 2;
const RUN_US: usize = 3;
const RX_WINDOW_STAT: usize = 4;
const RUN_SECONDS_STAT: usize = 5;
const ADV_TX_OK: usize = 6;
const ADV_TX_ERR: usize = 7;
const WINDOWS: usize = 8;
const ARM_ERR: usize = 9;
const COMPLETIONS: usize = 10;
const TIMEOUTS: usize = 11;
const CRC_OK: usize = 12;
const CRC_ERR: usize = 13;
const BAD_LENGTH: usize = 14;
const REQ_ACCEPTED: usize = 15;
const RSP_SENT: usize = 16;
const LATE: usize = 17;
const TX_ERR: usize = 18;
const REQ_OTHER: usize = 19;
const CH_REQ_MASK: usize = 20;
const LAST_REQ_LEN: usize = 21;
const LAST_RSSI: usize = 22;
const LAST_ARM_LAT: usize = 23;
const MAX_ARM_LAT: usize = 24;
const LAST_TX_ENTRY: usize = 25;
const LAST_TX_RETURN: usize = 26;
const LAST_GATE: usize = 27;
const MAX_GATE: usize = 28;
const MIN_MARGIN: usize = 29;
const LAST_MARGIN: usize = 30;
const RSP_OFFSET_STAT: usize = 31;
const CLOCK_HZ: usize = 32;
const FINAL_CMD: usize = 33;
const FINAL_MODE: usize = 34;
const ADV_LEN_STAT: usize = 35;
const RSP_LEN_STAT: usize = 36;
const RX_SLICE_STAT: usize = 37;
const TX_KICKS: usize = 38;
const LAST_REQ_AFTER_TX: usize = 39;
const LAST_DONE_AFTER_TX: usize = 40;
const WATCHDOG_HITS: usize = 41;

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

/// Scratch owned by the driver (DMA init seeds its pointers from it).
#[link_section = ".dma_buffer"]
static RX_SCRATCH: DmaCell<RX_DMA_MIN> = DmaCell::new();
/// Buffer handed to `rx_basic` for each listen window.
#[link_section = ".dma_buffer"]
static RX_BUF: DmaCell<RX_DMA_MIN> = DmaCell::new();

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
    fn raw(&self) -> u32 {
        hal::pac::SYSTICK.cntl().read().cntl()
    }
    fn ticks(&self) -> u32 {
        u32::MAX - self.raw()
    }
}

impl InstantUs for UsClock {
    fn now_us(&self) -> u32 {
        self.ticks() / self.ticks_per_us
    }
    fn delay_us(&self, us: u32) {
        let start = self.now_us();
        while self.now_us().wrapping_sub(start) < us {}
    }
}

/// Elapsed microseconds between two raw down-counter samples.
fn raw_delta_us(clock: &UsClock, earlier: u32, later: u32) -> u32 {
    later.wrapping_sub(earlier) / clock.ticks_per_us.max(1)
}

/// DMA-visible buffers must stay inside `0x2000_4000..0x2000_8000`.
fn check_dma(ptr: usize, len: usize) {
    if !wchble::rf::family::ch573::CAPS.contains_dma(ptr, len) {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
}

#[entry]
fn main() -> ! {
    let _p = hal::init(rcc::Config::PLL_60MHZ.into());
    let clock = UsClock::start();
    let hz = rcc::clocks().sysclk.0;

    for i in 0..64 {
        put(i, 0);
    }
    put(0, 0x5335_3733);
    put(1, 1);
    put(STAGE, STAGE_INIT);
    put(RX_WINDOW_STAT, RX_WINDOW_HALF_US);
    put(RUN_SECONDS_STAT, RUN_SECONDS);
    put(RSP_OFFSET_STAT, RSP_OFFSET_US);
    put(CLOCK_HZ, hz);
    put(RX_SLICE_STAT, RX_SLICE as u32);
    put(MIN_MARGIN, 0xffff_ffff);

    let mut adv = AdvState {
        enabled: true,
        own_addr: OWN_ADDR,
        random_addr: true,
        ..AdvState::default()
    };
    adv.set_adv_data(ADV_DATA.len() as u8, &ADV_DATA);
    adv.set_scan_rsp(SCAN_RSP.len() as u8, &SCAN_RSP);

    let mut adv_buf = [0u8; 64];
    let mut rsp_buf = [0u8; 64];
    let adv_len = match adv.build_adv_scan_ind(&mut adv_buf) {
        Some(n) => n,
        None => {
            put(STAGE, STAGE_INIT_FAIL);
            park();
        }
    };
    let rsp_len = match adv.build_scan_rsp(&mut rsp_buf) {
        Some(n) => n,
        None => {
            put(STAGE, STAGE_INIT_FAIL);
            park();
        }
    };
    put(ADV_LEN_STAT, adv_len as u32);
    put(RSP_LEN_STAT, rsp_len as u32);

    // SAFETY: single-threaded; the buffers are used only here.
    let scratch: &mut [u8] = unsafe { &mut *RX_SCRATCH.0.get() };
    let rx: &mut [u8; RX_DMA_MIN] = unsafe { &mut *RX_BUF.0.get() };
    check_dma(scratch.as_ptr() as usize, scratch.len());
    check_dma(rx.as_ptr() as usize, rx.len());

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

    if USE_ISR {
        unsafe { install_ble_irq() };
    }

    put(STAGE, STAGE_RUNNING);
    let run_start = clock.now_us();
    let mut channel_index = 0usize;
    while clock.now_us().wrapping_sub(run_start) < RUN_SECONDS * 1_000_000 {
        let ch = CHANNELS[channel_index];
        channel_index = (channel_index + 1) % CHANNELS.len();
        if radio.set_channel(ch).is_err() {
            inc(ARM_ERR);
            continue;
        }

        let mut tx_end = clock.now_us();
        if DO_ADV {
            // SAFETY: a failed TX or chained arm must reach idle before
            // the next iteration can reuse either buffer.
            if unsafe { radio.tx_then_listen(&clock, &adv_buf[..adv_len], None, rx) }.is_err() {
                inc(ADV_TX_ERR);
                if !radio.stop(&clock) {
                    put(STAGE, STAGE_STOP_FAIL);
                    park();
                }
                continue;
            }
            inc(ADV_TX_OK);
            tx_end = clock.now_us();
        } else if unsafe { radio.rx_arm_now(rx) }.is_err() {
            inc(ARM_ERR);
            radio.shut();
            continue;
        }
        inc(WINDOWS);
        let armed = clock.now_us();
        let arm_lat = armed.wrapping_sub(tx_end);
        put(LAST_ARM_LAT, arm_lat);
        if arm_lat > get(MAX_ARM_LAT) {
            put(MAX_ARM_LAT, arm_lat);
        }

        let mut done = false;
        let mut end = armed;
        let mut req = [0u8; 14];
        let mut req_len = 0u8;
        let mut rssi = 0i8;
        let mut crc_ok = false;
        let mut done_raw = 0u32;
        loop {
            let poll = if USE_ISR {
                rx_isr_take().unwrap_or(RxPoll::Armed)
            } else {
                unsafe { radio.rx_poll() }
            };
            match poll {
                RxPoll::Armed => {
                    if clock.now_us().wrapping_sub(armed) >= WATCHDOG_US {
                        inc(TIMEOUTS);
                        inc(WATCHDOG_HITS);
                        break;
                    }
                }
                RxPoll::Timeout => {
                    inc(TIMEOUTS);
                    break;
                }
                RxPoll::Done {
                    len,
                    rssi: r,
                    crc_ok: c,
                } => {
                    // Timestamp and copy first: the window is still counting
                    // and a later frame could overwrite the DMA buffer.
                    if USE_ISR {
                        done_raw = rx_done_ticks();
                        end = (u32::MAX - done_raw) / clock.ticks_per_us.max(1);
                    } else {
                        end = clock.now_us();
                        done_raw = clock.raw();
                    }
                    req_len = len;
                    rssi = r;
                    crc_ok = c;
                    let n = usize::from(len).saturating_add(2).min(req.len());
                    req[..n].copy_from_slice(&rx[..n]);
                    done = true;
                    break;
                }
            }
        }
        if !done {
            // rx-smoke shows the next window is deaf unless the RF rests.
            radio.shut();
            clock.delay_us(5_000);
            continue;
        }
        inc(COMPLETIONS);
        let done_after_tx = end.wrapping_sub(tx_end);
        put(LAST_DONE_AFTER_TX, done_after_tx);
        put(LAST_REQ_LEN, u32::from(req_len));
        put(LAST_RSSI, rssi as u32);
        if !crc_ok {
            inc(CRC_ERR);
            radio.shut();
            clock.delay_us(5_000);
            continue;
        }
        inc(CRC_OK);
        if req_len != 12 {
            inc(BAD_LENGTH);
            radio.shut();
            clock.delay_us(5_000);
            continue;
        }
        if !adv.validate_scan_req(&req, crc_ok) {
            inc(REQ_OTHER);
            radio.shut();
            clock.delay_us(5_000);
            continue;
        }
        inc(REQ_ACCEPTED);
        put(CH_REQ_MASK, get(CH_REQ_MASK) | (1 << (ch - 37)));
        put(LAST_REQ_AFTER_TX, done_after_tx);

        // Build in a static-free path: `tx_basic` bounces unaligned frames.
        let deadline = end.wrapping_add(RSP_OFFSET_US);
        let entry = clock.now_us();
        let kicks_before = tx_kick_count();
        let result = radio.tx_or_park(&clock, &rsp_buf[..rsp_len], Some(deadline));
        let ret = clock.now_us();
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
        put(LAST_TX_ENTRY, entry.wrapping_sub(end));
        put(LAST_TX_RETURN, ret.wrapping_sub(end));
        if tx_kick_count() != kicks_before {
            // SysTick counts down: the kick sample is numerically smaller.
            let gate = raw_delta_us(&clock, tx_kick_ticks(), done_raw);
            put(LAST_GATE, gate);
            if gate > get(MAX_GATE) {
                put(MAX_GATE, gate);
            }
        }
        put(TX_KICKS, tx_kick_count());
        match result {
            Ok(()) => inc(RSP_SENT),
            Err(wchble::Error::Late) => inc(LATE),
            Err(_) => inc(TX_ERR),
        }
        radio.shut();
        clock.delay_us(5_000);
    }
    radio.shut();
    put(RUN_US, clock.now_us().wrapping_sub(run_start));
    unsafe {
        put(FINAL_CMD, regs::read(wchble::rf::family::ch573::LLE_BASE, 0x00));
        put(FINAL_MODE, regs::read(wchble::rf::family::ch573::LLE_BASE, 0x50));
    }
    put(STAGE, STAGE_DONE);
    park();
}
