//! Finite, peripheral-first CH592 experiment. The two links share a clock,
//! one RF owner and one DMA set. Board timing and watermark are unverified.
use super::*;
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use trouble_host::prelude::{
    AdStructure, Advertisement, AdvertisementParameters, AttributeServer, AttributeTable,
    CharacteristicProp, GattConnectionEvent, GattEvent, Service, BR_EDR_NOT_SUPPORTED,
    LE_GENERAL_DISCOVERABLE,
};
use wchble::ll::link::{
    central::CentralLink, cp::CpLink, receive_advertising, Control, RxResult, Session,
};
use wchble::ll::sched::{
    BackgroundKind, BackgroundWindow, CompleteResult, Decision, EventOutcome, LinkTable,
};

const _: () = assert!(MAX_LINKS == 2);
type Table = LinkTable<CpLink<LinkAes>, MAX_LINKS>;
static TABLE: StaticCell<Table> = StaticCell::new();
#[no_mangle]
static CP_WRITES: AtomicU32 = AtomicU32::new(0);

static CLOSE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

pub(super) async fn wait_for_write() {
    // Count only writes seen after the outbound link reached the Host.
    while CP_WRITES.load(Ordering::Relaxed) == 0 {
        yield_now().await;
    }
}

pub(super) fn close_server() {
    CLOSE.signal(())
}

