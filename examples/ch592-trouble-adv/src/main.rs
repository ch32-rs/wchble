//! CH592 legacy advertising and GATT through SoftRunner and Trouble Host.
//!
//! The Host owns advertising through HCI. PeripheralRunner sends ADV_IND,
//! listens for CONNECT_IND and runs the shared link and termination engine.

#![no_std]
#![no_main]

#[cfg(feature = "stop-sweep")]
mod sweep;

use ch5xx_hal as hal;
use ch5xx_hal::rcc;
use core::{cell::Cell, future::Future, pin::Pin};
use embassy_futures::join::join;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Timer};
use portable_atomic::{AtomicU32, Ordering};
use qingke_rt::entry;
use static_cell::StaticCell;
use trouble_host::advertise::{AdvFilterPolicy, Advertisement, AdvertisementParameters};
use trouble_host::att::{AttClient, AttReq};
use trouble_host::prelude::*;
use wchble::crypto::Aes128;
use wchble::hci::link::LinkExtras;
use wchble::hci::{
    peripheral, pump_and_poll, BleResources, IdleHook, PeripheralConfig, PeripheralEvent,
    PeripheralOutcome, SoftRunner,
};
use wchble::ll::ctrl::{
    feature_bits, FEATURE_LE_2M_PHY, FEATURE_LE_CSA2, FEATURE_LE_DATA_LENGTH_EXTENSION,
};
use wchble::ll::link::X1Snapshot;
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, Radio};
use wchble::time::{ExtendingTicks, InstantUs, TickRate};
use wchble_trouble::time_driver;

#[cfg(any(
    all(feature = "short-run", feature = "long-run"),
    all(feature = "short-run", feature = "long-run-1800"),
    all(feature = "long-run", feature = "long-run-1800"),
))]
compile_error!("enable at most one of `short-run`, `long-run`, `long-run-1800`");

#[no_mangle]
#[used]
pub static RUN_SECONDS: u32 = if cfg!(feature = "long-run-1800") {
    // Optional 30 s allowance for discovery, GATT setup and clean shutdown.
    if cfg!(feature = "hold-1800") {
        1830
    } else {
        1800
    }
} else if cfg!(feature = "long-run") {
    360
} else if cfg!(feature = "short-run") {
    30
} else {
    120
};

const LOCAL_FEATURES: [u8; 8] = feature_bits(&[
    FEATURE_LE_DATA_LENGTH_EXTENSION,
    FEATURE_LE_2M_PHY,
    FEATURE_LE_CSA2,
]);

/// Example random-static address in little-endian order.
const RAND_ADDR: [u8; 6] = [0x92, 0x00, 0x00, 0xEE, 0xFF, 0xC2];

type BleStack = Stack<'static, wchble::hci::SoftController, DefaultPacketPool>;

static BLE: StaticCell<BleResources> = StaticCell::new();
static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static RESOURCES: StaticCell<HostResources<DefaultPacketPool, 1, 1>> = StaticCell::new();
static STACK: StaticCell<BleStack> = StaticCell::new();
/// Built from `main` into BSS. The CH585 client looks for this service.
type GattServer = AttributeServer<'static, NoopRawMutex, DefaultPacketPool, 12, 1>;
#[cfg(feature = "dle")]
type Value = [u8; 244];
#[cfg(feature = "dle")]
const INITIAL: Value = [0; 244];
#[cfg(not(feature = "dle"))]
type Value = u32;
#[cfg(not(feature = "dle"))]
const INITIAL: Value = 0x2a;
const SIZE: usize = core::mem::size_of::<Value>();
// This characteristic requires replacement of the entire value.
const INCOMPLETE_VALUE: AttErrorCode = AttErrorCode::new(0x80);
static GATT_STORAGE: StaticCell<[u8; SIZE]> = StaticCell::new();
static GATT_SERVER: StaticCell<GattServer> = StaticCell::new();
static GATT_VALUE: StaticCell<Characteristic<Value>> = StaticCell::new();
static GAP_NAME: [u8; 10] = *b"ch592-host";
static GAP_APPEARANCE: [u8; 2] = [0, 0];
/// 128-bit service the local CH585 central discovers.
const SERVICE_BYTES: [u8; 16] = 0x00001000_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes();
const SERVICE_UUID: Uuid = Uuid::new_long(SERVICE_BYTES);
const VALUE_UUID: Uuid = Uuid::new_long(0x00001001_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
/// GATT counters: 0 reads, 1 writes, 2 notifies, 3 other ATT, 4 last write
/// (length for dle), 5 disconnects, 6 errors, 7 last four disconnect reasons.
#[no_mangle]
#[used]
pub static GATTSTATS: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

fn gatt_add(slot: usize) {
    if let Some(s) = GATTSTATS.get(slot) {
        s.fetch_add(1, Ordering::Relaxed);
    }
}

fn gatt_stat(slot: usize, value: u32) {
    if let Some(s) = GATTSTATS.get(slot) {
        s.store(value, Ordering::Relaxed);
    }
}

// Read once after the finite run parks at stage 3.
// Preserve the original Host accept and advertising counter offsets.
// 0 stage, 4/5 ADV TX OK/error, 7 HCI failure, 16 Host state, 17..22 panic,
// 40..44 scan requests allowed, responses completed/unconfirmed/late/failed.
// 31 disconnect request, 32/33 CONNECT_IND seen/admitted,
// 52 interval, 58 timeout, 64 Host accepts, 65 skipped events, 66 CSA,
// 67/68 TX/RX PHY, 69/70 negotiated octets, 71/72 peak lengths, 73 elapsed us.
#[no_mangle]
#[used]
pub static P5STATS: [AtomicU32; 74] = [const { AtomicU32::new(0) }; 74];

fn stat(slot: usize, value: u32) {
    P5STATS[slot].store(value, Ordering::Relaxed);
}

fn stat_add(slot: usize) {
    P5STATS[slot].fetch_add(1, Ordering::Relaxed);
}

/// Shared link engine counters, indexed by wchble::ll::link.
#[no_mangle]
static LINKSTATS: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];

