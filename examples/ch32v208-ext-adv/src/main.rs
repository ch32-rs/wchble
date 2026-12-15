//! CH32V208 raw-HCI extended advertiser (non-connectable, non-scannable).
//!
//! Host commands configure set 0 through `SoftRunner`; the RF loop transmits
//! `ADV_EXT_IND` on every selected primary channel with its `AUX_ADV_IND` 600
//! µs later. `--features periodic` adds SyncInfo and one `AUX_SYNC_IND` per
//! 160 ms round. This is a peer for `ch585-ext-scan` / `ch32v208-ext-scan`.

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
use wchble::ll::adv::ExtAdvState;
#[cfg(feature = "periodic")]
use wchble::ll::sync::SyncInfo;
use wchble::rf::family::ch32v208::Ch32v208Radio;
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, LinkRadio, PhyMode, Radio};
use wchble::time::InstantUs;
use {panic_halt as _, qingke_rt as _};

const RCC_AHB_BLE_CRC: u32 = 0x0003_0040;
const RCC_AHBPCENR: *mut u32 = 0x4002_1014 as *mut u32;
const OSC_HSE_CAL_CTRL: *mut u32 = 0x4002_202C as *mut u32;

const RUN_SECONDS: u32 = 90;
const ADV_AA: u32 = 0x8e89_bed6;
const ADV_CRC_INIT: u32 = 0x55_5555;
const RANDOM_ADDRESS: [u8; 6] = [0x18, 0x00, 0x00, 0xee, 0xff, 0xc1];
const EXT_INTERVAL: u32 = 0x0100; // 160 ms in 0.625 ms slots
#[cfg(feature = "periodic")]
const PERIODIC_INTERVAL: u16 = 128; // 160 ms in 1.25 ms slots
const PRIMARY_PREP_US: u32 = 300;
const AUX_OFFSET_US: u32 = 600;

static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static ADV_BUF: StaticCell<DmaBuf<40>> = StaticCell::new();
static AUX_BUF: StaticCell<DmaBuf<257>> = StaticCell::new();
#[cfg(feature = "periodic")]
static SYNC_BUF: StaticCell<DmaBuf<257>> = StaticCell::new();

#[no_mangle]
#[used]
pub static RUN_SECONDS_SYM: u32 = RUN_SECONDS;
#[no_mangle]
static mut STATS: [u32; 24] = [0; 24];

const MAGIC: u32 = 0x4558_4131; // "EXA1"
const STAGE: usize = 2;
const RUN_US: usize = 3;
const RUN_SECONDS_STAT: usize = 4;
const ROUNDS: usize = 5;
const PRIMARY_TX: usize = 6;
const AUX_TX: usize = 7;
#[cfg(feature = "periodic")]
const PERIODIC_TX: usize = 8;
const TX_ERRORS: usize = 9;
const COMMAND_FAIL: usize = 10;
const STOP_FAIL: usize = 11;
const LAST_STATUS: usize = 12;
const LAST_AUX_CHANNEL: usize = 13;
const LAST_AUX_PHY: usize = 14;
#[cfg(feature = "periodic")]
const LAST_PERIODIC_CHANNEL: usize = 15;
#[cfg(feature = "periodic")]
const LAST_EVENT_COUNTER: usize = 16;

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
            .write_volatile(v);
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

fn marker() -> [u8; 128] {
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
                put(LAST_STATUS, u32::from(payload[5]));
                return payload[5] == 0;
            }
        }
    }
    false
}

