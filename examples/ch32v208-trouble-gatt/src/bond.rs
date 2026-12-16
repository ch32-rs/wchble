//! Bond persistence wiring for the secure example.
//!
//! The library stores an opaque, Host-independent [`PersistedBond`] record;
//! this module converts between it and Trouble's `BondInformation`, and keeps
//! the RAM counters the runner reads back over SWD.

use core::cell::Cell;

use heapless::Vec;
use trouble_host::prelude::*;
pub use wchble::storage::bond::{PersistedBond, MAX_BONDS};
pub use wchble::storage::LocalIdentity;

static mut SIGNALS: BondSignals = BondSignals::new();
static mut BOOT_BONDS: [PersistedBond; MAX_BONDS] = [PersistedBond::empty(); MAX_BONDS];
static mut BOOT_COUNT: usize = 0;
static mut LOCAL_IRK: [u8; 16] = [0; 16];
static mut RL_EXPECTED: [(u8, [u8; 6], [u8; 16]); MAX_BONDS] = [EXPECTED_EMPTY; MAX_BONDS];
static mut RL_EXPECTED_LEN: usize = 0;

const EXPECTED_EMPTY: (u8, [u8; 6], [u8; 16]) = (0, [0; 6], [0; 16]);

/// Shared request slots, reachable from both the RF owner and the Host future.
pub fn signals() -> &'static BondSignals {
    // SAFETY: single-threaded example; the Cell fields are only touched from
    // the Host poll and read by the RF loop between polls.
    unsafe { &*core::ptr::addr_of!(SIGNALS) }
}

/// Publish the bonds read from flash before the Host starts advertising.
pub fn set_boot_bonds(list: &[PersistedBond]) {
    let count = list.len().min(MAX_BONDS);
    // SAFETY: single-threaded boot; written before the Host future is polled.
    unsafe {
        let out = core::ptr::addr_of_mut!(BOOT_BONDS).cast::<PersistedBond>();
        for (index, record) in list[..count].iter().enumerate() {
            out.add(index).write_volatile(*record);
        }
        core::ptr::addr_of_mut!(BOOT_COUNT).write_volatile(count);
    }
}

/// Bonds loaded at boot, for [`crate::host::run`].
pub fn boot_bonds() -> &'static [PersistedBond] {
    // SAFETY: written once at boot before the Host is polled, then read-only.
    unsafe {
        let count = core::ptr::addr_of!(BOOT_COUNT).read_volatile();
        core::slice::from_raw_parts(core::ptr::addr_of!(BOOT_BONDS).cast(), count)
    }
}

/// Local IRK in use, or all zero when this boot does not use privacy.
pub fn set_local_irk(irk: &[u8; 16]) {
    // SAFETY: written once at boot before the Host is polled.
    unsafe { core::ptr::addr_of_mut!(LOCAL_IRK).write_volatile(*irk) };
}

pub fn local_irk() -> [u8; 16] {
    // SAFETY: written once at boot, then read-only.
    unsafe { core::ptr::addr_of!(LOCAL_IRK).read_volatile() }
}

/// Peers whose IRKs must be in the controller before advertising starts.
pub fn set_rl_expected(list: &[PersistedBond]) {
    let mut count = 0;
    // SAFETY: written from boot or the Host task between polls.
    unsafe {
        let out = core::ptr::addr_of_mut!(RL_EXPECTED).cast::<(u8, [u8; 6], [u8; 16])>();
        for record in list {
            let Some(irk) = record.irk else {
                continue;
            };
            if count == MAX_BONDS || irk == [0; 16] {
                continue;
            }
            // Stored addresses are display order; the controller works on-air.
            // Identity kinds 2/3 map to the on-air public/random bit.
            let mut address = record.address;
            address.reverse();
            out.add(count)
                .write_volatile((record.address_kind & 1, address, irk));
            count += 1;
        }
        core::ptr::addr_of_mut!(RL_EXPECTED_LEN).write_volatile(count);
    }
}

