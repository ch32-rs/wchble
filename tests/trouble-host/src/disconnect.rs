//! Disconnect delivery while the application waits on Trouble's `next()`.
//!
//! The 2026-12-05 CH573 runs that consumed `Connection::next()` panicked in
//! Trouble's `disconnected()` on a `RefCell` borrow. These fixtures keep each
//! `next()` future pending across the controller's Disconnection Complete and
//! check the event arrives without a panic, over the real Host and soft HCI.

use core::sync::atomic::{AtomicU32, Ordering};

use embassy_futures::join::join;
use embassy_futures::select::{select, select3, Either, Either3};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use trouble_host::attribute::AttributeTable;
use trouble_host::prelude::*;

use wchble::hci::SoftController;

pub const ADDRESS: [u8; 6] = [0x33, 0x00, 0x00, 0xee, 0xff, 0xc2];

pub const WAIT_CONNECTION: u32 = 1;
pub const WAIT_GATT: u32 = 2;
pub const WAIT_BOTH: u32 = 3;
/// Disconnect seen while `next()` was the only pending future.
pub const DONE_PLAIN: u32 = 4;
pub const WAIT_AGAIN: u32 = 5;
/// Disconnect seen while `next()` was polled beside another future.
pub const DONE_BESIDE: u32 = 6;

#[derive(Default)]
pub struct Stats {
    pub phase: AtomicU32,
    pub connections: AtomicU32,
    pub reason: AtomicU32,
}

impl Stats {
    fn set(&self, phase: u32) {
        self.phase.store(phase, Ordering::SeqCst);
    }
}

fn advertisement<'a>() -> Advertisement<'a> {
    Advertisement::ConnectableScannableUndirected {
        adv_data: &[0x02, 0x01, 0x06],
        scan_data: &[],
    }
}

/// The 2026-12-05 shape: accept, then wait on `Connection::next()` alone.
/// The second connection waits on it beside a never-ready future.
pub async fn run_connection_next(controller: SoftController, stats: &Stats) -> ! {
    let mut resources: HostResources<DefaultPacketPool, 1, 2> = HostResources::new();
    let stack = trouble_host::new(controller, &mut resources)
        .set_random_address(Address::random(ADDRESS))
        .build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();
    let app = async {
        for beside in [false, true] {
            let acceptor = peripheral
                .advertise(&AdvertisementParameters::default(), advertisement())
                .await
                .unwrap();
            let connection = acceptor.accept().await.unwrap();
            stats.connections.fetch_add(1, Ordering::SeqCst);
            stats.set(if beside { WAIT_AGAIN } else { WAIT_CONNECTION });
            loop {
                let event = if beside {
                    match select(connection.next(), core::future::pending::<()>()).await {
                        Either::First(event) => event,
                        Either::Second(()) => unreachable!(),
                    }
                } else {
                    connection.next().await
                };
                if let ConnectionEvent::Disconnected { reason } = event {
                    stats
                        .reason
                        .store(u8::from(reason).into(), Ordering::SeqCst);
                    stats.set(if beside { DONE_BESIDE } else { DONE_PLAIN });
                    break;
                }
            }
            // Dropping the connection releases Trouble's connection slot.
            drop(connection);
        }
        core::future::pending::<()>().await
    };
    let _ = join(runner.run(), app).await;
    loop {
        core::future::pending::<()>().await;
    }
}

