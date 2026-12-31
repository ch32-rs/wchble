//! raw-HCI extended advertiser (non-connectable, non-scannable).
//!
//! All three ADV_EXT_IND packets point to a single AUX_ADV_IND. A separate
//! periodic train has a fixed 160 ms interval regardless of advDelay.

#[path = "adv_schedule.rs"]
mod adv_schedule;
use super::RANDOM_ADDRESS;
use adv_schedule::{Schedule, INTERVAL};
use core::cell::Cell;

use ch5xx_hal as hal;
use hal::{rcc, time::Hertz};
use static_cell::StaticCell;
use wchble::hci::transport::{self, PacketKind};
use wchble::hci::SoftRunner;
use wchble::ll::adv::ExtAdvState;
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, PhyMode, Radio};
use wchble::rf::{Backend, LinkRadio};
use wchble::time::{ExtendingTicks, InstantUs, TickRate};
use {panic_halt as _, portable_atomic as _};

const RUN_SECONDS: u32 = 30;
const ADV_AA: u32 = 0x8e89_bed6;
const ADV_CRC_INIT: u32 = 0x55_5555;

const EXT_INTERVAL: u32 = INTERVAL / 625;
#[cfg(feature = "periodic")]
const PERIODIC_INTERVAL: u16 = (INTERVAL / 1_250) as u16;
const PREP_US: u32 = 1_000;

static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static ADV_BUF: StaticCell<DmaBuf<40>> = StaticCell::new();
static AUX_BUF: StaticCell<DmaBuf<257>> = StaticCell::new();
#[cfg(feature = "periodic")]
static SYNC_BUF: StaticCell<DmaBuf<257>> = StaticCell::new();
static SOFT: StaticCell<SoftRunner> = StaticCell::new();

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

const MIN_DELAY: usize = 17;
const MAX_DELAY: usize = 18;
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

