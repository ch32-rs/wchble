//! CH585 Direct Test Mode SoftRunner example (Phase 4).
//!
//! In-process HCI `0x201d`/`0x201e`/`0x201f` (1M) or `0x2033`/`0x2034` (2M via
//! features). Whitening is OFF to match WCH EVT `RF_dtm.c`. Probe-readable
//! `STATS` is the board gate; UART HCI is a later follow-up.
//!
//! Features: `role-rx` (default) or `role-tx`; `phy-1m` (default) or `phy-2m`.
//! Flash the peer first in the opposite role, then the DUT under test.

#![no_std]
#![no_main]

use core::cell::Cell;

use ch5xx_hal as hal;
use hal::{rcc, time::Hertz};
use qingke_rt::entry;
use static_cell::StaticCell;
use wchble::hci::transport::{self, PacketKind};
use wchble::hci::SoftRunner;
use wchble::ll::dtm::{self, DtmMode};
use wchble::rf::family::ch585::{Ch585Radio, BB_BASE, LLE_BASE};
use wchble::rf::regs::{self, bb, bb_irq, lle};
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, PhyMode, Radio};
use wchble::time::{ExtendingTicks, InstantUs, TickRate};
use {panic_halt as _, portable_atomic as _};

const RUN_SECONDS: u32 = 10;
/// HCI RF_Channel N (0..=39). Default mid-band data channel.
const RF_CHANNEL: u8 = 19;
const TX_LENGTH: u8 = 37;
const PAYLOAD_TYPE: u8 = 0; // PRBS9
/// Inter-packet gap after TX finish (EVT CMW comment uses 150 µs).
const TX_GAP_US: u32 = 150;
/// RX window in LLE half-µs ticks (~10 ms).
const RX_WINDOW_HALF_US: u32 = 20_000;

static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static RX_BUF: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static TX_FRAME: StaticCell<[u8; 260]> = StaticCell::new();

#[no_mangle]
#[used]
pub static RUN_SECONDS_SYM: u32 = RUN_SECONDS;

#[no_mangle]
static mut STATS: [u32; 24] = [0; 24];

const MAGIC: u32 = 0x4454_4d31; // "DTM1"
const STAGE: usize = 2;
const RUN_US: usize = 3;
const RUN_SECONDS_STAT: usize = 4;
const ROLE: usize = 5; // 1 = RX, 2 = TX
const PHY: usize = 6;
const RF_CH: usize = 7;
const BLE_CH: usize = 8;
const TX_COUNT: usize = 9;
const RX_OK: usize = 10;
const RX_CRC_ERR: usize = 11;
const ARM_ERRORS: usize = 12;
const COMMAND_FAIL: usize = 13;
const TEST_END_COUNT: usize = 14;
const STOP_FAIL: usize = 15;
const LAST_STATUS: usize = 16;

const STAGE_INIT: u32 = 1;
const STAGE_RUNNING: u32 = 2;
const STAGE_DONE: u32 = 3;
const STAGE_INIT_FAIL: u32 = 0x10;
const STAGE_STOP_FAIL: u32 = 0x11;