/// The current CH573 shape: `GattConnection::next()`, once alone and once
/// beside a never-ready future.
pub async fn run_gatt_next(controller: SoftController, stats: &Stats) -> ! {
    let mut resources: HostResources<DefaultPacketPool, 1, 2> = HostResources::new();
    let stack = trouble_host::new(controller, &mut resources)
        .set_random_address(Address::random(ADDRESS))
        .build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();

    let mut table: AttributeTable<'_, NoopRawMutex, 4> = AttributeTable::new();
    table.add_service(Service::new(0xfff0u16));
    let server = AttributeServer::<NoopRawMutex, DefaultPacketPool, 4, 1>::new(table);

    let app = async {
        for beside in [false, true] {
            let acceptor = peripheral
                .advertise(&AdvertisementParameters::default(), advertisement())
                .await
                .unwrap();
            let connection = acceptor.accept().await.unwrap();
            let gatt = connection.with_attribute_server(&server).unwrap();
            stats.connections.fetch_add(1, Ordering::SeqCst);
            stats.set(if beside { WAIT_AGAIN } else { WAIT_GATT });
            loop {
                let event = if beside {
                    match select3(
                        gatt.next(),
                        core::future::pending::<()>(),
                        core::future::pending::<()>(),
                    )
                    .await
                    {
                        Either3::First(event) => event,
                        _ => unreachable!(),
                    }
                } else {
                    gatt.next().await
                };
                if let GattConnectionEvent::Disconnected { reason } = event {
                    stats
                        .reason
                        .store(u8::from(reason).into(), Ordering::SeqCst);
                    stats.set(if beside { DONE_BESIDE } else { DONE_PLAIN });
                    break;
                }
            }
            drop(gatt);
        }
        core::future::pending::<()>().await
    };
    let _ = join(runner.run(), app).await;
    loop {
        core::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use core::future::Future;
    use core::pin::{pin, Pin};
    use core::task::{Context, Waker};

    use wchble::hci::{ConnectionInfo, SoftRunner};

    use super::*;

    const PUMP_LIMIT: usize = 2048;

    struct Fixture<'a, F: Future> {
        host: Pin<&'a mut F>,
        stats: &'a Stats,
        controller: SoftRunner,
    }

    impl<F: Future> Fixture<'_, F> {
        fn phase(&self) -> u32 {
            self.stats.phase.load(Ordering::SeqCst)
        }

        fn pump(&mut self) {
            let mut cx = Context::from_waker(Waker::noop());
            let _ = self.host.as_mut().poll(&mut cx);
            self.controller.pump_once();
        }

        fn until(&mut self, label: &str, phase: u32) {
            for _ in 0..PUMP_LIMIT {
                self.pump();
                if self.phase() == phase {
                    return;
                }
            }
            panic!("{label}: stuck in phase {}", self.phase());
        }

        fn connect(&mut self, handle: u16, waiting: u32) {
            for _ in 0..PUMP_LIMIT {
                if self.controller.adv_enabled() {
                    break;
                }
                self.pump();
            }
            assert!(self.controller.adv_enabled(), "Host is not advertising");
            self.controller.ll.adv.enabled = false;
            self.controller
                .bridge
                .connected(ConnectionInfo {
                    handle,
                    role: wchble::ll::Role::Peripheral,
                    peer_address_type: 1,
                    peer_address: [1, 2, 3, 4, 5, 0xc6],
                    interval: 24,
                    latency: 0,
                    supervision_timeout: 200,
                    master_clock_accuracy: 0,
                    peer_rpa: None,
                    local_rpa: None,
                    peer_identity: None,
                })
                .unwrap();
            self.until("Host accepts the connection", waiting);
        }

        /// Supervision-timeout close from the controller, as on 2026-12-05.
        fn disconnect(&mut self, done: u32) {
            self.controller.bridge.disconnected(0x08);
            self.until("Host delivers the disconnect", done);
            assert_eq!(self.stats.reason.load(Ordering::SeqCst), 0x08);
        }
    }

    #[test]
    fn connection_next_receives_the_disconnect_without_a_borrow_panic() {
        let _guard = crate::serialize();
        let stats = Stats::default();
        let controller = SoftRunner::new();
        let mut future = pin!(run_connection_next(wchble::hci::new(), &stats));
        let mut f = Fixture {
            host: future.as_mut(),
            stats: &stats,
            controller,
        };
        f.connect(1, WAIT_CONNECTION);
        f.disconnect(DONE_PLAIN);
        f.connect(2, WAIT_AGAIN);
        f.disconnect(DONE_BESIDE);
        assert_eq!(stats.connections.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn gatt_next_receives_the_disconnect_without_a_borrow_panic() {
        let _guard = crate::serialize();
        let stats = Stats::default();
        let controller = SoftRunner::new();
        let mut future = pin!(run_gatt_next(wchble::hci::new(), &stats));
        let mut f = Fixture {
            host: future.as_mut(),
            stats: &stats,
            controller,
        };
        f.connect(1, WAIT_GATT);
        f.disconnect(DONE_PLAIN);
        f.connect(2, WAIT_AGAIN);
        f.disconnect(DONE_BESIDE);
        assert_eq!(stats.connections.load(Ordering::SeqCst), 2);
    }
}
