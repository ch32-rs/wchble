//! HID-over-GATT (HOGP) keyboard on the same Trouble Host poll as S2/S3.
//!
//! The RF/Host plumbing is the ch585-trouble-gatt pump copied verbatim; only
//! this module differs. Reports are emitted from a one-second timer tick, not
//! from a connection event, so a subscribed host sees a deterministic key
//! sequence without depending on other GATT traffic. Under `secure` the
//! reports only leave once the link is encrypted.

use core::cell::Cell;
use core::convert::Infallible;
use core::future::pending;

use embassy_futures::join::join;
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::{Duration, Instant, Timer};
use trouble_host::prelude::*;

pub const LOCAL_NAME: &[u8] = b"wch208-hid";

// Static identity: macOS and Android cache a peer's GATT layout by address,
// so every table change needs a new address (P4/P5 had no HID service; this
// revision adds the mandatory Battery Service and DIS PnP ID). The address is
// fixed across boots so the S3 bond store can answer the peer's old LTK; a
// local-identity change therefore needs a store wipe before pairing.
//
// `accept-control` changes the table too (it adds characteristic 1A01), so the
// acceptance-only build gets its own identity. Sharing the address would let
// the wipe tool reuse a macOS cache made by the gate image, where 1A01 does
// not exist.
//
// privacy drops HOGP from the GATT table so Android does not retain the ACL.
#[cfg(feature = "privacy")]
pub const RANDOM_ADDRESS: [u8; 6] = [0x42, 0x00, 0x00, 0xee, 0xff, 0xc1];
#[cfg(all(feature = "accept-control", not(feature = "privacy")))]
pub const RANDOM_ADDRESS: [u8; 6] = [0x32, 0x00, 0x00, 0xee, 0xff, 0xc1];
#[cfg(all(not(feature = "accept-control"), not(feature = "privacy")))]
pub const RANDOM_ADDRESS: [u8; 6] = [0x22, 0x00, 0x00, 0xee, 0xff, 0xc1];

/// Appearance 0x03C1 (Keyboard) under normal builds; 0x0000 (generic) under privacy.
#[cfg(not(feature = "privacy"))]
const APPEARANCE: u16 = 0x03C1;
#[cfg(feature = "privacy")]
const APPEARANCE: u16 = 0x0000;

/// Bond capacity of the Host. Matches `storage::bond::MAX_BONDS` so the stored
/// list always fits the Host's in-memory table.
#[cfg(feature = "secure")]
const BOND_CAPACITY: usize = crate::bond::MAX_BONDS;
#[cfg(not(feature = "secure"))]
const BOND_CAPACITY: usize = 10;

// HOGP requires report access on an encrypted link. The plain build keeps the
// same service readable so the GATT table can be exercised without a bond.
#[cfg(feature = "secure")]
const HID_PERMISSION: PermissionLevel = PermissionLevel::EncryptionRequired;
#[cfg(not(feature = "secure"))]
const HID_PERMISSION: PermissionLevel = PermissionLevel::Allowed;

