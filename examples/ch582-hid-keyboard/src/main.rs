//! CH582 Trouble HID keyboard peripheral on the `ch583` backend.
//!
//! LE 2M PHY, DLE and CSA #2 are always advertised. The default build adds
//! LESC bonding and client-ATT persistence in DataFlash plus RPA privacy.
#![no_std]
#![no_main]

#[cfg(all(
    feature = "volatile-peer",
    any(feature = "privacy", feature = "accept-control", feature = "long-run")
))]
compile_error!("volatile-peer requires a standalone, non-persistent short run");

// Registers the low-stack P-256 ECDH driver with embassy-crypto.
#[cfg(feature = "secure")]
extern crate p256_min as _;
use ch5xx_hal as hal;
use core::cell::Cell;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Waker};
use hal::{
    gpio::{Level, Output, Speed},
    rcc,
    time::Hertz,
};
use qingke_rt::entry;
use static_cell::StaticCell;
use wchble::crypto::Aes128;
use wchble::hci::connection::ConnectionInfo;
use wchble::hci::link::LinkExtras;
use wchble::hci::{
    peripheral, BleResources, IdleHook, PeripheralConfig, PeripheralEvent, PeripheralOutcome,
    PeripheralRunner, PeripheralState, SoftRunner,
};
use wchble::ll::conn::PeripheralConnection;
#[cfg(feature = "secure")]
use wchble::ll::ctrl::FEATURE_LE_ENCRYPTION;
use wchble::ll::ctrl::{
    feature_bits, FEATURE_LE_2M_PHY, FEATURE_LE_CSA2, FEATURE_LE_DATA_LENGTH_EXTENSION,
};
use wchble::ll::link::X1Snapshot;
#[cfg(feature = "secure")]
use wchble::rf::family::ch583::Ch583DataFlash;
use wchble::rf::family::ch583::{Ch583Radio, LLE_BASE};
use wchble::rf::regs::{self, lle};
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, PhyMode, Radio, Response};
#[cfg(feature = "secure")]
use wchble::storage::bond::{decode_bonds, encode_bonds, PersistedBond, MAX_BONDS, MAX_PAYLOAD};
#[cfg(feature = "secure")]
use wchble::storage::{DualCopyStore, LoadOutcome};
use wchble::time::{ExtendingTicks, InstantUs, TickRate};
use {panic_halt as _, portable_atomic as _};

#[cfg(feature = "secure")]
mod bond;
#[cfg(feature = "secure")]
use wchble_trouble::client_att;
mod host;
#[cfg(feature = "privacy")]
mod privacy;
#[cfg(feature = "secure")]
use wchble_trouble::rng;
use wchble_trouble::time_driver;

#[cfg(feature = "secure")]
type BondStore = DualCopyStore<Ch583DataFlash>;
#[cfg(not(feature = "secure"))]
type BondStore = ();

static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static RESOURCES: StaticCell<BleResources> = StaticCell::new();

#[no_mangle]
#[used]
pub static RUN_SECONDS: u32 = if cfg!(feature = "volatile-peer") {
    30
} else if cfg!(feature = "long-run") {
    360
} else {
    120
};

/// `rpa-fast` rotates the RPA quickly; production privacy keeps 900 s.
const RPA_TIMEOUT_SECS: u32 = if cfg!(feature = "rpa-fast") { 5 } else { 900 };

const STAT_ADV_CRC_ERR: usize = 64;
const TRACE_ROWS: usize = 8;
const TRACE_WORDS: usize = 5;
const SEC_MAGIC: u32 = 0x5332_3538;

#[no_mangle]
static mut STATS: [u32; 65] = [0; 65];
#[no_mangle]
static mut HOST_STATS: [u32; host::HOST_STATS_WORDS] = [0; host::HOST_STATS_WORDS];
#[no_mangle]
static mut TRACE: [u32; TRACE_ROWS * TRACE_WORDS] = [0; TRACE_ROWS * TRACE_WORDS];
#[no_mangle]
static mut SECURE_STATS: [u32; 16] = [0; 16];
#[no_mangle]
static mut SEC_DIAG: [u32; 8] = [0; 8];
#[no_mangle]
static mut PERIPHERAL_ADDRESS: [u32; 2] = [0; 2];

const DIAG_DISCONNECT_REASON: usize = 0;
const DIAG_DISCONNECT_COUNT: usize = 1;
const DIAG_SLOW_POLLS: usize = 2;
const DIAG_SKIPPED_EVENTS: usize = 3;
const DIAG_START_REQ_QUEUED: usize = 4;
const DIAG_START_RSP_QUEUED: usize = 5;
const DIAG_HCI_FAILURE: usize = 6;
const DIAG_BAD_PDU: usize = 7;

#[cfg(feature = "secure")]
const LOCAL_FEATURES: [u8; 8] = feature_bits(&[
    FEATURE_LE_ENCRYPTION,
    FEATURE_LE_DATA_LENGTH_EXTENSION,
    FEATURE_LE_2M_PHY,
    FEATURE_LE_CSA2,
]);

#[cfg(not(feature = "secure"))]
const LOCAL_FEATURES: [u8; 8] = feature_bits(&[
    FEATURE_LE_DATA_LENGTH_EXTENSION,
    FEATURE_LE_2M_PHY,
    FEATURE_LE_CSA2,
]);

