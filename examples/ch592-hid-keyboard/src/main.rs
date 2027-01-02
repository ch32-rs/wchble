//! Finite CH592 Report and Boot keyboard. Only demo-key can generate a press.
#![no_std]
#![no_main]

mod keyboard;
#[cfg(feature = "secure")]
extern crate p256_min as _;
#[path = "../../ch592-common/board.rs"]
mod board;
#[cfg(feature = "secure")]
#[path = "../../ch592-common/store.rs"]
mod store;
use board::{poll_task, seed_entropy, Clock, Extras, Idle};
#[cfg(feature = "secure")]
const BOND_BASE: u32 = 0x7800;

use ch5xx_hal as hal;
use ch5xx_hal::rcc;
use core::task::Poll;
use core::{cell::Cell, future::Future};

use embassy_time::{Duration, Instant, Timer};

use portable_atomic::{AtomicU32, Ordering};
use qingke_rt::entry;
use static_cell::StaticCell;
use trouble_host::prelude::*;
use wchble::crypto::AesEngine;

use wchble::hci::{peripheral, BleResources, PeripheralConfig, PeripheralOutcome, SoftController};
use wchble::ll::ctrl::{
    feature_bits, FEATURE_LE_2M_PHY, FEATURE_LE_CSA2, FEATURE_LE_DATA_LENGTH_EXTENSION,
};
use wchble::rf::family::ch592::Ch592Aes;
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, Radio};
use wchble::time::{ExtendingTicks, InstantUs, TickRate};
#[cfg(feature = "secure")]
use wchble_trouble::bond_manager::{to_bond, BondIdleHook, SingleBond};

#[cfg(all(feature = "long-run", feature = "short-run"))]
compile_error!("select one duration");
const SECONDS: u32 = if cfg!(feature = "short-run") {
    30
} else if cfg!(feature = "long-run") {
    360
} else {
    120
};
const FEATURES: [u8; 8] = feature_bits(&[
    #[cfg(feature = "secure")]
    wchble::ll::ctrl::FEATURE_LE_ENCRYPTION,
    FEATURE_LE_2M_PHY,
    FEATURE_LE_CSA2,
    FEATURE_LE_DATA_LENGTH_EXTENSION,
]);
// Separate static random identities avoid mixing cached permissions and bonds.
const IDENTITY: [u8; 6] = [
    0x92,
    if cfg!(feature = "secure") { 3 } else { 4 },
    0,
    0xee,
    0xff,
    0xc2,
];
type Host = Stack<'static, SoftController, DefaultPacketPool>;
type Resources = HostResources<DefaultPacketPool, 1, 1, 1, 1>;
static BLE: StaticCell<BleResources<Ch592Aes>> = StaticCell::new();
static SCRATCH: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static RESOURCES: StaticCell<Resources> = StaticCell::new();
static STACK: StaticCell<Host> = StaticCell::new();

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
fn init_host(
    controller: SoftController,
    #[cfg(feature = "secure")] store: &store::Store,
) -> &'static Host {
    let resources = RESOURCES.init_with(Resources::new);
    let host = STACK.init_with(|| {
        let builder =
            trouble_host::new(controller, resources).set_random_address(Address::random(IDENTITY));
        // Resolve a bonded central's RPA while advertising a static identity.
        #[cfg(feature = "secure")]
        let builder =
            builder.enable_privacy(IdentityResolvingKey::from_le_bytes(store.local_irk()).unwrap());
        builder.build()
    });
    #[cfg(feature = "secure")]
    for b in store.boot_bonds() {
        if host.add_bond_information(to_bond(b)).is_err() {
            park(14);
        }
    }
    host
}