/// Vendor service holding the diagnostic mirror and, in acceptance images,
/// the S3 bond commands (`DEL!`, `WIPE`, `FALT`). Separate UUID from the
/// P4/P5 vendor service so a phone never confuses the two GATT layouts.
#[cfg(feature = "secure")]
pub const CONTROL_SERVICE_UUID: Uuid =
    Uuid::new_long(0x00001a00_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
/// Bond-command characteristic. Non-default `accept-control` only: an
/// unauthenticated peer in range can erase every bond through it.
#[cfg(feature = "accept-control")]
pub const BOND_CONTROL_UUID: Uuid =
    Uuid::new_long(0x00001a01_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
/// Diagnostic mirror of the HID input report. Apple's Accessory Design
/// Guidelines (GATT Server section) filter the BLE HID service out of
/// CoreBluetooth discovery, so no macOS app can subscribe to 0x2A4D. This
/// characteristic carries the same bytes on the same encrypted link for the
/// automated harness; it is not part of HOGP and HOGP hosts ignore it.
#[cfg(feature = "secure")]
pub const MIRROR_UUID: Uuid =
    Uuid::new_long(0x00001a02_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
#[cfg(feature = "privacy")]
pub const PRIVACY_SERVICE_UUID: Uuid =
    Uuid::new_long(0x00001000_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());
#[cfg(feature = "privacy")]
pub const PRIVACY_VALUE_UUID: Uuid =
    Uuid::new_long(0x00001001_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());

// HID Information: bcdHID 0x0111, country code 0. The flags byte stays zero:
// this firmware has no suspend/wake path, so it must not advertise RemoteWake
// (HOGP 1.1 §3.3.1: bit 0 is RemoteWake).
const HID_INFORMATION: [u8; 4] = [0x11, 0x01, 0x00, 0x00];

// Boot keyboard report map from the vendor `HID_Keyboard` example
// (CH585EVT/EXAM/BLE/HID_Keyboard/Profile/hidkbdservice.c): 8 modifier bits,
// one reserved byte, five LED bits plus three padding bits, six key bytes.
const REPORT_MAP: [u8; 63] = [
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01,
    0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x05, 0x75, 0x01,
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, 0x95, 0x06,
    0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xc0,
];

// Report Reference values: [report ID, report type]. Type 1 = input,
// type 2 = output. The boot reports reuse the same IDs and map, as in the
// vendor example.
const REPORT_REF_INPUT: [u8; 2] = [0x00, 0x01];
const REPORT_REF_OUTPUT: [u8; 2] = [0x00, 0x02];

const REPORT_INTERVAL_MS: u64 = 1_000;
/// Keys 'a'..'d' (HID usage 0x04..0x07), each pressed and released. The host
/// receives this exact cycle, so the client can assert bytes, not just counts.
const REPORT_CYCLE: [[u8; 8]; 8] = [
    [0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
];

/// Protocol Mode value: 1 = report protocol, 0 = boot protocol.
const PROTOCOL_REPORT: u8 = 1;

pub const HOST_STATS_WORDS: usize = 16;
pub const STAT_PHASE: usize = 0;
pub const STAT_CONNECTIONS: usize = 1;
pub const STAT_DISCONNECTS: usize = 2;
// Layout constant for both builds; only the secure build writes it.
#[allow(dead_code)]
pub const STAT_SECURITY: usize = 3;
pub const STAT_ERRORS: usize = 4;
pub const STAT_LAST_ERROR: usize = 5;
pub const STAT_ADVERTISE_ATTEMPTS: usize = 6;

#[cfg(feature = "secure")]
pub const SECURITY_REQUESTED: u32 = 1;
#[cfg(feature = "secure")]
pub const SECURITY_PAIRED: u32 = 2;
#[cfg(feature = "secure")]
pub const SECURITY_ENCRYPTED: u32 = 3;
#[cfg(feature = "secure")]
pub const SECURITY_FAILED: u32 = 4;

pub const PHASE_STARTING: u32 = 1;
pub const PHASE_ADVERTISING: u32 = 2;
pub const PHASE_CONNECTED: u32 = 3;
pub const PHASE_FATAL: u32 = 0xff;

/// HID evidence buffer, read over SWD by `tools/hid_run.py`.
pub const HID_STATS_WORDS: usize = 16;
pub const HID_MAGIC: u32 = 0x4849_4431;
pub const HID_VERSION: u32 = 1;
pub const HID_REPORTS_SENT: usize = 2;
pub const HID_NOTIFY_ERRORS: usize = 3;
pub const HID_SUBSCRIPTION_EDGES: usize = 4;
pub const HID_LED_WRITES: usize = 5;
pub const HID_LED_VALUE: usize = 6;
pub const HID_CONTROL_POINT_WRITES: usize = 7;
pub const HID_CONTROL_POINT_LAST: usize = 8;
pub const HID_PROTOCOL_MODE: usize = 9;
pub const HID_PROTOCOL_MODE_WRITES: usize = 10;
pub const HID_BOOT_INPUT_SENT: usize = 11;
pub const HID_REPORT_MAP_READS: usize = 12;
pub const HID_INFO_READS: usize = 13;
pub const HID_BLOCKED_UNENCRYPTED: usize = 14;
pub const HID_LAST_ERROR: usize = 15;

#[no_mangle]
static mut HID_STATS: [u32; HID_STATS_WORDS] = [0; HID_STATS_WORDS];

fn hid_put(index: usize, value: u32) {
    // SAFETY: single-threaded example; only the Host poll writes HID_STATS.
    unsafe {
        core::ptr::addr_of_mut!(HID_STATS)
            .cast::<u32>()
            .add(index)
            .write_volatile(value)
    }
}

fn hid_get(index: usize) -> u32 {
    // SAFETY: single-threaded example; only the Host poll reads HID_STATS.
    unsafe {
        core::ptr::addr_of!(HID_STATS)
            .cast::<u32>()
            .add(index)
            .read_volatile()
    }
}

fn hid_inc(index: usize) {
    hid_put(index, hid_get(index).wrapping_add(1));
}

/// Read a HID counter. The firmware runner uses the exported symbol; the
/// native host fixture uses this hook.
#[allow(dead_code)]
pub fn hid_word(index: usize) -> u32 {
    hid_get(index)
}

// X1 telemetry: CSA #2 selection and the bidirectional DLE negotiation. The
// RF owner writes these words; the HID runner reads them after a finite run.
pub const X1_STATS_WORDS: usize = 24;
pub const X1_MAGIC_INDEX: usize = 0;
pub const X1_VERSION_INDEX: usize = 1;
pub const X1_MAGIC: u32 = 0x5831_0001;
pub const X1_VERSION: u32 = 1;
/// 1 = CSA #1, 2 = CSA #2.
pub const X1_ALGORITHM: usize = 2;
pub const X1_EVENT_COUNTER: usize = 3;
/// ChSel bit this peripheral put in its own ADV_IND/ADV_SCAN_IND.
pub const X1_ADV_CHSEL: usize = 4;
/// ChSel bit the central put in CONNECT_IND.
pub const X1_INIT_CHSEL: usize = 5;
pub const X1_LENGTH_REQ_RX: usize = 6;
pub const X1_LENGTH_RSP_RX: usize = 7;
pub const X1_LENGTH_REQ_TX: usize = 8;
pub const X1_LENGTH_RSP_TX: usize = 9;
/// Effective on-air limits; 27/31 until the peer answers an `LL_LENGTH_REQ`.
pub const X1_TX_OCTETS: usize = 10;
pub const X1_RX_OCTETS: usize = 11;
pub const X1_TX_TIME: usize = 12;
pub const X1_RX_TIME: usize = 13;
pub const X1_MAX_TX_PDU: usize = 14;
pub const X1_MAX_RX_PDU: usize = 15;
pub const X1_RX_OVER_27: usize = 16;
pub const X1_TX_OVER_27: usize = 17;
/// Host ACL packets that needed more than one LL fragment.
pub const X1_HOST_PACKETS_SEGMENTED: usize = 18;
pub const X1_HOST_FRAGMENTS: usize = 19;
pub const X1_TX_PDUS: usize = 20;
pub const X1_RX_PDUS: usize = 21;
/// 1 once the peer feature set is known (0 = still unknown).
pub const X1_FEATURE_EXCHANGE: usize = 22;
pub const X1_LAST_ERROR: usize = 23;

#[no_mangle]
static mut X1_STATS: [u32; X1_STATS_WORDS] = [0; X1_STATS_WORDS];

pub fn x1_put(index: usize, value: u32) {
    // SAFETY: single-threaded example; only the RF owner writes X1_STATS.
    unsafe {
        core::ptr::addr_of_mut!(X1_STATS)
            .cast::<u32>()
            .add(index)
            .write_volatile(value)
    }
}

pub fn x1_get(index: usize) -> u32 {
    // SAFETY: single-threaded example; only the RF owner reads X1_STATS.
    unsafe {
        core::ptr::addr_of!(X1_STATS)
            .cast::<u32>()
            .add(index)
            .read_volatile()
    }
}

#[allow(dead_code)]
pub fn x1_inc(index: usize) {
    x1_put(index, x1_get(index).wrapping_add(1));
}

/// Read an X1 counter. The firmware runner uses the exported symbol; the
/// native host fixture uses this hook.
#[allow(dead_code)]
pub fn x1_word(index: usize) -> u32 {
    x1_get(index)
}

/// Debug text of the error that ended the Host runner. Word 0 is the byte
/// count; words 1.. carry the UTF-8 bytes little-endian, so the runner can
/// read the reason back over SWD without an allocator.
pub const HOST_ERROR_WORDS: usize = 32;
#[no_mangle]
pub static mut HOST_ERROR: [u32; HOST_ERROR_WORDS] = [0; HOST_ERROR_WORDS];

struct ErrorSink;

impl core::fmt::Write for ErrorSink {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        // SAFETY: signal-free single-threaded example; only the Host poll writes here.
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

/// Main owns this value next to the pinned future; only that thread accesses it.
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

    fn set(&self, index: usize, value: u32) {
        self.words[index].set(value);
    }

    fn inc(&self, index: usize) {
        self.set(index, self.word(index).wrapping_add(1));
    }

    fn phase(&self, phase: u32) {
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

/// Local HID bookkeeping; reset for every connection.
struct HidState {
    seq: usize,
    subscribed: bool,
    protocol_mode: u8,
}

impl HidState {
    fn new() -> Self {
        Self {
            seq: 0,
            subscribed: false,
            protocol_mode: PROTOCOL_REPORT,
        }
    }
}

/// Report scheduling state and the notifying characteristic handles.
/// `run` drives this from the connection loop; the pending report is sent on
/// the timer tick, never inside a connection event.
pub async fn run(
    controller: wchble::hci::SoftController,
    stats: &HostStats,
    address: [u8; 6],
    #[cfg_attr(not(feature = "privacy"), allow(unused_variables))] local_irk: Option<[u8; 16]>,
    #[cfg_attr(not(feature = "privacy"), allow(unused_variables))] rpa_timeout_secs: u32,
) -> ! {
    stats.phase(PHASE_STARTING);
    hid_put(0, HID_MAGIC);
    hid_put(1, HID_VERSION);
    hid_put(HID_PROTOCOL_MODE, u32::from(PROTOCOL_REPORT));
    // One connection; ATT and the LE signaling channel, with no dynamic channels.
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
    // Restore bonds before advertising: the stack answers a peer's LTK request
    // from this table, so a rebooted device can resume encryption instead of
    // pairing again.
    #[cfg(feature = "secure")]
    for record in crate::bond::boot_bonds() {
        match stack.add_bond_information(crate::bond::to_bond(record)) {
            Ok(()) => crate::bond::bump(crate::bond::STAT_ADD_BOND_OK),
            Err(_) => crate::bond::bump(crate::bond::STAT_ADD_BOND_FAIL),
        }
    }
    // Remove every in-memory bond; the RF owner erases the flash copy after
    // the Host has dropped them.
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
            if stack.remove_bond_information(identity).is_ok() {
                crate::bond::bump(crate::bond::STAT_IN_MEMORY_REMOVED);
            }
        }
    };
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();

    let appearance = APPEARANCE.to_le_bytes();
    #[cfg(not(feature = "privacy"))]
    let mut protocol_mode_storage = [PROTOCOL_REPORT];
    #[cfg(not(feature = "privacy"))]
    let mut control_point_storage = [0u8; 1];
    #[cfg(not(feature = "privacy"))]
    let mut input_storage = [0u8; 8];
    #[cfg(not(feature = "privacy"))]
    let mut output_storage = [0u8; 1];
    #[cfg(not(feature = "privacy"))]
    let mut boot_input_storage = [0u8; 8];
    #[cfg(not(feature = "privacy"))]
    let mut boot_output_storage = [0u8; 1];
    #[cfg(feature = "accept-control")]
    let mut bond_control_storage = [0u8; 4];
    #[cfg(feature = "secure")]
    let mut mirror_storage = [0u8; 8];
    #[cfg(feature = "privacy")]
    let mut privacy_value_storage = [0u8; 4];
    // Sample PnP identity and a fixed battery level. The attribute table
    // borrows these values, so they must outlive it.
    let pnp_id = [0x02u8, 0x09, 0x12, 0x50, 0x58, 0x00, 0x01];
    #[cfg(not(feature = "privacy"))]
    let battery_level = [100u8];
    // GAP + GATT + DIS + HID + vendor control. `AttributeTable::push` panics
    // on overflow at the first poll, so the capacity is stated once here and
    // mirrored by the server's const generic below.
    let mut table: AttributeTable<'_, NoopRawMutex, 64> = AttributeTable::new();
    let mut gap = table.add_service(Service::new(0x1800u16));
    gap.add_characteristic_ro(0x2a00u16, LOCAL_NAME);
    gap.add_characteristic_ro(0x2a01u16, &appearance);
    gap.build();
    table.add_service(Service::new(0x1801u16)).build();

    // Standard Device Information Service, read-only so a client can identify
    // this build without any vendor-specific schema.
    let mut info = table.add_service(Service::new(0x180Au16));
    info.add_characteristic_ro(0x2a29u16, "wchble");
    info.add_characteristic_ro(0x2a24u16, "ch32v208-hid-keyboard");
    info.add_characteristic_ro(0x2a26u16, "x4b-0.1");
    // HOGP 1.1 §3.3.2 requires the PnP ID (0x2A50); a Report Host reads it on
    // the first connection to choose a driver. The values are a sample
    // identity (USB-IF source, the pid.codes open-source vendor ID), not a
    // product claim; a product build needs its own assigned ID.
    info.add_characteristic_ro(0x2a50u16, &pnp_id);
    info.build();

    // HOGP 1.1 Table 3.1 marks the Battery Service (0x180F) mandatory. A
    // read-only Battery Level is enough for the profile; this example has no
    // battery measurement, so it reports a fixed sample value and no CCCD.
    // Not present in privacy builds (no HOGP exposed).
    #[cfg(not(feature = "privacy"))]
    {
        let mut battery = table.add_service(Service::new(0x180Fu16));
        battery.add_characteristic_ro(0x2a19u16, &battery_level);
        battery.build();
    }

    // Standard HID service. Not present in privacy builds (no HOGP exposed).
    #[cfg(not(feature = "privacy"))]
    let mut hid = table.add_service(Service::new(0x1812u16));
    // HID Information and the Report Map stay readable without encryption even
    // in secure builds. This deviates from HOGP §7.1 for host interop: the
    // macOS system HID stack reads both during discovery, and gating them
    // behind Insufficient Authentication delayed discovery from 0.14 s to 30 s
    // in our local runs. Apple's Accessory Design Guidelines say an accessory
    // should not require pairing, authentication or encryption to discover
    // services and characteristics; they do not name these two values. Report
    // values and CCCDs remain encryption-required.
    #[cfg(not(feature = "privacy"))]
    let hid_info: Characteristic<[u8; 4]> = hid
        .add_characteristic_ro(0x2a4au16, &HID_INFORMATION)
        .read_permission(PermissionLevel::Allowed)
        .build();
    #[cfg(not(feature = "privacy"))]
    let report_map: Characteristic<[u8; 63]> = hid
        .add_characteristic_ro(0x2a4bu16, &REPORT_MAP)
        .read_permission(PermissionLevel::Allowed)
        .build();
    #[cfg(not(feature = "privacy"))]
    let control_point: Characteristic<u8> = hid
        .add_characteristic(
            0x2a4cu16,
            &[CharacteristicProp::WriteWithoutResponse],
            0u8,
            &mut control_point_storage,
        )
        .write_permission(HID_PERMISSION)
        .build();
    #[cfg(not(feature = "privacy"))]
    let protocol_mode: Characteristic<u8> = hid
        .add_characteristic(
            0x2a4eu16,
            &[
                CharacteristicProp::Read,
                CharacteristicProp::WriteWithoutResponse,
            ],
            PROTOCOL_REPORT,
            &mut protocol_mode_storage,
        )
        .read_permission(HID_PERMISSION)
        .write_permission(HID_PERMISSION)
        .build();
    #[cfg(not(feature = "privacy"))]
    let mut input_builder = hid
        .add_characteristic(
            0x2a4du16,
            &[CharacteristicProp::Read, CharacteristicProp::Notify],
            [0u8; 8],
            &mut input_storage,
        )
        .read_permission(HID_PERMISSION)
        .cccd_permission(HID_PERMISSION);
    // The Report Reference carries no secret, and a HOGP host may read it
    // before bonding: keep descriptor discovery unencrypted even under secure.
    #[cfg(not(feature = "privacy"))]
    input_builder.add_descriptor_ro(0x2908u16, PermissionLevel::Allowed, &REPORT_REF_INPUT);
    #[cfg(not(feature = "privacy"))]
    let input_report: Characteristic<[u8; 8]> = input_builder.build();
    #[cfg(not(feature = "privacy"))]
    let mut output_builder = hid
        .add_characteristic(
            0x2a4du16,
            &[
                CharacteristicProp::Read,
                CharacteristicProp::Write,
                CharacteristicProp::WriteWithoutResponse,
            ],
            [0u8; 1],
            &mut output_storage,
        )
        .read_permission(HID_PERMISSION)
        .write_permission(HID_PERMISSION);
    #[cfg(not(feature = "privacy"))]
    output_builder.add_descriptor_ro(0x2908u16, PermissionLevel::Allowed, &REPORT_REF_OUTPUT);
    #[cfg(not(feature = "privacy"))]
    let output_report: Characteristic<[u8; 1]> = output_builder.build();
    #[cfg(not(feature = "privacy"))]
    let boot_input: Characteristic<[u8; 8]> = hid
        .add_characteristic(
            0x2a22u16,
            &[CharacteristicProp::Read, CharacteristicProp::Notify],
            [0u8; 8],
            &mut boot_input_storage,
        )
        .read_permission(HID_PERMISSION)
        .cccd_permission(HID_PERMISSION)
        .build();
    // HOGP lists Read, Write and Write Without Response for the Boot Keyboard
    // Output Report: a host may drive the LEDs with a Write Command.
    #[cfg(not(feature = "privacy"))]
    let boot_output: Characteristic<[u8; 1]> = hid
        .add_characteristic(
            0x2a32u16,
            &[
                CharacteristicProp::Read,
                CharacteristicProp::Write,
                CharacteristicProp::WriteWithoutResponse,
            ],
            [0u8; 1],
            &mut boot_output_storage,
        )
        .read_permission(HID_PERMISSION)
        .write_permission(HID_PERMISSION)
        .build();
    #[cfg(not(feature = "privacy"))]
    hid.build();

    // Vendor service. The mirror is diagnostic; the bond commands are a test
    // control, not part of a product profile: an unauthenticated peer must be
    // able to clear a bond it cannot use, so `DEL!`/`WIPE`/`FALT` only exist
    // in images built with the non-default `accept-control` feature.
    #[cfg(feature = "secure")]
    let mut control_service = table.add_service(Service::new(CONTROL_SERVICE_UUID));
    #[cfg(feature = "accept-control")]
    let bond_control: Characteristic<[u8; 4]> = control_service
        .add_characteristic(
            BOND_CONTROL_UUID,
            &[CharacteristicProp::Write],
            [0u8; 4],
            &mut bond_control_storage,
        )
        .build();
    #[cfg(feature = "secure")]
    let mirror: Characteristic<[u8; 8]> = control_service
        .add_characteristic(
            MIRROR_UUID,
            &[CharacteristicProp::Read, CharacteristicProp::Notify],
            [0u8; 8],
            &mut mirror_storage,
        )
        .read_permission(HID_PERMISSION)
        .cccd_permission(HID_PERMISSION)
        .build();
    #[cfg(feature = "secure")]
    control_service.build();
    // Privacy-only service: opaque value behind HID_PERMISSION; no HOGP in
    // the live table so Android releases the ACL and RPA rotation proceeds.
    #[cfg(feature = "privacy")]
    let mut _privacy_svc = table.add_service(Service::new(PRIVACY_SERVICE_UUID));
    #[cfg(feature = "privacy")]
    let _privacy_value: Characteristic<[u8; 4]> = _privacy_svc
        .add_characteristic(
            PRIVACY_VALUE_UUID,
            &[
                CharacteristicProp::Read,
                CharacteristicProp::Write,
                CharacteristicProp::Notify,
            ],
            [0u8; 4],
            &mut privacy_value_storage,
        )
        .read_permission(HID_PERMISSION)
        .write_permission(HID_PERMISSION)
        .cccd_permission(HID_PERMISSION)
        .build();
    #[cfg(feature = "privacy")]
    _privacy_svc.build();
    let server = AttributeServer::<NoopRawMutex, DefaultPacketPool, 64, 1>::new(table);

    let runner_task = async {
        use core::fmt::Write;
        if let Err(error) = runner.run().await {
            let _ = write!(ErrorSink, "{error:?}");
        }
        fatal(stats, 1).await;
    };
    let app_task = async {
        let mut adv_data = [0u8; 31];
        // Android commonly receives only ADV_IND, so the name and the HID
        // service UUID have to be in the advertising data itself.
        // Under privacy, omit HID UUID and appearance so Android does not cache
        // the HOGP layout and retains the ACL across app disconnect.
        #[cfg(not(feature = "privacy"))]
        let hid_uuids = [[0x12u8, 0x18u8]];
        #[cfg(not(feature = "privacy"))]
        let adv_structures = [
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::CompleteServiceUuids16(&hid_uuids),
            AdStructure::Unknown {
                ty: 0x19,
                data: &appearance,
            },
            AdStructure::CompleteLocalName(LOCAL_NAME),
        ];
        #[cfg(feature = "privacy")]
        let adv_structures = [
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::CompleteLocalName(LOCAL_NAME),
        ];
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

        // Per-peer client ATT shadow, seeded from the records read at boot.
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
            #[allow(unused_mut)]
            let mut adv_params = AdvertisementParameters::default();
            // Rebuild the Filter Accept List from the live bond table: the
            // controller resolves the peer's RPA and admits only listed
            // identities. Without bonds the list stays empty and advertising
            // remains unfiltered, so first pairing still works.
            #[cfg(feature = "fal-filter")]
            let members = stack.with_bond_information(|bonds| {
                let mut list = heapless::Vec::<Address, BOND_CAPACITY>::new();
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
            // Bonding: without the bonding bit Android's SMP takes its
            // non-bonding path and never follows LL_ENC_RSP with
            // LL_START_ENC_REQ.
            #[cfg(feature = "secure")]
            if connection.set_bondable(true).is_err() {
                fatal(stats, 16).await;
            }
            let connection = match connection.with_attribute_server(&server) {
                Ok(connection) => connection,
                Err(_) => fatal(stats, 6).await,
            };
            // Restore the bonded peer's CCCD state now that the Host has
            // allocated this connection's client-table slot.
            #[cfg(feature = "secure")]
            crate::client_att::restore(&server, &connection, &att_shadow);
            stats.inc(STAT_CONNECTIONS);
            stats.phase(PHASE_CONNECTED);
            // Reset protocol mode per connection (not applicable under privacy).
            #[cfg(not(feature = "privacy"))]
            if connection.set(&protocol_mode, &PROTOCOL_REPORT).is_err() {
                fatal(stats, 18).await;
            }
            hid_put(HID_PROTOCOL_MODE, u32::from(PROTOCOL_REPORT));
            // The peripheral Security Request is what makes macOS show its
            // pairing prompt before the app touches an encrypted attribute.
            // It must not race an app-initiated pairing: Android aborts SMP
            // when a Security Request arrives while it is already pairing, so
            // only send it once the central's own flow had ample time.
            #[cfg(feature = "secure")]
            let mut security_deadline = Some(Instant::now() + Duration::from_millis(10_000));
            // CCCD descriptors accept writes before the peer bonds, so a
            // subscription can exist while `snapshot` still refuses to record
            // it. Remember the write and persist it once pairing completes.
            #[cfg(feature = "secure")]
            let mut cccd_written = false;
            #[cfg(not(feature = "privacy"))]
            let mut hid_state = HidState::new();
            let mut next_report_at = Instant::now();

            loop {
                // Report tick. It runs between connection events: the Host
                // task is polled cooperatively by the RF pump, so awaiting the
                // notification here never touches a radio deadline.
                if Instant::now() >= next_report_at {
                    next_report_at = Instant::now() + Duration::from_millis(REPORT_INTERVAL_MS);
                    // HID reports and mirror are skipped under privacy; the tick
                    // still fires to keep the security-deadline timer responsive.
                    #[cfg(not(feature = "privacy"))]
                    {
                        #[cfg(feature = "secure")]
                        let encrypted = connection
                            .raw()
                            .security_level()
                            .map(|level| level.encrypted())
                            .unwrap_or(false);
                        #[cfg(not(feature = "secure"))]
                        let encrypted = true;
                        // Diagnostic only: with encryption-required CCCDs a
                        // subscribed link is already encrypted, so this counts
                        // ticks spent on a plain link, not lost reports.
                        if !encrypted {
                            hid_inc(HID_BLOCKED_UNENCRYPTED);
                        }
                        let boot = hid_state.protocol_mode == 0;
                        let hid_subscribed = if boot {
                            boot_input.should_notify(&connection)
                        } else {
                            input_report.should_notify(&connection)
                        };
                        // The diagnostic mirror is subscribed by the macOS harness,
                        // which cannot see the HID service through CoreBluetooth.
                        #[cfg(feature = "secure")]
                        let mirror_subscribed = mirror.should_notify(&connection);
                        #[cfg(not(feature = "secure"))]
                        let mirror_subscribed = false;
                        let subscribed = hid_subscribed || mirror_subscribed;
                        if subscribed && !hid_state.subscribed {
                            hid_state.seq = 0;
                            hid_inc(HID_SUBSCRIPTION_EDGES);
                        }
                        hid_state.subscribed = subscribed;
                        if subscribed && encrypted {
                            let bytes = REPORT_CYCLE[hid_state.seq % REPORT_CYCLE.len()];
                            let mut sent_any = false;
                            if hid_subscribed {
                                // `try_` keeps the Host poll non-blocking: a full
                                // queue is counted and the same report is retried
                                // on the next tick.
                                let sent = if boot {
                                    boot_input.try_notify_raw(&connection, &bytes, false)
                                } else {
                                    input_report.try_notify_raw(&connection, &bytes, false)
                                };
                                match sent {
                                    Ok(()) => {
                                        if boot {
                                            hid_inc(HID_BOOT_INPUT_SENT);
                                        } else {
                                            hid_inc(HID_REPORTS_SENT);
                                        }
                                        sent_any = true;
                                    }
                                    Err(_) => {
                                        hid_inc(HID_NOTIFY_ERRORS);
                                        hid_put(HID_LAST_ERROR, 1);
                                    }
                                }
                            }
                            #[cfg(feature = "secure")]
                            if mirror_subscribed {
                                match mirror.try_notify_raw(&connection, &bytes, false) {
                                    Ok(()) => sent_any = true,
                                    Err(_) => {
                                        hid_inc(HID_NOTIFY_ERRORS);
                                        hid_put(HID_LAST_ERROR, 2);
                                    }
                                }
                            }
                            if sent_any {
                                hid_state.seq = (hid_state.seq + 1) % REPORT_CYCLE.len();
                            }
                        } else {
                            hid_state.seq = 0;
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

                // The deadline also bounds the report timer, so the tick above
                // is never delayed past its interval by a long select.
                #[cfg(feature = "secure")]
                let deadline = match security_deadline {
                    Some(deadline) if deadline < next_report_at => deadline,
                    _ => next_report_at,
                };
                #[cfg(not(feature = "secure"))]
                let deadline = next_report_at;
                let event = match select(connection.next(), Timer::at(deadline)).await {
                    Either::First(event) => Some(event),
                    Either::Second(()) => None,
                };
                let Some(event) = event else {
                    continue;
                };
                match event {
                    GattConnectionEvent::Disconnected { .. } => {
                        // The GattConnection and its client table are still
                        // alive here; capture the final CCCD state before the
                        // drop clears it for non-bonded peers. A subscription
                        // written before pairing completed may only be
                        // recordable now that the peer is bonded.
                        #[cfg(feature = "secure")]
                        crate::client_att::snapshot(
                            &server,
                            &connection,
                            &mut att_shadow,
                            cccd_written,
                        );
                        stats.inc(STAT_DISCONNECTS);
                        break;
                    }
                    GattConnectionEvent::Gatt { event } => {
                        #[cfg(not(feature = "privacy"))]
                        let mut wrote_output = false;
                        #[cfg(not(feature = "privacy"))]
                        let mut wrote_boot_output = false;
                        #[cfg(not(feature = "privacy"))]
                        let mut wrote_control_point = false;
                        #[cfg(not(feature = "privacy"))]
                        let mut wrote_protocol = false;
                        #[cfg(feature = "accept-control")]
                        let mut wrote_bond_control = false;
                        match &event {
                            #[cfg(not(feature = "privacy"))]
                            GattEvent::Read(event) if event.handle() == hid_info.handle => {
                                hid_inc(HID_INFO_READS);
                            }
                            #[cfg(not(feature = "privacy"))]
                            GattEvent::Read(event) if event.handle() == report_map.handle => {
                                hid_inc(HID_REPORT_MAP_READS);
                            }
                            #[cfg(not(feature = "privacy"))]
                            GattEvent::Write(event) if event.handle() == output_report.handle => {
                                wrote_output = true;
                            }
                            #[cfg(not(feature = "privacy"))]
                            GattEvent::Write(event) if event.handle() == boot_output.handle => {
                                wrote_boot_output = true;
                            }
                            #[cfg(not(feature = "privacy"))]
                            GattEvent::Write(event) if event.handle() == control_point.handle => {
                                wrote_control_point = true;
                            }
                            #[cfg(not(feature = "privacy"))]
                            GattEvent::Write(event) if event.handle() == protocol_mode.handle => {
                                wrote_protocol = true;
                            }
                            #[cfg(feature = "accept-control")]
                            GattEvent::Write(event) if event.handle() == bond_control.handle => {
                                wrote_bond_control = true;
                            }
                            _ => {}
                        }
                        // A CCCD write is the only GATT event that changes the
                        // client ATT table we persist.
                        #[cfg(feature = "secure")]
                        let wrote_cccd = match &event {
                            GattEvent::Write(event) => {
                                let h = event.handle();
                                #[cfg(not(feature = "privacy"))]
                                let report_cccd = input_report.cccd_handle == Some(h)
                                    || boot_input.cccd_handle == Some(h);
                                #[cfg(feature = "privacy")]
                                let report_cccd = _privacy_value.cccd_handle == Some(h);
                                report_cccd || mirror.cccd_handle == Some(h)
                            }
                            _ => false,
                        };
                        // Discovery, MTU exchange and CCCD writes also need replies.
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
                        #[cfg(not(feature = "privacy"))]
                        if wrote_output {
                            let led = match connection.get(&output_report) {
                                Ok(value) => value,
                                Err(_) => fatal(stats, 8).await,
                            };
                            hid_inc(HID_LED_WRITES);
                            hid_put(HID_LED_VALUE, u32::from(led[0]));
                        }
                        #[cfg(not(feature = "privacy"))]
                        if wrote_boot_output {
                            let led = match connection.get(&boot_output) {
                                Ok(value) => value,
                                Err(_) => fatal(stats, 9).await,
                            };
                            hid_inc(HID_LED_WRITES);
                            hid_put(HID_LED_VALUE, u32::from(led[0]));
                        }
                        #[cfg(not(feature = "privacy"))]
                        if wrote_control_point {
                            let command = match connection.get(&control_point) {
                                Ok(value) => value,
                                Err(_) => fatal(stats, 10).await,
                            };
                            hid_inc(HID_CONTROL_POINT_WRITES);
                            hid_put(HID_CONTROL_POINT_LAST, u32::from(command));
                        }
                        #[cfg(not(feature = "privacy"))]
                        if wrote_protocol {
                            let mode = match connection.get(&protocol_mode) {
                                Ok(value) => value,
                                Err(_) => fatal(stats, 12).await,
                            };
                            hid_state.protocol_mode = mode;
                            hid_state.subscribed = false;
                            hid_state.seq = 0;
                            hid_inc(HID_PROTOCOL_MODE_WRITES);
                            hid_put(HID_PROTOCOL_MODE, u32::from(mode));
                        }
                        #[cfg(feature = "accept-control")]
                        if wrote_bond_control {
                            let command = match connection.get(&bond_control) {
                                Ok(command) => command,
                                Err(_) => fatal(stats, 17).await,
                            };
                            crate::bond::bump(crate::bond::STAT_CONTROL_WRITES);
                            match &command {
                                b"DEL!" => {
                                    crate::bond::bump(crate::bond::STAT_CLEAR_REQUESTS);
                                    remove_all_bonds();
                                    crate::bond::set_rl_expected(&[]);
                                    // A snapshot queued before this command must
                                    // not be written after the tombstone, and
                                    // the shadow must not resurrect the deleted
                                    // peers on the next snapshot.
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
                        // Pairing Complete can arrive after Encryption Change;
                        // the encrypted state is the stronger fact.
                        if stats.word(STAT_SECURITY) != SECURITY_ENCRYPTED {
                            stats.set(STAT_SECURITY, SECURITY_PAIRED);
                        }
                        if let Some(bond) = bond {
                            // Trouble already inserted it; hand the full list to
                            // the RF owner, which persists it between events.
                            crate::bond::echo(&bond);
                            let snapshot = stack.with_bond_information(|bonds| {
                                let mut list = crate::bond::BondSnapshot::new();
                                for entry in bonds {
                                    let _ = list.push(entry.clone());
                                }
                                list
                            });
                            // Include this bond in the next advertisement's
                            // resolving-list and accept-list expectations.
                            crate::bond::set_rl_expected_from_snapshot(&snapshot);
                            crate::bond::signals().set_pending(snapshot);
                            // The peer may have subscribed before it bonded;
                            // snapshot() refused that write while the peer was
                            // not bonded, so fold it into the shadow now.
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
