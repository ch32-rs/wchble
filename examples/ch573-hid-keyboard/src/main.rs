//! Unencrypted, single-link LE 1M keyboard. See README before enabling demo-key.
#![no_std]
#![no_main]

use ch573_trouble_adv::{start, BleStack};
use core::sync::atomic::{AtomicU32, Ordering};
use embassy_executor::Spawner;
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Instant, Timer};
use static_cell::StaticCell;
use trouble_host::prelude::*;

const ADDRESS: [u8; 6] = [0x77, 0, 0, 0xee, 0xff, 0xc2];
const NAME: &[u8; 9] = b"ch573-hid";
const APPEARANCE: [u8; 2] = 0x03c1u16.to_le_bytes();
const INFO: [u8; 4] = [0x11, 1, 0, 0];
// Same boot keyboard layout as ch582-hid-keyboard. No report ID byte.
const REPORT_MAP: [u8; 63] = [
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01,
    0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x05, 0x75, 0x01,
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, 0x95, 0x06,
    0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xc0,
];

// 5 services, 13 declaration/value pairs, two CCCDs and two Report References.
const ATTRS: usize = 35;
type Server = AttributeServer<'static, NoopRawMutex, DefaultPacketPool, ATTRS, 1>;
type Input = Characteristic<[u8; 8]>;
type Byte = Characteristic<u8>;
struct Keyboard {
    input: Input,
    output: Byte,
    boot_input: Input,
    boot_output: Byte,
    mode: Byte,
    control: Byte,
    map: u16,
}
static SERVER: StaticCell<Server> = StaticCell::new();
static VALUES: StaticCell<[u8; 20]> = StaticCell::new();
static KEYS: StaticCell<Keyboard> = StaticCell::new();

// Word indices in the debugger-visible HID_STATS array.
#[repr(usize)]
enum Stat {
    Phase,
    Connected,
    Disconnected,
    Errors,
    ReportNotify,
    BootNotify,
    ReportWrite,
    BootWrite,
    LastLeds,
    ModeWrite,
    ControlWrite,
    MapRead,
    LastReason,
    Rejected,
}

#[no_mangle]
static HID_STATS: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];
fn inc(i: Stat) {
    HID_STATS[i as usize].fetch_add(1, Ordering::Relaxed);
}
fn put(i: Stat, v: u32) {
    HID_STATS[i as usize].store(v, Ordering::Relaxed);
}