macro_rules! words {
    ($array:ident, $get:ident, $put:ident, $inc:ident) => {
        fn $get(i: usize) -> u32 {
            // SAFETY: single-threaded firmware.
            unsafe {
                core::ptr::addr_of!($array)
                    .cast::<u32>()
                    .add(i)
                    .read_volatile()
            }
        }
        fn $put(i: usize, v: u32) {
            // SAFETY: single-threaded firmware.
            unsafe {
                core::ptr::addr_of_mut!($array)
                    .cast::<u32>()
                    .add(i)
                    .write_volatile(v)
            }
        }
        fn $inc(i: usize) {
            $put(i, $get(i).wrapping_add(1));
        }
    };
}

words!(STATS, get, put, inc);
words!(SECURE_STATS, sec_get, sec_put, sec_inc);
words!(SEC_DIAG, diag_get, diag_put, diag_inc);

fn set_peripheral_address(address: &[u8; 6]) {
    let words = [
        u32::from_le_bytes([address[0], address[1], address[2], address[3]]),
        u32::from_le_bytes([address[4], address[5], 0, 0]),
    ];
    // SAFETY: single-threaded firmware.
    unsafe {
        let dst = core::ptr::addr_of_mut!(PERIPHERAL_ADDRESS).cast::<u32>();
        dst.add(0).write_volatile(words[0]);
        dst.add(1).write_volatile(words[1]);
    }
}

fn diag_disconnect(reason: u8) {
    diag_put(DIAG_DISCONNECT_REASON, u32::from(reason));
    diag_inc(DIAG_DISCONNECT_COUNT);
}

fn reg(base: usize, offset: usize) -> u32 {
    unsafe { regs::read(base, offset) }
}
fn reached(now: u32, deadline: u32) -> bool {
    now.wrapping_sub(deadline) as i32 >= 0
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LedState {
    Advertising,
    Connected,
    Fault,
    Complete,
}

struct StatusLed<'d> {
    pin: Output<'d>,
    state: Option<LedState>,
    epoch: u32,
    on: bool,
}

impl<'d> StatusLed<'d> {
    fn new(pin: Output<'d>) -> Self {
        Self {
            pin,
            state: None,
            epoch: 0,
            on: false,
        }
    }

    fn update(&mut self, now: u32, state: LedState) {
        if self.state != Some(state) {
            self.state = Some(state);
            self.epoch = now;
        }
        let elapsed = now.wrapping_sub(self.epoch);
        let on = match state {
            LedState::Advertising => elapsed % 2_000_000 < 100_000,
            LedState::Connected => {
                let phase = elapsed % 1_000_000;
                phase < 80_000 || (200_000..280_000).contains(&phase)
            }
            LedState::Fault => {
                let phase = elapsed % 1_000_000;
                phase < 80_000
                    || (160_000..240_000).contains(&phase)
                    || (320_000..400_000).contains(&phase)
            }
            LedState::Complete => elapsed % 2_000_000 < 500_000,
        };
        if on != self.on {
            self.pin
                .set_level(if on { Level::Low } else { Level::High });
            self.on = on;
        }
    }
}

struct Clock {
    ticks: Cell<ExtendingTicks>,
    rate: TickRate,
}
impl InstantUs for Clock {
    fn now_us(&self) -> u32 {
        // CH58x SysTick is only 32 bits. This polling executor has one clock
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

/// Rolling trace: the first half keeps the earliest rows, the second half
/// keeps the most recent ones.
#[allow(clippy::too_many_arguments)]
fn trace_at(now_us: u32, kind: u32, event: u16, channel: u8, header: u8, len: u8, a: u32, b: u32) {
    let count = get(39) as usize;
    let row = if count < TRACE_ROWS {
        count
    } else {
        TRACE_ROWS / 2 + count % (TRACE_ROWS / 2)
    };
    let words = [
        now_us,
        (kind << 16) | u32::from(event),
        (u32::from(channel) << 16) | (u32::from(header) << 8) | u32::from(len),
        a,
        b,
    ];
    for (i, word) in words.into_iter().enumerate() {
        // SAFETY: single-threaded firmware.
        unsafe {
            core::ptr::addr_of_mut!(TRACE)
                .cast::<u32>()
                .add(row * TRACE_WORDS + i)
                .write_volatile(word)
        }
    }
    put(39, (count + 1) as u32);
    if count >= TRACE_ROWS {
        inc(40);
    }
}

fn fault_park(led: &mut StatusLed<'_>, clock: &Clock) -> ! {
    loop {
        led.update(clock.now_us(), LedState::Fault);
        clock.delay_us(10_000);
    }
}

/// A stop that does not confirm idle may leave DMA running, so park.
fn stop(radio: &mut Ch583Radio, clock: &Clock, led: &mut StatusLed<'_>) {
    if !radio.stop(clock) {
        inc(22);
        put(2, 0xee);
        fault_park(led, clock);
    }
}

struct Stores {
    bonds: BondStore,
    #[cfg(feature = "secure")]
    att: BondStore,
}

struct Extra<'a> {
    clock: &'a Clock,
}

impl LinkExtras for Extra<'_> {
    type Aes = Aes128;

    fn local_features(&self) -> [u8; 8] {
        LOCAL_FEATURES
    }

    fn allows_feature_request(&self) -> bool {
        true
    }

    #[inline(always)]
    fn stat_inc(&mut self, slot: usize) {
        inc(slot);
    }

    #[inline(always)]
    fn stat_put(&mut self, slot: usize, value: u32) {
        put(slot, value);
    }

    #[inline(always)]
    fn stat_get(&self, slot: usize) -> u32 {
        get(slot)
    }