async fn app(
    host: &Host,
    #[cfg(feature = "secure")] enrollment: &SingleBond,
    server: &'static keyboard::Server,
    k: &'static keyboard::Keyboard,
) -> ! {
    let mut peripheral = host.peripheral();
    // Flags, HID and Battery UUIDs, keyboard appearance and complete name.
    let adv = b"\x02\x01\x06\x05\x03\x12\x18\x0f\x18\x03\x19\xc1\x03\x0a\x09ch592-hid";
    loop {
        let mut params = AdvertisementParameters::default();
        params.own_addr_kind = Some(AddrKind::RANDOM);
        params.interval_min = Duration::from_millis(100);
        params.interval_max = params.interval_min;
        // Wait for the verified write before accepting another connection.
        #[cfg(feature = "secure")]
        while enrollment.has_pending() {
            Timer::after(Duration::from_millis(10)).await;
        }
        #[cfg(feature = "secure")]
        let peer = {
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
            enrollment.peer()
        };
        #[cfg(feature = "secure")]
        {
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
                    scan_data: &[],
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
        #[cfg(feature = "secure")]
        conn.set_bondable(peer.is_none()).unwrap();
        let gatt = conn.with_attribute_server(server).unwrap();
        // Give synchronous P-256 enough time before the peer starts pairing.
        #[cfg(feature = "secure")]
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
        k.reset(server);
        let mut pending_release = false;
        let mut deadline = Instant::now() + keyboard::PERIOD;
        #[cfg(feature = "secure")]
        let mut closing = false;
        loop {
            let mut next = core::pin::pin!(gatt.next());
            let event = core::future::poll_fn(|cx| {
                #[cfg(feature = "secure")]
                if !closing
                    && enrollment.enrolled()
                    && !host.with_bond_information(|b| enrollment.matches_host(b))
                {
                    closing = true;
                    inc(11);
                    gatt.raw().disconnect();
                }
                // Idle polls the app on every pump, even without a GATT event.
                match next.as_mut().poll(cx) {
                    Poll::Ready(e) => Poll::Ready(Some(e)),
                    Poll::Pending if Instant::now() >= deadline => Poll::Ready(None),
                    Poll::Pending => Poll::Pending,
                }
            })
            .await;
            let Some(event) = event else {
                deadline = Instant::now() + keyboard::PERIOD;
                #[cfg(feature = "secure")]
                if closing
                    || !enrollment.enrolled()
                    || !gatt.raw().security_level().is_ok_and(|s| s.encrypted())
                {
                    continue;
                }
                k.tick(server, &gatt, &mut pending_release).await;
                continue;
            };
            match event {
                GattConnectionEvent::Disconnected { reason } => {
                    inc(4);
                    put(5, reason.into_inner() as u32);
                    break;
                }
                #[cfg(feature = "secure")]
                GattConnectionEvent::PairingComplete {
                    bond: Some(bond), ..
                } if !closing && enrollment.confirm(&bond) => {
                    inc(6);
                    let _ = gatt.raw().set_bondable(false);
                }
                #[cfg(feature = "secure")]
                GattConnectionEvent::Encrypted { bond, .. } => {
                    inc(7);
                    if bond.is_some() {
                        inc(8);
                    }
                }
                GattConnectionEvent::Gatt { event } => {
                    #[cfg(feature = "secure")]
                    if closing {
                        drop(event.into_payload());
                        continue;
                    }
                    k.handle(server, event).await;
                }
                GattConnectionEvent::RequestConnectionParams(req) => {
                    let _ = req.reject(host).await;
                }
                GattConnectionEvent::ConnectionParamsUpdated { .. } => inc(32),
                #[cfg(feature = "secure")]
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
#[cfg(feature = "secure")]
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

    // Build the 35 attributes before reserving the runner and SMP futures.
    let (server, keys) = keyboard::init_gatt();
    run(server, keys)
}

#[inline(never)]
fn run(server: &'static keyboard::Server, keys: &'static keyboard::Keyboard) -> ! {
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
    #[cfg(feature = "secure")]
    let mut store = store::load(hal::flash::Flash::new(p.FLASHROM)).unwrap_or_else(|e| park(e));
    let stack = init_host(
        controller,
        #[cfg(feature = "secure")]
        &store,
    );

    #[cfg(feature = "secure")]
    let enrollment = SingleBond::new(store.boot_bonds()).unwrap_or_else(|| park(13));
    let (mut rx, mut control, mut tx) = stack.runner().split();
    let mut tx = core::pin::pin!(tx.run());
    let mut rx = core::pin::pin!(rx.run());
    let mut control = core::pin::pin!(control.run());
    let mut app = core::pin::pin!(app(
        stack,
        #[cfg(feature = "secure")]
        &enrollment,
        server,
        keys
    ));
    let mut future = core::pin::pin!(core::future::poll_fn(|cx| {
        poll_task(tx.as_mut(), cx);
        poll_task(rx.as_mut(), cx);
        poll_task(control.as_mut(), cx);
        poll_task(app.as_mut(), cx);
        Poll::<()>::Pending
    }));
    let idle = Idle {
        app: future.as_mut(),
        clock: &clock,
    };
    #[cfg(feature = "secure")]
    let mut idle = BondIdleHook::for_single(idle, &mut store, &enrollment, &clock);
    #[cfg(not(feature = "secure"))]
    let mut idle = idle;
    let start = clock.now_us();
    put(0, 2);
    // SAFETY: `radio.stop` confirms idle before DMA storage is reused; on any
    // non-budget exit the firmware parks without reusing the buffers.
    let outcome = unsafe {
        runner.run(
            &mut radio,
            &clock,
            &mut idle,
            &mut Extras::<false>,
            PeripheralConfig::new(FEATURES).with_duration_us(SECONDS * 1_000_000),
        )
    };
    if outcome != PeripheralOutcome::BudgetElapsed {
        park(15);
    }
    #[cfg(feature = "secure")]
    let verified = {
        enrollment.flush(&mut store, &clock, None);
        let verified = verify_saved(&mut store, stack, &enrollment);
        put(33, store.boot_bonds().len() as u32);
        put(34, store.max_save_us());
        verified
    };
    let stats = runner.soft().privacy_stats();
    put(35, stats.generations);
    put(36, stats.rotations);
    put(37, stats.resolve_ok);
    put(38, stats.rejected_not_listed);
    put(39, clock.now_us().wrapping_sub(start));
    #[cfg(feature = "secure")]
    if !verified {
        park(17);
    }
    park(3)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    park(0xff)
}
