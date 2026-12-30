//! CH573 LE 1M Direct Test Mode with the in-process SoftRunner HCI transport.
//! Matches ch582-dtm's channel, PRBS9 payload, whitening and STATS layout.
#![no_std]
#![no_main]

use ch5xx_hal as hal;
use core::cell::Cell;
use core::sync::atomic::{AtomicU32, Ordering};
use panic_halt as _;
use qingke_rt::entry;
use static_cell::StaticCell;
use wchble::hci::transport::{self, PacketKind};
use wchble::hci::SoftRunner;
use wchble::ll::dtm::{self, DtmMode};
use wchble::rf::family::ch573::{Ch573Radio, RxPoll};
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{LinkRadio, PhyMode, Radio};
use wchble::time::{ExtendingTicks, InstantUs, TickRate};

const RF_CHANNEL: u8 = 19;
const LENGTH: u8 = 37;
const PRBS9: u8 = 0;
const TX: bool = cfg!(feature = "role-tx");
const RUN_SECONDS: u32 = 10;
const RX_WINDOW_US: u32 = 10_000;
const TX_GAP_US: u32 = 150;

const STAGE: usize = 2;
const TX_COUNT: usize = 9;
const RX_OK: usize = 10;
const RX_CRC_ERR: usize = 11;
const ARM_ERRORS: usize = 12;
const COMMAND_FAIL: usize = 13;
const TEST_END_COUNT: usize = 14;
const STOP_FAIL: usize = 15;
const LAST_STATUS: usize = 16;
const REJECTED_PHYS: usize = 17;
const BAD_FRAME: usize = 18;

#[no_mangle]
static STATS: [AtomicU32; 24] = [const { AtomicU32::new(0) }; 24];
static SOFT: StaticCell<SoftRunner> = StaticCell::new();

// One scratch buffer and one packet buffer. The roles are mutually exclusive.
type Buffer = DmaBuf<RX_DMA_MIN>;
#[link_section = ".dma_buffer"]
static mut DMA: core::mem::MaybeUninit<[Buffer; 2]> = core::mem::MaybeUninit::uninit();

fn put(i: usize, v: u32) {
    STATS[i].store(v, Ordering::Relaxed);
}

fn get(i: usize) -> u32 {
    STATS[i].load(Ordering::Relaxed)
}

fn inc(i: usize) {
    put(i, get(i) + 1);
}

fn park(stage: u32) -> ! {
    put(STAGE, stage);
    loop {
        core::hint::spin_loop();
    }
}

struct Clock {
    ticks: Cell<ExtendingTicks>,
    rate: TickRate,
}

fn ticks() -> u32 {
    // SysTick counts down on CH573.
    !hal::pac::SYSTICK.cntl().read().cntl()
}

impl InstantUs for Clock {
    fn now_us(&self) -> u32 {
        let mut t = self.ticks.get();
        let elapsed = t.sample(ticks());
        self.ticks.set(t);
        self.rate.micros(elapsed)
    }

    fn delay_us(&self, us: u32) {
        let start = self.now_us();
        while self.now_us().wrapping_sub(start) < us {
            core::hint::spin_loop();
        }
    }
}

fn stop(radio: &mut Ch573Radio, clock: &Clock) {
    if !radio.stop(clock) {
        inc(STOP_FAIL);
        // Leave DTM ownership and both DMA buffers intact.
        park(0x11)
    }
}

fn command_failed() -> ! {
    inc(COMMAND_FAIL);
    park(0x12)
}

/// This fixture is the only HCI sender. Require a matching Command Complete
/// and an explicit two-byte count even when Test End should return zero.
fn command(soft: &mut SoftRunner, opcode: u16, params: &[u8], expected: u8) -> u16 {
    let packet = transport::command_packet(opcode, params).unwrap_or_else(|| command_failed());
    if transport::try_send_host_packet(packet).is_err() {
        command_failed()
    }
    for _ in 0..16 {
        soft.pump_once();
        while let Some(evt) = transport::try_receive_controller_packet() {
            let p = evt.payload();
            if evt.kind != PacketKind::Event
                || p.len() < 6
                || p[0] != 0x0e
                || u16::from_le_bytes([p[3], p[4]]) != opcode
            {
                continue;
            }
            put(LAST_STATUS, u32::from(p[5]));
            if p[5] != expected {
                command_failed()
            }
            return match (opcode, &p[6..]) {
                (0x201f, [lo, hi]) => u16::from_le_bytes([*lo, *hi]),
                (0x201f, _) => command_failed(),
                (_, []) => 0,
                _ => command_failed(),
            };
        }
    }
    command_failed()
}

fn check_phys(soft: &mut SoftRunner) {
    // Enhanced RX has one Coded selector, TX has S=8 and S=2.
    for phy in [2, 3, 4] {
        if phy != 4 {
            command(soft, 0x2033, &[RF_CHANNEL, phy, 0], 0x11);
            if soft.dtm_active() {
                command_failed()
            }
            inc(REJECTED_PHYS);
        }
        command(soft, 0x2034, &[RF_CHANNEL, LENGTH, PRBS9, phy], 0x11);
        if soft.dtm_active() {
            command_failed()
        }
        inc(REJECTED_PHYS);
    }
}