    fn sec_inc(&mut self, slot: usize) {
        sec_inc(slot);
    }

    fn sec_put(&mut self, slot: usize, value: u32) {
        sec_put(slot, value);
    }

    fn trace(
        &mut self,
        now_us: u32,
        kind: u32,
        event: u16,
        channel: u8,
        header: u8,
        len: u8,
        a: u32,
        b: u32,
    ) {
        trace_at(now_us, kind, event, channel, header, len, a, b);
    }

    fn note_bad_pdu(&mut self, header: u8, len: usize) {
        if diag_get(DIAG_BAD_PDU) == 0 {
            diag_put(
                DIAG_BAD_PDU,
                1 | (u32::from(header) << 8) | ((len as u32) << 16),
            );
        }
    }

    fn note_start_req_queued(&mut self) {
        diag_inc(DIAG_START_REQ_QUEUED);
    }

    fn note_start_rsp_queued(&mut self) {
        diag_inc(DIAG_START_RSP_QUEUED);
    }

    fn diag_skipped_event(&mut self) {
        diag_inc(DIAG_SKIPPED_EVENTS);
    }

    fn resolve_peer(&mut self, soft: &mut SoftRunner, info: &mut ConnectionInfo) {
        // A resolved identity is the only case where Peer_RPA is valid, and
        // the resolution runs here, on the idle path, before the Host sees it.
        #[cfg(feature = "privacy")]
        if info.peer_address_type != 0 && wchble::ll::privacy::is_resolvable(info.peer_address) {
            info.peer_rpa = Some(info.peer_address);
            let started = self.clock.now_us();
            info.peer_identity = soft
                .resolve_pending_peer()
                .or_else(|| soft.resolve_peer(info.peer_address, true))
                .or_else(|| bond::resolve_identity(info.peer_address))
                .or_else(|| bond::resolve_identity_boot(info.peer_address));
            privacy::note_resolve(self.clock.now_us().wrapping_sub(started));
        }
        #[cfg(not(feature = "privacy"))]
        let _ = (soft, info);
    }

    fn published_connection(&mut self, soft: &mut SoftRunner) {
        #[cfg(feature = "privacy")]
        privacy::note_connection(soft);
        #[cfg(not(feature = "privacy"))]
        let _ = soft;
    }

    fn publish_x1(&mut self, snapshot: &X1Snapshot) {
        publish_x1(snapshot);
    }

    fn after_close(&mut self, soft: &mut SoftRunner) {
        #[cfg(feature = "privacy")]
        privacy::snapshot(soft);
        #[cfg(not(feature = "privacy"))]
        let _ = soft;
    }

    fn on_disconnect_request(&mut self, reason: u8) {
        diag_disconnect(reason);
    }

    fn pre_iteration(&mut self) {
        time_driver::advance(self.clock.now_us());
    }
}

fn publish_x1(x: &X1Snapshot) {
    use host::{
        x1_put, X1_ADV_CHSEL, X1_ALGORITHM, X1_EVENT_COUNTER, X1_FEATURE_EXCHANGE,
        X1_HOST_FRAGMENTS, X1_HOST_PACKETS_SEGMENTED, X1_INIT_CHSEL, X1_LAST_ERROR,
        X1_LENGTH_REQ_RX, X1_LENGTH_REQ_TX, X1_LENGTH_RSP_RX, X1_LENGTH_RSP_TX, X1_MAGIC,
        X1_MAGIC_INDEX, X1_MAX_RX_PDU, X1_MAX_TX_PDU, X1_RX_OCTETS, X1_RX_OVER_27, X1_RX_PDUS,
        X1_RX_TIME, X1_TX_OCTETS, X1_TX_OVER_27, X1_TX_PDUS, X1_TX_TIME, X1_VERSION,
        X1_VERSION_INDEX,
    };
    x1_put(X1_MAGIC_INDEX, X1_MAGIC);
    x1_put(X1_VERSION_INDEX, X1_VERSION);
    x1_put(X1_ALGORITHM, u32::from(x.algorithm));
    x1_put(X1_EVENT_COUNTER, u32::from(x.event_counter));
    x1_put(X1_ADV_CHSEL, u32::from(x.adv_chsel));
    x1_put(X1_INIT_CHSEL, u32::from(x.init_chsel));
    x1_put(X1_LENGTH_REQ_RX, x.length_req_rx);
    x1_put(X1_LENGTH_RSP_RX, x.length_rsp_rx);
    x1_put(X1_LENGTH_REQ_TX, x.length_req_tx);
    x1_put(X1_LENGTH_RSP_TX, x.length_rsp_tx);
    x1_put(X1_TX_OCTETS, u32::from(x.tx_octets));
    x1_put(X1_RX_OCTETS, u32::from(x.rx_octets));
    x1_put(X1_TX_TIME, u32::from(x.tx_time));
    x1_put(X1_RX_TIME, u32::from(x.rx_time));
    x1_put(X1_MAX_TX_PDU, u32::from(x.max_tx_pdu));
    x1_put(X1_MAX_RX_PDU, u32::from(x.max_rx_pdu));
    x1_put(X1_RX_OVER_27, x.rx_over_27);
    x1_put(X1_TX_OVER_27, x.tx_over_27);
    x1_put(X1_HOST_PACKETS_SEGMENTED, x.host_packets_segmented);
    x1_put(X1_HOST_FRAGMENTS, x.host_fragments);
    x1_put(X1_TX_PDUS, x.tx_pdus);
    x1_put(X1_RX_PDUS, x.rx_pdus);
    x1_put(X1_FEATURE_EXCHANGE, u32::from(x.feature_exchange));
    x1_put(X1_LAST_ERROR, x.last_error);
}

