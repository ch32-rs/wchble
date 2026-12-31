//! Single-bond LESC Just Works, encrypted GATT and local RPA on CH592.
#![no_std]
#![no_main]

extern crate p256_min as _;
#[path = "../../ch592-common/board.rs"]
mod board;
#[path = "../../ch592-common/store.rs"]
mod store;
use board::{poll_task, seed_entropy, Clock, Extras, Idle};
const BOND_BASE: u32 = 0x7c00;

use ch5xx_hal as hal;
use ch5xx_hal::rcc;
use core::task::Poll;
use core::{cell::Cell, future::Future};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Timer};
use portable_atomic::{AtomicU32, Ordering};
use qingke_rt::entry;
use static_cell::StaticCell;
use trouble_host::att::{AttClient, AttReq};
use trouble_host::prelude::*;
use wchble::crypto::AesEngine;

use wchble::hci::{peripheral, BleResources, PeripheralConfig, PeripheralOutcome, SoftController};
use wchble::ll::ctrl::{
    feature_bits, FEATURE_LE_2M_PHY, FEATURE_LE_CSA2, FEATURE_LE_DATA_LENGTH_EXTENSION,
    FEATURE_LE_ENCRYPTION,
};
use wchble::rf::family::ch592::Ch592Aes;
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, Radio};
use wchble::time::{ExtendingTicks, InstantUs, TickRate};
use wchble_trouble::bond_manager::{to_bond, BondIdleHook, SingleBond};

