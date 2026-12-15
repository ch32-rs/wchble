//! CH32V208 Direct Test Mode SoftRunner example.
//!
//! In-process HCI `0x201d`/`0x201e`/`0x201f` (1M) or `0x2033`/`0x2034` (2M).
//! Whitening is OFF to match WCH EVT `RF_dtm.c`, as in `examples/ch585-dtm`.
//! `--features fixture` keeps the older continuous TX/RX signal source.

#![no_std]
#![no_main]

use core::ptr::{read_volatile, write_volatile};

use ch32_hal as hal;
use ch32_hal::interrupt;
use ch32_hal::pac::SYSTICK;
use ch32_hal::rcc::{
    AHBPrescaler, APBPrescaler, Config as RccConfig, HsPllSource, Hse, HseMode, LsConfig, Pll,
    PllMul, PllPreDiv, PllSource, Sysclk,
};
use ch32_hal::time::Hertz;
use ch32_hal::try_println as println;
use static_cell::StaticCell;
use wchble::hci::transport::{self, PacketKind};
use wchble::hci::SoftRunner;
use wchble::ll::dtm::{self, DtmMode};
use wchble::rf::family::ch32v208::{Ch32v208Radio, BB_BASE, LLE_BASE};
use wchble::rf::regs::{self, bb, bb_irq, lle, lle_irq};
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{LinkRadio, PhyMode, Radio};
use wchble::time::InstantUs;
use {ch32_hal as _, panic_halt as _};

const RCC_AHB_BLE_CRC: u32 = 0x0003_0040;
const RCC_AHBPCENR: *mut u32 = 0x4002_1014 as *mut u32;
const OSC_HSE_CAL_CTRL: *mut u32 = 0x4002_202C as *mut u32;

const RUN_SECONDS: u32 = 10;
/// HCI RF_Channel N (0..=39). Default mid-band data channel.
const RF_CHANNEL: u8 = 19;
const TX_LENGTH: u8 = 37;
const PAYLOAD_TYPE: u8 = 0; // PRBS9
const TX_GAP_US: u32 = 150;
const RX_WINDOW_HALF_US: u32 = 20_000;

static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static RX_BUF: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static TX_FRAME: StaticCell<[u8; 260]> = StaticCell::new();
#[cfg(feature = "fixture")]
static WORK: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();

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
        core::ptr::addr_of_mut!(STATS)
            .cast::<u32>()
            .add(i)
            .write_volatile(v);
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