fn host_snapshot(stats: &host::HostStats) {
    for i in 0..host::HOST_STATS_WORDS {
        unsafe {
            core::ptr::addr_of_mut!(HOST_STATS)
                .cast::<u32>()
                .add(i)
                .write_volatile(stats.word(i));
        }
    }
}

#[cfg(feature = "secure")]
fn save_guard_us() -> u32 {
    // CH582/CH583 DataFlash sector erase plus page program takes ~52-55 ms on
    // hardware, so a save inside a connection gap waits for at least 60 ms.
    let observed = bond::value(bond::STAT_MAX_SAVE_US) + 2_000;
    observed.max(60_000)
}

#[cfg(feature = "secure")]
fn record_save_time(clock: &Clock, started: u32) {
    let took = clock.now_us().wrapping_sub(started);
    bond::set(bond::STAT_LAST_SAVE_US, took);
    bond::observe_max(bond::STAT_MAX_SAVE_US, took);
}

#[cfg(feature = "privacy")]
fn persist_irk(store: &mut BondStore, irk: &[u8; 16], bonds: &[PersistedBond]) -> bool {
    let mut payload = [0u8; MAX_PAYLOAD];
    let Ok(len) = encode_bonds(&bond::local_identity(), irk, bonds, &mut payload) else {
        return false;
    };
    for _ in 0..2 {
        bond::bump(bond::STAT_SAVE_ATTEMPTS);
        if store.save(&payload[..len]).is_ok() {
            bond::bump(bond::STAT_SAVE_OK);
            return true;
        }
        bond::bump(bond::STAT_SAVE_FAIL);
    }
    false
}

#[cfg(not(feature = "secure"))]
fn flush_bonds(_: &mut Stores, _: &Clock, _: Option<u32>) {}

#[cfg(feature = "secure")]
fn flush_bonds(stores: &mut Stores, clock: &Clock, deadline: Option<u32>) {
    if cfg!(feature = "volatile-peer") {
        return;
    }
    let store = &mut stores.bonds;
    let att_store = &mut stores.att;
    let signals = bond::signals();
    // A completed WIPE is terminal until the next reset. Every subsequent
    // clear, erase, fault injection, or save is suppressed.
    if signals.wipe_pending_restart.get() {
        return;
    }
    // Corrupt, foreign, or unreadable flash blocks every write for this boot,
    // including the lab control commands and fault injection. This keeps a
    // stale or untrusted record from being resurrected or silently overwritten.
    if signals.writes_blocked.get() {
        if signals.take_pending().is_some() {
            bond::bump(bond::STAT_BLOCKED_SAVES);
        }
        client_att::signals().discard_pending();
        signals.delete.set(false);
        signals.wipe.set(false);
        signals.fault.set(false);
        return;
    }
    if let Some(deadline) = deadline {
        if reached(clock.now_us().wrapping_add(save_guard_us()), deadline) {
            bond::bump(bond::STAT_DEFERRED);
            return;
        }
    }
    if signals.wipe.take() {
        signals.discard_pending();
        let started = clock.now_us();
        bond::bump(bond::STAT_CLEAR_REQUESTS);
        match store.erase_all() {
            Ok(()) => {
                bond::bump(bond::STAT_CLEAR_OK);
                signals.wipe_succeeded();
                signals.wipe_pending_restart.set(true);
                bond::set_local_irk(&[0; 16]);
                #[cfg(feature = "privacy")]
                privacy::set_flag(privacy::FLAG_WIPE_PENDING);
            }
            Err(_) => {
                bond::bump(bond::STAT_CLEAR_FAIL);
                bond::set(bond::STAT_LAST_ERROR, 1);
                if !signals.retry_wipe() {
                    bond::set(bond::STAT_LAST_ERROR, 7);
                }
            }
        }
        let _ = att_store.erase_all();
        record_save_time(clock, started);
        return;
    }
    if signals.delete.take() {
        signals.discard_pending();
        let started = clock.now_us();
        bond::bump(bond::STAT_CLEAR_REQUESTS);
        match store.clear() {
            Ok(()) => {
                bond::bump(bond::STAT_CLEAR_OK);
                signals.delete_succeeded();
            }
            Err(_) => {
                bond::bump(bond::STAT_CLEAR_FAIL);
                bond::set(bond::STAT_LAST_ERROR, 1);
                if !signals.retry_delete() {
                    bond::set(bond::STAT_LAST_ERROR, 7);
                }
            }
        }
        let _ = att_store.clear();
        record_save_time(clock, started);
        return;
    }
    if signals.fault.take() {
        #[cfg(feature = "bond-fault")]
        {
            let mut payload = [0u8; MAX_PAYLOAD];
            let started = clock.now_us();
            match store.load(&mut payload) {
                Ok(Some(len)) => match store.save_with_fault(&payload[..len], len / 2) {
                    Err(wchble::storage::StoreError::Injected) => {
                        bond::bump(bond::STAT_FAULT_INJECTED)
                    }
                    _ => bond::bump(bond::STAT_SAVE_FAIL),
                },
                _ => bond::bump(bond::STAT_SAVE_FAIL),
            }
            record_save_time(clock, started);
        }
        #[cfg(not(feature = "bond-fault"))]
        bond::bump(bond::STAT_SAVE_FAIL);
        return;
    }
    if let Some(snapshot) = signals.take_pending() {
        let mut records = [PersistedBond::empty(); MAX_BONDS];
        let mut count = 0usize;
        for entry in &snapshot {
            if count == MAX_BONDS {
                break;
            }
            records[count] = bond::from_bond(entry);
            count += 1;
        }
        let mut payload = [0u8; MAX_PAYLOAD];
        let len = match encode_bonds(
            &bond::local_identity(),
            &bond::local_irk(),
            &records[..count],
            &mut payload,
        ) {
            Ok(len) => len,
            Err(_) => {
                bond::bump(bond::STAT_SAVE_FAIL);
                bond::set(bond::STAT_LAST_ERROR, 2);
                return;
            }
        };
        bond::bump(bond::STAT_SAVE_ATTEMPTS);
        let started = clock.now_us();
        match store.save(&payload[..len]) {
            Ok(()) => {
                bond::bump(bond::STAT_SAVE_OK);
                signals.save_succeeded();
                if deadline.is_none() {
                    bond::bump(bond::STAT_SAVE_ON_DISCONNECT);
                }
            }
            Err(_) => {
                bond::bump(bond::STAT_SAVE_FAIL);
                bond::set(bond::STAT_LAST_ERROR, 3);
                if !signals.retry_pending(snapshot) {
                    bond::set(bond::STAT_LAST_ERROR, 7);
                }
            }
        }
        record_save_time(clock, started);
        return;
    }
    if let Some(att_snapshot) = client_att::signals().take_pending() {
        let mut records = [client_att::ClientAttRecord::empty(); client_att::MAX_CLIENT_ATT];
        let mut count = 0usize;
        for record in &att_snapshot {
            if count == client_att::MAX_CLIENT_ATT {
                break;
            }
            records[count] = *record;
            count += 1;
        }
        let mut payload = [0u8; client_att::MAX_PAYLOAD];
        if let Ok(len) =
            client_att::encode_client_att(&bond::local_identity(), &records[..count], &mut payload)
        {
            client_att::bump(client_att::STAT_SAVE_ATTEMPTS);
            match att_store.save(&payload[..len]) {
                Ok(()) => client_att::bump(client_att::STAT_SAVE_OK),
                Err(_) => client_att::bump(client_att::STAT_SAVE_FAIL),
            }
        } else {
            client_att::bump(client_att::STAT_SAVE_FAIL);
        }
    }
}