#[cfg(all(feature = "long-run", feature = "short-run"))]
compile_error!("select one duration");
#[cfg(all(feature = "identity-adv", feature = "rpa-fast"))]
compile_error!("identity advertising does not rotate the local address");
const SECONDS: u32 = if cfg!(feature = "short-run") {
    30
} else if cfg!(feature = "long-run") {
    360
} else {
    120
};
const FEATURES: [u8; 8] = feature_bits(&[
    FEATURE_LE_ENCRYPTION,
    FEATURE_LE_2M_PHY,
    FEATURE_LE_CSA2,
    FEATURE_LE_DATA_LENGTH_EXTENSION,
]);
// Example identity, in wire order. Independent of the unencrypted fixture.
const IDENTITY: [u8; 6] = [0x92, 0x02, 0x00, 0xee, 0xff, 0xc2];
const SERVICE: Uuid = Uuid::new_long(0x00001000_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
const VALUE: Uuid = Uuid::new_long(0x00001001_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
type Host = Stack<'static, SoftController, DefaultPacketPool>;
type Resources = HostResources<DefaultPacketPool, 1, 1, 1, 1>;
type Server = AttributeServer<'static, NoopRawMutex, DefaultPacketPool, 3, 1>;
static BLE: StaticCell<BleResources<Ch592Aes>> = StaticCell::new();
static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static RESOURCES: StaticCell<Resources> = StaticCell::new();
static STACK: StaticCell<Host> = StaticCell::new();
static SERVER: StaticCell<Server> = StaticCell::new();
static STORAGE: StaticCell<[u8; 4]> = StaticCell::new();

#[no_mangle]
pub static STATS: [AtomicU32; 44] = [const { AtomicU32::new(0) }; 44];
fn put(i: usize, v: u32) {
    STATS[i].store(v, Ordering::Relaxed);
}
fn inc(i: usize) {
    STATS[i].fetch_add(1, Ordering::Relaxed);
}
fn park(stage: u32) -> ! {
    put(0, stage);
    loop {
        core::hint::spin_loop();
    }
}

#[inline(never)]
fn init_host(controller: SoftController, store: &store::Store) -> &'static Host {
    let resources = RESOURCES.init_with(Resources::new);
    let host = STACK.init_with(|| {
        trouble_host::new(controller, resources)
            .set_random_address(Address::random(IDENTITY))
            .enable_privacy(IdentityResolvingKey::from_le_bytes(store.local_irk()).unwrap())
            .set_rpa_timeout(Duration::from_secs(if cfg!(feature = "rpa-fast") {
                5
            } else {
                900
            }))
            .build()
    });
    for b in store.boot_bonds() {
        if host.add_bond_information(to_bond(b)).is_err() {
            park(14);
        }
    }
    host
}

#[inline(never)]
fn init_gatt() -> (&'static Server, u16) {
    let mut table: AttributeTable<'_, NoopRawMutex, 3> = AttributeTable::new();
    let mut vendor = table.add_service(Service::new(SERVICE));
    let value = vendor
        .add_characteristic(
            VALUE,
            [CharacteristicProp::Read, CharacteristicProp::Write],
            42u32,
            STORAGE.init([0; 4]),
        )
        .read_permission(PermissionLevel::EncryptionRequired)
        .write_permission(PermissionLevel::EncryptionRequired)
        .build();
    vendor.build();
    (SERVER.init(AttributeServer::new(table)), value.handle)
}

async fn app(host: &Host, enrollment: &SingleBond, server: &Server, handle: u16) -> ! {
    let mut peripheral = host.peripheral();
    let adv = b"\x02\x01\x06\x0d\x09ch592-secure";
    loop {
        let mut params = AdvertisementParameters::default();
        if cfg!(feature = "identity-adv") {
            params.own_addr_kind = Some(AddrKind::RANDOM);
        }
        params.interval_min = Duration::from_millis(100);
        params.interval_max = params.interval_min;
        // Wait for the verified write before accepting another connection.
        while enrollment.has_pending() {
            Timer::after(Duration::from_millis(10)).await;
        }
        let matches = host.with_bond_information(|b| enrollment.matches_host(b));
        if !enrollment.reconcile(matches, |bond| {
            host.add_bond_information(bond).is_ok()
                && host.with_bond_information(|b| enrollment.matches_host(b))
        }) {
            inc(11);
            // Leave the finite runner in control of radio shutdown and parking.
            core::future::pending::<()>().await;
            continue;
        }
        let peer = enrollment.peer();
        if cfg!(feature = "fal-filter") {
            if let Some(id) = peer {
                let member = Address::new(AddrKind::new(id.kind.into_inner() & 1), id.addr);
                if peripheral.set_filter_accept_list(&[member]).await.is_err() {
                    inc(30);
                    Timer::after(Duration::from_millis(100)).await;
                    continue;
                }
                params.filter_policy = AdvFilterPolicy::FilterConn;
                inc(31);
            }
        }
        let Ok(advertiser) = peripheral
            .advertise(
                &params,
                Advertisement::ConnectableScannableUndirected {
                    adv_data: adv,
                    scan_data: b"\x03\x19\x00\x00",
                },
            )
            .await
        else {
            inc(11);
            Timer::after(Duration::from_millis(100)).await;
            continue;
        };
        let Ok(conn) = advertiser.accept().await else {
            inc(11);
            continue;
        };
        inc(3);
        conn.set_bondable(peer.is_none()).unwrap();
        let gatt = conn.with_attribute_server(server).unwrap();
        // Give synchronous P-256 enough time before the peer starts pairing.
        if peer.is_none() {
            let requested = RequestedConnParams {
                min_connection_interval: Duration::from_millis(30),
                max_connection_interval: Duration::from_millis(50),
                max_latency: 0,
                min_event_length: Duration::from_millis(0),
                max_event_length: Duration::from_millis(0),
                supervision_timeout: Duration::from_secs(2),
            };
            if gatt
                .raw()
                .update_connection_params(host, &requested)
                .await
                .is_err()
            {
                inc(11);
            }
        }
        let mut closing = false;
        loop {
            // Check even when the connection-event queue dropped BondLost.
            let mut next = core::pin::pin!(gatt.next());
            let event = core::future::poll_fn(|cx| {
                if !closing
                    && enrollment.enrolled()
                    && !host.with_bond_information(|b| enrollment.matches_host(b))
                {
                    closing = true;
                    inc(11);
                    gatt.raw().disconnect();
                }
                next.as_mut().poll(cx)
            })
            .await;
            match event {
                GattConnectionEvent::Disconnected { reason } => {
                    inc(4);
                    put(5, reason.into_inner() as u32);
                    break;
                }
                GattConnectionEvent::PairingComplete {
                    bond: Some(bond), ..
                } if !closing && enrollment.confirm(&bond) => {
                    inc(6);
                    let _ = gatt.raw().set_bondable(false);
                }
                GattConnectionEvent::Encrypted { bond, .. } => {
                    inc(7);
                    if bond.is_some() {
                        inc(8);
                    }
                }
                GattConnectionEvent::Gatt { event } => {
                    // Suppress responses even for commands denied by the permission check.
                    if closing || matches!(event.payload().incoming(), AttClient::Command(_)) {
                        drop(event.into_payload());
                        continue;
                    }
                    let reply = match event {
                        GattEvent::Read(read) if read.handle() == handle => {
                            inc(9);
                            read.accept()
                        }
                        GattEvent::Write(write) if write.handle() == handle => match write
                            .payload()
                            .incoming()
                        {
                            AttClient::Request(AttReq::Write { data, .. }) if data.len() == 4 => {
                                inc(10);
                                write.accept()
                            }
                            AttClient::Request(AttReq::Write { data, .. }) if data.len() > 4 => {
                                write.reject(AttErrorCode::INVALID_ATTRIBUTE_VALUE_LENGTH)
                            }
                            _ => write.reject(AttErrorCode::new(0x80)),
                        },
                        other => other.accept(),
                    };
                    match reply {
                        Ok(reply) => reply.send().await,
                        Err(_) => inc(11),
                    }
                }
                GattConnectionEvent::RequestConnectionParams(req) => {
                    let _ = req.reject(host).await;
                }
                GattConnectionEvent::ConnectionParamsUpdated { .. } => inc(32),
                GattConnectionEvent::PairingFailed(_)
                | GattConnectionEvent::BondLost
                | GattConnectionEvent::PairingComplete { .. } => {
                    closing = true;
                    inc(11);
                    gatt.raw().disconnect();
                }
                _ => {}
            }
        }
        Timer::after(Duration::from_millis(100)).await;
    }
}
#[inline(never)]
fn verify_saved(store: &mut store::Store, stack: &Host, enrollment: &SingleBond) -> bool {
    let irk = store.local_irk();
    let boot = store.load_boot_strict();
    !boot.writes_blocked
        && boot.local_irk == irk
        && stack.with_bond_information(|b| enrollment.verified(b, store.boot_bonds()))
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

    let p = hal::init(rcc::Config::hse_nearest(hal::time::Hertz(60_000_000)).into());
    let clock = Clock {
        ticks: Cell::new(ExtendingTicks::new(hal::pac::SYSTICK.cntl().read().cntl())),
        rate: TickRate::new(rcc::clocks().sysclk.0).unwrap(),
    };
    put(0, 1);
    let scratch = SCRATCH.init(DmaBuf::zeroed());
    let mut radio = new_radio_with_dma(&mut scratch.0).unwrap();
    radio.init(&clock).unwrap();
    let mut block = [0u8; 16];
    if Ch592Aes::new(&[0; 16]).encrypt_block(&mut block).is_err()
        || block != 0x66e94bd4ef8a2c3b884cfa59ca342b2eu128.to_be_bytes()
    {
        park(9);
    }
    let (controller, mut runner) = peripheral(BleResources::init_in_place(BLE.uninit()));
    if !seed_entropy(p.ADC, runner.soft_mut()) {
        park(10);
    }
    runner.soft_mut().set_le_features(FEATURES);
    runner.soft_mut().ll.adv.chsel = true;
    let mut store = store::load(hal::flash::Flash::new(p.FLASHROM)).unwrap_or_else(|e| park(e));
    let stack = init_host(controller, &store);
    let (server, handle) = init_gatt();
    let enrollment = SingleBond::new(store.boot_bonds()).unwrap_or_else(|| park(13));
    let (mut rx, mut control, mut tx) = stack.runner().split();
    let mut tx = core::pin::pin!(tx.run());
    let mut rx = core::pin::pin!(rx.run());
    let mut control = core::pin::pin!(control.run());
    let mut app = core::pin::pin!(app(stack, &enrollment, server, handle));
    let mut future = core::pin::pin!(core::future::poll_fn(|cx| {
        poll_task(tx.as_mut(), cx);
        poll_task(rx.as_mut(), cx);
        poll_task(control.as_mut(), cx);
        poll_task(app.as_mut(), cx);
        Poll::<()>::Pending
    }));
    let mut idle = BondIdleHook::for_single(
        Idle {
            app: future.as_mut(),
            clock: &clock,
        },
        &mut store,
        &enrollment,
        &clock,
    );
    let start = clock.now_us();
    put(0, 2);
    let outcome = runner.run(
        &mut radio,
        &clock,
        &mut idle,
        &mut Extras,
        PeripheralConfig::new(FEATURES).with_duration_us(SECONDS * 1_000_000),
    );
    if outcome != PeripheralOutcome::BudgetElapsed {
        park(15);
    }
    enrollment.flush(&mut store, &clock, None);
    let verified = verify_saved(&mut store, stack, &enrollment);
    put(33, store.boot_bonds().len() as u32);
    put(34, store.max_save_us());
    let stats = runner.soft().privacy_stats();
    put(35, stats.generations);
    put(36, stats.rotations);
    put(37, stats.resolve_ok);
    put(38, stats.rejected_not_listed);
    put(39, clock.now_us().wrapping_sub(start));
    if !verified {
        park(17);
    }
    park(3)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    park(0xff)
}
