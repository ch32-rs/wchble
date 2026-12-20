//! Trouble GATT Host constants, stats and the single-link peripheral `run()`.

use core::cell::Cell;
use core::convert::Infallible;
use core::future::pending;

use embassy_futures::join::join;
#[cfg(feature = "secure")]
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
#[cfg(feature = "secure")]
use embassy_time::{Duration, Instant, Timer};
use heapless::Vec;
use trouble_host::prelude::*;

pub const LOCAL_NAME: &[u8] = b"wch208-g1";
#[allow(dead_code)]
pub const SERVICE_UUID_TEXT: &str = "00001000-b0cd-11ec-871f-d45ddf138840";
#[allow(dead_code)]
pub const VALUE_UUID_TEXT: &str = "00001001-b0cd-11ec-871f-d45ddf138840";
pub const SERVICE_UUID: Uuid =
    Uuid::new_long(0x00001000_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
pub const VALUE_UUID: Uuid =
    Uuid::new_long(0x00001001_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
pub const UART_SERVICE_UUID: Uuid =
    Uuid::new_long(0x6e400001_b5a3_f393_e0a9_e50e24dcca9eu128.to_le_bytes());
pub const UART_RX_UUID: Uuid =
    Uuid::new_long(0x6e400002_b5a3_f393_e0a9_e50e24dcca9eu128.to_le_bytes());
pub const UART_TX_UUID: Uuid =
    Uuid::new_long(0x6e400003_b5a3_f393_e0a9_e50e24dcca9eu128.to_le_bytes());

// V208 identities — different from CH585 so peers never confuse the two.
// S3 fixes the address: the bond store answers the peer's old LTK.
// `acceptance` adds characteristic 1002, so that image gets its own identity.
#[cfg(feature = "acceptance")]
pub const RANDOM_ADDRESS: [u8; 6] = [0x29, 0x00, 0x00, 0xee, 0xff, 0xc1];
#[cfg(not(feature = "acceptance"))]
pub const RANDOM_ADDRESS: [u8; 6] = [0x28, 0x00, 0x00, 0xee, 0xff, 0xc1];

/// Test-only delete/wipe/fault command characteristic (`acceptance` only).
#[cfg(feature = "acceptance")]
pub const BOND_CONTROL_UUID: Uuid =
    Uuid::new_long(0x00001002_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());

#[cfg(feature = "secure")]
const BOND_CAPACITY: usize = crate::bond::MAX_BONDS;
#[cfg(not(feature = "secure"))]
const BOND_CAPACITY: usize = 10;

#[cfg(feature = "secure")]
const VALUE_PERMISSION: PermissionLevel = PermissionLevel::EncryptionRequired;
#[cfg(not(feature = "secure"))]
const VALUE_PERMISSION: PermissionLevel = PermissionLevel::Allowed;

// X1 telemetry constants.
pub const X1_STATS_WORDS: usize = 24;
pub const X1_MAGIC_INDEX: usize = 0;
pub const X1_VERSION_INDEX: usize = 1;
pub const X1_MAGIC: u32 = 0x5831_0001;
pub const X1_VERSION: u32 = 1;
pub const X1_ALGORITHM: usize = 2;
pub const X1_EVENT_COUNTER: usize = 3;
pub const X1_ADV_CHSEL: usize = 4;
pub const X1_INIT_CHSEL: usize = 5;
pub const X1_LENGTH_REQ_RX: usize = 6;
pub const X1_LENGTH_RSP_RX: usize = 7;
pub const X1_LENGTH_REQ_TX: usize = 8;
pub const X1_LENGTH_RSP_TX: usize = 9;
pub const X1_TX_OCTETS: usize = 10;
pub const X1_RX_OCTETS: usize = 11;
pub const X1_TX_TIME: usize = 12;
pub const X1_RX_TIME: usize = 13;
pub const X1_MAX_TX_PDU: usize = 14;
pub const X1_MAX_RX_PDU: usize = 15;
pub const X1_RX_OVER_27: usize = 16;
pub const X1_TX_OVER_27: usize = 17;
pub const X1_HOST_PACKETS_SEGMENTED: usize = 18;
pub const X1_HOST_FRAGMENTS: usize = 19;
pub const X1_TX_PDUS: usize = 20;
pub const X1_RX_PDUS: usize = 21;
pub const X1_FEATURE_EXCHANGE: usize = 22;
pub const X1_LAST_ERROR: usize = 23;

#[no_mangle]
static mut X1_STATS: [u32; X1_STATS_WORDS] = [0; X1_STATS_WORDS];

pub fn x1_put(index: usize, value: u32) {
    unsafe {
        core::ptr::addr_of_mut!(X1_STATS)
            .cast::<u32>()
            .add(index)
            .write_volatile(value)
    }
}

pub fn x1_get(index: usize) -> u32 {
    unsafe {
        core::ptr::addr_of!(X1_STATS)
            .cast::<u32>()
            .add(index)
            .read_volatile()
    }
}

pub fn x1_inc(index: usize) {
    x1_put(index, x1_get(index).wrapping_add(1));
}

pub const HOST_STATS_WORDS: usize = 17;
pub const STAT_PHASE: usize = 0;
pub const STAT_CONNECTIONS: usize = 1;
pub const STAT_DISCONNECTS: usize = 2;
pub const STAT_READS: usize = 3;
pub const STAT_WRITES: usize = 4;
pub const STAT_NOTIFICATIONS: usize = 5;
pub const STAT_VALUE: usize = 6;
pub const STAT_ERRORS: usize = 7;
pub const STAT_LAST_ERROR: usize = 8;
pub const STAT_OTHER: usize = 9;
pub const STAT_SUBSCRIBED: usize = 10;
pub const STAT_ADVERTISE_ATTEMPTS: usize = 11;
pub const STAT_UART_WRITES: usize = 12;
pub const STAT_UART_NOTIFICATIONS: usize = 13;
pub const STAT_UART_LEN: usize = 14;
#[allow(dead_code)]
pub const STAT_CONN_PARAMS: usize = 15;
#[cfg(feature = "secure")]
pub const STAT_SECURITY: usize = 15;
#[cfg(feature = "secure")]
pub const SECURITY_REQUESTED: u32 = 1;
#[cfg(feature = "secure")]
pub const SECURITY_PAIRED: u32 = 2;
#[cfg(feature = "secure")]
pub const SECURITY_ENCRYPTED: u32 = 3;
#[cfg(feature = "secure")]
pub const SECURITY_FAILED: u32 = 4;

#[cfg(feature = "secure")]
const SECURITY_REQUEST_DELAY_MS: u64 = 2_000;

pub const PHASE_STARTING: u32 = 1;
pub const PHASE_ADVERTISING: u32 = 2;
pub const PHASE_CONNECTED: u32 = 3;
pub const PHASE_FATAL: u32 = 0xff;

pub const HOST_ERROR_WORDS: usize = 32;
#[no_mangle]
pub static mut HOST_ERROR: [u32; HOST_ERROR_WORDS] = [0; HOST_ERROR_WORDS];

struct ErrorSink;

impl core::fmt::Write for ErrorSink {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let words = unsafe { &mut *core::ptr::addr_of_mut!(HOST_ERROR) };
        let capacity = (HOST_ERROR_WORDS - 1) * 4;
        let mut length = words[0] as usize;
        for &byte in text.as_bytes() {
            if length == capacity {
                break;
            }
            words[1 + length / 4] |= u32::from(byte) << ((length % 4) * 8);
            length += 1;
        }
        words[0] = length as u32;
        Ok(())
    }
}

pub struct HostStats {
    words: [Cell<u32>; HOST_STATS_WORDS],
}

impl HostStats {
    pub const fn new() -> Self {
        Self {
            words: [const { Cell::new(0) }; HOST_STATS_WORDS],
        }
    }

    pub fn word(&self, index: usize) -> u32 {
        self.words.get(index).map_or(0, Cell::get)
    }

    pub(crate) fn set(&self, index: usize, value: u32) {
        self.words[index].set(value);
    }

    pub(crate) fn inc(&self, index: usize) {
        self.set(index, self.word(index).wrapping_add(1));
    }

    pub(crate) fn phase(&self, phase: u32) {
        if self.word(STAT_PHASE) != PHASE_FATAL {
            self.set(STAT_PHASE, phase);
        }
    }

    fn error(&self, stage: u32) {
        self.inc(STAT_ERRORS);
        self.set(STAT_LAST_ERROR, stage);
    }
}

async fn fatal(stats: &HostStats, stage: u32) -> ! {
    stats.error(stage);
    stats.set(STAT_PHASE, PHASE_FATAL);
    match pending::<Infallible>().await {}
}

/// Single-link peripheral host.
pub async fn run(
    controller: wchble::hci::SoftController,
    stats: &HostStats,
    address: [u8; 6],
    #[cfg_attr(not(feature = "privacy"), allow(unused_variables))] local_irk: Option<[u8; 16]>,
    #[cfg_attr(not(feature = "privacy"), allow(unused_variables))] rpa_timeout_secs: u32,
) -> ! {
    stats.phase(PHASE_STARTING);
    let mut resources: HostResources<DefaultPacketPool, 1, 2, 1, BOND_CAPACITY> =
        HostResources::new();
    #[allow(unused_mut)]
    let mut builder =
        trouble_host::new(controller, &mut resources).set_random_address(Address::random(address));
    #[cfg(feature = "privacy")]
    if let Some(irk) = local_irk {
        if let Some(key) = IdentityResolvingKey::from_le_bytes(irk) {
            builder = builder
                .enable_privacy(key)
                .set_rpa_timeout(Duration::from_secs(u64::from(rpa_timeout_secs)));
        }
    }
    let stack = builder.build();
    #[cfg(feature = "secure")]
    for record in crate::bond::boot_bonds() {
        match stack.add_bond_information(crate::bond::to_bond(record)) {
            Ok(()) => crate::bond::bump(crate::bond::STAT_ADD_BOND_OK),
            Err(_) => crate::bond::bump(crate::bond::STAT_ADD_BOND_FAIL),
        }
    }
    #[cfg(feature = "acceptance")]
    let remove_all_bonds = || {
        let identities = stack.with_bond_information(|bonds| {
            let mut list = heapless::Vec::<Identity, BOND_CAPACITY>::new();
            for bond in bonds {
                let _ = list.push(bond.identity);
            }
            list
        });
        for identity in identities {
            let _ = stack.remove_bond_information(identity);
        }
    };
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();

    let appearance = [0u8, 0];
    let mut storage = [0u8; 4];
    #[cfg(feature = "acceptance")]
    let mut control_storage = [0u8; 4];
    let mut uart_rx_storage = [0u8; 4];
    let mut uart_tx_storage = [0u8; 4];
    let mut table: AttributeTable<'_, NoopRawMutex, 32> = AttributeTable::new();
    let mut gap = table.add_service(Service::new(0x1800u16));
    gap.add_characteristic_ro(0x2a00u16, LOCAL_NAME);
    gap.add_characteristic_ro(0x2a01u16, &appearance);
    gap.build();
    table.add_service(Service::new(0x1801u16)).build();

    let mut info = table.add_service(Service::new(0x180Au16));
    info.add_characteristic_ro(0x2a29u16, "wchble");
    info.add_characteristic_ro(0x2a24u16, "ch32v208-trouble-gatt");
    info.add_characteristic_ro(0x2a26u16, "0.1");
    info.build();

    let mut vendor = table.add_service(Service::new(SERVICE_UUID));
    let value: Characteristic<u32> = vendor
        .add_characteristic(
            VALUE_UUID,
            &[
                CharacteristicProp::Read,
                CharacteristicProp::Write,
                CharacteristicProp::Notify,
            ],
            0u32,
            &mut storage,
        )
        .read_permission(VALUE_PERMISSION)
        .write_permission(VALUE_PERMISSION)
        .build();
    // Unauthenticated lab commands: DEL! / WIPE / FALT. Acceptance images only.
    #[cfg(feature = "acceptance")]
    let control: Characteristic<[u8; 4]> = vendor
        .add_characteristic(
            BOND_CONTROL_UUID,
            &[CharacteristicProp::Write],
            [0u8; 4],
            &mut control_storage,
        )
        .build();
    vendor.build();

    let mut uart = table.add_service(Service::new(UART_SERVICE_UUID));
    let uart_rx: Characteristic<Vec<u8, 64>> = uart
        .add_characteristic(
            UART_RX_UUID,
            &[CharacteristicProp::Write],
            Vec::new(),
            &mut uart_rx_storage,
        )
        .build();
    let uart_tx: Characteristic<Vec<u8, 64>> = uart
        .add_characteristic(
            UART_TX_UUID,
            &[CharacteristicProp::Notify],
            Vec::new(),
            &mut uart_tx_storage,
        )
        .build();
    uart.build();
    let server = AttributeServer::<NoopRawMutex, DefaultPacketPool, 32, 1>::new(table);

    let runner_task = async {
        use core::fmt::Write;
        if let Err(error) = runner.run().await {
            let _ = write!(ErrorSink, "{error:?}");
        }
        fatal(stats, 1).await;
    };
    let app_task = async {
        let mut adv_data = [0u8; 31];
        #[cfg(feature = "secure")]
        let adv_structures = [
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::CompleteLocalName(LOCAL_NAME),
        ];
        #[cfg(not(feature = "secure"))]
        let adv_structures = [AdStructure::Flags(
            LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED,
        )];
        let adv_len = match AdStructure::encode_slice(&adv_structures, &mut adv_data) {
            Ok(len) => len,
            Err(_) => fatal(stats, 2).await,
        };
        let mut scan_data = [0u8; 31];
        let scan_len = match AdStructure::encode_slice(
            &[AdStructure::CompleteLocalName(LOCAL_NAME)],
            &mut scan_data,
        ) {
            Ok(len) => len,
            Err(_) => fatal(stats, 3).await,
        };
        #[cfg(feature = "secure")]
        let mut att_shadow = crate::client_att::shadow_from_boot();
        #[cfg(feature = "secure")]
        crate::client_att::set(
            crate::client_att::STAT_SHADOW_RECORDS,
            att_shadow.len() as u32,
        );
        loop {
            stats.phase(PHASE_ADVERTISING);
            stats.inc(STAT_ADVERTISE_ATTEMPTS);
            #[cfg(feature = "privacy")]
            if !crate::bond::rl_expected().is_empty() {
                let mut ready = false;
                for _ in 0..100 {
                    if crate::bond::signals().rl_ready.get() {
                        ready = true;
                        break;
                    }
                    Timer::after(Duration::from_millis(10)).await;
                }
                if !ready {
                    crate::privacy::set_flag(crate::privacy::FLAG_RL_NOT_READY);
                    crate::bond::bump(crate::bond::STAT_RL_NOT_READY);
                }
            }
            let adv_params = AdvertisementParameters::default();
            let acceptor = match peripheral
                .advertise(
                    &adv_params,
                    Advertisement::ConnectableScannableUndirected {
                        adv_data: &adv_data[..adv_len],
                        scan_data: &scan_data[..scan_len],
                    },
                )
                .await
            {
                Ok(acceptor) => acceptor,
                Err(_) => fatal(stats, 4).await,
            };
            let connection = match acceptor.accept().await {
                Ok(connection) => connection,
                Err(_) => fatal(stats, 5).await,
            };
            #[cfg(feature = "secure")]
            if connection.set_bondable(true).is_err() {
                fatal(stats, 16).await;
            }
            let connection = match connection.with_attribute_server(&server) {
                Ok(connection) => connection,
                Err(_) => fatal(stats, 6).await,
            };
            #[cfg(feature = "secure")]
            crate::client_att::restore(&server, &connection, &att_shadow);
            stats.inc(STAT_CONNECTIONS);
            stats.phase(PHASE_CONNECTED);
            stats.set(STAT_SUBSCRIBED, 0);
            #[cfg(feature = "secure")]
            let mut security_deadline =
                Some(Instant::now() + Duration::from_millis(SECURITY_REQUEST_DELAY_MS));
            #[cfg(feature = "secure")]
            let mut cccd_written = false;
            loop {
                #[cfg(feature = "secure")]
                if security_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    security_deadline = None;
                    let unencrypted = matches!(
                        connection.raw().security_level(),
                        Ok(SecurityLevel::NoEncryption)
                    );
                    if unencrypted {
                        match connection.raw().request_security() {
                            Ok(()) => stats.set(STAT_SECURITY, SECURITY_REQUESTED),
                            Err(_) => {
                                stats.error(14);
                                stats.set(STAT_SECURITY, SECURITY_FAILED);
                            }
                        }
                    }
                }
                #[cfg(feature = "secure")]
                let event = {
                    let timer = async {
                        match security_deadline {
                            Some(deadline) => Timer::at(deadline).await,
                            None => pending::<()>().await,
                        }
                    };
                    match select(connection.next(), timer).await {
                        Either::First(event) => Some(event),
                        Either::Second(()) => None,
                    }
                };
                #[cfg(not(feature = "secure"))]
                let event = Some(connection.next().await);
                let Some(event) = event else {
                    continue;
                };
                match event {
                    GattConnectionEvent::Disconnected { .. } => {
                        #[cfg(feature = "secure")]
                        crate::client_att::snapshot(
                            &server,
                            &connection,
                            &mut att_shadow,
                            cccd_written,
                        );
                        stats.inc(STAT_DISCONNECTS);
                        stats.set(STAT_SUBSCRIBED, 0);
                        break;
                    }
                    GattConnectionEvent::Gatt { event } => {
                        let mut wrote_value = false;
                        let mut wrote_uart = false;
                        #[cfg(feature = "acceptance")]
                        let mut wrote_control = false;
                        match &event {
                            GattEvent::Read(event) if event.handle() == value.handle => {
                                stats.inc(STAT_READS);
                            }
                            GattEvent::Write(event) if event.handle() == value.handle => {
                                wrote_value = true;
                            }
                            GattEvent::Write(event) if event.handle() == uart_rx.handle => {
                                wrote_uart = true;
                            }
                            #[cfg(feature = "acceptance")]
                            GattEvent::Write(event) if event.handle() == control.handle => {
                                wrote_control = true;
                            }
                            _ => stats.inc(STAT_OTHER),
                        }
                        #[cfg(feature = "secure")]
                        let wrote_cccd = match &event {
                            GattEvent::Write(event) => {
                                value.cccd_handle == Some(event.handle())
                                    || uart_tx.cccd_handle == Some(event.handle())
                            }
                            _ => false,
                        };
                        match event.accept() {
                            Ok(reply) => reply.send().await,
                            Err(_) => fatal(stats, 7).await,
                        }
                        #[cfg(feature = "secure")]
                        if wrote_cccd {
                            cccd_written = true;
                            crate::client_att::snapshot(
                                &server,
                                &connection,
                                &mut att_shadow,
                                true,
                            );
                        }
                        let subscribed = value.should_notify(&connection);
                        stats.set(STAT_SUBSCRIBED, u32::from(subscribed));
                        if wrote_value {
                            let current = match connection.get(&value) {
                                Ok(current) => current,
                                Err(_) => fatal(stats, 8).await,
                            };
                            stats.inc(STAT_WRITES);
                            stats.set(STAT_VALUE, current);
                            if subscribed {
                                match value.notify(&connection, &current, false).await {
                                    Ok(()) => stats.inc(STAT_NOTIFICATIONS),
                                    Err(_) => stats.error(9),
                                }
                            }
                        }
                        if wrote_uart {
                            let bytes = match connection.get(&uart_rx) {
                                Ok(bytes) => bytes,
                                Err(_) => fatal(stats, 11).await,
                            };
                            stats.inc(STAT_UART_WRITES);
                            stats.set(STAT_UART_LEN, bytes.len() as u32);
                            if uart_tx.should_notify(&connection) {
                                match uart_tx.notify(&connection, &bytes, false).await {
                                    Ok(()) => stats.inc(STAT_UART_NOTIFICATIONS),
                                    Err(_) => stats.error(12),
                                }
                            }
                        }
                        #[cfg(feature = "acceptance")]
                        if wrote_control {
                            let command = match connection.get(&control) {
                                Ok(command) => command,
                                Err(_) => fatal(stats, 17).await,
                            };
                            crate::bond::bump(crate::bond::STAT_CONTROL_WRITES);
                            match &command {
                                b"DEL!" => {
                                    crate::bond::bump(crate::bond::STAT_CLEAR_REQUESTS);
                                    remove_all_bonds();
                                    crate::bond::set_rl_expected(&[]);
                                    crate::bond::signals().discard_pending();
                                    crate::client_att::clear_shadow(&mut att_shadow);
                                    crate::bond::signals().delete.set(true);
                                }
                                b"WIPE" => {
                                    remove_all_bonds();
                                    crate::bond::set_rl_expected(&[]);
                                    crate::bond::signals().discard_pending();
                                    crate::client_att::clear_shadow(&mut att_shadow);
                                    crate::bond::signals().wipe.set(true);
                                }
                                b"FALT" => crate::bond::signals().fault.set(true),
                                _ => crate::bond::bump(crate::bond::STAT_MALFORMED_CONTROL_WRITES),
                            }
                        }
                    }
                    GattConnectionEvent::RequestConnectionParams(request) => {
                        if request.reject(&stack).await.is_err() {
                            stats.error(10);
                        }
                    }
                    #[cfg(feature = "secure")]
                    GattConnectionEvent::PairingComplete { bond, .. } => {
                        if stats.word(STAT_SECURITY) != SECURITY_ENCRYPTED {
                            stats.set(STAT_SECURITY, SECURITY_PAIRED);
                        }
                        if let Some(bond) = bond {
                            crate::bond::echo(&bond);
                            let snapshot = stack.with_bond_information(|bonds| {
                                let mut list = crate::bond::BondSnapshot::new();
                                for entry in bonds {
                                    let _ = list.push(entry.clone());
                                }
                                list
                            });
                            crate::bond::set_rl_expected_from_snapshot(&snapshot);
                            crate::bond::signals().set_pending(snapshot);
                            if cccd_written {
                                crate::client_att::snapshot(
                                    &server,
                                    &connection,
                                    &mut att_shadow,
                                    true,
                                );
                            }
                        } else {
                            crate::bond::bump(crate::bond::STAT_PAIRS_WITHOUT_BOND);
                        }
                    }
                    #[cfg(feature = "secure")]
                    GattConnectionEvent::Encrypted { .. } => {
                        stats.set(STAT_SECURITY, SECURITY_ENCRYPTED);
                    }
                    #[cfg(feature = "secure")]
                    GattConnectionEvent::PairingFailed(_) => {
                        stats.error(15);
                        stats.set(STAT_SECURITY, SECURITY_FAILED);
                    }
                    _ => {}
                }
            }
        }
    };
    let _ = join(runner_task, app_task).await;
    match pending::<Infallible>().await {}
}