/// One extended advertising round, optionally with its periodic packet.
#[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
#[inline(never)]
fn adv_round(
    radio: &mut Ch32v208Radio,
    clock: &Clock,
    soft: &mut SoftRunner,
    round: &mut u32,
    adv_buf: &mut DmaBuf<40>,
    aux_buf: &mut DmaBuf<257>,
    #[cfg(feature = "periodic")] sync_buf: &mut DmaBuf<257>,
) {
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    let aux_phy = if soft.ll.ext_adv.aux_phy & 0x02 != 0 {
        PhyMode::Rate2m
    } else {
        PhyMode::Rate1m
    };
    #[cfg(feature = "periodic")]
    let last_channel = [39u8, 38, 37]
        .into_iter()
        .find(|channel| soft.ll.ext_adv.channel_map & (1 << (channel - 37)) != 0);
    #[cfg(feature = "periodic")]
    let mut periodic_anchor: Option<u32> = None;
    for channel in [37u8, 38, 39] {
        if soft.ll.ext_adv.channel_map & (1 << (channel - 37)) == 0 {
            continue;
        }
        let aux_channel = ExtAdvState::aux_channel(*round);
        let Some(adv_len) = soft
            .ll
            .ext_adv
            .build_adv_ext_ind(&mut adv_buf.0, aux_channel)
        else {
            break;
        };
        // The previous AUX left the radio on the secondary PHY; every
        // primary advertising PDU is LE 1M.
        radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
        if radio.set_channel(channel).is_err() {
            inc(TX_ERRORS);
            continue;
        }
        let primary_start = clock.now_us().wrapping_add(PRIMARY_PREP_US);
        // SAFETY: the frame lives in static RAM and is untouched until the
        // scheduled TX completes; an error path stops the engine first.
        if unsafe { radio.tx_basic(clock, &adv_buf.0[..adv_len], 0, Some(primary_start)) }.is_err()
        {
            inc(TX_ERRORS);
            let _ = stop(radio, clock);
            continue;
        }
        inc(PRIMARY_TX);
        let aux_start = primary_start.wrapping_add(AUX_OFFSET_US);
        #[cfg(feature = "periodic")]
        let sync_info = if Some(channel) == last_channel {
            soft.ll.periodic.sync_info()
        } else {
            None
        };
        #[cfg(not(feature = "periodic"))]
        let sync_info: Option<[u8; 18]> = None;
        let Some(aux_len) = soft
            .ll
            .ext_adv
            .build_aux_adv_ind_with_sync(&mut aux_buf.0, sync_info.as_ref())
        else {
            break;
        };
        if radio.set_channel(aux_channel).is_err() {
            inc(TX_ERRORS);
            continue;
        }
        radio.set_phy(aux_phy, aux_phy);
        match unsafe { radio.tx_basic(clock, &aux_buf.0[..aux_len], 0, Some(aux_start)) } {
            Ok(()) => inc(AUX_TX),
            Err(_) => {
                inc(TX_ERRORS);
                let _ = stop(radio, clock);
            }
        }
        put(LAST_AUX_CHANNEL, u32::from(aux_channel));
        put(
            LAST_AUX_PHY,
            if matches!(aux_phy, PhyMode::Rate2m) {
                2
            } else {
                1
            },
        );
        #[cfg(feature = "periodic")]
        if Some(channel) == last_channel {
            periodic_anchor = Some(aux_start);
        }
    }
    #[cfg(feature = "periodic")]
    if let Some(anchor) = periodic_anchor {
        let counter = soft.ll.periodic.event_counter;
        let sync_channel = soft.ll.periodic.channel(counter);
        let offset_us = soft
            .ll
            .periodic
            .sync_info()
            .map(|bytes| SyncInfo::parse(&bytes).offset_us())
            .unwrap_or(0);
        let access_addr = soft.ll.periodic.access_addr;
        let crc_init = soft.ll.periodic.crc_init;
        let sync_len = soft.ll.periodic.build_aux_sync_ind(&mut sync_buf.0);
        if let (Some(len), Some(channel)) = (sync_len, sync_channel) {
            if radio.set_channel(channel).is_ok() {
                radio.set_aa_crc(access_addr, crc_init);
                match unsafe {
                    radio.tx_basic(
                        clock,
                        &sync_buf.0[..len],
                        0,
                        Some(anchor.wrapping_add(offset_us)),
                    )
                } {
                    Ok(()) => {
                        inc(PERIODIC_TX);
                        put(LAST_PERIODIC_CHANNEL, u32::from(channel));
                        put(LAST_EVENT_COUNTER, u32::from(counter));
                    }
                    Err(_) => {
                        inc(TX_ERRORS);
                        let _ = stop(radio, clock);
                    }
                }
                radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
            }
        }
    }
    if soft.ll.periodic.enabled {
        soft.ll.periodic.packet_sent();
    }
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    *round = round.wrapping_add(1);
}