type Table = AttributeTable<'static, NoopRawMutex, ATTRS>;
#[inline(never)]
fn init_gatt() -> (&'static Server, &'static Keyboard) {
    const {
        assert!(core::mem::size_of::<Table>() <= core::mem::size_of::<Server>());
        assert!(core::mem::align_of::<Table>() <= core::mem::align_of::<Server>());
    }
    let slot = SERVER.uninit();
    // SAFETY: the uninitialized Server allocation is large and aligned
    // enough for its owned Table. No Server exists while populating it.
    let tmp = unsafe { &mut *slot.as_mut_ptr().cast::<core::mem::MaybeUninit<Table>>() };
    let table = tmp.write(Table::new());
    let keys = KEYS.init_with(|| populate(table));
    // SAFETY: the table is initialized and its last borrow ended above.
    let server = unsafe { finish(slot) };
    (server, keys)
}
// Keep table construction and server construction in disjoint stack frames.
// SAFETY: slot contains a populated Table at offset zero, which we move
// out before writing the Server. No table references may escape populate.
#[inline(never)]
unsafe fn finish(slot: &'static mut core::mem::MaybeUninit<Server>) -> &'static Server {
    let table = unsafe { slot.as_ptr().cast::<Table>().read() };
    slot.write(AttributeServer::new(table))
}

#[inline(never)]
fn populate(table: &mut Table) -> Keyboard {
    let (input, rest) = VALUES.init([0; 20]).split_at_mut(8);
    let (boot, bytes) = rest.split_at_mut(8);
    let [out, bout, mode, control] = bytes else {
        unreachable!()
    };

    let mut gap = table.add_service(Service::new(0x1800u16));
    gap.add_characteristic_ro(0x2a00u16, NAME);
    gap.add_characteristic_ro(0x2a01u16, &APPEARANCE);
    gap.build();
    table.add_service(Service::new(0x1801u16)).build();
    let mut info = table.add_service(Service::new(0x180au16));
    info.add_characteristic_ro(0x2a24u16, "ch573-hid-keyboard");
    // Sample PnP identity only. A product needs its own assigned IDs.
    info.add_characteristic_ro(0x2a50u16, &[2u8, 9, 0x12, 0x73, 0x57, 0, 1]);
    info.build();
    let mut battery = table.add_service(Service::new(0x180fu16));
    battery.add_characteristic_ro(0x2a19u16, &[100u8]);
    battery.build();

    use CharacteristicProp::{Notify, Read, Write, WriteWithoutResponse};
    let mut hid = table.add_service(Service::new(0x1812u16));
    hid.add_characteristic_ro(0x2a4au16, &INFO);
    let map = hid
        .add_characteristic_ro(0x2a4bu16, &REPORT_MAP)
        .build()
        .handle;
    let control = hid
        .add_characteristic(
            0x2a4cu16,
            &[WriteWithoutResponse],
            1u8,
            core::slice::from_mut(control),
        )
        .build();
    let mode = hid
        .add_characteristic(
            0x2a4eu16,
            &[Read, WriteWithoutResponse],
            1u8,
            core::slice::from_mut(mode),
        )
        .build();
    let mut c = hid.add_characteristic(0x2a4du16, &[Read, Notify], [0u8; 8], input);
    c.add_descriptor_ro(0x2908u16, PermissionLevel::Allowed, &[0u8, 1]);
    let input = c.build();
    let mut c = hid.add_characteristic(
        0x2a4du16,
        &[Read, Write, WriteWithoutResponse],
        0u8,
        core::slice::from_mut(out),
    );
    c.add_descriptor_ro(0x2908u16, PermissionLevel::Allowed, &[0u8, 2]);
    let output = c.build();
    let boot_input = hid
        .add_characteristic(0x2a22u16, &[Read, Notify], [0u8; 8], boot)
        .build();
    let boot_output = hid
        .add_characteristic(
            0x2a32u16,
            &[Read, Write, WriteWithoutResponse],
            0u8,
            core::slice::from_mut(bout),
        )
        .build();
    hid.build();
    Keyboard {
        input,
        output,
        boot_input,
        boot_output,
        mode,
        control,
        map,
    }
}

#[embassy_executor::task]
async fn keyboard(stack: &'static BleStack, server: &'static Server, k: &'static Keyboard) -> ! {
    let mut peripheral = stack.peripheral();
    let mut params = AdvertisementParameters::default();
    params.interval_min = Duration::from_millis(50);
    params.interval_max = params.interval_min;
    params.own_addr_kind = Some(AddrKind::RANDOM);
    loop {
        put(Stat::Phase, 1);
        let Ok(adv) = peripheral
            .advertise(
                &params,
                Advertisement::ConnectableScannableUndirected {
                    // General discoverable, HID and Battery services, keyboard appearance.
                    adv_data: &[2, 1, 6, 5, 3, 0x12, 0x18, 0x0f, 0x18, 3, 0x19, 0xc1, 3],
                    scan_data: b"\x0a\x09ch573-hid",
                },
            )
            .await
        else {
            inc(Stat::Errors);
            Timer::after_millis(100).await;
            continue;
        };
        let Ok(connection) = adv.accept().await else {
            inc(Stat::Errors);
            continue;
        };
        let Ok(gatt) = connection.with_attribute_server(server) else {
            inc(Stat::Errors);
            continue;
        };
        put(Stat::Phase, 2);
        put(Stat::LastLeds, 0);
        inc(Stat::Connected);
        for (c, v) in [
            (&k.mode, 1),
            (&k.control, 1),
            (&k.output, 0),
            (&k.boot_output, 0),
        ] {
            c.set(server, &v).unwrap();
        }
        k.input.set(server, &[0; 8]).unwrap();
        k.boot_input.set(server, &[0; 8]).unwrap();
        let mut deadline = Instant::now() + Duration::from_millis(500);
        let mut press = true;
        loop {
            let event = match select(gatt.next(), Timer::at(deadline)).await {
                Either::First(e) => e,
                Either::Second(_) => {
                    deadline = Instant::now() + Duration::from_millis(500);
                    let boot = k.mode.get(server).unwrap() == 0;
                    let input = if boot { &k.boot_input } else { &k.input };
                    if k.control.get(server).unwrap() == 0 || !input.should_notify(&gatt) {
                        press = true;
                        continue;
                    }
                    let mut keys = [0u8; 8];
                    if cfg!(feature = "demo-key") && press {
                        keys[2] = 4;
                    }
                    if input.notify(&gatt, &keys, true).await.is_ok() {
                        inc(if boot {
                            Stat::BootNotify
                        } else {
                            Stat::ReportNotify
                        });
                        press = !press;
                    } else {
                        inc(Stat::Errors);
                    }
                    continue;
                }
            };
            match event {
                GattConnectionEvent::Disconnected { reason } => {
                    put(Stat::LastReason, u32::from(reason.into_inner()));
                    inc(Stat::Disconnected);
                    break;
                }
                GattConnectionEvent::Gatt { event } => {
                    let mut reject = None;
                    let mut change = None;
                    match &event {
                        GattEvent::Read(r) if r.handle() == k.map => inc(Stat::MapRead),
                        GattEvent::Write(w) => {
                            let handle = w.handle();
                            if let Some(c) = [&k.mode, &k.control, &k.output, &k.boot_output]
                                .into_iter()
                                .find(|c| c.handle == handle)
                            {
                                match w.value(c) {
                                    Err(_) => {
                                        reject = Some(AttErrorCode::INVALID_ATTRIBUTE_VALUE_LENGTH)
                                    }
                                    Ok(v)
                                        if v > 1
                                            && (handle == k.mode.handle
                                                || handle == k.control.handle) =>
                                    {
                                        reject = Some(AttErrorCode::VALUE_NOT_ALLOWED)
                                    }
                                    Ok(v) => change = Some((handle, v)),
                                }
                            }
                        }
                        _ => {}
                    }
                    let reply = if let Some(e) = reject {
                        inc(Stat::Rejected);
                        event.reject(e)
                    } else {
                        event.accept()
                    };
                    let Ok(reply) = reply else {
                        inc(Stat::Errors);
                        break;
                    };
                    reply.send().await;
                    if let Some((handle, v)) = change {
                        if handle == k.mode.handle {
                            inc(Stat::ModeWrite);
                            press = true;
                        } else if handle == k.control.handle {
                            inc(Stat::ControlWrite);
                        } else {
                            inc(if handle == k.output.handle {
                                Stat::ReportWrite
                            } else {
                                Stat::BootWrite
                            });
                            put(Stat::LastLeds, u32::from(v));
                            // Both output reports control the same LEDs.
                            k.output.set(server, &v).unwrap();
                            k.boot_output.set(server, &v).unwrap();
                        }
                    }
                }
                GattConnectionEvent::RequestConnectionParams(r) => {
                    let _ = r.reject(stack).await;
                }
                _ => {}
            }
        }
        Timer::after_millis(100).await;
    }
}

// Before HAL/interrupt initialization, mark only the unused stack below
// the current frame. Read back after a run to find the deepest write.
#[inline(never)]
fn mark_stack() {
    extern "C" {
        static _stack_end: u8;
    }
    let base = core::ptr::addr_of!(_stack_end) as usize;
    // SAFETY: no heap, no other stack user. This leaf assembly never moves
    // SP, skips live frames and keeps a further 128 bytes clear.
    unsafe {
        core::arch::asm!(
            "addi {limit}, sp, -128",
            "2: bgeu {p}, {limit}, 3f",
            "sw {value}, 0({p})",
            "addi {p}, {p}, 4",
            "j 2b",
            "3:",
            p=inout(reg) base=>_, limit=out(reg) _, value=in(reg) 0xa55a69c3u32,
            options(nostack)
        );
    }
}

#[embassy_executor::main(entry = "ch5xx_hal::entry")]
async fn main(spawner: Spawner) {
    mark_stack();
    let (server, keys) = init_gatt();
    let stack = start(spawner, ADDRESS).await;
    spawner.spawn(keyboard(stack, server, keys).unwrap());
}
