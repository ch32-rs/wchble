//! Single-link CH573 Central with a Trouble GATT client.
#![no_std]
#![no_main]

mod host;

use ch5xx_hal as hal;
use core::cell::Cell;
use core::sync::atomic::{AtomicU32, Ordering};
use embassy_executor::Spawner;
use embassy_futures::yield_now;
use qingke_rt as _;
use static_cell::StaticCell;
use trouble_host::prelude::{Address, DefaultPacketPool, HostResources};
use wchble::crypto::Aes128;
use wchble::hci::connection::RadioRequest;
use wchble::hci::link::{LinkExtras, RunnerHost};
use wchble::hci::SoftRunner;
use wchble::ll::conn::{valid_access_address, ConnectParams};
use wchble::ll::link::{
    central::{self, CentralLink},
    Control,
};
use wchble::ll::scan::{Pdu, PduType};
use wchble::ll::sched::ScheduledLink;
use wchble::rf::family::ch573::{Ch573Radio, RxPoll};
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::{LinkRadio, Radio};
use wchble::time::InstantUs;

type Controller = wchble::hci::SoftController;
type Pool = DefaultPacketPool;
type Stack = trouble_host::Stack<'static, Controller, Pool>;

const CYCLES: u32 = 3;
const LOCAL_CLOSE: u8 = 0x16;
const TERMINATED_ACK: usize = 28; // Shared LL counter in ll/link.rs.

mod stat {
    pub const PHASE: usize = 0;
    pub const REPORTS: usize = 1;
    pub const MATCHES: usize = 2;
    pub const CONNECTED: usize = 3;
    pub const DISCOVERED: usize = 4;
    pub const READS: usize = 5;
    pub const WRITES: usize = 6;
    pub const DISCONNECTED: usize = 7;
    pub const COMPLETED: usize = 8;
    pub const FAILURE: usize = 9;
    pub const BEFORE: usize = 10;
    pub const AFTER: usize = 11;
    pub const QUEUED: usize = 12;
    pub const PREPARED: usize = 13;
    pub const ATTEMPTS: usize = 14;
    pub const SENT: usize = 15;
    pub const LATE: usize = 16;
    pub const TX_END_US: usize = 17;
    pub const RADIO_ERRORS: usize = 18;
    pub const LL_REASON: usize = 19;
    pub const SKIPPED: usize = 20;
    pub const HCI_REASON: usize = 21;
    pub const PANIC_LINE: usize = 22;
    pub const PANIC_COLUMN: usize = 23;
}

// Retained for probe readout after the run. See README for the slot map.
#[no_mangle]
static CENTRAL_STATS: [AtomicU32; 24] = [const { AtomicU32::new(0) }; 24];
#[no_mangle]
static LINKSTATS: [AtomicU32; 40] = [const { AtomicU32::new(0) }; 40];

fn put(n: usize, x: u32) {
    CENTRAL_STATS[n].store(x, Ordering::Relaxed)
}

fn count(n: usize) {
    CENTRAL_STATS[n].fetch_add(1, Ordering::Relaxed);
}

