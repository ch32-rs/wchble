//! Single-threaded CH592 clock, radio counters and Trouble polling adapter.
use super::{inc, park, put, FEATURES};
use ch5xx_hal as hal;
use core::{cell::Cell, future::Future, pin::Pin, task::Context};
use wchble::hci::link::LinkExtras;
use wchble::hci::{pump_and_poll, ConnectionInfo, IdleHook, PeripheralEvent, SoftRunner};
use wchble::rf::family::ch592::Ch592Aes;
use wchble::time::{ExtendingTicks, InstantUs, TickRate};
use wchble_trouble::time_driver;

pub(super) struct Extras;
impl LinkExtras for Extras {
    type Aes = Ch592Aes;
    fn local_features(&self) -> [u8; 8] {
        FEATURES
    }
    fn sec_inc(&mut self, slot: usize) {
        match slot {
            4 => inc(12),
            5 => inc(13),
            8 => inc(14),
            9 => inc(15),
            10 => inc(16),
            11 => inc(17),
            12 => inc(18),
            _ => {}
        }
    }
    fn stat_inc(&mut self, slot: usize) {
        match slot {
            16 => inc(19),
            19 => inc(20),
            20 => inc(21),
            29 => inc(22),
            31 => inc(23),
            63 => inc(24),
            _ => {}
        }
    }
    fn resolve_peer(&mut self, soft: &mut SoftRunner, info: &mut ConnectionInfo) {
        if info.peer_address_type != 0 && wchble::ll::privacy::is_resolvable(info.peer_address) {
            info.peer_rpa = Some(info.peer_address);
            info.peer_identity = soft
                .resolve_pending_peer()
                .or_else(|| soft.resolve_peer(info.peer_address, true));
            if info.peer_identity.is_some() {
                inc(25);
            }
        }
    }
}

pub(super) struct Clock {
    pub(super) ticks: Cell<ExtendingTicks>,
    pub(super) rate: TickRate,
}
impl InstantUs for Clock {
    fn now_us(&self) -> u32 {
        // Extend the low word of the CH592 SysTick counter. This polling executor has one clock
        // owner and samples continuously, including all deadline waits.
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

mod entropy;
pub(super) use entropy::seed_entropy;

// Keep the GATT and HCI polling frames disjoint on the pairing path.
#[inline(never)]
pub(super) fn poll_task(f: Pin<&mut impl Future>, cx: &mut Context<'_>) {
    if f.poll(cx).is_ready() {
        park(16);
    }
}

pub(super) struct Idle<'a, F> {
    pub(super) app: Pin<&'a mut F>,
    pub(super) clock: &'a Clock,
}
impl<F: Future> IdleHook for Idle<'_, F> {
    fn on_idle(&mut self, soft: &mut SoftRunner, until: u32, _deadline: Option<u32>) {
        time_driver::advance(self.clock.now_us());
        pump_and_poll(soft, self.app.as_mut(), self.clock, until, 2000, 4);
        if let Some(err) = soft.last_command_failure() {
            put(26, err);
        }
    }
    fn on_event(&mut self, event: PeripheralEvent) {
        match event {
            PeripheralEvent::AdvTxOk => inc(27),
            PeripheralEvent::ScanReqAllowed => inc(40),
            PeripheralEvent::ScanRspSent(_) => inc(41),
            PeripheralEvent::ScanRspLate => inc(42),
            PeripheralEvent::ScanRspErr => inc(43),
            PeripheralEvent::ConnectIndSeen => inc(28),
            PeripheralEvent::ConnectAdmitted { .. } => inc(29),
            _ => {}
        }
    }
}
