//! CH32V208 DTM peer fixture (Phase 4).
//!
//! Continuous TX (default) or RX using the same AA/CRC/whitening-OFF and PDU
//! layout as `examples/ch585-dtm`. This is a dual-DUT signal source, not a claim
//! that V208 HCI DTM is board-verified.

#![no_std]
#![no_main]

use core::ptr::{read_volatile, write_volatile};

use ch32_hal::interrupt;
use ch32_hal::pac::SYSTICK;
use ch32_hal::rcc::{
    AHBPrescaler, APBPrescaler, Config as RccConfig, HsPllSource, Hse, HseMode, LsConfig, Pll,
    PllMul, PllPreDiv, PllSource, Sysclk,
};
use ch32_hal::time::Hertz;
use ch32_hal::try_println as println;
use static_cell::StaticCell;
use wchble::ll::dtm;
use wchble::rf::family::ch32v208::Ch32v208Radio;
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{PhyMode, Radio};
use wchble::time::InstantUs;
use {ch32_hal as _, panic_halt as _};
use ch32_hal as hal;

const RCC_AHB_BLE_CRC: u32 = 0x0003_0040;
const RCC_AHBPCENR: *mut u32 = 0x4002_1014 as *mut u32;
const OSC_HSE_CAL_CTRL: *mut u32 = 0x4002_202C as *mut u32;

const RF_CHANNEL: u8 = 19;
const TX_LENGTH: u8 = 37;
const PAYLOAD_TYPE: u8 = 0;
const TX_GAP_US: u32 = 150;
const RX_WINDOW_HALF_US: u32 = 20_000;

static RX_DMA: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static WORK: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();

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

fn phy_mode() -> PhyMode {
    #[cfg(feature = "phy-2m")]
    {
        PhyMode::Rate2m
    }
    #[cfg(not(feature = "phy-2m"))]
    {
        PhyMode::Rate1m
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

    println!("wchble ch32v208 dtm fixture");
    enable_ble_clock_and_hse_trim();
    let hclk = hal::rcc::clocks().hclk.0;
    let clock = UsClock::start(hclk);

    let rx = &mut RX_DMA.init(DmaBuf::zeroed()).0;
    let mut radio = match Ch32v208Radio::new(rx) {
        Ok(r) => r,
        Err(e) => {
            println!("radio new err {:?}", e);
            loop {}
        }
    };
    if let Err(e) = radio.init(&clock) {
        println!("rf init err {:?}", e);
        loop {}
    }

    let ble_ch = dtm::rf_channel_to_ble(RF_CHANNEL).unwrap();
    let phy = phy_mode();
    radio.set_aa_crc(dtm::DTM_AA, dtm::DTM_CRC_INIT);
    radio.set_whiten_disabled(true);
    radio.set_phy(phy, phy);
    if radio.set_channel(ble_ch).is_err() {
        println!("set_channel fail");
        loop {}
    }

    #[cfg(feature = "role-rx")]
    {
        radio.set_dtm(true);
        let work = &mut WORK.init(DmaBuf::zeroed()).0;
        let mut ok = 0u32;
        let mut err = 0u32;
        loop {
            let _ = radio.set_channel(ble_ch);
            if unsafe { radio.rx_basic(&clock, work, RX_WINDOW_HALF_US) }.is_ok() {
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
            if unsafe { radio.tx_basic(&clock, &frame[..n], 0, None) }.is_ok() {
                count = count.wrapping_add(1);
            }
            clock.delay_us(TX_GAP_US);
            if count % 256 == 0 {
                println!("tx {}", count);
            }
        }
    }
}