#[inline(never)]
fn poll_host<F: Future>(future: Pin<&mut F>) -> bool {
    let mut cx = Context::from_waker(Waker::noop());
    future.poll(&mut cx).is_ready()
}

// Keep HCI dispatch temporaries off the stack during a Host poll.
#[inline(never)]
fn pump_controller(soft: &mut SoftRunner) {
    soft.pump_once();
}

fn idle<F: Future>(
    soft: &mut SoftRunner,
    mut future: Pin<&mut F>,
    stats: &host::HostStats,
    clock: &Clock,
    until: u32,
) {
    for _ in 0..4 {
        time_driver::advance(clock.now_us());
        let before = clock.now_us();
        if reached(before.wrapping_add(2_000), until) {
            break;
        }
        pump_controller(soft);
        if let Some(failure) = soft.last_command_failure() {
            diag_put(DIAG_HCI_FAILURE, failure);
        }
        if poll_host(future.as_mut()) {
            inc(63);
        }
        let took = clock.now_us().wrapping_sub(before);
        // Pairing-window polls may hold LESC P-256; boot polls with no live
        // link cannot starve a connection, so they are not measured.
        #[cfg(feature = "secure")]
        let pairing = matches!(
            stats.word(host::STAT_SECURITY),
            host::SECURITY_REQUESTED | host::SECURITY_PAIRED
        );
        #[cfg(not(feature = "secure"))]
        let pairing = false;
        if soft.any_link_connected() {
            let slot = if pairing { 60 } else { 61 };
            if took > get(slot) {
                put(slot, took);
            }
        }
        if took > 100_000 {
            diag_inc(DIAG_SLOW_POLLS);
        }
        if reached(clock.now_us(), until) {
            inc(62);
            break;
        }
    }
    host_snapshot(stats);
}

struct HidIdle<'a, 'b, F: Future> {
    app: Pin<&'a mut F>,
    app_stats: &'a host::HostStats,
    clock: &'a Clock,
    stores: &'a mut Stores,
    led: &'a mut StatusLed<'b>,
    led_state: LedState,
    chsel: bool,
}

impl<F: Future> IdleHook for HidIdle<'_, '_, F> {
    fn on_idle(&mut self, soft: &mut SoftRunner, until_us: u32, deadline_us: Option<u32>) {
        self.led.update(self.clock.now_us(), self.led_state);
        if let Some(deadline) = deadline_us {
            flush_bonds(self.stores, self.clock, Some(deadline));
        }
        idle(
            soft,
            self.app.as_mut(),
            self.app_stats,
            self.clock,
            until_us,
        );
    }

    fn on_adv_tick(&mut self, soft: &mut SoftRunner) {
        flush_bonds(self.stores, self.clock, None);
        #[cfg(feature = "privacy")]
        bond::signals().rl_ready.set(
            bond::rl_expected()
                .iter()
                .all(|&(kind, address, irk)| soft.privacy_has_peer(kind, address, &irk)),
        );
        #[cfg(not(feature = "privacy"))]
        let _ = soft;
    }

