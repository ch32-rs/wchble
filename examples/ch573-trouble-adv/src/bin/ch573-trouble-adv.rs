//! Minimal CH573 P5 Host: SoftRunner + Trouble advertising, connection, GATT.
//!
//! Single unencrypted link; one custom service (`0xFFF0` / `0xFFF1`) with
//! read, write and notify. Optional DLE on LE 1M. No SMP or multi-connection.

#![no_std]
#![no_main]

#[cfg(feature = "host-self-test")]
use ch573_trouble_adv::self_test;
use ch573_trouble_adv::{gatt_add, gatt_stat, start, stat, BleStack, GATTSTATS};
use core::sync::atomic::Ordering;
use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Timer};
use static_cell::StaticCell;
use trouble_host::advertise::{Advertisement, AdvertisementParameters};
use trouble_host::prelude::*;

#[cfg(feature = "dle")]
type Value = [u8; 117]; // 124 ACL octets minus L2CAP and ATT Write Request headers.
#[cfg(feature = "dle")]
const INITIAL: Value = [0; 117];
#[cfg(not(feature = "dle"))]
type Value = u32;
#[cfg(not(feature = "dle"))]
const INITIAL: Value = 0;
const SIZE: usize = core::mem::size_of::<Value>();

/// Example random-static address in little-endian order.
const RAND_ADDR: [u8; 6] = [0x75, 0x00, 0x00, 0xEE, 0xFF, 0xC2];
/// Custom GATT service (16-bit) and value characteristic for the P5 milestone.
const P5_SERVICE_UUID: u16 = 0xfff0;
const P5_VALUE_UUID: u16 = 0xfff1;

