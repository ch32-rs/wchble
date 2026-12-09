//! Bond persistence over two CH32V208 code-flash pages.
//!
//! The 24-byte store header plus a full bond list fit one 256-byte fast-program
//! page. Records are declined when the slot was written by another advertised
//! identity; the caller must not serve them to a peer.

use ch32_hal::flash::{Blocking, Flash};
use heapless::Vec;
use trouble_host::prelude::*;
use wchble::storage::bond::{
    decode_bonds, encode_bonds, PersistedBond, MAX_BONDS, MAX_PAYLOAD,
};
use wchble::storage::{
    DualCopyStore, FlashError, FlashRegion, LoadOutcome, LocalIdentity, StoreError,
};

use crate::RAND_ADDR;

/// Two 256-byte code-flash pages reserved after the image (hot-low.x asserts
/// the link does not grow into them).
pub const BOND_SLOTS: [u32; 2] = [0x7_0000, 0x7_0100];
const PAGE_SIZE: usize = 256;

/// Store-load outcomes, for the board counters.
pub const LOAD_EMPTY: u32 = 0;
pub const LOAD_VALID: u32 = 1;
pub const LOAD_UNTRUSTED: u32 = 2;
pub const LOAD_ERROR: u32 = 3;

/// Code flash through `ch32-hal`, presented to `DualCopyStore`.
pub struct V208Flash {
    flash: Flash<'static, Blocking>,
    page: [u8; PAGE_SIZE],
    base: u32,
    erased: bool,
}

impl V208Flash {
    pub fn new(flash: Flash<'static, Blocking>) -> Self {
        Self {
            flash,
            page: [0xFF; PAGE_SIZE],
            base: 0,
            erased: false,
        }
    }
}

/// Last raw HAL flash error, for the counter dump. The HAL error kinds are
/// not exposed through `FlashError`, so keep the code here before mapping.
pub static LAST_FLASH_ERROR: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

fn raw_code(error: ch32_hal::flash::Error) -> u32 {
    match error {
        ch32_hal::flash::Error::Prog => 1,
        ch32_hal::flash::Error::Size => 2,
        ch32_hal::flash::Error::Miss => 3,
        ch32_hal::flash::Error::Seq => 4,
        ch32_hal::flash::Error::Protected => 5,
        ch32_hal::flash::Error::Unaligned => 6,
        ch32_hal::flash::Error::Parallelism => 7,
    }
}

fn map_error(error: ch32_hal::flash::Error) -> FlashError {
    LAST_FLASH_ERROR.store(raw_code(error), core::sync::atomic::Ordering::Relaxed);
    match error {
        ch32_hal::flash::Error::Size | ch32_hal::flash::Error::Unaligned => {
            FlashError::OutOfRange
        }
        ch32_hal::flash::Error::Protected => FlashError::Timeout,
        _ => FlashError::Busy,
    }
}

impl FlashRegion for V208Flash {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), FlashError> {
        self.flash.blocking_read(offset, out).map_err(map_error)
    }

    // The erase start stalls instruction fetch. Issued from the slow part of
    // flash (>128K) the core resumes at a corrupted PC, so keep both flash
    // operations in the zero-wait section via hot-low.x.
    #[inline(never)]
    #[link_section = ".highcode"]
    fn erase(&mut self, offset: u32) -> Result<(), FlashError> {
        let base = offset & !(PAGE_SIZE as u32 - 1);
        critical_section::with(|_| {
            self.flash
                .blocking_erase(base, base + PAGE_SIZE as u32)
                .map_err(map_error)
        })?;
        self.page = [0xFF; PAGE_SIZE];
        self.base = base;
        self.erased = true;
        Ok(())
    }

    #[inline(never)]
    #[link_section = ".highcode"]
    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
        let base = offset & !(PAGE_SIZE as u32 - 1);
        if !self.erased || base != self.base {
            return Err(FlashError::OutOfRange);
        }
        let start = (offset - base) as usize;
        let end = start.checked_add(data.len()).ok_or(FlashError::OutOfRange)?;
        if end > PAGE_SIZE {
            return Err(FlashError::OutOfRange);
        }
        self.page[start..end].copy_from_slice(data);
        // The HAL programs one full 256-byte page; erased bytes stay 0xFF.
        critical_section::with(|_| {
            self.flash
                .blocking_write(base, &self.page)
                .map_err(map_error)
        })
    }
}

/// Local advertised identity; records from another address are ignored.
pub fn local_identity() -> LocalIdentity {
    LocalIdentity::random(RAND_ADDR)
}

pub struct BondStore {
    store: DualCopyStore<V208Flash>,
    last: [u8; MAX_PAYLOAD],
    last_len: usize,
}

impl BondStore {
    pub fn new(flash: Flash<'static, Blocking>) -> Self {
        Self {
            store: DualCopyStore::new(V208Flash::new(flash), BOND_SLOTS),
            last: [0; MAX_PAYLOAD],
            last_len: 0,
        }
    }

    /// Load the newest valid list. A foreign or corrupt slot is reported but
    /// never erased; the first save overwrites the older copy.
    pub fn load(&mut self) -> (Vec<PersistedBond, MAX_BONDS>, u32) {
        let mut payload = [0u8; MAX_PAYLOAD];
        match self.store.load_checked(&mut payload) {
            Ok(LoadOutcome::Record(len)) => {
                let mut decoded = [PersistedBond::empty(); MAX_BONDS];
                match decode_bonds(&payload[..len], &local_identity(), &mut decoded) {
                    Ok(Some(bonds)) => {
                        self.last[..len].copy_from_slice(&payload[..len]);
                        self.last_len = len;
                        (bonds.bonds.iter().copied().collect(), LOAD_VALID)
                    }
                    Ok(None) => (Vec::new(), LOAD_UNTRUSTED),
                    Err(_) => (Vec::new(), LOAD_ERROR),
                }
            }
            Ok(LoadOutcome::Empty) => (Vec::new(), LOAD_EMPTY),
            Ok(LoadOutcome::Untrusted) => (Vec::new(), LOAD_UNTRUSTED),
            Err(_) => (Vec::new(), LOAD_ERROR),
        }
    }

    /// Persist the Host's live bond table when it differs from the last write.
    pub fn save(&mut self, stack: &crate::BleStack) -> Result<bool, StoreError> {
        let mut records = Vec::<PersistedBond, MAX_BONDS>::new();
        stack.with_bond_information(|bonds| {
            for bond in bonds {
                if records.push(from_bond(bond)).is_err() {
                    break;
                }
            }
        });
        let mut payload = [0u8; MAX_PAYLOAD];
        // No command deletes bonds here, so an empty table means the Host has
        // not finished a pairing; storing it would shadow a live bond.
        if records.is_empty() {
            return Ok(false);
        }
        let len = encode_bonds(&local_identity(), &[0; 16], &records, &mut payload)?;
        if len == self.last_len && payload[..len] == self.last[..len] {
            return Ok(false);
        }
        self.store.save(&payload[..len])?;
        self.last[..len].copy_from_slice(&payload[..len]);
        self.last_len = len;
        Ok(true)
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