#[embassy_executor::task]
pub(super) async fn server(stack: &'static Stack, spawner: Spawner) {
    let mut storage = [0u8; 4];
    let mut table = AttributeTable::<NoopRawMutex, 3>::new();
    let mut service = table.add_service(Service::new(0xfff0u16));
    let value = service
        .add_characteristic(
            0xfff1u16,
            &[CharacteristicProp::Read, CharacteristicProp::Write],
            0u32,
            &mut storage,
        )
        .build();
    service.build();
    let server = AttributeServer::<NoopRawMutex, Pool, 3, 1>::new(table);
    let mut peripheral = stack.peripheral();
    let mut data = [0; 31];
    let len = AdStructure::encode_slice(
        &[
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::CompleteLocalName(b"wch592p"),
        ],
        &mut data,
    )
    .unwrap();
    let adv = peripheral
        .advertise(
            &AdvertisementParameters::default(),
            Advertisement::ConnectableScannableUndirected {
                adv_data: &data[..len],
                scan_data: &[],
            },
        )
        .await
        .unwrap();
    let conn = adv
        .accept()
        .await
        .unwrap()
        .with_attribute_server(&server)
        .unwrap();
    spawner.spawn(host::client(stack).unwrap());
    let mut closing = false;
    loop {
        let event = match select(conn.next(), CLOSE.wait()).await {
            Either::First(event) => event,
            Either::Second(()) => {
                closing = true;
                conn.raw().disconnect();
                continue;
            }
        };
        match event {
            GattConnectionEvent::Disconnected { reason }
                if closing && reason.into_inner() == LOCAL_CLOSE =>
            {
                put(stat::PHASE, 6);
                return;
            }
            GattConnectionEvent::Disconnected { .. } => fail(51),
            GattConnectionEvent::Gatt { event } => {
                let write = CENTRAL_STATS[stat::PHASE].load(Ordering::Relaxed) == 4
                    && matches!(&event, GattEvent::Write(w)
                        if w.handle() == value.handle && w.value(&value).is_ok());
                event.accept().unwrap().send().await;
                if write {
                    CP_WRITES.fetch_add(1, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }
}

#[inline(never)]
fn advertise(
    soft: &mut SoftRunner,
    radio: &mut Backend,
    clock: &Clock,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    ch: u8,
) -> Option<(ConnectParams, u32)> {
    let len = soft.build_adv_pdu(&mut tx.0)?;
    radio.set_channel(ch).unwrap();
    radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
    // SAFETY: static DMA under exclusive RF ownership until confirmed idle.
    if unsafe { radio.tx_basic(clock, &tx.0[..len], 10_000, None) }.is_err() {
        stop(radio, clock);
        return None;
    }
    let until = clock.now_us().wrapping_add(600);
    // SAFETY: on a primed response path we stop before reusing either buffer.
    let outcome = unsafe {
        receive_advertising(
            radio,
            clock,
            &mut RunnerHost::new(soft, Extras),
            rx,
            until,
            until.wrapping_add(700),
            700,
            &mut [0; 2],
        )
    };
    let frame = match outcome {
        RxResult::Stopped => fail(30),
        RxResult::Missed => return None,
        RxResult::Packet(frame) => frame,
    };
    let pdu = &rx.0[..frame.len];
    if soft.ll.adv.validate_scan_req(pdu, frame.crc_ok)
        && soft.scan_request_allowed(pdu[2..8].try_into().unwrap(), pdu[0] & 0x40 != 0)
    {
        if let Some(n) = soft.ll.adv.build_scan_rsp(&mut tx.0) {
            // SAFETY: the completed advertising TX no longer owns tx.
            if let Ok(wchble::rf::Response::Unconfirmed) =
                unsafe { radio.respond(clock, &tx.0[..n], frame.end) }
            {
                // Let a submitted LE 1M response finish before stopping.
                let air_end = 150 + 80 + 8 * (n as u32 - 2) + 8;
                clock.delay_us(air_end.saturating_sub(clock.now_us().wrapping_sub(frame.end)));
            }
        }
    }
    stop(radio, clock);
    let params = ConnectParams::parse(
        pdu,
        frame.crc_ok,
        soft.ll.adv.own_addr,
        soft.ll.adv.random_addr,
    )
    .ok()?;
    soft.admit_connection(params.peer_addr, params.peer_random)
        .then_some((params, frame.end))
}

// Separate construction from the event path so neither role's temporary
// adds to the controller frame while it services the other link.
#[inline(never)]
fn add_peripheral(
    links: &mut Table,
    params: ConnectParams,
    end: u32,
    clock: &Clock,
    soft: &mut SoftRunner,
) {
    let mut rand = [0; 12];
    soft.fill_random(&mut rand);
    let session = Session::new(params, soft.ll.adv.chsel, end, clock.now_us(), rand, [0; 8]);
    links.insert(CpLink::peripheral(session)).unwrap();
}

#[inline(never)]
fn add_central(links: &mut Table, params: ConnectParams, end: u32, clock: &Clock) {
    links
        .insert(CpLink::central(CentralLink::new(
            params,
            end,
            clock.now_us(),
            [0; 8],
        )))
        .unwrap();
}

#[embassy_executor::task]
pub(super) async fn controller(
    soft: &'static mut SoftRunner,
    radio: &'static mut Backend,
    clock: &'static Clock,
    rx: &'static mut DmaBuf<RX_DMA_MIN>,
    tx: &'static mut DmaBuf<MAX_PDU>,
) {
    STAGE.store(2, Ordering::Relaxed);
    let finish = clock.now_us().wrapping_add(60_000_000);
    let ptr = TABLE.uninit().as_mut_ptr();
    // SAFETY: unique aligned allocation for the whole table, initialized once.
    let links = unsafe {
        Table::new_in_place(ptr, 300);
        &mut *ptr
    };
    let mut adv = clock.now_us();
    let mut ch = 37;
    // One pending background ticket. Each 4 ms fragment reserves an
    // additional 1.6 ms for capture, CONNECT_IND airtime and confirmed stop.
    let mut scan_pending = false;
    let mut init: Option<Initiator> = None;
    loop {
        yield_now().await;
        soft.pump_once();
        let now = clock.now_us();
        if reached(now, finish) {
            stop(radio, clock);
            fail(33)
        }
        if soft.reset_pending() {
            stop(radio, clock);
            if !links.is_empty() {
                fail(52)
            }
            for slot in 0..MAX_LINKS as u8 {
                soft.link_bridge_mut(slot).unwrap().reset_finished();
            }
            soft.reset_radio_stopped();
            continue;
        }
        if links.is_empty() {
            if CENTRAL_STATS[stat::PHASE].load(Ordering::Relaxed) == 6 {
                stop(radio, clock);
                if LINKSTATS[TERMINATED_ACK].load(Ordering::Relaxed) != 2 {
                    fail(36)
                }
                put(stat::PHASE, 9);
                STAGE.store(3, Ordering::Relaxed);
                return;
            }
            if soft.adv_enabled() && reached(now, adv) {
                for channel in 37..=39 {
                    if soft.ll.adv.channel_map & (1 << (channel - 37)) == 0 {
                        continue;
                    }
                    if let Some((params, end)) = advertise(soft, radio, clock, rx, tx, channel) {
                        add_peripheral(links, params, end, clock, soft);
                        break;
                    }
                }
                adv = now.wrapping_add(soft.adv_interval_us());
            }
            continue;
        }
        if soft.pending_connect().is_none() {
            init = None
        } else if init.is_none() {
            init = prepare(soft, now)
        }
        if init.as_ref().is_some_and(|i| reached(now, i.deadline)) {
            fail(53)
        }
        if !scan_pending && links.len() == 1 && (init.is_some() || soft.scan_state().enabled) {
            links
                .insert_background(
                    BackgroundWindow {
                        kind: BackgroundKind::Scanning,
                        start_us: now,
                        end_us: now.wrapping_add(4_000),
                        exit_us: 1_600,
                        priority: 0,
                    },
                    now,
                )
                .unwrap();
            scan_pending = true;
        }
        match links.select(now, finish) {
            Decision::Run { ticket, .. } => {
                if links.begin(ticket, clock.now_us()).is_err() {
                    let _ = links.cancel(ticket);
                    continue;
                }
                let slot = ticket.id().slot();
                let link = links.link_mut(ticket.id()).unwrap();
                // SAFETY: one owner, static DMA and radio, failed stop parks.
                let control = unsafe {
                    link.step(
                        &mut RunnerHost::for_slot(slot, soft, Extras),
                        radio,
                        clock,
                        rx,
                        tx,
                        ticket.hard_end_us(),
                    )
                };
                if control == Control::StopTimeout {
                    fail(30)
                }
                let consumed_event = link.take_event_served();
                let result = links
                    .complete(
                        ticket,
                        EventOutcome::Done {
                            consumed_event,
                            idle_at_us: clock.now_us(),
                        },
                    )
                    .unwrap();
                if matches!(result, CompleteResult::Overrun { .. }) {
                    fail(54)
                }
                match control {
                    Control::Continue => {}
                    Control::Closed(reason) if reason == LOCAL_CLOSE => {
                        links.remove(ticket.id()).unwrap();
                    }
                    Control::Closed(reason) => {
                        put(stat::LL_REASON, u32::from(reason));
                        fail(55)
                    }
                    _ => fail(56),
                }
            }
            Decision::RunBackground { ticket, .. } => {
                if links.begin_background(ticket, clock.now_us()).is_err() {
                    let _ = links.cancel_background(ticket);
                    continue;
                }
                let mut connected = None;
                if init.is_some() || soft.scan_state().enabled {
                    radio.set_channel(ch).unwrap();
                    ch = if ch == 39 { 37 } else { ch + 1 };
                    radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
                    connected = scan(radio, clock, rx, tx, soft, init.as_ref(), ticket.end_us());
                }
                let result = links
                    .complete_background(
                        ticket,
                        EventOutcome::Done {
                            consumed_event: false,
                            idle_at_us: clock.now_us(),
                        },
                    )
                    .unwrap();
                if matches!(result, CompleteResult::Overrun { .. }) {
                    fail(57)
                }
                scan_pending = false;
                if let Some(end) = connected {
                    soft.clear_pending_connect();
                    add_central(links, init.take().unwrap().params, end, clock);
                }
            }
            Decision::Skipped { .. } => count(stat::SKIPPED),
            Decision::BackgroundMissed { .. } => scan_pending = false,
            Decision::Idle { .. } => {}
            Decision::Close { reason, .. } => {
                put(stat::LL_REASON, u32::from(reason));
                fail(58)
            }
            _ => fail(59),
        }
    }
}
