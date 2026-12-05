//! CH32V208 BLE framework skeleton.
//!
//! Brings up HAL clocks, the BLE AHB clock / HSE trim, the V208 radio, the
//! Soft HCI controller + SoftRunner and a Trouble Host stack. Role logic
//! (advertising, connections, GATT) is left as TODOs; the working legacy-ADV
//! slice lives in `examples/ch32v208-trouble-adv`.

#![no_std]
#![no_main]

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU32, Ordering};

use ch32_hal as hal;
use ch32_hal::interrupt;
use ch32_hal::rcc::{
    AHBPrescaler, APBPrescaler, Config as RccConfig, HsPllSource, Hse, HseMode, LsConfig, Pll,
    PllMul, PllPreDiv, PllSource, Sysclk,
};
use ch32_hal::time::Hertz;
use ch32_hal::try_println as println;
use embassy_executor::Spawner;
use embassy_futures::join::join3;
use embassy_time::{Duration, Instant, Timer};
use static_cell::StaticCell;
use trouble_host::prelude::*;
use wchble::hci::SoftRunner;
use wchble::rf::family::ch32v208::Ch32v208Radio;
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{PhyMode, Radio};
use wchble::time::InstantUs;
use {panic_halt as _, qingke_rt as _};

/// `RCC_AHBPeriph_BLE_CRC` — AHBPCENR bits 17/18 (BLE) + bit 6 (CRC).
const RCC_AHB_BLE_CRC: u32 = 0x0003_0040;
const RCC_AHBPCENR: *mut u32 = 0x4002_1014 as *mut u32;
/// `OSC->HSE_CAL_CTRL` (AHBPERIPH_BASE + 0x202C).
const OSC_HSE_CAL_CTRL: *mut u32 = 0x4002_202C as *mut u32;

const ADV_AA: u32 = 0x8e89_bed6;
const ADV_CRC_INIT: u32 = 0x55_5555;

/// Static random address C1:FF:EE:00:00:42 (last octet bits 7..6 = 11).
const RAND_ADDR: [u8; 6] = [0x42, 0x00, 0x00, 0xEE, 0xFF, 0xC1];

/// RX scratch: the LLE DMAs through `RXBUFPTR`, so it must be word-aligned.
static RX_DMA: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();

/// Bring-up counters, RAM-readable with `probe-rs` while halted.
/// 0 = init complete, 1 = HCI poll loops.
#[no_mangle]
#[used]
pub static FRAMEWORK_STATS: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

fn stat(slot: usize, value: u32) {
    FRAMEWORK_STATS[slot].store(value, Ordering::Relaxed);
}

/// `InstantUs` over the Embassy time driver (SysTick). Do not steal SYSTICK.
struct EmbassyClock;

impl InstantUs for EmbassyClock {
    fn now_us(&self) -> u32 {
        Instant::now().as_micros() as u32
    }

    fn delay_us(&self, us: u32) {
        let start = Instant::now();
        let wait = Duration::from_micros(u64::from(us));
        while Instant::now().duration_since(start) < wait {}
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

/// HCI pump. Role radio requests (adv TX, connection RX/TX) go here.
async fn controller_task(soft: &mut SoftRunner, _radio: &mut Ch32v208Radio) -> ! {
    loop {
        let _ = soft.poll_once().await;
        FRAMEWORK_STATS[1].fetch_add(1, Ordering::Relaxed);
        // TODO(role): execute SoftRunner radio requests on `_radio`.
        Timer::after(Duration::from_millis(1)).await;
    }
}

/// Application task: role logic and GATT services belong here.
async fn app_task<C, P>(_peripheral: Peripheral<'_, C, P>) -> !
where
    C: Controller,
    P: PacketPool,
{
    println!("app task up (role logic TODO)");
    // TODO(role): advertising / scanning / connections and GATT server setup.
    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}

async fn halt(msg: &str) -> ! {
    println!("{}", msg);
    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}

#[embassy_executor::main(entry = "ch32_hal::entry")]
async fn main(_spawner: Spawner) -> ! {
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

    println!("wchble ch32v208 ble framework");
    println!("chip {}", hal::signature::chip_id().name());

    enable_ble_clock_and_hse_trim();

    let hclk = hal::rcc::clocks().hclk.0;
    println!("hclk={} Hz", hclk);

    let clock = EmbassyClock;
    let rx = &mut RX_DMA.init(DmaBuf::zeroed()).0;
    let mut radio = match Ch32v208Radio::new(rx) {
        Ok(r) => r,
        Err(_) => halt("radio new err").await,
    };

    match radio.init(&clock) {
        Ok(()) => println!("rf init ok"),
        Err(_) => halt("rf init err").await,
    }

    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);

    let controller = wchble::hci::new();
    let mut soft = SoftRunner::new();
    soft.set_bd_addr([0x00, 0x00, 0x00, 0xc1, 0xff, 0xee]);
    // Trouble sends HCI 0x2005 after Reset for this address; seeding
    // SoftRunner is a HAL fallback. Both sides use the same bytes.
    soft.set_random_addr(RAND_ADDR);

    let address = Address::random(RAND_ADDR);
    let mut resources: HostResources<DefaultPacketPool, 1, 2> = HostResources::new();
    let stack = trouble_host::new(controller, &mut resources)
        .set_random_address(address)
        .build();

    println!("hci host up");
    stat(0, 1);

    let mut runner = stack.runner();
    let peripheral = stack.peripheral();

    join3(
        controller_task(&mut soft, &mut radio),
        async {
            if let Err(_e) = runner.run().await {
                println!("host runner err");
            }
            loop {
                Timer::after(Duration::from_secs(1)).await;
            }
        },
        app_task(peripheral),
    )
    .await;

    #[allow(unreachable_code)]
    halt("framework exited").await
}