fn receive(radio: &mut Ch573Radio, clock: &Clock, buf: &mut Buffer) -> Option<bool> {
    // SAFETY: single polling owner, static DMA. Every exit confirms idle
    // before the caller may inspect the packet or re-arm the buffer.
    if unsafe { radio.rx_basic(clock, &mut buf.0, 2 * RX_WINDOW_US) }.is_err() {
        inc(ARM_ERRORS);
        stop(radio, clock);
        return None;
    }
    let start = clock.now_us();
    let result = loop {
        // SAFETY: no BLE ISR is installed. Only this loop services the RX window.
        match unsafe { radio.rx_poll() } {
            RxPoll::Done { crc_ok, .. } => break Some(crc_ok),
            RxPoll::Timeout => break None,
            RxPoll::Armed if clock.now_us().wrapping_sub(start) >= RX_WINDOW_US + 2_000 => {
                break None
            }
            RxPoll::Armed => {}
        }
    };
    stop(radio, clock);
    result
}

#[entry]
fn main() -> ! {
    let _p = hal::init(hal::rcc::Config::PLL_60MHZ.into());
    let clock = Clock {
        ticks: Cell::new(ExtendingTicks::new(ticks())),
        rate: TickRate::new(60_000_000).unwrap(),
    };
    put(0, 0x4454_4d31);
    put(1, 1);
    put(STAGE, 1);
    put(4, RUN_SECONDS);
    put(5, if TX { 2 } else { 1 });
    put(6, 1);
    put(7, u32::from(RF_CHANNEL));

    // SAFETY: initialize the NOLOAD allocation once. All bytes belong to
    // the two byte arrays and zero is a valid initial value.
    let [scratch, buf] = unsafe {
        let p = core::ptr::addr_of_mut!(DMA).cast::<[Buffer; 2]>();
        p.write_bytes(0, 1);
        &mut *p
    };
    let mut radio = Ch573Radio::new(&mut scratch.0).unwrap_or_else(|_| park(0x10));
    radio.init(&clock).unwrap_or_else(|_| park(0x10));
    stop(&mut radio, &clock);
    clock.delay_us(200_000);

    let ptr = SOFT.uninit().as_mut_ptr();
    // SAFETY: the static cell owns a full SoftRunner and is initialized once.
    let soft = unsafe {
        SoftRunner::new_in_place(ptr);
        &mut *ptr
    };
    check_phys(soft);
    if TX {
        command(soft, 0x201e, &[RF_CHANNEL, LENGTH, PRBS9], 0);
    } else {
        command(soft, 0x201d, &[RF_CHANNEL], 0);
    }
    let cfg = soft.dtm_config().unwrap_or_else(|| command_failed());
    if cfg.phy != 1 || (cfg.mode == DtmMode::Tx) != TX {
        command_failed()
    }
    put(8, u32::from(cfg.ble_channel));
    radio.set_aa_crc(dtm::DTM_AA, dtm::DTM_CRC_INIT);
    radio.set_whiten_disabled(true);
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    radio
        .set_channel(cfg.ble_channel)
        .unwrap_or_else(|_| park(0x10));

    let mut reference = [0; 2 + LENGTH as usize];
    dtm::build_tx_frame(&mut reference, PRBS9, LENGTH).unwrap();
    if TX {
        buf.0[..reference.len()].copy_from_slice(&reference);
    }
    put(STAGE, 2);
    let start = clock.now_us();
    while clock.now_us().wrapping_sub(start) < RUN_SECONDS * 1_000_000 {
        if TX {
            // SAFETY: static, aligned frame, held unchanged until confirmed stop.
            let tx = unsafe { radio.tx_basic(&clock, &buf.0[..reference.len()], 10_000, None) };
            if tx.is_ok() {
                soft.dtm_note_packet();
                inc(TX_COUNT);
            } else {
                inc(ARM_ERRORS);
                stop(&mut radio, &clock);
            }
            clock.delay_us(TX_GAP_US);
        } else {
            match receive(&mut radio, &clock, buf) {
                Some(true) => {
                    soft.dtm_note_packet();
                    inc(RX_OK);
                    if buf.0[..reference.len()] != reference {
                        inc(BAD_FRAME);
                    }
                }
                Some(false) => inc(RX_CRC_ERR),
                None => {}
            }
        }
    }

    let count = command(soft, 0x201f, &[], 0);
    put(TEST_END_COUNT, u32::from(count));
    stop(&mut radio, &clock);
    radio.set_whiten_disabled(false);
    if !soft.dtm_stop_requested() {
        command_failed()
    }
    soft.dtm_ack_stopped();
    put(3, clock.now_us().wrapping_sub(start));
    if soft.dtm_active() || u32::from(count) != get(RX_OK) {
        command_failed()
    }
    park(3)
}