    fn after_close(&mut self, _soft: &mut SoftRunner) {
        flush_bonds(self.stores, self.clock, None);
    }

    fn on_event(&mut self, event: PeripheralEvent) {
        let now = self.clock.now_us();
        match event {
            PeripheralEvent::State(PeripheralState::Advertising) => {
                put(2, 2);
                self.led_state = LedState::Advertising;
                self.led.update(now, self.led_state);
            }
            PeripheralEvent::State(PeripheralState::Connected) => {
                put(2, 3);
                put(37, 0);
                self.led_state = LedState::Connected;
                self.led.update(now, self.led_state);
            }
            PeripheralEvent::State(PeripheralState::Stopped) => {}
            PeripheralEvent::RadioReset => put(2, 2),
            PeripheralEvent::DisconnectRequest(reason) => diag_disconnect(reason),
            PeripheralEvent::AdvTxAttempt => inc(3),
            PeripheralEvent::AdvTxOk => inc(4),
            PeripheralEvent::AdvTxErr => inc(5),
            PeripheralEvent::AdvRxCrcErr {
                channel,
                header,
                air_len,
                end_us,
            } => {
                inc(STAT_ADV_CRC_ERR);
                trace_at(now, 10, 0, channel, header, air_len, end_us, 0);
            }
            PeripheralEvent::AdvRxIgnored => inc(9),
            PeripheralEvent::ScanReqAllowed => inc(10),
            PeripheralEvent::ScanRspSent(Response::Completed) => inc(11),
            PeripheralEvent::ScanRspSent(Response::Unconfirmed) => inc(62),
            PeripheralEvent::ScanRspLate => inc(12),
            PeripheralEvent::ScanRspErr => inc(5),
            PeripheralEvent::ConnectIndSeen => inc(13),
            PeripheralEvent::ConnectRejected { admit_us } => {
                #[cfg(feature = "privacy")]
                privacy::note_admit(admit_us);
                #[cfg(not(feature = "privacy"))]
                let _ = admit_us;
            }
            PeripheralEvent::ConnectAdmitted {
                channel,
                header,
                len,
                params,
                end_us,
                admit_us,
            } => {
                #[cfg(feature = "privacy")]
                privacy::note_admit(admit_us);
                #[cfg(not(feature = "privacy"))]
                let _ = admit_us;
                inc(14);
                put(45, u32::from(params.interval));
                put(46, u32::from(params.hop));
                put(
                    47,
                    u32::from_le_bytes(params.channel_map[..4].try_into().unwrap()),
                );
                put(48, u32::from(params.channel_map[4]));
                let conn = PeripheralConnection::new(params, end_us, self.chsel);
                put(49, conn.event_start_us());
                put(50, u32::from(params.win_size) * 1250);
                put(53, u32::from(conn.channel()));
                trace_at(now, 1, 0, channel, header, len, params.access_addr, end_us);
            }
            PeripheralEvent::ConnectParseErr {
                channel,
                header,
                len,
                err,
                end_us,
            } => {
                inc(9);
                trace_at(now, 2, 0, channel, header, len, err as u32, end_us);
            }
            PeripheralEvent::BuildScanRspFailed => {
                inc(63);
                put(2, 0xe3);
            }
            PeripheralEvent::RadioFault => {
                inc(22);
                put(2, 0xee);
            }
        }
    }
}

/// Seed the controller DRBG from ADC temperature noise and give the Host a
/// second stream drawn from it. Refuses a stuck converter.
#[cfg(feature = "secure")]
#[inline(never)]
fn seed_entropy(adc_peri: hal::Peri<'_, hal::peripherals::ADC>, soft: &mut SoftRunner) -> bool {
    use wchble::rand::EntropyPool;
    let mut pool = EntropyPool::new();
    let mut adc = hal::adc::Adc::new(adc_peri, hal::adc::Config::default());
    let mut temperature = adc.enable_temperature();
    let mut values = [0u32; 32];
    let mut distinct = 0usize;
    let mut count = 0u32;
    let mut min = u32::MAX;
    let mut max = 0u32;
    for _ in 0..128 {
        if let Ok(value) = adc.blocking_read(&mut temperature) {
            let value = u32::from(value);
            pool.add_sample(value);
            pool.add_sample(hal::pac::SYSTICK.cntl().read().cntl());
            count += 1;
            min = min.min(value);
            max = max.max(value);
            if !values[..distinct].contains(&value) && distinct < values.len() {
                values[distinct] = value;
                distinct += 1;
            }
        }
    }
    let entropy_ok = count >= 64 && max.wrapping_sub(min) >= 2 && distinct >= 4;
    if !entropy_ok {
        return false;
    }
    let seed = pool.seed();
    let _ = soft.set_entropy_seed(&seed);
    // Advance the controller stream, then seed the Host from fresh output.
    let mut host_seed = [0u8; 32];
    soft.fill_random(&mut host_seed);
    rng::seed(&host_seed);
    sec_put(
        1,
        1 | (1 << 8) | (u32::from(rng::seeded()) << 9) | (u32::from(soft.entropy_seeded()) << 10),
    );
    true
}

