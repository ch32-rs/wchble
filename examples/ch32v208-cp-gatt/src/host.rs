//! Trouble GATT Host constants and stats for the dual-role example.

use core::cell::Cell;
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

// Bond-store identity; the live CP table uses `PP_RANDOM_ADDRESS`.
pub const RANDOM_ADDRESS: [u8; 6] = [0x28, 0x00, 0x00, 0xee, 0xff, 0xc1];
// `acceptance` adds characteristic 1002, so that image gets its own identity.
#[cfg(feature = "acceptance")]
pub const PP_RANDOM_ADDRESS: [u8; 6] = [0x2b, 0x00, 0x00, 0xee, 0xff, 0xc1];
#[cfg(not(feature = "acceptance"))]
pub const PP_RANDOM_ADDRESS: [u8; 6] = [0x2a, 0x00, 0x00, 0xee, 0xff, 0xc1];

/// Test-only delete/wipe/fault command characteristic (`acceptance` only).
#[cfg(feature = "acceptance")]
pub const BOND_CONTROL_UUID: Uuid =
    Uuid::new_long(0x00001002_b0cd_11ec_871f_d45ddf138840u128.to_le_bytes());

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
/// CP central: L2CAP Connection Parameter Updates accepted (HCI 0x2013).
pub const STAT_UPDATE_ACCEPTED: usize = 16;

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

pub const PHASE_STARTING: u32 = 1;
pub const PHASE_ADVERTISING: u32 = 2;
pub const PHASE_CONNECTED: u32 = 3;
pub const PHASE_FATAL: u32 = 0xff;

pub const HOST_ERROR_WORDS: usize = 32;
#[no_mangle]
pub static mut HOST_ERROR: [u32; HOST_ERROR_WORDS] = [0; HOST_ERROR_WORDS];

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
}