#[qingke_rt::entry]
fn main() -> ! {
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
    for i in 0..24 {
        put(i, 0);
    }
    let run_seconds = *core::hint::black_box(&RUN_SECONDS_SYM);
    put(0, MAGIC);
    put(1, 1);
    put(STAGE, STAGE_INIT);
    put(RUN_SECONDS_STAT, run_seconds);

    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let adv_buf = ADV_BUF.init(DmaBuf::zeroed());
    let aux_buf = AUX_BUF.init(DmaBuf::zeroed());
    #[cfg(feature = "periodic")]
    let sync_buf = SYNC_BUF.init(DmaBuf::zeroed());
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
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    if !stop(&mut radio, clock) {
        park();
    }
    clock.delay_us(500_000);

    let mut soft = SoftRunner::new();
    let data = marker();
    let interval = EXT_INTERVAL.to_le_bytes();
    let mut ext_params = [0u8; 25];
    ext_params[3] = interval[0];
    ext_params[4] = interval[1];
    ext_params[5] = interval[2];
    ext_params[6] = interval[0];
    ext_params[7] = interval[1];
    ext_params[8] = interval[2];
    ext_params[9] = 0x07; // all three primary channels
    ext_params[10] = 0x01; // random own address
    ext_params[19] = 0x7f; // Tx power echoed, not programmed
    ext_params[20] = 0x01; // primary LE 1M
    ext_params[22] = if cfg!(feature = "phy-2m") { 0x02 } else { 0x01 };
    ext_params[23] = 0; // SID 0
    let mut ext_data = [0u8; 132];
    ext_data[1] = 3; // complete data
    ext_data[3] = data.len() as u8;
    ext_data[4..].copy_from_slice(&data);
    let mut ok = command(&mut soft, 0x2005, &RANDOM_ADDRESS)
        && command(&mut soft, 0x2036, &ext_params)
        && command(&mut soft, 0x2037, &ext_data);
    #[cfg(feature = "periodic")]
    {
        let slots = PERIODIC_INTERVAL.to_le_bytes();
        let periodic_params = [0, slots[0], slots[1], slots[0], slots[1], 0, 0];
        let mut periodic_data = [0u8; 3 + 128];
        periodic_data[1] = 3; // complete data
        periodic_data[2] = data.len() as u8;
        periodic_data[3..].copy_from_slice(&data);
        ok = ok
            && command(&mut soft, 0x203e, &periodic_params)
            && command(&mut soft, 0x203f, &periodic_data);
    }
    ok = ok && command(&mut soft, 0x2039, &[1, 1, 0, 0, 0, 0]);
    #[cfg(feature = "periodic")]
    {
        ok = ok && command(&mut soft, 0x2040, &[3, 0]); // enable + IncludeADI
    }
    if !ok {
        inc(COMMAND_FAIL);
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
    soft.ext_adv_started(clock.now_us());

    put(STAGE, STAGE_RUNNING);
    let run_start = clock.now_us();
    let mut round = 0u32;
    let mut next = run_start;
    while clock.now_us().wrapping_sub(run_start) < run_seconds * 1_000_000 {
        soft.pump_once();
        if !soft.ll.ext_adv.enabled {
            break;
        }
        let now = clock.now_us();
        if (now.wrapping_sub(next) as i32) < 0 {
            core::hint::spin_loop();
            continue;
        }
        adv_round(
            &mut radio,
            clock,
            &mut soft,
            &mut round,
            adv_buf,
            aux_buf,
            #[cfg(feature = "periodic")]
            sync_buf,
        );
        inc(ROUNDS);
        if soft.ext_adv_round_done(clock.now_us()) {
            break;
        }
        let interval_us = u32::from(soft.ll.ext_adv.interval_slots) * 625;
        next = next.wrapping_add(interval_us);
        let now = clock.now_us();
        if (now.wrapping_sub(next) as i32) >= 0 {
            let skipped = now.wrapping_sub(next) / interval_us + 1;
            next = next.wrapping_add(skipped * interval_us);
            for _ in 0..skipped {
                soft.ll.periodic.packet_sent();
            }
        }
        let remain = next.wrapping_sub(clock.now_us());
        if (remain as i32) > 0 {
            clock.delay_us(remain);
        }
    }
    if !stop(&mut radio, clock) {
        park();
    }
    put(RUN_US, clock.now_us().wrapping_sub(run_start));
    put(STAGE, STAGE_DONE);
    park();
}
