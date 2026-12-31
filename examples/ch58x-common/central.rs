//! Central with a Trouble GATT client. The board supplies
//! the timer direction, DMA placement and initiating turnaround.
#[cfg(feature = "cp")]
#[path = "../ch592-central/src/cp.rs"]
mod cp;
#[path = "central_host.rs"]
mod host;
use super::{init_board, scan, ticks, DMA, LOCAL};
use core::cell::Cell;
use core::sync::atomic::{AtomicU32, Ordering};
#[cfg(feature = "cp")]
use cp::controller;
use embassy_executor::Spawner;
use embassy_futures::yield_now;
use qingke_rt as _;
use static_cell::StaticCell;
use trouble_host::prelude::{Address, DefaultPacketPool, HostResources};
#[cfg(not(any(feature = "cp", ch592_hogp)))]
use wchble::crypto::Aes128 as LinkAes;
#[cfg(not(feature = "cp"))]
use wchble::hci::connection::RadioRequest;
use wchble::hci::link::{LinkExtras, RunnerHost};
use wchble::hci::transport::MAX_LINKS;
use wchble::hci::SoftRunner;
use wchble::ll::conn::{valid_access_address, ConnectParams};
#[cfg(not(feature = "cp"))]
use wchble::ll::link::{
    central::{self, CentralLink},
    Control,
};
#[cfg(not(feature = "cp"))]
use wchble::ll::sched::ScheduledLink;
#[cfg(any(feature = "cp", ch592_hogp))]
use wchble::rf::family::ch592::Ch592Aes as LinkAes;
use wchble::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use wchble::rf::Backend;
use wchble::rf::{LinkRadio, Radio};
use wchble::time::InstantUs;

type Controller = wchble::hci::SoftController;
type Pool = DefaultPacketPool;
type Stack = trouble_host::Stack<'static, Controller, Pool>;

pub(super) const CYCLES: u32 = if cfg!(any(feature = "cp", ch592_hogp)) {
    1
} else if cfg!(feature = "termination-audit") {
    20
} else {
    3
};
const LOCAL_CLOSE: u8 = 0x16;
const TERMINATED_ACK: usize = 28; // Shared LL counter in ll/link.rs.

pub(super) mod stat {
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
    #[cfg(not(ch592_hogp))]
    pub const BEFORE: usize = 10;
    #[cfg(not(ch592_hogp))]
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
    pub const UNCONFIRMED: usize = 24;
}

// Retained for probe readout after the run. See README for the slot map.
#[no_mangle]
static STAGE: AtomicU32 = AtomicU32::new(0);
#[no_mangle]
static CENTRAL_STATS: [AtomicU32; stat::UNCONFIRMED + 1] =
    [const { AtomicU32::new(0) }; stat::UNCONFIRMED + 1];
#[no_mangle]
static LINKSTATS: [AtomicU32; 40] = [const { AtomicU32::new(0) }; 40];

pub(super) fn put(n: usize, x: u32) {
    CENTRAL_STATS[n].store(x, Ordering::Relaxed)
}

pub(super) fn count(n: usize) {
    CENTRAL_STATS[n].fetch_add(1, Ordering::Relaxed);
}