/// Re-derive the resolving-list expectations from the Host's live bond table,
/// so a bond added during this boot also gates the next advertisement.
pub fn set_rl_expected_from_snapshot(snapshot: &[BondInformation]) {
    let mut records = Vec::<PersistedBond, MAX_BONDS>::new();
    for bond in snapshot {
        if records.push(from_bond(bond)).is_err() {
            break;
        }
    }
    set_rl_expected(&records);
}

/// `(kind, on-air address, peer IRK)` pairs expected in the resolving list.
pub fn rl_expected() -> &'static [(u8, [u8; 6], [u8; 16])] {
    // SAFETY: written from boot or the Host task between polls.
    unsafe {
        let count = core::ptr::addr_of!(RL_EXPECTED_LEN).read_volatile();
        core::slice::from_raw_parts(core::ptr::addr_of!(RL_EXPECTED).cast(), count)
    }
}

/// Full bond list as the Host holds it.
pub type BondSnapshot = Vec<BondInformation, MAX_BONDS>;

pub const BOND_MAGIC: u32 = 0x4233_5330;
pub const BOND_ECHO_MAGIC: u32 = 0x4F48_4345;
pub const BOND_STATS_WORDS: usize = 32;
pub const BOND_ECHO_WORDS: usize = 16;

/// Load outcome reported in [`walk`] word 2.
pub const LOAD_NONE: u32 = 0;
pub const LOAD_VALID: u32 = 1;
pub const LOAD_CORRUPT: u32 = 2;
pub const LOAD_IO: u32 = 3;
pub const LOAD_FOREIGN: u32 = 4;

/// Identity advertised by this image; records from another identity are
/// ignored at boot.
pub fn local_identity() -> LocalIdentity {
    LocalIdentity::random(crate::host::RANDOM_ADDRESS)
}

pub const STAT_LOAD_RESULT: usize = 2;
pub const STAT_RECORDS_LOADED: usize = 3;
pub const STAT_WINNER_SLOT: usize = 4;
pub const STAT_WINNER_SEQ: usize = 5;
pub const STAT_SAVE_ATTEMPTS: usize = 6;
pub const STAT_SAVE_OK: usize = 7;
pub const STAT_SAVE_FAIL: usize = 8;
pub const STAT_DEFERRED: usize = 9;
pub const STAT_SAVE_ON_DISCONNECT: usize = 10;
pub const STAT_CLEAR_REQUESTS: usize = 11;
pub const STAT_CLEAR_OK: usize = 12;
pub const STAT_CLEAR_FAIL: usize = 13;
#[cfg(feature = "bond-fault")]
pub const STAT_FAULT_INJECTED: usize = 14;
pub const STAT_LAST_ERROR: usize = 15;
pub const STAT_MAX_SAVE_US: usize = 16;
pub const STAT_LAST_SAVE_US: usize = 17;
pub const STAT_BOOT_READ_US: usize = 18;
pub const STAT_PAIRS_COMPLETE: usize = 19;
pub const STAT_PAIRS_WITHOUT_BOND: usize = 20;
#[cfg(feature = "accept-control")]
pub const STAT_IN_MEMORY_REMOVED: usize = 21;
#[cfg(feature = "accept-control")]
pub const STAT_CONTROL_WRITES: usize = 22;
#[cfg(feature = "accept-control")]
pub const STAT_MALFORMED_CONTROL_WRITES: usize = 23;
pub const STAT_ADD_BOND_OK: usize = 24;
pub const STAT_ADD_BOND_FAIL: usize = 25;
pub const STAT_IDENTITY_MISMATCH: usize = 26;
pub const STAT_BLOCKED_SAVES: usize = 27;
pub const STAT_RL_NOT_READY: usize = 28;
#[cfg(feature = "fal-filter")]
pub const STAT_FAL_BUILDS: usize = 29;
#[cfg(feature = "fal-filter")]
pub const STAT_FAL_BUSY_RETRIES: usize = 30;
#[cfg(feature = "fal-filter")]
pub const STAT_FAL_MEMBERS_MAX: usize = 31;

