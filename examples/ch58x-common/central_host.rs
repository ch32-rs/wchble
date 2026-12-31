//! Single-peer Trouble Central. The image selects one fixed CH582 fixture.
use super::{count, fail, put, stat, Controller, Pool, Stack};
#[cfg(not(ch592_hogp))]
use embassy_futures::join::join;
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::Duration;
use trouble_host::prelude::*;

// The fixture advertises its random-static identity without privacy.
#[cfg(ch592_hogp)]
const PEER: [u8; 6] = [0x85, 0, 0, 0xee, 0xff, 0xc1];
#[cfg(not(ch592_hogp))]
const PEER: [u8; 6] = [0x83, 0, 0, 0xee, 0xff, 0xc1];
#[cfg(not(ch592_hogp))]
const SERVICE: Uuid = Uuid::new_long(0x00001000_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
#[cfg(not(ch592_hogp))]
const VALUE: Uuid = Uuid::new_long(0x00001001_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
static FOUND: Signal<CriticalSectionRawMutex, Address> = Signal::new();

struct Reports;
impl EventHandler for Reports {
    fn on_adv_reports(&self, mut reports: LeAdvReportsIter<'_>) {
        while let Some(Ok(report)) = reports.next() {
            count(stat::REPORTS);
            if report.addr.raw() == PEER
                && report.addr_kind == AddrKind::RANDOM
                && report.event_kind == bt_hci::param::LeAdvEventKind::AdvInd
            {
                count(stat::MATCHES);
                FOUND.signal(Address::random(PEER));
            }
        }
    }
}

#[embassy_executor::task]
pub async fn control(mut task: ControlRunner<'static, Controller, Pool>) {
    let _ = task.run().await;
    fail(101)
}

#[embassy_executor::task]
pub async fn receive(mut task: RxRunner<'static, Controller, Pool>) {
    let _ = task.run_with_handler(&Reports).await;
    fail(102)
}

#[embassy_executor::task]
pub async fn transmit(mut task: TxRunner<'static, Controller, Pool>) {
    let _ = task.run().await;
    fail(103)
}

#[cfg(not(ch592_hogp))]
async fn gatt(client: &GattClient<'_, Controller, Pool, 1>, expected: u32) -> Result<(), u32> {
    let services = client.services_by_uuid(&SERVICE).await.map_err(|_| 21u32)?;
    let service = services.first().ok_or(22u32)?;
    let value: Characteristic<u32> = client
        .characteristic_by_uuid(service, &VALUE)
        .await
        .map_err(|_| 23u32)?;
    count(stat::DISCOVERED);
    let mut data = [0; 4];
    let len = client
        .read_characteristic(&value, &mut data)
        .await
        .map_err(|_| 24u32)?;
    put(stat::BEFORE, u32::from_le_bytes(data));
    if len != 4 || data != expected.to_le_bytes() {
        return Err(25);
    }
    count(stat::READS);
    let next = (expected + 1).to_le_bytes();
    client
        .write_characteristic(&value, &next)
        .await
        .map_err(|_| 26u32)?;
    count(stat::WRITES);
    let len = client
        .read_characteristic(&value, &mut data)
        .await
        .map_err(|_| 27u32)?;
    if len != 4 || data != next {
        return Err(28);
    }
    put(stat::AFTER, u32::from_le_bytes(data));
    count(stat::READS);
    Ok(())
}

#[embassy_executor::task]
pub async fn client(stack: &'static Stack) {
    let mut central = stack.central();
    for cycle in 0..super::CYCLES {
        put(stat::PHASE, 2);
        FOUND.reset();
        let target = {
            let mut scanner = Scanner::new(&mut central);
            let params = ScanConfig {
                active: false,
                phys: PhySet::M1,
                interval: Duration::from_millis(15),
                window: Duration::from_millis(15),
                ..Default::default()
            };
            let session = scanner.scan(&params).await.unwrap_or_else(|_| fail(10));
            let peer = FOUND.wait().await;
            session.stop().await;
            peer
        };
        put(stat::PHASE, 3);
        let params = ConnectConfig {
            connect_params: RequestedConnParams {
                min_connection_interval: Duration::from_millis(30),
                max_connection_interval: Duration::from_millis(30),
                max_latency: 0,
                min_event_length: Duration::from_micros(0),
                max_event_length: Duration::from_micros(0),
                supervision_timeout: Duration::from_millis(if cfg!(ch592_hogp) {
                    4000
                } else {
                    2000
                }),
            },
            scan_config: ScanConfig {
                active: false,
                filter_accept_list: &[target],
                phys: PhySet::M1,
                interval: Duration::from_millis(15),
                window: Duration::from_millis(15),
                timeout: Duration::from_secs(0),
                ..Default::default()
            },
        };
        #[cfg(not(any(feature = "termination-audit", ch592_hogp)))]
        let connection = central.connect(&params).await.unwrap_or_else(|_| fail(11));
        #[cfg(any(feature = "termination-audit", ch592_hogp))]
        let connection = {
            // The audit peer has a fixed address and advertises again after
            // a failed establishment. LINKSTATS[30] still counts each 0x3e.
            let mut retries = 0;
            loop {
                match central.connect(&params).await {
                    Ok(connection) => break connection,
                    Err(_) if super::establishment_failed() => {
                        if retries == 3 {
                            fail(37)
                        }
                        retries += 1;
                    }
                    Err(_) => fail(11),
                }
            }
        };
        count(stat::CONNECTED);
        put(stat::PHASE, 4);
        #[cfg(feature = "cp")]
        super::cp::wait_for_matching_write().await;
        #[cfg(ch592_hogp)]
        let reason = super::super::keyboard::run(stack, &connection).await;
        #[cfg(not(ch592_hogp))]
        let reason = {
            let client = GattClient::<_, Pool, 1>::new(stack, &connection)
                .await
                .unwrap_or_else(|_| fail(12));
            let (ended, result) = join(client.task(), async {
                let result = gatt(&client, cycle).await;
                connection.disconnect();
                result
            })
            .await;
            if let Err(stage) = result {
                fail(stage)
            }
            if !matches!(
                ended,
                Err(trouble_host::BleHostError::BleHost(
                    trouble_host::Error::Disconnected
                ))
            ) {
                fail(13)
            }
            // Trouble clears the event queue on disconnect, then publishes
            // the HCI reason. A closed GATT queue alone is insufficient.
            let trouble_host::connection::ConnectionEvent::Disconnected { reason } =
                connection.next().await
            else {
                fail(14)
            };
            reason
        };
        put(stat::HCI_REASON, u32::from(reason.into_inner()));
        if reason.into_inner() != super::LOCAL_CLOSE {
            fail(15)
        }
        count(stat::DISCONNECTED);
        put(stat::COMPLETED, cycle + 1);
    }
    // Let the RF owner confirm all termination ACKs and idle before success.
    put(stat::PHASE, 5);
    #[cfg(feature = "cp")]
    super::cp::close_server();
}