fn stop(radio: &mut Backend, clock: &Clock) {
    if !LinkRadio::stop(radio, clock) {
        inc(STOP_FAIL);
        put(STAGE, STAGE_STOP_FAIL);
        park();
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

fn send(radio: &mut Backend, clock: &Clock, channel: u8, frame: &[u8], start: u32, counter: usize) {
    // SAFETY: every caller uses static DMA, held until completion or stop.
    if radio.set_channel(channel).is_err()
        || unsafe { radio.tx_basic(clock, frame, 10_000, Some(start)) }.is_err()
    {
        inc(TX_ERRORS);
        stop(radio, clock);
    } else {
        inc(counter);
    }
}

fn secondary(soft: &SoftRunner) -> PhyMode {
    if soft.ll.ext_adv.aux_phy & 2 != 0 {
        PhyMode::Rate2m
    } else {
        PhyMode::Rate1m
    }
}

#[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
#[inline(never)]
fn adv_round(
    radio: &mut Backend,
    clock: &Clock,
    soft: &mut SoftRunner,
    plan: &Schedule,
    adv_buf: &mut DmaBuf<40>,
    aux_buf: &mut DmaBuf<257>,
) {
    let aux_channel = ExtAdvState::aux_channel(get(ROUNDS));
    let phy = secondary(soft);
    let info = plan.sync_info(&mut soft.ll.periodic);
    let ext = &soft.ll.ext_adv;
    let Some(aux_len) = ext.build_aux_adv_ind_with_sync(&mut aux_buf.0, info.as_ref()) else {
        inc(TX_ERRORS);
        return;
    };
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    for channel in 37..=39 {
        if ext.channel_map & (1 << (channel - 37)) == 0 {
            continue;
        }
        let Some((at, len)) = plan.primary(ext, channel, aux_channel, &mut adv_buf.0) else {
            inc(TX_ERRORS);
            return;
        };
        send(radio, clock, channel, &adv_buf.0[..len], at, PRIMARY_TX);
    }
    radio.set_phy(phy, phy);
    send(
        radio,
        clock,
        aux_channel,
        &aux_buf.0[..aux_len],
        plan.aux(),
        AUX_TX,
    );
    put(LAST_AUX_CHANNEL, u32::from(aux_channel));
    put(
        LAST_AUX_PHY,
        if matches!(phy, PhyMode::Rate2m) { 2 } else { 1 },
    );
}

#[cfg(feature = "periodic")]
fn periodic(
    radio: &mut Backend,
    clock: &Clock,
    soft: &mut SoftRunner,
    plan: &mut Schedule,
    buf: &mut DmaBuf<257>,
) {
    let phy = secondary(soft);
    let train = &mut soft.ll.periodic;
    let counter = train.event_counter;
    if let (Some(channel), Some(len)) =
        (train.channel(counter), train.build_aux_sync_ind(&mut buf.0))
    {
        radio.set_phy(phy, phy);
        radio.set_aa_crc(train.access_addr, train.crc_init);
        send(
            radio,
            clock,
            channel,
            &buf.0[..len],
            plan.next(),
            PERIODIC_TX,
        );
        put(LAST_PERIODIC_CHANNEL, u32::from(channel));
        put(LAST_EVENT_COUNTER, u32::from(counter));
    } else {
        inc(TX_ERRORS);
    }
}

#[inline(never)]
fn fixture_seed(adc: hal::Peri<'_, hal::peripherals::ADC>) -> [u8; 32] {
    // Vary the fixture DRBG across power cycles using temperature ADC
    // samples and their timing. This is not a security entropy claim.
    let mut adc = hal::adc::Adc::new(adc, hal::adc::Config::default());
    let mut temperature = adc.enable_temperature();
    let mut pool = wchble::rand::EntropyPool::new();
    for _ in 0..128 {
        if let Ok(value) = adc.blocking_read(&mut temperature) {
            pool.add_sample(u32::from(value));
            pool.add_sample(hal::pac::SYSTICK.cntl().read().cntl());
        }
    }
    pool.seed()
}

pub fn run() -> ! {
    let p = hal::init(rcc::Config::hse_nearest(Hertz(60_000_000)).into());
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
    if radio.init(&clock).is_err() {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    stop(&mut radio, &clock);
    clock.delay_us(500_000);

    let soft_ptr = SOFT.uninit().as_mut_ptr();
    let soft = unsafe {
        SoftRunner::new_in_place(soft_ptr);
        &mut *soft_ptr
    };
    if !soft.set_entropy_seed(&fixture_seed(p.ADC)) {
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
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
    let mut ok = command(soft, 0x2005, &RANDOM_ADDRESS)
        && command(soft, 0x2036, &ext_params)
        && command(soft, 0x2037, &ext_data);
    #[cfg(feature = "periodic")]
    {
        let slots = PERIODIC_INTERVAL.to_le_bytes();
        let periodic_params = [0, slots[0], slots[1], slots[0], slots[1], 0, 0];
        let mut periodic_data = [0u8; 3 + 128];
        periodic_data[1] = 3; // complete data
        periodic_data[2] = data.len() as u8;
        periodic_data[3..].copy_from_slice(&data);
        ok = ok && command(soft, 0x203e, &periodic_params) && command(soft, 0x203f, &periodic_data);
    }
    ok = ok && command(soft, 0x2039, &[1, 1, 0, 0, 0, 0]);
    #[cfg(feature = "periodic")]
    {
        ok = ok && command(soft, 0x2040, &[3, 0]); // enable + IncludeADI
    }
    if !ok {
        inc(COMMAND_FAIL);
        put(STAGE, STAGE_INIT_FAIL);
        park();
    }
    soft.ext_adv_started(clock.now_us());

    put(STAGE, STAGE_RUNNING);
    let run_start = clock.now_us();
    put(MIN_DELAY, u32::MAX);
    let mut plan = Schedule::new(run_start.wrapping_add(PREP_US), cfg!(feature = "periodic"));
    while plan.next().wrapping_sub(run_start) < run_seconds * 1_000_000 {
        soft.pump_once();
        if !soft.ll.ext_adv.enabled {
            break;
        }
        let wait = plan
            .next()
            .wrapping_sub(PREP_US)
            .wrapping_sub(clock.now_us());
        if (wait as i32) > 0 {
            clock.delay_us(wait);
        }
        if plan.next() != plan.first {
            #[cfg(feature = "periodic")]
            periodic(&mut radio, &clock, soft, &mut plan, sync_buf);
            plan.advance_sync(&mut soft.ll.periodic);
            continue;
        }
        adv_round(&mut radio, &clock, soft, &plan, adv_buf, aux_buf);
        inc(ROUNDS);
        if soft.ext_adv_round_done(clock.now_us()) {
            break;
        }
        let previous = plan.first;
        plan.advance_adv(soft.rand_u32());
        if plan.first.wrapping_sub(run_start) < run_seconds * 1_000_000 {
            let delay = plan.first.wrapping_sub(previous) - INTERVAL;
            put(MIN_DELAY, get(MIN_DELAY).min(delay));
            put(MAX_DELAY, get(MAX_DELAY).max(delay));
        }
    }
    stop(&mut radio, &clock);
    put(RUN_US, clock.now_us().wrapping_sub(run_start));
    put(STAGE, STAGE_DONE);
    park();
}