/// Built from `main` into BSS: constructing on the advertise-task poll frame
/// overflowed the CH573 executor stack.
type GattServer = AttributeServer<'static, NoopRawMutex, DefaultPacketPool, 10, 1>;
static GATT_STORAGE: StaticCell<[u8; SIZE]> = StaticCell::new();
static GATT_SERVER: StaticCell<GattServer> = StaticCell::new();
static GATT_VALUE: StaticCell<Characteristic<Value>> = StaticCell::new();
static GAP_NAME: [u8; 8] = *b"ch573-p5";
static GAP_APPEARANCE: [u8; 2] = [0, 0];
#[embassy_executor::task]
async fn advertise_task(
    stack: &'static BleStack,
    server: &'static GattServer,
    value: &'static Characteristic<Value>,
) -> ! {
    let mut peripheral = stack.peripheral();
    let adv_data = [
        0x02, 0x01, 0x06, // Flags: LE General Discoverable + BR/EDR Not Supported
        0x09, 0x09, b'c', b'h', b'5', b'7', b'3', b'-', b'p', b'5',
    ];
    // Non-empty SCAN_RSP so active scanners (incl. Android reassembly) get a
    // complete name after SCAN_REQ; timing still has to hit ~150 µs T_IFS.
    let scan_data = [0x09, 0x09, b'c', b'h', b'5', b'7', b'3', b'-', b'p', b'5'];

    let mut params = AdvertisementParameters::default();
    // Requested 50 ms; the radio task then adds 0-10 ms advDelay (about
    // 50-60 ms). Denser than 100 ms for Android LOW_LATENCY scan windows.
    params.interval_min = Duration::from_millis(50);
    params.interval_max = Duration::from_millis(50);
    #[cfg(not(feature = "privacy"))]
    {
        params.own_addr_kind = Some(AddrKind::RANDOM);
    }
    #[cfg(feature = "privacy")]
    {
        use bt_hci::cmd::le::{
            LeAddDeviceToResolvingList, LeRand, LeSetAddrResolutionEnable,
            LeSetResolvablePrivateAddrTimeout,
        };
        // Volatile local IRK. A zero peer IRK does not resolve any peer.
        let mut irk = [0; 16];
        for part in irk.chunks_exact_mut(8) {
            part.copy_from_slice(&stack.command(LeRand::new()).await.unwrap());
        }
        assert_ne!(irk, [0; 16]);
        stack
            .command(LeAddDeviceToResolvingList::new(
                AddrKind::PUBLIC,
                BdAddr::default(),
                [0; 16],
                irk,
            ))
            .await
            .unwrap();
        stack
            .command(LeSetResolvablePrivateAddrTimeout::new(
                bt_hci::param::Duration::from_secs(10),
            ))
            .await
            .unwrap();
        stack
            .command(LeSetAddrResolutionEnable::new(true))
            .await
            .unwrap();
        params.own_addr_kind = Some(AddrKind::RESOLVABLE_PRIVATE_OR_RANDOM);
        #[cfg(feature = "fal-filter")]
        {
            // Synthetic random-static identity from the CH582 central example.
            let test_peer = Address::random([0x21, 0, 0, 0xee, 0xff, 0xc1]);
            peripheral
                .set_filter_accept_list(&[test_peer])
                .await
                .unwrap();
            params.filter_policy = AdvFilterPolicy::FilterConn;
        }
    }

    loop {
        match peripheral
            .advertise(
                &params,
                Advertisement::ConnectableScannableUndirected {
                    adv_data: &adv_data,
                    scan_data: &scan_data,
                },
            )
            .await
        {
            Ok(advertiser) => {
                stat(16, 2);
                match advertiser.accept().await {
                    Ok(connection) => {
                        stat(16, 3);
                        let Ok(gatt) = connection.with_attribute_server(server) else {
                            // Dropping `connection` disconnects.
                            stat(16, 5);
                            Timer::after(Duration::from_millis(100)).await;
                            continue;
                        };
                        gatt_add(6);
                        loop {
                            match gatt.next().await {
                                GattConnectionEvent::Disconnected { reason } => {
                                    stat(16, 6);
                                    let history = GATTSTATS[7].load(Ordering::Relaxed);
                                    gatt_stat(7, (history << 8) | u32::from(reason.into_inner()));
                                    gatt_add(5);
                                    break;
                                }
                                GattConnectionEvent::Gatt { event } => {
                                    let mut pending_read = false;
                                    let mut pending_write = None;
                                    match &event {
                                        GattEvent::Read(read) if read.handle() == value.handle => {
                                            pending_read = true;
                                        }
                                        GattEvent::Write(write)
                                            if write.handle() == value.handle =>
                                        {
                                            pending_write = Some((
                                                write.validate(0, SIZE).is_ok(),
                                                write.value(value).ok(),
                                            ));
                                        }
                                        _ => {}
                                    }
                                    match event.accept() {
                                        Ok(reply) => {
                                            reply.send().await;
                                            if pending_read {
                                                gatt_add(0);
                                            } else if let Some((true, Some(v))) = pending_write {
                                                gatt_add(1);
                                                #[cfg(not(feature = "dle"))]
                                                gatt_stat(4, v);
                                                #[cfg(feature = "dle")]
                                                gatt_stat(4, v.len() as u32);
                                                // Trouble also returns Ok for an unsubscribed peer.
                                                if value.should_notify(&gatt)
                                                    && value.notify(&gatt, &v, false).await.is_ok()
                                                {
                                                    gatt_add(2);
                                                }
                                            } else {
                                                gatt_add(3);
                                            }
                                        }
                                        Err(_) => {
                                            // Like the other Host examples,
                                            // treat a failed accept as fatal:
                                            // leave the session so the link drops.
                                            gatt_add(3);
                                            break;
                                        }
                                    }
                                }
                                GattConnectionEvent::RequestConnectionParams(request) => {
                                    // Peripheral-only: `accept` needs `central`
                                    // or `connection-params-update`.
                                    let _ = request.reject(&stack).await;
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(_) => stat(16, 4),
                }
            }
            Err(_) => stat(16, 1),
        }
        Timer::after(Duration::from_millis(100)).await;
    }
}

#[inline(never)]
fn init_gatt() -> (&'static GattServer, &'static Characteristic<Value>) {
    let storage = GATT_STORAGE.init([0u8; SIZE]);
    let mut table: AttributeTable<'static, NoopRawMutex, 10> = AttributeTable::new();
    let mut gap = table.add_service(Service::new(0x1800u16));
    let _ = gap.add_characteristic_ro(0x2a00u16, &GAP_NAME);
    let _ = gap.add_characteristic_ro(0x2a01u16, &GAP_APPEARANCE);
    gap.build();
    table.add_service(Service::new(0x1801u16)).build();
    let mut vendor = table.add_service(Service::new(P5_SERVICE_UUID));
    let value = vendor
        .add_characteristic(
            P5_VALUE_UUID,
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

#[embassy_executor::main(entry = "ch5xx_hal::entry")]
async fn main(spawner: Spawner) -> ! {
    // SAFETY: first operation on the only stack, before HAL setup.
    unsafe { ch573_trouble_adv::mark_stack() };
    let stack = start(spawner, RAND_ADDR).await;
    let (gatt_server, gatt_value) = init_gatt();
    #[cfg(feature = "host-self-test")]
    self_test::set_handles(gatt_value);
    stat(0, 8);

    match advertise_task(stack, gatt_server, gatt_value) {
        Ok(token) => spawner.spawn(token),
        Err(_) => stat(39, 2),
    }
    stat(0, 7);

    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}