/// Load persisted bonds and, under `privacy`, the local IRK.
#[cfg(feature = "secure")]
#[inline(never)]
fn load_stores(
    store: &mut BondStore,
    att_store: &mut BondStore,
    clock: &Clock,
) -> Option<[u8; 16]> {
    #[allow(unused_mut, unused_variables)]
    let mut privacy_irk: Option<[u8; 16]> = None;
    bond::set(0, bond::BOND_MAGIC);
    bond::set(1, 1);
    client_att::set(client_att::STAT_MAGIC, client_att::CATT_MAGIC);
    client_att::set(client_att::STAT_VERSION, client_att::CATT_VERSION);
    let mut boot_bonds = [PersistedBond::empty(); MAX_BONDS];
    let mut local_irk = [0u8; 16];
    let mut payload = [0u8; MAX_PAYLOAD];
    let read_started = clock.now_us();
    match store.load_checked(&mut payload) {
        Ok(LoadOutcome::Record(len)) => {
            match decode_bonds(&payload[..len], &bond::local_identity(), &mut boot_bonds) {
                Ok(Some(decoded)) => {
                    local_irk = decoded.local_irk;
                    bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_VALID);
                    bond::set(bond::STAT_RECORDS_LOADED, decoded.bonds.len() as u32);
                    bond::set(
                        bond::STAT_WINNER_SLOT,
                        store.active_slot().unwrap_or(0) as u32,
                    );
                    bond::set(bond::STAT_WINNER_SEQ, store.seq());
                    bond::set_boot_bonds(decoded.bonds);
                }
                Ok(None) => {
                    bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_FOREIGN);
                    bond::bump(bond::STAT_IDENTITY_MISMATCH);
                }
                Err(_) => bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_CORRUPT),
            }
        }
        Ok(LoadOutcome::Empty) => bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_NONE),
        Ok(LoadOutcome::Untrusted) => {
            bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_CORRUPT);
        }
        Err(_) => {
            bond::set(bond::STAT_LOAD_RESULT, bond::LOAD_IO);
            bond::set(bond::STAT_LAST_ERROR, 4);
        }
    }
    bond::set(
        bond::STAT_BOOT_READ_US,
        clock.now_us().wrapping_sub(read_started),
    );
    let load = bond::value(bond::STAT_LOAD_RESULT);
    if matches!(
        load,
        bond::LOAD_IO | bond::LOAD_CORRUPT | bond::LOAD_FOREIGN
    ) {
        // Fail closed for the whole boot. No clear, erase, fault injection, or
        // save is allowed until an explicit reboot after recovery.
        bond::signals().writes_blocked.set(true);
        #[cfg(feature = "privacy")]
        privacy::set_flag(privacy::FLAG_WRITES_BLOCKED);
        bond::set_local_irk(&[0; 16]);
        return None;
    }

    bond::set_rl_expected(bond::boot_bonds());
    #[cfg(feature = "privacy")]
    {
        let records = bond::value(bond::STAT_RECORDS_LOADED);
        if load == bond::LOAD_VALID && local_irk != [0; 16] {
            // Same identity key across the reboot.
        } else {
            if load == bond::LOAD_VALID && records > 0 {
                privacy::set_flag(privacy::FLAG_IRK_MISSING);
            }
            let mut fresh = [0u8; 16];
            rng::fill(&mut fresh);
            local_irk = fresh;
            if !persist_irk(store, &local_irk, bond::boot_bonds()) {
                privacy::set_flag(privacy::FLAG_IRK_UNPERSISTED);
                local_irk = [0; 16];
                bond::set(bond::STAT_LAST_ERROR, 6);
            }
        }
        if local_irk != [0; 16] {
            privacy_irk = Some(local_irk);
        }
    }
    #[cfg(not(feature = "privacy"))]
    let _ = local_irk;
    bond::set_local_irk(&local_irk);

    let mut boot_att = [client_att::ClientAttRecord::empty(); client_att::MAX_CLIENT_ATT];
    let mut att_payload = [0u8; client_att::MAX_PAYLOAD];
    match att_store.load(&mut att_payload) {
        Ok(Some(len)) => match client_att::decode_client_att(
            &att_payload[..len],
            &bond::local_identity(),
            &mut boot_att,
        ) {
            Ok(Some(count)) => {
                client_att::set(client_att::STAT_LOAD_RESULT, client_att::LOAD_VALID);
                client_att::set(client_att::STAT_RECORDS_LOADED, count as u32);
                client_att::set_boot_records(&boot_att[..count]);
            }
            Ok(None) => {
                client_att::set(client_att::STAT_LOAD_RESULT, client_att::LOAD_FOREIGN);
                client_att::bump(client_att::STAT_IDENTITY_MISMATCH);
            }
            Err(_) => client_att::set(client_att::STAT_LOAD_RESULT, client_att::LOAD_CORRUPT),
        },
        Ok(None) => client_att::set(client_att::STAT_LOAD_RESULT, client_att::LOAD_NONE),
        Err(_) => {
            client_att::set(client_att::STAT_LOAD_RESULT, client_att::LOAD_IO);
            client_att::set(client_att::STAT_LAST_ERROR, 5);
        }
    }

    privacy_irk
}

