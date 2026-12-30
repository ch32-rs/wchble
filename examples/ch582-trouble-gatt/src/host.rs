//! Trouble GATT Host constants, stats and the single-link peripheral `run()`.

use core::cell::Cell;
use core::convert::Infallible;
use core::future::pending;

use embassy_futures::join::join;
#[cfg(feature = "secure")]
use embassy_futures::select::{select4, Either4};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
#[cfg(feature = "secure")]
use embassy_time::{Duration, Instant, Timer};
#[cfg(any(feature = "fal-filter", feature = "accept-control"))]
use heapless::Vec;
use static_cell::StaticCell;
use trouble_host::prelude::*;

#[cfg(feature = "secure")]
pub const LOCAL_NAME: &[u8] = b"wch582-s1";
#[allow(dead_code)]
pub const SERVICE_UUID_TEXT: &str = "00001000-b0cd-11ec-871f-d45ddf138840";
#[allow(dead_code)]
pub const VALUE_UUID_TEXT: &str = "00001001-b0cd-11ec-871f-d45ddf138840";
pub const SERVICE_UUID: Uuid =
    Uuid::new_long(0x00001000_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
pub const VALUE_UUID: Uuid =
    Uuid::new_long(0x00001001_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());

// CH582 secure-peripheral identities, distinct from `ch582-peripheral`.
// The address is fixed: the bond store answers the peer's old LTK.
// `accept-control` adds characteristic 1002, so that image gets its own identity.
#[cfg(feature = "accept-control")]
pub const RANDOM_ADDRESS: [u8; 6] = [0x84, 0x00, 0x00, 0xee, 0xff, 0xc1];
#[cfg(not(feature = "accept-control"))]
pub const RANDOM_ADDRESS: [u8; 6] = [0x83, 0x00, 0x00, 0xee, 0xff, 0xc1];

/// Test-only delete/wipe/fault command characteristic (`accept-control` only).
#[cfg(feature = "accept-control")]
pub const BOND_CONTROL_UUID: Uuid =
    Uuid::new_long(0x00001002_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
#[cfg(feature = "accept-control")]
pub const CONTROL_VALUE_LEN: usize = 160;

#[cfg(feature = "secure")]
const BOND_CAPACITY: usize = crate::bond::MAX_BONDS;
#[cfg(not(feature = "secure"))]
const BOND_CAPACITY: usize = 10;

// The GATT example uses ATT on its fixed L2CAP CID and has one strict
// peripheral link. One dynamically allocatable L2CAP channel is therefore
// sufficient and avoids reserving another large channel queue in SRAM.
type Resources = HostResources<DefaultPacketPool, 1, 1, 1, BOND_CAPACITY>;
static RESOURCES: StaticCell<Resources> = StaticCell::new();
static VALUE_STORAGE: StaticCell<[u8; 4]> = StaticCell::new();
#[cfg(feature = "accept-control")]
static CONTROL_STORAGE: StaticCell<[u8; CONTROL_VALUE_LEN]> = StaticCell::new();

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

// X1b: PHY procedure telemetry. Words 0..=8 are written by the RF owner every
// event; the Host records the `LE Read PHY` result and the last completion
// status in 9..=11.
pub const PHY_STATS_WORDS: usize = 16;
pub const PHY_TX: usize = 0;
pub const PHY_RX: usize = 1;
pub const PHY_REQ_TX: usize = 2;
pub const PHY_REQ_RX: usize = 3;
pub const PHY_RSP_TX: usize = 4;
pub const PHY_RSP_RX: usize = 5;
pub const PHY_UPDATE_RX: usize = 6;
pub const PHY_CHANGES: usize = 7;
pub const PHY_INVALID: usize = 8;
pub const PHY_READ_TX: usize = 9;
pub const PHY_READ_RX: usize = 10;
pub const PHY_LAST_STATUS: usize = 11;
pub const PHY_IND_M2S: usize = 12;
pub const PHY_IND_S2M: usize = 13;
pub const PHY_IND_INSTANT: usize = 14;
pub const PHY_IND_COUNTER: usize = 15;

#[no_mangle]
static mut PHY_STATS: [u32; PHY_STATS_WORDS] = [0; PHY_STATS_WORDS];

pub fn phy_put(index: usize, value: u32) {
    // SAFETY: single-threaded example; the RF owner and Host share the array.
    unsafe {
        core::ptr::addr_of_mut!(PHY_STATS)
            .cast::<u32>()
            .add(index)
            .write_volatile(value)
    }
}

fn phy_code(phy: PhyKind) -> u32 {
    match phy {
        PhyKind::Le2M => 2,
        _ => 1,
    }
}

pub const HOST_STATS_WORDS: usize = 17;
pub const STAT_PHASE: usize = 0;
pub const STAT_CONNECTIONS: usize = 1;
pub const STAT_DISCONNECTS: usize = 2;
pub const STAT_READS: usize = 3;
pub const STAT_WRITES: usize = 4;
pub const STAT_VALUE: usize = 6;
pub const STAT_ERRORS: usize = 7;
pub const STAT_LAST_ERROR: usize = 8;
pub const STAT_OTHER: usize = 9;
pub const STAT_ADVERTISE_ATTEMPTS: usize = 11;
#[cfg(feature = "accept-control")]
pub const STAT_CONTROL_LEN: usize = 12;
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
#[cfg(feature = "secure")]
const SECURITY_RETRY_DELAY_MS: u64 = 500;
#[cfg(feature = "secure")]
const SECURITY_RETRY_LIMIT: u8 = 2;

pub const PHASE_STARTING: u32 = 1;
pub const PHASE_ADVERTISING: u32 = 2;
pub const PHASE_CONNECTED: u32 = 3;
pub const PHASE_FATAL: u32 = 0xff;

pub const HOST_ERROR_WORDS: usize = 16;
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

struct Gatt<'a> {
    server: AttributeServer<'a, NoopRawMutex, DefaultPacketPool, 5, 1>,
    value: Characteristic<u32>,
    #[cfg(feature = "accept-control")]
    control: Characteristic<Vec<u8, CONTROL_VALUE_LEN>>,
}

// Keep the temporary AttributeTable out of the pinned Host future.
#[inline(never)]
fn build_gatt<'a>(
    storage: &'a mut [u8; 4],
    #[cfg(feature = "accept-control")] control_storage: &'a mut [u8],
) -> Gatt<'a> {
    // Keep only the services required by this fixture. The table lives in the
    // pinned Host future, so each unused attribute directly costs stack.
    let mut table: AttributeTable<'_, NoopRawMutex, 5> = AttributeTable::new();
    let mut vendor = table.add_service(Service::new(SERVICE_UUID));
    let value: Characteristic<u32> = vendor
        .add_characteristic(
            VALUE_UUID,
            [CharacteristicProp::Read, CharacteristicProp::Write],
            0u32,
            storage,
        )
        .read_permission(VALUE_PERMISSION)
        .write_permission(VALUE_PERMISSION)
        .build();
    // Unauthenticated lab commands: DEL! / WIPE / FALT. Acceptance images only.
    #[cfg(feature = "accept-control")]
    let control: Characteristic<Vec<u8, CONTROL_VALUE_LEN>> = vendor
        .add_characteristic(
            BOND_CONTROL_UUID,
            [CharacteristicProp::Read, CharacteristicProp::Write],
            Vec::new(),
            control_storage,
        )
        .build();
    vendor.build();

    Gatt {
        server: AttributeServer::new(table),
        value,
        #[cfg(feature = "accept-control")]
        control,
    }
}