fn put(i: usize, v: u32) {
    unsafe {
        core::ptr::addr_of_mut!(STATS).cast::<u32>().add(i).write_volatile(v);
    }
}
fn get(i: usize) -> u32 {
    unsafe { core::ptr::addr_of!(STATS).cast::<u32>().add(i).read_volatile() }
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

/// Send one HCI command and wait for its Command Complete. Returns `(ok, le_u16)`
/// where `le_u16` is the first two return bytes (Test End packet count).
fn command(soft: &mut SoftRunner, opcode: u16, params: &[u8]) -> (bool, u16) {
    let Some(packet) = transport::command_packet(opcode, params) else {
        return (false, 0);
    };
    if transport::try_send_host_packet(packet).is_err() {
        return (false, 0);
    }
    for _ in 0..16 {
        soft.pump_once();
        while let Some(evt) = transport::try_receive_controller_packet() {
            let p = evt.payload();
            if evt.kind != PacketKind::Event || p.len() < 6 {
                continue;
            }
            if p[0] == 0x0e && u16::from_le_bytes([p[3], p[4]]) == opcode {
                let status = p[5];
                put(LAST_STATUS, u32::from(status));
                let ret = if p.len() >= 8 {
                    u16::from_le_bytes([p[6], p[7]])
                } else {
                    0
                };
                return (status == 0, ret);
            }
        }
    }
    (false, 0)
}

fn phy_mode() -> (PhyMode, u8) {
    #[cfg(feature = "phy-2m")]
    {
        (PhyMode::Rate2m, 2)
    }
    #[cfg(not(feature = "phy-2m"))]
    {
        (PhyMode::Rate1m, 1)
    }
}

fn role_is_tx() -> bool {
    cfg!(feature = "role-tx")
}

fn apply_radio(radio: &mut Ch585Radio, ble_channel: u8, phy: PhyMode) -> bool {
    radio.set_aa_crc(dtm::DTM_AA, dtm::DTM_CRC_INIT);
    radio.set_whiten_disabled(true);
    radio.set_phy(phy, phy);
    radio.set_channel(ble_channel).is_ok()
}

fn tx_once(radio: &mut Ch585Radio, clock: &Clock, frame: &[u8]) -> bool {
    unsafe { radio.tx_basic(clock, frame, 0, None) }.is_ok()
}

fn rx_once(
    radio: &mut Ch585Radio,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
) -> Option<bool> {
    unsafe {
        regs::write(BB_BASE, bb::IRQSTAT, 0xf0);
    }
    if unsafe { radio.rx_basic(clock, &mut rx.0, RX_WINDOW_HALF_US) }.is_err() {
        inc(ARM_ERRORS);
        let _ = stop(radio, clock);
        return None;
    }
    let armed = clock.now_us();
    let wait_us = (RX_WINDOW_HALF_US / 2).saturating_add(1_000);
    let mut completed = false;
    while clock.now_us().wrapping_sub(armed) < wait_us {
        if reg(LLE_BASE, lle::IRQSTAT) & 5 != 0 {
            completed = true;
            break;
        }
        core::hint::spin_loop();
    }
    let crc_ok = reg(BB_BASE, bb::IRQSTAT) & bb_irq::CRC_ERR == 0;
    if !stop(radio, clock) {
        park();
    }
    if !completed {
        return None;
    }
    Some(crc_ok)
}

#[entry]
fn main() -> ! {
    let _p = hal::init(rcc::Config::hse_nearest(Hertz(60_000_000)).into());
    let hz = hal::rcc::clocks().sysclk.0;
    let clock = Clock {
        ticks: Cell::new(ExtendingTicks::new(hal::pac::SYSTICK.cntl().read().cntl())),
        rate: TickRate::new(hz).unwrap(),
    };
    for i in 0..24 {
        put(i, 0);
    }

    let run_seconds = *core::hint::black_box(&RUN_SECONDS_SYM);
    put(0, MAGIC);
    put(1, 1);
    put(STAGE, STAGE_INIT);
    put(RUN_SECONDS_STAT, run_seconds);
    put(ROLE, if role_is_tx() { 2 } else { 1 });
    let (phy, phy_hci) = phy_mode();
    put(PHY, u32::from(phy_hci));
    put(RF_CH, u32::from(RF_CHANNEL));

    let Some(ble_channel) = dtm::rf_channel_to_ble(RF_CHANNEL) else {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    };
    put(BLE_CH, u32::from(ble_channel));

    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let rx_buf = RX_BUF.init(DmaBuf::zeroed());
    let tx_frame = TX_FRAME.init([0u8; 260]);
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
    if !apply_radio(&mut radio, ble_channel, phy) {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
    if !stop(&mut radio, &clock) {
        park();
    }
    clock.delay_us(200_000);

    let mut soft = SoftRunner::new();
    if role_is_tx() {
        if dtm::build_tx_frame(tx_frame, PAYLOAD_TYPE, TX_LENGTH).is_none() {
            put(STAGE, STAGE_INIT_FAIL);
            park();
        }
    }
    let (start_ok, _) = if role_is_tx() {
        if phy_hci == 1 {
            command(&mut soft, 0x201e, &[RF_CHANNEL, TX_LENGTH, PAYLOAD_TYPE])
        } else {
            command(
                &mut soft,
                0x2034,
                &[RF_CHANNEL, TX_LENGTH, PAYLOAD_TYPE, phy_hci],
            )
        }
    } else if phy_hci == 1 {
        command(&mut soft, 0x201d, &[RF_CHANNEL])
    } else {
        command(&mut soft, 0x2033, &[RF_CHANNEL, phy_hci, 0])
    };
    if !start_ok {
        inc(COMMAND_FAIL);
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }

    put(STAGE, STAGE_RUNNING);
    let run_start = clock.now_us();
    let deadline = run_start.wrapping_add(run_seconds.saturating_mul(1_000_000));

    while clock.now_us().wrapping_sub(deadline) >= 1 << 31 {
        soft.pump_once();
        if soft.dtm_stop_requested() || soft.dtm_config().is_none() {
            break;
        }
        let Some(cfg) = soft.dtm_config() else {
            break;
        };
        match cfg.mode {
            DtmMode::Tx => {
                let need = 2usize + usize::from(cfg.length);
                if tx_once(&mut radio, &clock, &tx_frame[..need]) {
                    soft.dtm_note_packet();
                    inc(TX_COUNT);
                } else {
                    inc(ARM_ERRORS);
                    let _ = stop(&mut radio, &clock);
                }
                clock.delay_us(TX_GAP_US);
            }
            DtmMode::Rx => {
                if !apply_radio(&mut radio, cfg.ble_channel, phy) {
                    inc(ARM_ERRORS);
                    continue;
                }
                match rx_once(&mut radio, &clock, rx_buf) {
                    Some(true) => {
                        soft.dtm_note_packet();
                        inc(RX_OK);
                    }
                    Some(false) => inc(RX_CRC_ERR),
                    None => {}
                }
            }
        }
    }

    if soft.reset_pending() {
        // Reset supersedes Test End: retire the radio and the bridge so the
        // Runner can emit 0x0c03, then finish the finite run.
        if !stop(&mut radio, &clock) {
            park();
        }
        soft.dtm_ack_stopped();
        soft.bridge.reset_finished();
        soft.pump_once();
    } else {
        let (end_ok, end_count) = command(&mut soft, 0x201f, &[]);
        if !end_ok {
            inc(COMMAND_FAIL);
        }
        put(TEST_END_COUNT, u32::from(end_count));
        if !stop(&mut radio, &clock) {
            park();
        }
        // Test End keeps SoftRunner busy until the RF owner acks the stop.
        soft.dtm_ack_stopped();
        soft.pump_once();
    }
    // Restore whitening default for any later smoke reuse of this image.
    radio.set_whiten_disabled(false);

    put(RUN_US, clock.now_us().wrapping_sub(run_start));
    put(STAGE, STAGE_DONE);
    park();
}