/// Marker the acceptance runner reads to refuse a `fault` phase against an
/// image built without the injection feature.
#[cfg(feature = "bond-fault")]
#[used]
#[no_mangle]
pub static BOND_FAULT_BUILD: u32 = 1;

/// Counters and requests shared between the Host future and the RF owner.
#[no_mangle]
pub static mut BOND_STATS: [u32; BOND_STATS_WORDS] = [0; BOND_STATS_WORDS];

/// Latest bond key material, so the runner can compare the flash dump against
/// what the Host actually used without decoding the pcap.
#[no_mangle]
pub static mut BOND_ECHO: [u32; BOND_ECHO_WORDS] = [0; BOND_ECHO_WORDS];

fn word(index: usize) -> u32 {
    // SAFETY: single-threaded example; the RF loop and the Host poll never run
    // at the same time.
    unsafe {
        core::ptr::addr_of!(BOND_STATS)
            .cast::<u32>()
            .add(index)
            .read_volatile()
    }
}

/// Increment a counter.
pub fn bump(index: usize) {
    let next = word(index).wrapping_add(1);
    // SAFETY: see `word`.
    unsafe {
        core::ptr::addr_of_mut!(BOND_STATS)
            .cast::<u32>()
            .add(index)
            .write_volatile(next);
    }
}

/// Set a counter or observation.
pub fn set(index: usize, value: u32) {
    // SAFETY: see `word`.
    unsafe {
        core::ptr::addr_of_mut!(BOND_STATS)
            .cast::<u32>()
            .add(index)
            .write_volatile(value);
    }
}

/// Read a counter or observation.
pub fn value(index: usize) -> u32 {
    word(index)
}

/// Highest observed value.
pub fn observe_max(index: usize, value: u32) {
    if value > word(index) {
        set(index, value);
    }
}

/// Requests set by the Host and consumed by the RF owner.
pub struct BondSignals {
    pending: Cell<Option<BondSnapshot>>,
    /// `DEL!`: remove the in-memory bonds and write a tombstone.
    pub delete: Cell<bool>,
    /// `WIPE`: erase both slots (acceptance setup).
    pub wipe: Cell<bool>,
    /// `FALT`: truncate the next save on purpose (needs `bond-fault`).
    pub fault: Cell<bool>,
    /// Set by the RF owner once every expected peer IRK is in the controller.
    pub rl_ready: Cell<bool>,
    /// Boot loading failed or the slot holds a foreign identity: no writes.
    pub writes_blocked: Cell<bool>,
    /// `WIPE` succeeded: this boot must not save again.
    pub wipe_pending_restart: Cell<bool>,
}

impl BondSignals {
    pub const fn new() -> Self {
        Self {
            pending: Cell::new(None),
            delete: Cell::new(false),
            wipe: Cell::new(false),
            fault: Cell::new(false),
            rl_ready: Cell::new(false),
            writes_blocked: Cell::new(false),
            wipe_pending_restart: Cell::new(false),
        }
    }

    /// Replace the snapshot that is waiting to be written.
    pub fn set_pending(&self, snapshot: BondSnapshot) {
        self.pending.replace(Some(snapshot));
    }

    pub fn take_pending(&self) -> Option<BondSnapshot> {
        self.pending.take()
    }

    /// Drop a queued snapshot. A delete/wipe must not be undone by a snapshot
    /// captured before it, for either store.
    pub fn discard_pending(&self) {
        self.pending.set(None);
        crate::client_att::signals().discard_pending();
    }
}

/// Convert a Host bond into the stored record.
pub fn from_bond(bond: &BondInformation) -> PersistedBond {
    let address = bond.identity.addr.to_bytes();
    let mut record = PersistedBond::empty();
    record.ltk = bond.ltk.to_le_bytes();
    record.address_kind = address[0];
    record.address.copy_from_slice(&address[1..]);
    record.irk = bond.identity.irk.map(|key| key.0.get().to_le_bytes());
    record.is_bonded = bond.is_bonded;
    record.security_level = match bond.security_level {
        SecurityLevel::NoEncryption => 0,
        SecurityLevel::Encrypted => 1,
        SecurityLevel::EncryptedAuthenticated => 2,
    };
    record
}