pub type HostStack = Stack<'static, wchble::hci::SoftController, DefaultPacketPool>;

#[cfg(feature = "secure")]
fn snapshot_bonds(stack: &HostStack) -> crate::bond::BondSnapshot {
    stack.with_bond_information(|bonds| {
        let mut list = crate::bond::BondSnapshot::new();
        for entry in bonds {
            let _ = list.push(entry.clone());
        }
        list
    })
}

#[cfg(feature = "secure")]
fn persist_live_bonds(stack: &HostStack) {
    let snapshot = snapshot_bonds(stack);
    crate::bond::set_rl_expected_from_snapshot(&snapshot);
    crate::bond::signals().set_pending(snapshot);
}

// Trouble generates its LESC public key during initialization. Finish that
// work before allocating the large firmware futures.
#[inline(never)]
pub fn init(
    controller: wchble::hci::SoftController,
    address: [u8; 6],
    #[cfg_attr(not(feature = "privacy"), allow(unused_variables))] local_irk: Option<[u8; 16]>,
    #[cfg_attr(not(feature = "privacy"), allow(unused_variables))] rpa_timeout_secs: u32,
) -> HostStack {
    let resources = RESOURCES.init_with(Resources::new);
    #[allow(unused_mut)]
    let mut builder =
        trouble_host::new(controller, resources).set_random_address(Address::random(address));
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
    stack
}