struct UsClock {
    ticks_per_us: u32,
}
impl UsClock {
    fn start(hclk_hz: u32) -> Self {
        let ticks_per_us = (hclk_hz / 1_000_000).max(1);
        use ch32_hal::pac::systick::vals;
        SYSTICK.cntl().write_value(0);
        SYSTICK.cnth().write_value(0);
        SYSTICK.cmpl().write_value(0xffff_ffff);
        SYSTICK.ctlr().modify(|w| {
            w.set_stclk(vals::Stclk::HCLK);
            w.set_ste(true);
        });
        Self { ticks_per_us }
    }
    fn ticks(&self) -> u64 {
        let h = SYSTICK.cnth().read() as u64;
        let l = SYSTICK.cntl().read() as u64;
        (h << 32) | l
    }
}
impl InstantUs for UsClock {
    fn now_us(&self) -> u32 {
        (self.ticks() / u64::from(self.ticks_per_us)) as u32
    }
    fn delay_us(&self, us: u32) {
        let start = self.now_us();
        while self.now_us().wrapping_sub(start) < us {}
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

fn stop(radio: &mut Ch32v208Radio, clock: &UsClock) -> bool {
    let ok = LinkRadio::stop(radio, clock);
    if !ok {
        inc(STOP_FAIL);
        put(STAGE, STAGE_STOP_FAIL);
    }
    ok
}

fn apply_radio(radio: &mut Ch32v208Radio, ble_channel: u8, phy: PhyMode) -> bool {
    radio.set_dtm(true);
    radio.set_aa_crc(dtm::DTM_AA, dtm::DTM_CRC_INIT);
    radio.set_whiten_disabled(true);
    radio.set_phy(phy, phy);
    radio.set_channel(ble_channel).is_ok()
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

fn tx_once(radio: &mut Ch32v208Radio, clock: &UsClock, frame: &[u8]) -> bool {
    unsafe { radio.tx_basic(clock, frame, 0, None) }.is_ok()
}

fn rx_once(radio: &mut Ch32v208Radio, clock: &UsClock, rx: &mut DmaBuf<RX_DMA_MIN>) -> Option<bool> {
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
        if reg(LLE_BASE, lle::IRQSTAT) & lle_irq::RX_DONE != 0 {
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

#[cfg(feature = "fixture")]
fn fixture(radio: &mut Ch32v208Radio, clock: &UsClock, rx: &mut DmaBuf<RX_DMA_MIN>, phy: PhyMode, ble_ch: u8) -> ! {
    radio.set_aa_crc(dtm::DTM_AA, dtm::DTM_CRC_INIT);
    radio.set_whiten_disabled(true);
    radio.set_phy(phy, phy);
    if radio.set_channel(ble_ch).is_err() {
        println!("set_channel fail");
        park();
    }
    #[cfg(feature = "role-rx")]
    {
        radio.set_dtm(true);
        let work = &mut WORK.init(DmaBuf::zeroed()).0;
        let mut ok = 0u32;
        let mut err = 0u32;
        loop {
            let _ = radio.set_channel(ble_ch);
            if unsafe { radio.rx_basic(clock, work, RX_WINDOW_HALF_US) }.is_ok() {
                clock.delay_us(RX_WINDOW_HALF_US / 2 + 500);
                if radio.crc_ok() {
                    ok = ok.wrapping_add(1);
                } else {
                    err = err.wrapping_add(1);
                }
            }
            radio.shut();
            if ok % 32 == 1 {
                println!("rx ok={} err={}", ok, err);
            }
        }
    }
    #[cfg(not(feature = "role-rx"))]
    {
        let mut frame = [0u8; 260];
        let n = dtm::build_tx_frame(&mut frame, PAYLOAD_TYPE, TX_LENGTH).unwrap();
        println!("dtm tx ble_ch={} phy={:?} len={}", ble_ch, phy, n);
        let mut count = 0u32;
        loop {
            let _ = radio.set_channel(ble_ch);
            if unsafe { radio.tx_basic(clock, &frame[..n], 0, None) }.is_ok() {
                count = count.wrapping_add(1);
            }
            clock.delay_us(TX_GAP_US);
            if count % 256 == 0 {
                println!("tx {}", count);
            }
        }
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

    println!("wchble ch32v208 dtm");
    enable_ble_clock_and_hse_trim();
    let hclk = hal::rcc::clocks().hclk.0;
    let clock = UsClock::start(hclk);

    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let rx_buf = RX_BUF.init(DmaBuf::zeroed());
    let tx_frame = TX_FRAME.init([0u8; 260]);
    let mut radio = match Ch32v208Radio::new(&mut scratch.0) {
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

    let (phy, phy_hci) = phy_mode();
    #[cfg(feature = "fixture")]
    {
        let Some(ble_ch) = dtm::rf_channel_to_ble(RF_CHANNEL) else {
            park();
        };
        fixture(&mut radio, &clock, rx_buf, phy, ble_ch);
    }

    for i in 0..24 {
        put(i, 0);
    }
    let run_seconds = *core::hint::black_box(&RUN_SECONDS_SYM);
    put(0, MAGIC);
    put(1, 1);
    put(STAGE, STAGE_INIT);
    put(RUN_SECONDS_STAT, run_seconds);
    put(ROLE, if role_is_tx() { 2 } else { 1 });
    put(PHY, u32::from(phy_hci));
    put(RF_CH, u32::from(RF_CHANNEL));

    let Some(ble_channel) = dtm::rf_channel_to_ble(RF_CHANNEL) else {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    };
    put(BLE_CH, u32::from(ble_channel));

    if !apply_radio(&mut radio, ble_channel, phy) {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
    if !stop(&mut radio, &clock) {
        park();
    }
    clock.delay_us(200_000);

    let mut soft = SoftRunner::new();
    if role_is_tx() && dtm::build_tx_frame(tx_frame, PAYLOAD_TYPE, TX_LENGTH).is_none() {
        put(STAGE, STAGE_INIT_FAIL);
        park();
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
                // Rebuild the frame when the HCI test parameters differ.
                if tx_frame[0] != cfg.payload_type || tx_frame[1] != cfg.length {
                    if dtm::build_tx_frame(tx_frame, cfg.payload_type, cfg.length).is_none() {
                        inc(COMMAND_FAIL);
                        break;
                    }
                }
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
                let cfg_phy = if cfg.phy == 2 {
                    PhyMode::Rate2m
                } else {
                    PhyMode::Rate1m
                };
                if !apply_radio(&mut radio, cfg.ble_channel, cfg_phy) {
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
        soft.dtm_ack_stopped();
        soft.pump_once();
    }
    radio.set_whiten_disabled(false);

    put(RUN_US, clock.now_us().wrapping_sub(run_start));
    put(STAGE, STAGE_DONE);
    park();
}