#[entry]
fn main() -> ! {
    // Leave a stack watermark for SWD inspection after the finite run. The
    // linker leaves this interval unused and the loop never touches this frame.
    unsafe {
        core::arch::asm!(
            "la {ptr}, _ebss",
            "addi {ptr}, {ptr}, 3",
            "andi {ptr}, {ptr}, -4",
            "li {mark}, 0x5aa55aa5",
            "2:",
            "bgeu {ptr}, sp, 3f",
            "sw {mark}, 0({ptr})",
            "addi {ptr}, {ptr}, 4",
            "j 2b",
            "3:",
            ptr = out(reg) _,
            mark = out(reg) _,
            options(nostack),
        );
    }
    let p = hal::init(rcc::Config::hse_nearest(Hertz(60_000_000)).into());
    let mut led = StatusLed::new(Output::new(p.PB4, Level::High, Speed::Low));
    // HSE/PLL nominal is more accurate than the RC-referenced delay estimate.
    let hz = hal::rcc::clocks().sysclk.0;
    let clock = Clock {
        ticks: Cell::new(ExtendingTicks::new(hal::pac::SYSTICK.cntl().read().cntl())),
        rate: TickRate::new(hz).unwrap(),
    };
    put(0, 0x5335_3832);
    put(1, 1);
    put(2, 1);
    put(35, hz);
    sec_put(0, SEC_MAGIC);
    sec_put(1, 1);
    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let resources = BleResources::init_in_place(RESOURCES.uninit());
    let mut radio = new_radio_with_dma(&mut scratch.0).unwrap();
    if radio.init(&clock).is_err() {
        put(2, 0xe1);
        fault_park(&mut led, &clock);
    }
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    stop(&mut radio, &clock, &mut led);
    clock.delay_us(500_000);
    let (controller, mut runner) = peripheral(resources);
    #[cfg(feature = "secure")]
    if !seed_entropy(p.ADC, runner.soft_mut()) {
        put(2, 0xe2);
        fault_park(&mut led, &clock);
    }
    runner.soft_mut().set_le_features(LOCAL_FEATURES);
    runner.soft_mut().ll.adv.chsel = true;
    #[cfg(feature = "secure")]
    let mut stores = Stores {
        bonds: DualCopyStore::new(Ch583DataFlash, Ch583DataFlash::BOND_SLOTS),
        att: DualCopyStore::new(Ch583DataFlash, Ch583DataFlash::CLIENT_ATT_SLOTS),
    };
    #[cfg(not(feature = "secure"))]
    let mut stores = Stores { bonds: () };
    #[cfg(feature = "secure")]
    let privacy_irk = if cfg!(feature = "volatile-peer") {
        None
    } else {
        load_stores(&mut stores.bonds, &mut stores.att, &clock)
    };
    #[cfg(not(feature = "secure"))]
    let privacy_irk = None;
    let stack = host::init(
        controller,
        host::RANDOM_ADDRESS,
        privacy_irk,
        RPA_TIMEOUT_SECS,
    );
    set_peripheral_address(&host::RANDOM_ADDRESS);
    run_radio(
        &mut radio,
        &clock,
        &mut led,
        &mut stores,
        &mut runner,
        &stack,
    )
}

#[inline(never)]
fn run_radio(
    radio: &mut Ch583Radio,
    clock: &Clock,
    led: &mut StatusLed<'_>,
    stores: &mut Stores,
    runner: &mut PeripheralRunner<'_>,
    stack: &host::HostStack,
) -> ! {
    let app_stats = host::HostStats::new();
    #[cfg(not(feature = "volatile-peer"))]
    let mut app = core::pin::pin!(host::run(stack, &app_stats));

    // Keep synchronous ECDH off the GATT application poll frame.
    #[cfg(feature = "volatile-peer")]
    let (mut rx, mut control, mut tx) = stack.runner().split();
    #[cfg(feature = "volatile-peer")]
    let mut tx = core::pin::pin!(tx.run());
    #[cfg(feature = "volatile-peer")]
    let mut rx = core::pin::pin!(rx.run());
    #[cfg(feature = "volatile-peer")]
    let mut control = core::pin::pin!(control.run());
    #[cfg(feature = "volatile-peer")]
    let mut service = core::pin::pin!(host::run(stack, &app_stats));
    #[cfg(feature = "volatile-peer")]
    let mut app = core::pin::pin!(core::future::poll_fn(|_| {
        if poll_host(tx.as_mut())
            || poll_host(rx.as_mut())
            || poll_host(control.as_mut())
            || poll_host(service.as_mut())
        {
            core::task::Poll::Ready(())
        } else {
            core::task::Poll::Pending
        }
    }));
    let budget = *core::hint::black_box(&RUN_SECONDS) * 1_000_000;
    let started = clock.now_us();
    put(2, 2);
    let chsel = runner.soft().ll.adv.chsel;
    let mut extras = Extra { clock };
    let outcome = {
        let mut idle_hook = HidIdle {
            app: app.as_mut(),
            app_stats: &app_stats,
            clock,
            stores,
            led,
            led_state: LedState::Advertising,
            chsel,
        };
        // SAFETY: `radio.stop` confirms idle before DMA storage is reused; on
        // `RadioFault` the firmware parks without reusing the buffers.
        unsafe {
            runner.run(
                radio,
                clock,
                &mut idle_hook,
                &mut extras,
                PeripheralConfig::new(LOCAL_FEATURES).with_duration_us(budget),
            )
        }
    };
    if outcome == PeripheralOutcome::RadioFault {
        fault_park(led, clock);
    }
    flush_bonds(stores, clock, None);
    host_snapshot(&app_stats);
    #[cfg(feature = "privacy")]
    privacy::publish(runner.soft());
    put(32, clock.now_us().wrapping_sub(started));
    put(33, reg(LLE_BASE, lle::CMD));
    put(34, reg(LLE_BASE, lle::MODE));
    put(2, 9);
    loop {
        led.update(clock.now_us(), LedState::Complete);
        clock.delay_us(10_000);
    }
}