/// Rebuild a Host bond from the stored record.
pub fn to_bond(record: &PersistedBond) -> BondInformation {
    let mut address = record.address;
    address.reverse();
    let identity = Identity {
        addr: Address::new(AddrKind::new(record.address_kind), BdAddr::new(address)),
        irk: record
            .irk
            .and_then(|bytes| IdentityResolvingKey::new(u128::from_le_bytes(bytes))),
    };
    let level = match record.security_level {
        1 => SecurityLevel::Encrypted,
        2 => SecurityLevel::EncryptedAuthenticated,
        _ => SecurityLevel::NoEncryption,
    };
    BondInformation::new(
        identity,
        LongTermKey::from_le_bytes(record.ltk),
        level,
        record.is_bonded,
    )
}

/// Resolve an on-air RPA through the live resolving-list IRKs.
#[cfg(feature = "secure")]
pub fn resolve_identity(address: [u8; 6]) -> Option<(u8, [u8; 6])> {
    // Live list, not the boot snapshot: a bond the Host dropped after the
    // peer rejected its LTK must stop resolving that peer.
    let target = BdAddr::new(address);
    rl_expected().iter().find_map(|&(kind, on_air, irk)| {
        let key = IdentityResolvingKey::from_le_bytes(irk)?;
        key.resolve_address(&target).then_some((kind, on_air))
    })
}

/// Resolve an on-air RPA through the boot snapshot. BondLost prunes the live
/// list, but the reconnect still needs this peer's IRK until it re-pairs.
pub fn resolve_identity_boot(address: [u8; 6]) -> Option<(u8, [u8; 6])> {
    let target = BdAddr::new(address);
    boot_bonds().iter().find_map(|record| {
        let key = IdentityResolvingKey::from_le_bytes(record.irk?)?;
        key.resolve_address(&target).then_some({
            // Stored addresses are display order; the controller works on-air.
            let mut on_air = record.address;
            on_air.reverse();
            (record.address_kind & 1, on_air)
        })
    })
}

/// Record the key material of the bond the Host just added, for dump checks.
pub fn echo(bond: &BondInformation) {
    let record = from_bond(bond);
    let ltk = record.ltk;
    let words = [
        BOND_ECHO_MAGIC,
        1,
        u32::from_be_bytes([
            record.address[0],
            record.address[1],
            record.address[2],
            record.address[3],
        ]),
        (u32::from(record.address[4]) << 24)
            | (u32::from(record.address[5]) << 16)
            | (u32::from(record.address_kind) << 8)
            | u32::from(record.is_bonded),
        u32::from_le_bytes([ltk[0], ltk[1], ltk[2], ltk[3]]),
        u32::from_le_bytes([ltk[4], ltk[5], ltk[6], ltk[7]]),
        u32::from_le_bytes([ltk[8], ltk[9], ltk[10], ltk[11]]),
        u32::from_le_bytes([ltk[12], ltk[13], ltk[14], ltk[15]]),
        (u32::from(record.security_level) << 8)
            | (u32::from(record.irk.is_some()) << 16)
            | (u32::from(record.key_len) << 24),
        // Local identity the record was written under, so the runner can compare
        // the stored prefix with the advertised address.
        {
            let local = local_identity();
            u32::from_be_bytes([
                local.address[0],
                local.address[1],
                local.address[2],
                local.address[3],
            ])
        },
        {
            let local = local_identity();
            (u32::from(local.address[4]) << 24)
                | (u32::from(local.address[5]) << 16)
                | (u32::from(local.address_kind) << 8)
                | 1
        },
        0,
        0,
        0,
        0,
        0,
    ];
    // SAFETY: see `word`.
    unsafe {
        let out = core::ptr::addr_of_mut!(BOND_ECHO).cast::<u32>();
        for (index, value) in words.iter().enumerate() {
            out.add(index).write_volatile(*value);
        }
    }
    bump(STAT_PAIRS_COMPLETE);
}