struct Extras;

impl LinkExtras for Extras {
    type Aes = Aes128;

    fn local_features(&self) -> [u8; 8] {
        LOCAL_FEATURES
    }

    fn stat_inc(&mut self, slot: usize) {
        #[cfg(feature = "radio-audit")]
        if slot == 62 && self.stat_get(slot) == 0 {
            // First unconfirmed response, before any later event overwrites
            // these slots. Match to a timeout only when no stale bit was seen.
            stat(48, self.stat_get(51)); // event
            stat(49, self.stat_get(52)); // channel
            stat(50, self.stat_get(57)); // elapsed since RX end
            stat(51, P5STATS[33].load(Ordering::Relaxed)); // admission number
        }
        if let Some(s) = LINKSTATS.get(slot) {
            s.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn stat_put(&mut self, slot: usize, value: u32) {
        if let Some(s) = LINKSTATS.get(slot) {
            s.store(value, Ordering::Relaxed);
        }
    }
    fn stat_get(&self, slot: usize) -> u32 {
        LINKSTATS.get(slot).map_or(0, |s| s.load(Ordering::Relaxed))
    }

    fn diag_skipped_event(&mut self) {
        stat_add(65);
    }

    fn publish_x1(&mut self, x: &X1Snapshot) {
        stat(66, u32::from(x.algorithm));
        stat(67, u32::from(x.phy_tx));
        stat(68, u32::from(x.phy_rx));
        stat(69, u32::from(x.tx_octets));
        stat(70, u32::from(x.rx_octets));
        stat(71, u32::from(x.max_tx_pdu));
        stat(72, u32::from(x.max_rx_pdu));
    }

    fn on_disconnect_request(&mut self, reason: u8) {
        stat(31, u32::from(reason));
    }
}

extern "C" {
    static _ebss: u8;
}

struct Clock {
    ticks: Cell<ExtendingTicks>,
    rate: TickRate,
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

struct HostIdle<'a, F> {
    app: Pin<&'a mut F>,
    clock: &'a Clock,
}

impl<F: Future> IdleHook for HostIdle<'_, F> {
    fn on_idle(&mut self, soft: &mut SoftRunner, until: u32, _deadline: Option<u32>) {
        time_driver::advance(self.clock.now_us());
        pump_and_poll(soft, self.app.as_mut(), self.clock, until, 2_000, 4);
        if let Some(error) = soft.last_command_failure() {
            stat(7, error);
        }
    }
    fn on_event(&mut self, event: PeripheralEvent) {
        match event {
            PeripheralEvent::AdvTxOk => stat_add(4),
            PeripheralEvent::AdvTxErr => stat_add(5),
            PeripheralEvent::ScanReqAllowed => stat_add(40),
            PeripheralEvent::ScanRspSent(wchble::rf::Response::Completed) => stat_add(41),
            PeripheralEvent::ScanRspSent(wchble::rf::Response::Unconfirmed) => stat_add(42),
            PeripheralEvent::ScanRspLate => stat_add(43),
            PeripheralEvent::ScanRspErr => stat_add(44),
            PeripheralEvent::ConnectIndSeen => stat_add(32),
            PeripheralEvent::ConnectAdmitted { params, .. } => {
                stat_add(33);
                stat(52, u32::from(params.interval));
                stat(58, u32::from(params.timeout));
            }
            _ => {}
        }
    }
}

async fn advertise_task(
    stack: &'static BleStack,
    server: &'static GattServer,
    value: &'static Characteristic<Value>,
) -> ! {
    let mut peripheral = stack.peripheral();
    let adv_data = [
        0x02, 0x01, 0x06, // Flags: LE General Discoverable + BR/EDR Not Supported
        0x0b, 0x09, b'c', b'h', b'5', b'9', b'2', b'-', b'h', b'o', b's', b't',
    ];

    let mut params = AdvertisementParameters::default();
    params.interval_min = Duration::from_millis(100);
    params.interval_max = Duration::from_millis(100);
    params.own_addr_kind = Some(AddrKind::RANDOM);
    let mut scan_data = [0; 2 + SERVICE_BYTES.len()];
    let scan_data: &[u8] = if cfg!(feature = "scan-rsp") {
        params.filter_policy = AdvFilterPolicy::Unfiltered;
        scan_data[0] = (1 + SERVICE_BYTES.len()) as u8;
        scan_data[1] = 0x07; // Complete list of 128-bit service UUIDs.
        scan_data[2..].copy_from_slice(&SERVICE_BYTES);
        &scan_data
    } else {
        params.filter_policy = AdvFilterPolicy::FilterScan;
        &[]
    };

    loop {
        match peripheral
            .advertise(
                &params,
                Advertisement::ConnectableScannableUndirected {
                    adv_data: &adv_data,
                    scan_data,
                },
            )
            .await
        {
            Ok(advertiser) => {
                stat(16, 2);
                match advertiser.accept().await {
                    Ok(connection) => {
                        stat_add(64);
                        stat(16, 3);
                        let Ok(gatt) = connection.with_attribute_server(server) else {
                            gatt_add(6);
                            stat(16, 5);
                            Timer::after(Duration::from_millis(100)).await;
                            continue;
                        };
                        #[cfg(not(feature = "phy-peer"))]
                        if gatt.raw().set_phy(stack, PhyKind::Le2M).await.is_err() {
                            gatt_add(6);
                        }
                        loop {
                            match gatt.next().await {
                                GattConnectionEvent::Disconnected { reason } => {
                                    let history = GATTSTATS[7].load(Ordering::Relaxed);
                                    gatt_stat(7, (history << 8) | u32::from(reason.into_inner()));
                                    gatt_add(5);
                                    break;
                                }
                                GattConnectionEvent::Gatt { event } => {
                                    let mut pending_read = false;
                                    let mut pending_write = None;
                                    let response = match event {
                                        GattEvent::Read(read) if read.handle() == value.handle => {
                                            pending_read = true;
                                            read.accept()
                                        }
                                        GattEvent::Write(write)
                                            if write.handle() == value.handle =>
                                        {
                                            match write.payload().incoming() {
                                                // This characteristic advertises Write only.
                                                // Dropping the event would commit it, and
                                                // reject() would answer a command.
                                                AttClient::Command(_) => write.accept_unprocessed(),
                                                AttClient::Request(AttReq::Write {
                                                    data, ..
                                                }) => {
                                                    if data.len() > SIZE {
                                                        write.reject(AttErrorCode::INVALID_ATTRIBUTE_VALUE_LENGTH)
                                                    } else if data.len() < SIZE {
                                                        write.reject(INCOMPLETE_VALUE)
                                                    } else {
                                                        pending_write = write.value(value).ok();
                                                        write.accept()
                                                    }
                                                }
                                                _ => write
                                                    .reject(AttErrorCode::REQUEST_NOT_SUPPORTED),
                                            }
                                        }
                                        other => other.accept(),
                                    };
                                    match response {
                                        Ok(reply) => {
                                            reply.send().await;
                                            if pending_read {
                                                gatt_add(0);
                                            } else if let Some(v) = pending_write {
                                                gatt_add(1);
                                                #[cfg(not(feature = "dle"))]
                                                gatt_stat(4, v);
                                                #[cfg(feature = "dle")]
                                                gatt_stat(4, v.len() as u32);
                                                if value.should_notify(&gatt) {
                                                    match value.notify(&gatt, &v, false).await {
                                                        Ok(()) => gatt_add(2),
                                                        Err(_) => gatt_add(6),
                                                    }
                                                }
                                            } else {
                                                gatt_add(3);
                                            }
                                        }
                                        Err(_) => {
                                            gatt_add(3);
                                            gatt_add(6);
                                            break;
                                        }
                                    }
                                }
                                GattConnectionEvent::RequestConnectionParams(request) => {
                                    let _ = request.reject(&stack).await;
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(_) => {
                        gatt_add(6);
                        stat(16, 4);
                    }
                }
            }
            Err(_) => {
                gatt_add(6);
                stat(16, 1);
            }
        }
        // Let the controller retire the link before re-arming advertising.
        Timer::after(Duration::from_millis(100)).await;
    }
}

#[inline(never)]
fn init_resources() -> &'static mut HostResources<DefaultPacketPool, 1, 1> {
    RESOURCES.init_with(HostResources::new)
}

#[inline(never)]
fn init_gatt() -> (&'static GattServer, &'static Characteristic<Value>) {
    // The default value preserves the four-byte CH585 client contract.
    let storage = GATT_STORAGE.init([0; SIZE]);
    let mut table: AttributeTable<'static, NoopRawMutex, 12> = AttributeTable::new();
    let mut gap = table.add_service(Service::new(0x1800u16));
    let _ = gap.add_characteristic_ro(0x2a00u16, &GAP_NAME);
    let _ = gap.add_characteristic_ro(0x2a01u16, &GAP_APPEARANCE);
    gap.build();
    table.add_service(Service::new(0x1801u16)).build();
    let mut vendor = table.add_service(Service::new(SERVICE_UUID));
    let value = vendor
        .add_characteristic(
            VALUE_UUID,
            &[
                CharacteristicProp::Read,
                CharacteristicProp::Write,
                CharacteristicProp::Notify,
            ],
            INITIAL,
            storage,
        )
        .build();
    vendor.build();
    let server = GATT_SERVER.init(AttributeServer::new(table));
    let value = GATT_VALUE.init(value);
    (server, value)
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

    drop(hal::init(
        rcc::Config::hse_nearest(hal::time::Hertz(60_000_000)).into(),
    ));
    let clock = Clock {
        ticks: Cell::new(ExtendingTicks::new(hal::pac::SYSTICK.cntl().read().cntl())),
        rate: TickRate::new(rcc::clocks().sysclk.0).unwrap(),
    };
    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let mut radio = new_radio_with_dma(&mut scratch.0).unwrap();
    radio.init(&clock).unwrap();
    #[cfg(feature = "stop-sweep")]
    sweep::run(&mut radio, &clock);
    let resources = BleResources::init_in_place(BLE.uninit());
    let (controller, mut runner) = peripheral(resources);
    let soft = runner.soft_mut();
    soft.set_le_features(LOCAL_FEATURES);
    soft.ll.adv.chsel = true;
    #[cfg(not(feature = "scan-rsp"))]
    soft.require_empty_scan_filter();
    soft.set_bd_addr([0x00, 0x00, 0x00, 0xC2, 0xFF, 0xEE]);
    soft.set_random_addr(RAND_ADDR);
    let stack = STACK.init_with(|| {
        trouble_host::new(controller, init_resources())
            .set_random_address(Address::random(RAND_ADDR))
            .build()
    });
    let (server, value) = init_gatt();
    let mut host = stack.runner();
    let mut app = core::pin::pin!(join(
        async {
            let _ = host.run().await;
            gatt_add(6);
        },
        advertise_task(stack, server, value)
    ));
    let mut idle = HostIdle {
        app: app.as_mut(),
        clock: &clock,
    };
    stat(0, 2);
    let start = clock.now_us();
    // SAFETY: `radio.stop` confirms idle before DMA storage is reused; the
    // firmware never re-enters the runner after a fault.
    let outcome = unsafe {
        runner.run(
            &mut radio,
            &clock,
            &mut idle,
            &mut Extras,
            PeripheralConfig::new(LOCAL_FEATURES).with_duration_us(RUN_SECONDS * 1_000_000),
        )
    };
    stat(73, clock.now_us().wrapping_sub(start));
    stat(
        0,
        match outcome {
            PeripheralOutcome::BudgetElapsed => 3,
            PeripheralOutcome::BuildScanRspFailed => 4,
            PeripheralOutcome::RadioFault => 5,
        },
    );
    // Even an unconfirmed stop keeps the radio and its DMA storage live.
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    if let Some(loc) = info.location() {
        P5STATS[18].store(loc.line(), Ordering::Relaxed);
        P5STATS[19].store(loc.column(), Ordering::Relaxed);
        let file = loc.file().as_bytes();
        P5STATS[20].store(file.as_ptr() as usize as u32, Ordering::Relaxed);
        P5STATS[21].store(file.len() as u32, Ordering::Relaxed);
    }
    P5STATS[17].store(0xdead_0001, Ordering::Relaxed);
    let ebss = core::ptr::addr_of!(_ebss) as usize;
    P5STATS[22].store(ebss as u32, Ordering::Relaxed);
    loop {
        core::hint::spin_loop();
    }
}