/// Single-link peripheral host.
pub async fn run(stack: &HostStack, stats: &HostStats) -> ! {
    stats.phase(PHASE_STARTING);
    #[cfg(feature = "accept-control")]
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

    let storage = VALUE_STORAGE.init([0u8; 4]);
    let Gatt {
        server,
        value,
        #[cfg(feature = "accept-control")]
        control,
    } = build_gatt(
        storage,
        #[cfg(feature = "accept-control")]
        &mut CONTROL_STORAGE.init([0u8; CONTROL_VALUE_LEN])[..],
    );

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
            #[cfg_attr(not(feature = "fal-filter"), allow(unused_mut))]
            let mut adv_params = AdvertisementParameters::default();
            // Rebuild the Filter Accept List from the live bond table: the
            // controller resolves the peer's RPA and admits only listed
            // identities. Without bonds the list stays empty and advertising
            // remains unfiltered, so first pairing still works.
            #[cfg(feature = "fal-filter")]
            let members = stack.with_bond_information(|bonds| {
                let mut list = Vec::<Address, BOND_CAPACITY>::new();
                for bond in bonds {
                    let identity = bond.identity.addr;
                    let kind = AddrKind::new(identity.kind.into_inner() & 1);
                    let _ = list.push(Address::new(kind, identity.addr));
                }
                list
            });
            #[cfg(feature = "fal-filter")]
            if members.is_empty() {
                // Drop stale entries from a bond set that was just deleted.
                let _ = peripheral.set_filter_accept_list(&[]).await;
            } else {
                let mut applied = false;
                // 0x0C: the controller may still be tearing down an
                // advertisement from the previous iteration.
                for _ in 0..20 {
                    if peripheral.set_filter_accept_list(&members).await.is_ok() {
                        applied = true;
                        break;
                    }
                    crate::bond::bump(crate::bond::STAT_FAL_BUSY_RETRIES);
                    Timer::after(Duration::from_millis(10)).await;
                }
                // A populated accept list does not prove the peer RPAs resolve;
                // policy 2 would reject bonded peers whose entry is missing.
                let resolving =
                    crate::bond::rl_expected().is_empty() || crate::bond::signals().rl_ready.get();
                if applied && resolving {
                    adv_params.filter_policy = AdvFilterPolicy::FilterConn;
                    crate::bond::bump(crate::bond::STAT_FAL_BUILDS);
                    crate::bond::set(
                        crate::bond::STAT_FAL_MEMBERS_MAX,
                        crate::bond::value(crate::bond::STAT_FAL_MEMBERS_MAX)
                            .max(members.len() as u32),
                    );
                } else if !applied {
                    // Never advertise with a partial list; an unfiltered
                    // advertisement is visible in the counters, not silent.
                    crate::privacy::set_flag(crate::privacy::FLAG_FAL_REBUILD_FAILED);
                }
            }
            let acceptor = match peripheral
                .advertise(
                    &adv_params,
                    Advertisement::ConnectableScannableUndirected {
                        adv_data: &adv_data[..adv_len],
                        scan_data: &[],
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
            stats.inc(STAT_CONNECTIONS);
            stats.phase(PHASE_CONNECTED);
            // LESC's synchronous P-256 shared-secret calculation takes longer
            // than BlueZ's default 420 ms supervision timeout. Use the LL
            // Connection Parameters Request procedure to secure enough link
            // margin before starting pairing. Drive it concurrently with the
            // connection event loop so discovery traffic is not allowed to
            // fill the Host receive path while the request is in flight.
            #[cfg(feature = "secure")]
            let mut update_connection_params = core::pin::pin!(async {
                let params = RequestedConnParams {
                    min_connection_interval: Duration::from_millis(30),
                    max_connection_interval: Duration::from_millis(50),
                    max_latency: 0,
                    min_event_length: Duration::from_millis(0),
                    max_event_length: Duration::from_millis(0),
                    supervision_timeout: Duration::from_millis(2_000),
                };
                if connection
                    .raw()
                    .update_connection_params(stack, &params)
                    .await
                    .is_err()
                {
                    stats.error(21);
                }
            });
            #[cfg(feature = "secure")]
            let mut update_done = false;
            // Request 2M once the link exists. The secure build waits for the
            // connection-parameter command to complete so the PHY
            // update cannot collide with it. `phy-peer` leaves the request to
            // the central so the two cannot collide.
            #[cfg(all(not(feature = "secure"), not(feature = "phy-peer")))]
            if connection
                .raw()
                .set_phy(stack, PhyKind::Le2M)
                .await
                .is_err()
            {
                stats.error(18);
            }
            #[cfg(feature = "secure")]
            let mut security_deadline =
                Some(Instant::now() + Duration::from_millis(SECURITY_REQUEST_DELAY_MS));
            #[cfg(feature = "secure")]
            let mut security_retries = 0u8;
            #[cfg(all(feature = "secure", not(feature = "phy-peer")))]
            let mut phy_request = None;
            #[cfg(all(feature = "secure", not(feature = "phy-peer")))]
            let mut phy_in_flight = false;
            #[cfg(all(feature = "secure", not(feature = "phy-peer")))]
            let mut phy_attempts = 0u8;
            loop {
                #[cfg(all(feature = "secure", not(feature = "phy-peer")))]
                if phy_request.is_some_and(|deadline| Instant::now() >= deadline) {
                    phy_request = None;
                    if !phy_in_flight && phy_attempts < 3 {
                        phy_attempts += 1;
                        match connection.raw().set_phy(stack, PhyKind::Le2M).await {
                            Ok(()) => phy_in_flight = true,
                            Err(_) => {
                                stats.error(18);
                                phy_request = Some(Instant::now() + Duration::from_millis(200));
                            }
                        }
                    }
                }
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
                    let security_timer = async {
                        match security_deadline {
                            Some(deadline) => Timer::at(deadline).await,
                            None => pending::<()>().await,
                        }
                    };
                    let update_timer = async {
                        if update_done {
                            pending::<()>().await
                        } else {
                            update_connection_params.as_mut().await
                        }
                    };
                    #[cfg(not(feature = "phy-peer"))]
                    let phy_timer = async {
                        match phy_request {
                            Some(deadline) => Timer::at(deadline).await,
                            None => pending::<()>().await,
                        }
                    };
                    #[cfg(not(feature = "phy-peer"))]
                    match select4(connection.next(), security_timer, phy_timer, update_timer).await
                    {
                        Either4::First(event) => Some(event),
                        Either4::Second(()) => None,
                        Either4::Third(()) => continue,
                        Either4::Fourth(()) => {
                            update_done = true;
                            phy_request = Some(Instant::now() + Duration::from_millis(1_500));
                            continue;
                        }
                    }
                    #[cfg(feature = "phy-peer")]
                    match select4(
                        connection.next(),
                        security_timer,
                        pending::<()>(),
                        update_timer,
                    )
                    .await
                    {
                        Either4::First(event) => Some(event),
                        Either4::Second(()) => None,
                        Either4::Third(()) => continue,
                        Either4::Fourth(()) => {
                            update_done = true;
                            continue;
                        }
                    }
                };
                #[cfg(not(feature = "secure"))]
                let event = Some(connection.next().await);
                let Some(event) = event else {
                    continue;
                };
                match event {
                    GattConnectionEvent::Disconnected { .. } => {
                        stats.inc(STAT_DISCONNECTS);
                        break;
                    }
                    GattConnectionEvent::Gatt { event } => {
                        let mut wrote_value = false;
                        #[cfg(feature = "accept-control")]
                        let mut wrote_control = false;
                        match &event {
                            GattEvent::Read(event) if event.handle() == value.handle => {
                                stats.inc(STAT_READS);
                            }
                            GattEvent::Write(event) if event.handle() == value.handle => {
                                wrote_value = true;
                            }
                            #[cfg(feature = "accept-control")]
                            GattEvent::Write(event) if event.handle() == control.handle => {
                                wrote_control = true;
                            }
                            _ => stats.inc(STAT_OTHER),
                        }
                        match event.accept() {
                            Ok(reply) => reply.send().await,
                            Err(_) => fatal(stats, 7).await,
                        }
                        if wrote_value {
                            let current = match connection.get(&value) {
                                Ok(current) => current,
                                Err(_) => fatal(stats, 8).await,
                            };
                            stats.inc(STAT_WRITES);
                            stats.set(STAT_VALUE, current);
                        }
                        #[cfg(feature = "accept-control")]
                        if wrote_control {
                            let command = match connection.get(&control) {
                                Ok(command) => command,
                                Err(_) => fatal(stats, 17).await,
                            };
                            crate::bond::bump(crate::bond::STAT_CONTROL_WRITES);
                            stats.set(STAT_CONTROL_LEN, command.len() as u32);
                            match command.as_slice() {
                                b"DEL!" => {
                                    crate::bond::bump(crate::bond::STAT_CLEAR_REQUESTS);
                                    remove_all_bonds();
                                    crate::bond::clear_boot_bonds();
                                    crate::bond::set_rl_expected(&[]);
                                    crate::bond::signals().discard_pending();
                                    crate::bond::signals().request_delete();
                                }
                                b"WIPE" => {
                                    remove_all_bonds();
                                    crate::bond::clear_boot_bonds();
                                    crate::bond::set_rl_expected(&[]);
                                    crate::bond::signals().discard_pending();
                                    crate::bond::signals().request_wipe();
                                }
                                b"FALT" => crate::bond::signals().fault.set(true),
                                _ => crate::bond::bump(crate::bond::STAT_MALFORMED_CONTROL_WRITES),
                            }
                        }
                    }
                    #[allow(clippy::collapsible_match)]
                    GattConnectionEvent::RequestConnectionParams(request) => {
                        if request.reject(stack).await.is_err() {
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
                            persist_live_bonds(stack);
                        } else {
                            crate::bond::bump(crate::bond::STAT_PAIRS_WITHOUT_BOND);
                        }
                    }
                    #[cfg(feature = "secure")]
                    GattConnectionEvent::Encrypted { .. } => {
                        security_retries = 0;
                        stats.set(STAT_SECURITY, SECURITY_ENCRYPTED);
                    }
                    #[cfg(feature = "secure")]
                    GattConnectionEvent::BondLost => {
                        let identity = connection.raw().peer_identity();
                        if stack.remove_bond_information(identity).is_ok() {
                            crate::bond::bump(crate::bond::STAT_IN_MEMORY_REMOVED);
                        }
                        persist_live_bonds(stack);
                    }
                    #[cfg(all(feature = "secure", not(feature = "phy-peer")))]
                    GattConnectionEvent::ConnectionParamsUpdated { .. }
                        if !phy_in_flight && phy_attempts < 3 =>
                    {
                        phy_request = Some(Instant::now());
                    }
                    #[cfg(feature = "secure")]
                    GattConnectionEvent::PairingFailed(_) => {
                        stats.error(15);
                        stats.set(STAT_SECURITY, SECURITY_FAILED);
                        // Trouble inserts the prospective bond before link
                        // encryption completes. Remove that transient RAM entry
                        // so a failed DHKey/encryption attempt cannot be offered
                        // on the next reconnect.
                        if connection.raw().is_bonded_peer() {
                            let identity = connection.raw().peer_identity();
                            if stack.remove_bond_information(identity).is_ok() {
                                crate::bond::bump(crate::bond::STAT_IN_MEMORY_REMOVED);
                            }
                            persist_live_bonds(stack);
                        }
                        if security_retries < SECURITY_RETRY_LIMIT {
                            security_retries += 1;
                            security_deadline = Some(
                                Instant::now() + Duration::from_millis(SECURITY_RETRY_DELAY_MS),
                            );
                        }
                    }
                    GattConnectionEvent::PhyUpdated { tx_phy, rx_phy } => {
                        #[cfg(all(feature = "secure", not(feature = "phy-peer")))]
                        {
                            phy_in_flight = false;
                        }
                        phy_put(PHY_LAST_STATUS, 0);
                        phy_put(PHY_READ_TX, phy_code(tx_phy));
                        phy_put(PHY_READ_RX, phy_code(rx_phy));
                        match connection.raw().read_phy(stack).await {
                            Ok((tx, rx)) => {
                                phy_put(PHY_READ_TX, phy_code(tx));
                                phy_put(PHY_READ_RX, phy_code(rx));
                            }
                            Err(_) => stats.error(19),
                        }
                    }
                    GattConnectionEvent::PhyUpdateFailed { status } => {
                        #[cfg(all(feature = "secure", not(feature = "phy-peer")))]
                        {
                            phy_in_flight = false;
                            if phy_attempts < 3 {
                                phy_request = Some(Instant::now() + Duration::from_millis(200));
                            }
                        }
                        phy_put(PHY_LAST_STATUS, u32::from(status.into_inner()));
                        stats.error(20);
                    }
                    _ => {}
                }
            }
        }
    };
    let _ = join(runner_task, app_task).await;
    match pending::<Infallible>().await {}
}