fn fail(code: u32) -> ! {
    put(stat::FAILURE, code);
    put(stat::PHASE, 255);
    loop {
        core::hint::spin_loop()
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    if let Some(loc) = info.location() {
        put(stat::PANIC_LINE, loc.line());
        put(stat::PANIC_COLUMN, loc.column());
    }
    fail(255)
}

struct Extras;
impl LinkExtras for Extras {
    type Aes = Aes128;
    fn stat_inc(&mut self, n: usize) {
        if let Some(slot) = LINKSTATS.get(n) {
            slot.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn stat_put(&mut self, n: usize, x: u32) {
        if let Some(slot) = LINKSTATS.get(n) {
            slot.store(x, Ordering::Relaxed);
        }
    }
    fn stat_get(&self, n: usize) -> u32 {
        LINKSTATS.get(n).map_or(0, |s| s.load(Ordering::Relaxed))
    }
    fn diag_skipped_event(&mut self) {
        count(stat::SKIPPED);
    }
}

// PLL at 60 MHz. Extend the down-counter across wraps without division in
// the hot path. The radio task is the only clock user.
struct Clock {
    last: Cell<u32>,
    elapsed: Cell<u64>,
}

fn ticks() -> u32 {
    !hal::pac::SYSTICK.cntl().read().cntl()
}

impl InstantUs for Clock {
    #[link_section = ".highcode"]
    #[inline(never)]
    fn now_us(&self) -> u32 {
        let raw = ticks();
        let total = self.elapsed.get() + u64::from(raw.wrapping_sub(self.last.replace(raw)));
        self.elapsed.set(total);
        (total.wrapping_mul((1u64 << 32) / 60) >> 32) as u32
    }
    fn delay_us(&self, us: u32) {
        let start = self.now_us();
        while self.now_us().wrapping_sub(start) < us {
            core::hint::spin_loop();
        }
    }
}

fn reached(t: u32, deadline: u32) -> bool {
    t.wrapping_sub(deadline) as i32 >= 0
}

fn stop(radio: &mut Ch573Radio, clock: &Clock) {
    if !radio.stop(clock) {
        fail(30)
    }
}

#[link_section = ".highcode"]
#[inline(never)]
fn timestamp(radio: &mut Ch573Radio, clock: &Clock, limit: u32) -> u32 {
    loop {
        let done = radio.rx_state().done;
        let t = clock.now_us();
        if done || reached(t, limit) {
            return t;
        }
    }
}

struct Initiator {
    params: ConnectParams,
    deadline: u32,
}

fn prepare(soft: &mut SoftRunner, tx: &mut DmaBuf<MAX_PDU>, now: u32) -> Option<Initiator> {
    let r = soft.pending_connect()?;
    let (kind, peer) = if r.use_accept_list {
        // The Host requests exactly one random-static peer.
        if soft.filter_accept_entry(1).is_some() {
            fail(31)
        }
        soft.filter_accept_entry(0).unwrap_or_else(|| fail(31))
    } else {
        (u8::from(r.peer_random), r.peer_addr)
    };
    // Draw fresh LL fields for each attempt. No security or privacy in
    // this example. The runner's default DRBG is deterministic at boot.
    let access_addr = (0..32)
        .map(|_| soft.rand_u32())
        .find(|&aa| valid_access_address(aa))
        .unwrap_or_else(|| fail(32));
    let params = ConnectParams {
        peer_addr: peer,
        peer_random: kind == 1,
        chsel: false,
        access_addr,
        crc_init: soft.rand_u32() & 0x00ff_ffff,
        win_size: 8,
        win_offset: 0,
        interval: r.interval_min,
        latency: r.latency,
        timeout: r.timeout,
        channel_map: [255, 255, 255, 255, 31],
        hop: 5 + (soft.rand_u32() % 12) as u8,
        sca: 0,
    };
    let (own, random) = soft.initiator_addr(&r);
    if params.build_connect_ind(&mut tx.0, own, random) != Some(36) {
        fail(32)
    }
    count(stat::PREPARED);
    Some(Initiator {
        params,
        deadline: now.wrapping_add(6_000_000),
    })
}

// One passive scan window, or an initiating window with a prepared
// CONNECT_IND. Stop confirms ownership before inspecting or reusing DMA.
#[inline(never)]
fn scan(
    radio: &mut Ch573Radio,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &DmaBuf<MAX_PDU>,
    soft: &mut SoftRunner,
    init: Option<&Initiator>,
) -> Option<u32> {
    radio.clear_rx_status();
    let limit = clock.now_us().wrapping_add(15_000);
    // SAFETY: static buffers, single RF owner. A failed stop parks forever.
    if unsafe { radio.rx_basic(clock, &mut rx.0, 30_000) }.is_err() {
        stop(radio, clock);
        count(stat::RADIO_ERRORS);
        return None;
    }
    let mut stamp = None;
    let mut hit = None;
    while !reached(clock.now_us(), limit) {
        // SAFETY: only this task polls the window armed above.
        match unsafe { radio.rx_poll() } {
            RxPoll::Armed if radio.rx_payload_reloaded() => {
                stamp = Some(timestamp(radio, clock, limit))
            }
            RxPoll::Armed => {}
            RxPoll::Done { len, crc_ok, rssi } => {
                if crc_ok {
                    hit = Some((
                        usize::from(len) + 2,
                        stamp.unwrap_or_else(|| clock.now_us()),
                        rssi,
                    ))
                }
                break;
            }
            RxPoll::Timeout => break,
        }
    }
    stop(radio, clock);
    let (len, end, rssi) = hit?;
    let packet = Pdu::parse(&rx.0[..len], true)?;
    if let Some(i) = init {
        if packet.pdu_type() == PduType::AdvInd
            && packet.tx_add() == i.params.peer_random
            && packet.adv_a() == Some(&i.params.peer_addr)
        {
            // Schedule 30 us early to account for CH573 TX startup.
            // SAFETY: tx is static and the previous window is stopped.
            let result =
                unsafe { radio.tx_basic(clock, &tx.0[..36], 0, Some(end.wrapping_add(120))) };
            let done = clock.now_us();
            stop(radio, clock);
            count(stat::ATTEMPTS);
            put(stat::TX_END_US, done.wrapping_sub(end));
            match result {
                Ok(()) => {
                    count(stat::SENT);
                    return Some(done);
                }
                Err(wchble::Error::Late) => count(stat::LATE),
                Err(_) => count(stat::RADIO_ERRORS),
            }
        }
    } else if soft.push_adv_report(&packet, rssi) {
        count(stat::QUEUED)
    }
    None
}

#[embassy_executor::task]
async fn controller(
    soft: &'static mut SoftRunner,
    radio: &'static mut Ch573Radio,
    clock: &'static Clock,
    rx: &'static mut DmaBuf<RX_DMA_MIN>,
    tx: &'static mut DmaBuf<MAX_PDU>,
) {
    let finish = clock.now_us().wrapping_add(60_000_000);
    let mut session: Option<CentralLink<Aes128>> = None;
    let mut init = None;
    let mut ch = 37;
    loop {
        let now = clock.now_us();
        if session.is_none() && reached(now, finish) {
            stop(radio, clock);
            fail(33)
        }
        let _ = soft.pump_once();
        if let Some(link) = session.as_mut() {
            let published = soft.bridge.is_connected();
            let mut bridge = RunnerHost::new(soft, Extras);
            // SAFETY: the static radio and DMA cells outlive this task. No
            // reuse after an unconfirmed stop.
            match unsafe { central::step_budget(link, &mut bridge, radio, clock, rx, tx, finish) } {
                Control::Continue => {
                    // No multi-link scheduler here. Advance exactly once per
                    // dispatched event, never during an idle poll.
                    if link.take_event_served() {
                        link.advance_one().unwrap();
                    }
                }
                Control::Closed(reason) => {
                    put(stat::LL_REASON, u32::from(reason));
                    if !published && reason == 0x3e {
                        // No connection was published before the first anchor.
                        if !soft.connection_failed(reason) {
                            fail(34)
                        }
                    } else if reason != LOCAL_CLOSE {
                        fail(35)
                    }
                    session = None;
                }
                Control::Reset => {
                    session = None;
                    soft.reset_radio_stopped();
                }
                Control::StopTimeout => fail(30),
                Control::Finish => {
                    stop(radio, clock);
                    fail(33)
                }
            }
        } else {
            if let Some(RadioRequest::Reset) = soft.bridge.take_radio_request() {
                stop(radio, clock);
                init = None;
                soft.clear_pending_connect();
                soft.bridge.reset_finished();
                soft.reset_radio_stopped();
            }
            if soft.pending_connect().is_none() {
                init = None
            } else if init.is_none() {
                init = prepare(soft, tx, now)
            }
            if init.as_ref().is_some_and(|i| reached(now, i.deadline)) {
                soft.clear_pending_connect();
                if !soft.connection_failed(0x3e) {
                    fail(34)
                }
                init = None;
            }
            if init.is_some() || soft.scan_state().enabled {
                radio.set_channel(ch).unwrap();
                ch = if ch == 39 { 37 } else { ch + 1 };
                radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
                if let Some(end) = scan(radio, clock, rx, tx, soft, init.as_ref()) {
                    soft.clear_pending_connect();
                    let params = init.take().unwrap().params;
                    session = Some(CentralLink::new(params, end, clock.now_us(), [0; 8]));
                }
            } else if CENTRAL_STATS[stat::PHASE].load(Ordering::Relaxed) == 5 {
                stop(radio, clock);
                if LINKSTATS[TERMINATED_ACK].load(Ordering::Relaxed) != CYCLES {
                    fail(36)
                }
                put(stat::PHASE, 9);
                return;
            }
        }
        yield_now().await;
    }
}

#[repr(C)]
struct Dma {
    scratch: DmaBuf<RX_DMA_MIN>,
    rx: DmaBuf<RX_DMA_MIN>,
    tx: DmaBuf<MAX_PDU>,
}
#[link_section = ".dma_buffer"]
static mut DMA: core::mem::MaybeUninit<Dma> = core::mem::MaybeUninit::uninit();
static RADIO: StaticCell<Ch573Radio> = StaticCell::new();
static CLOCK: StaticCell<Clock> = StaticCell::new();
static RESOURCES: StaticCell<HostResources<Pool, 1, 1>> = StaticCell::new();
static SOFT: StaticCell<SoftRunner> = StaticCell::new();
static STACK: StaticCell<Stack> = StaticCell::new();

#[inline(never)]
fn init_soft() -> &'static mut SoftRunner {
    let dst = SOFT.uninit().as_mut_ptr();
    // SAFETY: single initialization into the full SoftRunner allocation.
    let soft = unsafe {
        SoftRunner::new_in_place(dst);
        &mut *dst
    };
    soft.set_random_addr(host::LOCAL);
    soft.set_le_features([0; 8]);
    soft
}

#[embassy_executor::main(entry = "ch5xx_hal::entry")]
async fn main(spawner: Spawner) {
    put(stat::PHASE, 1);
    drop(hal::init(hal::rcc::Config::PLL_60MHZ.into()));
    let clock = CLOCK.init(Clock {
        last: Cell::new(ticks()),
        elapsed: Cell::new(0),
    });
    // SAFETY: this is the only access to the NOLOAD allocation. All three
    // arrays accept zero as an initial value and are never moved.
    let dma = unsafe {
        let p = core::ptr::addr_of_mut!(DMA).cast::<Dma>();
        p.write_bytes(0, 1);
        &mut *p
    };
    let radio = RADIO.init(Ch573Radio::new(&mut dma.scratch.0).unwrap());
    radio.init(clock).unwrap();
    let c = wchble::hci::new();
    let soft = init_soft();
    let resources = RESOURCES.init_with(HostResources::new);
    let stack = STACK.init_with(|| {
        trouble_host::new(c, resources)
            .set_random_address(Address::random(host::LOCAL))
            .build()
    });
    let (rx, ctrl, tx) = stack.runner().split();
    spawner.spawn(host::receive(rx).unwrap());
    spawner.spawn(host::control(ctrl).unwrap());
    spawner.spawn(host::transmit(tx).unwrap());
    spawner.spawn(host::client(stack).unwrap());
    spawner.spawn(controller(soft, radio, clock, &mut dma.rx, &mut dma.tx).unwrap());
    core::future::pending::<()>().await;
}