#[cfg(any(feature = "termination-audit", ch592_hogp))]
pub(super) fn establishment_failed() -> bool {
    // Consume only a new, unpublished connection failure. Never retry an
    // established link or spend the next counter value after a timeout.
    CENTRAL_STATS[stat::LL_REASON]
        .compare_exchange(0x3e, 0, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
}

pub(super) fn fail(code: u32) -> ! {
    #[cfg(any(feature = "termination-audit", ch592_hogp))]
    if code == 33 || code == 35 || code == 37 {
        // These exits follow confirmed radio stop. PHASE and FAILURE
        // distinguish a failed parked run from a completed one.
        STAGE.store(3, Ordering::Relaxed);
    }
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

pub(super) struct Extras;
impl LinkExtras for Extras {
    type Aes = LinkAes;

    #[cfg(ch592_hogp)]
    fn local_features(&self) -> [u8; 8] {
        super::keyboard::FEATURES
    }
    #[cfg(ch592_hogp)]
    fn sec_inc(&mut self, n: usize) {
        super::keyboard::inc(n);
    }
    #[cfg(ch592_hogp)]
    fn sec_put(&mut self, n: usize, v: u32) {
        super::keyboard::put(n, v);
    }

    #[cfg(feature = "termination-audit")]
    fn trace(
        &mut self,
        now: u32,
        kind: u32,
        event: u16,
        channel: u8,
        header: u8,
        _len: u8,
        delay: u32,
        status: u32,
    ) {
        if kind == wchble::ll::link::central::TRACE_TERMINATE_RX {
            super::audit::record(
                CENTRAL_STATS[stat::COMPLETED].load(Ordering::Relaxed),
                now,
                event,
                channel,
                header,
                delay,
                status,
            );
        }
    }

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

// PLL at 60 MHz. Extend the counter across wraps without division in
// the hot path. The radio task is the only clock user.
pub(super) struct Clock {
    last: Cell<u32>,
    elapsed: Cell<u64>,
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

pub(super) fn reached(t: u32, deadline: u32) -> bool {
    t.wrapping_sub(deadline) as i32 >= 0
}

pub(super) fn stop(radio: &mut Backend, clock: &Clock) {
    if !radio.stop(clock) {
        fail(30)
    }
}

pub(super) struct Initiator {
    pub(super) params: ConnectParams,
    pub(super) own: ([u8; 6], bool),
    deadline: u32,
}

fn prepare(soft: &mut SoftRunner, now: u32) -> Option<Initiator> {
    let r = soft.pending_connect()?;
    let (kind, peer) = if r.use_accept_list {
        // Only a single entry is supported if a Host selects the list policy.
        if soft.filter_accept_entry(1).is_some() {
            fail(31)
        }
        soft.filter_accept_entry(0).unwrap_or_else(|| fail(31))
    } else {
        (u8::from(r.peer_random), r.peer_addr)
    };
    // Only the keyboard client seeds the DRBG before scanning.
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
    count(stat::PREPARED);
    Some(Initiator {
        params,
        own: soft.initiator_addr(&r),
        deadline: now.wrapping_add(6_000_000),
    })
}

#[cfg(not(feature = "cp"))]
#[embassy_executor::task]
async fn controller(
    soft: &'static mut SoftRunner,
    radio: &'static mut Backend,
    clock: &'static Clock,
    rx: &'static mut DmaBuf<RX_DMA_MIN>,
    tx: &'static mut DmaBuf<MAX_PDU>,
) {
    STAGE.store(2, Ordering::Relaxed);
    let finish = clock.now_us().wrapping_add(60_000_000);
    let mut session: Option<CentralLink<LinkAes>> = None;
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
                init = prepare(soft, now)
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
                    session = Some(CentralLink::new(
                        params,
                        end,
                        clock.now_us(),
                        Extras.local_features(),
                    ));
                }
            } else if CENTRAL_STATS[stat::PHASE].load(Ordering::Relaxed) == 5 {
                stop(radio, clock);
                if LINKSTATS[TERMINATED_ACK].load(Ordering::Relaxed) != CYCLES {
                    fail(36)
                }
                put(stat::PHASE, 9);
                STAGE.store(3, Ordering::Relaxed);
                return;
            }
        }
        yield_now().await;
    }
}

#[repr(C)]
pub(super) struct Dma {
    scratch: DmaBuf<RX_DMA_MIN>,
    rx: DmaBuf<RX_DMA_MIN>,
    tx: DmaBuf<MAX_PDU>,
}
static RADIO: StaticCell<Backend> = StaticCell::new();
static CLOCK: StaticCell<Clock> = StaticCell::new();
static RESOURCES: StaticCell<HostResources<Pool, MAX_LINKS, MAX_LINKS, 1, 1>> = StaticCell::new();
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
    soft.set_random_addr(LOCAL);
    soft.set_le_features(Extras.local_features());
    soft
}

// Keep HostResources construction off the SoftRunner initialization path.
#[inline(never)]
fn init_stack() -> &'static Stack {
    let resources = RESOURCES.init_with(HostResources::new);
    STACK.init_with(|| {
        trouble_host::new(wchble::hci::new(), resources)
            .set_random_address(Address::random(LOCAL))
            .build()
    })
}

#[embassy_executor::main(entry = "ch5xx_hal::entry")]
async fn main(spawner: Spawner) {
    #[cfg(not(ch592_hogp))]
    init_board();
    #[cfg(ch592_hogp)]
    let adc = init_board();
    put(stat::PHASE, 1);
    STAGE.store(1, Ordering::Relaxed);
    let clock = CLOCK.init(Clock {
        last: Cell::new(ticks()),
        elapsed: Cell::new(0),
    });
    // SAFETY: this is the only access to the static DMA allocation. All three
    // arrays accept zero as an initial value and are never moved.
    let dma = unsafe {
        let p = core::ptr::addr_of_mut!(DMA).cast::<Dma>();
        p.write_bytes(0, 1);
        &mut *p
    };
    let radio = RADIO.init(Backend::new(&mut dma.scratch.0).unwrap());
    radio.init(clock).unwrap();
    let soft = init_soft();
    #[cfg(ch592_hogp)]
    if !super::entropy::seed_entropy(adc, soft) {
        fail(38)
    }
    let stack = init_stack();
    let (rx, ctrl, tx) = stack.runner().split();
    spawner.spawn(host::receive(rx).unwrap());
    spawner.spawn(host::control(ctrl).unwrap());
    spawner.spawn(host::transmit(tx).unwrap());
    #[cfg(not(feature = "cp"))]
    spawner.spawn(host::client(stack).unwrap());
    #[cfg(feature = "cp")]
    spawner.spawn(cp::server(stack, spawner).unwrap());
    spawner.spawn(controller(soft, radio, clock, &mut dma.rx, &mut dma.tx).unwrap());
    core::future::pending::<()>().await;
}
