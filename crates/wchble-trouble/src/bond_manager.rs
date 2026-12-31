//! Cooperative bond and client-ATT persistence manager for Trouble Host.
//!
//! Designed to compose with [`wchble::hci::IdleHook`] without any `static mut`
//! state or SWD diagnostic globals. Flash writes are gated by a configurable
//! guard window against the next RF deadline so DataFlash erases/programs never
//! run inside a tight connection interval.

use core::cell::{Cell, RefCell};

use heapless::Vec;
use trouble_host::prelude::*;
use wchble::hci::{IdleHook, PeripheralEvent, SoftRunner};
use wchble::storage::bond::{
    decode_bonds, encode_bonds, PersistedBond, MAX_BONDS, MAX_PAYLOAD as BOND_MAX_PAYLOAD,
};
use wchble::storage::client_att::{
    decode_client_att, encode_client_att, ClientAttRecord, MAX_CLIENT_ATT,
    MAX_PAYLOAD as CLIENT_ATT_MAX_PAYLOAD,
};
use wchble::storage::{
    DualCopyStore, FlashError, FlashRegion, LoadOutcome, LocalIdentity, StoreError,
};
use wchble::time::InstantUs;

mod single;
pub use single::SingleBond;

const DEFAULT_SAVE_GUARD_US: u32 = 60_000;
const WRITE_RETRY_LIMIT: u8 = 5;

#[inline(always)]
fn reached(now: u32, target: u32) -> bool {
    now.wrapping_sub(target) < 0x8000_0000
}

/// Convert a Trouble Host [`BondInformation`] into a [`PersistedBond`].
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

/// Rebuild a Trouble Host [`BondInformation`] from a [`PersistedBond`].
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

/// Resolve an on-air RPA against a slice of persisted bonds.
///
/// Returns `(on_air_addr_kind, on_air_identity_address)` on match.
pub fn resolve_rpa(bonds: &[PersistedBond], on_air_rpa: [u8; 6]) -> Option<(u8, [u8; 6])> {
    let target = BdAddr::new(on_air_rpa);
    bonds.iter().find_map(|record| {
        let irk = record.irk?;
        let key = IdentityResolvingKey::from_le_bytes(irk)?;
        key.resolve_address(&target).then_some({
            let mut on_air = record.address;
            on_air.reverse();
            (record.address_kind & 1, on_air)
        })
    })
}

/// Outcome of loading one persistent store at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BondLoadStatus {
    Empty,
    Valid { count: usize },
    ForeignIdentity,
    Corrupt,
    IoError,
}

/// Summary of the boot-time flash load performed by [`BondManager::load_boot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootState {
    pub bond_status: BondLoadStatus,
    pub client_att_status: Option<BondLoadStatus>,
    pub local_irk: [u8; 16],
    pub writes_blocked: bool,
}

/// Outcome of one [`BondManager::flush`] pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushResult {
    Idle,
    Deferred,
    Blocked,
    SavedBonds,
    SavedClientAtt,
    Cleared,
    Wiped,
    Error(StoreError),
}

/// Placeholder [`FlashRegion`] when client-ATT persistence is not used.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoClientAttFlash;

impl FlashRegion for NoClientAttFlash {
    fn page_size(&self) -> usize {
        0
    }
    fn read(&mut self, _offset: u32, _out: &mut [u8]) -> Result<(), FlashError> {
        Err(FlashError::OutOfRange)
    }
    fn erase(&mut self, _offset: u32) -> Result<(), FlashError> {
        Err(FlashError::OutOfRange)
    }
    fn program(&mut self, _offset: u32, _data: &[u8]) -> Result<(), FlashError> {
        Err(FlashError::OutOfRange)
    }
}

/// Single-threaded cooperative queue bridging the Host task and [`BondManager`].
pub struct BondQueue {
    pending_bonds: RefCell<Option<Vec<PersistedBond, MAX_BONDS>>>,
    pending_client_att: RefCell<Option<Vec<ClientAttRecord, MAX_CLIENT_ATT>>>,
    bond_retries: Cell<u8>,
    client_att_retries: Cell<u8>,
    delete: Cell<bool>,
    wipe: Cell<bool>,
}

impl BondQueue {
    /// Create an empty queue.
    pub const fn new() -> Self {
        Self {
            pending_bonds: RefCell::new(None),
            pending_client_att: RefCell::new(None),
            bond_retries: Cell::new(0),
            client_att_retries: Cell::new(0),
            delete: Cell::new(false),
            wipe: Cell::new(false),
        }
    }

    /// Queue the Host's current bond snapshot for persistence.
    pub fn queue_bonds(&self, bonds: &[BondInformation]) {
        let mut records = Vec::<PersistedBond, MAX_BONDS>::new();
        for bond in bonds {
            if records.push(from_bond(bond)).is_err() {
                break;
            }
        }
        *self.pending_bonds.borrow_mut() = Some(records);
        self.bond_retries.set(0);
    }

    /// Queue the Host's current client-ATT CCCD snapshot for persistence.
    pub fn queue_client_att(&self, records: &[ClientAttRecord]) {
        let mut out = Vec::<ClientAttRecord, MAX_CLIENT_ATT>::new();
        for record in records {
            if out.push(*record).is_err() {
                break;
            }
        }
        *self.pending_client_att.borrow_mut() = Some(out);
        self.client_att_retries.set(0);
    }

    /// Request clearing active bond and client-ATT records (re-pairable).
    pub fn request_delete(&self) {
        self.delete.set(true);
    }

    /// Request erasing both flash slots permanently until the next reboot.
    pub fn request_wipe(&self) {
        self.wipe.set(true);
    }

    /// True when any persistence action is pending.
    pub fn has_pending(&self) -> bool {
        self.wipe.get()
            || self.delete.get()
            || self.pending_bonds.borrow().is_some()
            || self.pending_client_att.borrow().is_some()
    }

    fn discard_all(&self) {
        *self.pending_bonds.borrow_mut() = None;
        *self.pending_client_att.borrow_mut() = None;
        self.bond_retries.set(0);
        self.client_att_retries.set(0);
        self.delete.set(false);
        self.wipe.set(false);
    }
}

impl Default for BondQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// Stateful bond and client-ATT flash manager.
pub struct BondManager<B: FlashRegion, C: FlashRegion = NoClientAttFlash> {
    local_identity: LocalIdentity,
    local_irk: [u8; 16],
    bond_store: DualCopyStore<B>,
    client_att_store: Option<DualCopyStore<C>>,
    boot_bonds: Vec<PersistedBond, MAX_BONDS>,
    boot_client_att: Vec<ClientAttRecord, MAX_CLIENT_ATT>,
    save_guard_us: u32,
    max_save_us: u32,
    writes_blocked: bool,
    wiped: bool,
}

impl<B: FlashRegion> BondManager<B, NoClientAttFlash> {
    /// Create a manager backed only by `bond_store`.
    pub fn new(local_identity: LocalIdentity, bond_store: DualCopyStore<B>) -> Self {
        Self {
            local_identity,
            local_irk: [0; 16],
            bond_store,
            client_att_store: None,
            boot_bonds: Vec::new(),
            boot_client_att: Vec::new(),
            save_guard_us: DEFAULT_SAVE_GUARD_US,
            max_save_us: 0,
            writes_blocked: false,
            wiped: false,
        }
    }
}

impl<B: FlashRegion, C: FlashRegion> BondManager<B, C> {
    /// Create a manager backed by both `bond_store` and `client_att_store`.
    pub fn with_client_att(
        local_identity: LocalIdentity,
        bond_store: DualCopyStore<B>,
        client_att_store: DualCopyStore<C>,
    ) -> Self {
        Self {
            local_identity,
            local_irk: [0; 16],
            bond_store,
            client_att_store: Some(client_att_store),
            boot_bonds: Vec::new(),
            boot_client_att: Vec::new(),
            save_guard_us: DEFAULT_SAVE_GUARD_US,
            max_save_us: 0,
            writes_blocked: false,
            wiped: false,
        }
    }

    /// Override the minimum guard window (in microseconds) before an RF deadline.
    pub const fn with_save_guard_us(mut self, guard_us: u32) -> Self {
        self.save_guard_us = guard_us;
        self
    }

    /// Load bonds (and optional client-ATT records) from flash at boot.
    ///
    /// Fails closed (`writes_blocked = true`) on corrupt, untrusted, foreign, or
    /// unreadable flash so stale records are never silently overwritten.
    pub fn load_boot(&mut self) -> BootState {
        self.load(false)
    }

    /// Block startup and writes if either copy has an I/O error or a
    /// non-erased invalid record, even when the other copy can be loaded.
    pub fn load_boot_strict(&mut self) -> BootState {
        self.load(true)
    }

    fn load(&mut self, strict: bool) -> BootState {
        self.boot_bonds.clear();
        self.boot_client_att.clear();
        self.local_irk = [0; 16];
        self.writes_blocked = false;

        let mut bond_buf = [0u8; BOND_MAX_PAYLOAD];
        let loaded = if strict {
            self.bond_store.load_strict(&mut bond_buf)
        } else {
            self.bond_store.load_checked(&mut bond_buf)
        };
        let bond_status = match loaded {
            Ok(LoadOutcome::Record(len)) => {
                let mut out = [PersistedBond::empty(); MAX_BONDS];
                match decode_bonds(&bond_buf[..len], &self.local_identity, &mut out) {
                    Ok(Some(decoded)) => {
                        self.local_irk = decoded.local_irk;
                        let count = decoded.bonds.len();
                        for record in decoded.bonds {
                            let _ = self.boot_bonds.push(*record);
                        }
                        BondLoadStatus::Valid { count }
                    }
                    Ok(None) => BondLoadStatus::ForeignIdentity,
                    Err(_) => BondLoadStatus::Corrupt,
                }
            }
            Ok(LoadOutcome::Empty) => BondLoadStatus::Empty,
            Ok(LoadOutcome::Untrusted) => BondLoadStatus::Corrupt,
            Err(StoreError::BadFormat) => BondLoadStatus::Corrupt,
            Err(_) => BondLoadStatus::IoError,
        };

        if matches!(
            bond_status,
            BondLoadStatus::ForeignIdentity | BondLoadStatus::Corrupt | BondLoadStatus::IoError
        ) {
            self.writes_blocked = true;
            self.local_irk = [0; 16];
        }

        let client_att_status = if let Some(store) = self.client_att_store.as_mut() {
            let mut catt_buf = [0u8; CLIENT_ATT_MAX_PAYLOAD];
            let loaded = if strict {
                store.load_strict(&mut catt_buf)
            } else {
                store.load_checked(&mut catt_buf)
            };
            let status = match loaded {
                Ok(LoadOutcome::Record(len)) => {
                    let mut out = [ClientAttRecord::empty(); MAX_CLIENT_ATT];
                    match decode_client_att(&catt_buf[..len], &self.local_identity, &mut out) {
                        Ok(Some(count)) => {
                            for record in &out[..count] {
                                let _ = self.boot_client_att.push(*record);
                            }
                            BondLoadStatus::Valid { count }
                        }
                        Ok(None) => BondLoadStatus::ForeignIdentity,
                        Err(_) => BondLoadStatus::Corrupt,
                    }
                }
                Ok(LoadOutcome::Empty) => BondLoadStatus::Empty,
                Ok(LoadOutcome::Untrusted) => BondLoadStatus::Corrupt,
                Err(StoreError::BadFormat) => BondLoadStatus::Corrupt,
                Err(_) => BondLoadStatus::IoError,
            };
            if matches!(
                status,
                BondLoadStatus::ForeignIdentity | BondLoadStatus::Corrupt | BondLoadStatus::IoError
            ) {
                self.writes_blocked = true;
            }
            Some(status)
        } else {
            None
        };

        BootState {
            bond_status,
            client_att_status,
            local_irk: self.local_irk,
            writes_blocked: self.writes_blocked,
        }
    }

    /// Bonds currently mirrored by the manager.
    pub fn boot_bonds(&self) -> &[PersistedBond] {
        &self.boot_bonds
    }

    /// Client-ATT records currently mirrored by the manager.
    pub fn boot_client_att(&self) -> &[ClientAttRecord] {
        &self.boot_client_att
    }

    /// Local IRK loaded or configured for this boot.
    pub fn local_irk(&self) -> [u8; 16] {
        self.local_irk
    }

    /// Set the local IRK to include in subsequent bond saves.
    pub fn set_local_irk(&mut self, irk: [u8; 16]) {
        self.local_irk = irk;
    }

    /// Persist the current `local_irk` alongside the current `boot_bonds`.
    pub fn persist_irk(&mut self) -> Result<(), StoreError> {
        if self.writes_blocked || self.wiped {
            return Err(StoreError::BadFormat);
        }
        let mut payload = [0u8; BOND_MAX_PAYLOAD];
        let len = encode_bonds(
            &self.local_identity,
            &self.local_irk,
            &self.boot_bonds,
            &mut payload,
        )?;
        self.bond_store.save(&payload[..len])
    }

    pub fn writes_blocked(&self) -> bool {
        self.writes_blocked
    }

    pub fn is_wiped(&self) -> bool {
        self.wiped
    }

    pub fn max_save_us(&self) -> u32 {
        self.max_save_us
    }

    /// Effective flash-save guard window in microseconds.
    pub fn effective_guard_us(&self) -> u32 {
        self.max_save_us
            .saturating_add(2_000)
            .max(self.save_guard_us)
    }

    /// Flush at most one pending operation from `queue` if `deadline_us` allows.
    pub fn flush<T: InstantUs>(
        &mut self,
        queue: &BondQueue,
        clock: &T,
        deadline_us: Option<u32>,
    ) -> FlushResult {
        if self.wiped || self.writes_blocked {
            let had_work = queue.has_pending();
            queue.discard_all();
            return if had_work {
                FlushResult::Blocked
            } else {
                FlushResult::Idle
            };
        }
        if !queue.has_pending() {
            return FlushResult::Idle;
        }
        if let Some(deadline) = deadline_us {
            if reached(
                clock.now_us().wrapping_add(self.effective_guard_us()),
                deadline,
            ) {
                return FlushResult::Deferred;
            }
        }

        if queue.wipe.take() {
            queue.discard_all();
            let res = self.bond_store.erase_all().and_then(|()| {
                if let Some(catt) = self.client_att_store.as_mut() {
                    catt.erase_all()
                } else {
                    Ok(())
                }
            });
            return match res {
                Ok(()) => {
                    self.wiped = true;
                    self.boot_bonds.clear();
                    self.boot_client_att.clear();
                    self.local_irk = [0; 16];
                    FlushResult::Wiped
                }
                Err(err) => FlushResult::Error(err),
            };
        }

        if queue.delete.take() {
            let res = self.bond_store.clear().and_then(|()| {
                if let Some(catt) = self.client_att_store.as_mut() {
                    catt.clear()
                } else {
                    Ok(())
                }
            });
            return match res {
                Ok(()) => {
                    self.boot_bonds.clear();
                    self.boot_client_att.clear();
                    FlushResult::Cleared
                }
                Err(err) => FlushResult::Error(err),
            };
        }

        // Release the RefMut before a failed write can requeue this snapshot.
        let pending = queue.pending_bonds.borrow_mut().take();
        if let Some(records) = pending {
            let mut payload = [0u8; BOND_MAX_PAYLOAD];
            let len = match encode_bonds(
                &self.local_identity,
                &self.local_irk,
                &records,
                &mut payload,
            ) {
                Ok(len) => len,
                Err(err) => return FlushResult::Error(err),
            };
            let started = clock.now_us();
            let res = self.bond_store.save(&payload[..len]);
            let took = clock.now_us().wrapping_sub(started);
            self.max_save_us = self.max_save_us.max(took);
            return match res {
                Ok(()) => {
                    self.boot_bonds = records;
                    queue.bond_retries.set(0);
                    FlushResult::SavedBonds
                }
                Err(err) => {
                    let retries = queue.bond_retries.get();
                    if retries < WRITE_RETRY_LIMIT && queue.pending_bonds.borrow().is_none() {
                        queue.bond_retries.set(retries + 1);
                        *queue.pending_bonds.borrow_mut() = Some(records);
                    }
                    FlushResult::Error(err)
                }
            };
        }

        // Release the RefMut before a failed write can requeue this snapshot.
        let pending = queue.pending_client_att.borrow_mut().take();
        if let Some(records) = pending {
            let Some(store) = self.client_att_store.as_mut() else {
                return FlushResult::Idle;
            };
            let mut payload = [0u8; CLIENT_ATT_MAX_PAYLOAD];
            let len = match encode_client_att(&self.local_identity, &records, &mut payload) {
                Ok(len) => len,
                Err(err) => return FlushResult::Error(err),
            };
            let started = clock.now_us();
            let res = store.save(&payload[..len]);
            let took = clock.now_us().wrapping_sub(started);
            self.max_save_us = self.max_save_us.max(took);
            return match res {
                Ok(()) => {
                    self.boot_client_att = records;
                    queue.client_att_retries.set(0);
                    FlushResult::SavedClientAtt
                }
                Err(err) => {
                    let retries = queue.client_att_retries.get();
                    if retries < WRITE_RETRY_LIMIT && queue.pending_client_att.borrow().is_none() {
                        queue.client_att_retries.set(retries + 1);
                        *queue.pending_client_att.borrow_mut() = Some(records);
                    }
                    FlushResult::Error(err)
                }
            };
        }

        FlushResult::Idle
    }
}

enum Source<'a> {
    Queue(&'a BondQueue),
    Single(&'a SingleBond),
}

/// [`IdleHook`] adapter that flushes [`BondManager`] before delegating to `inner`.
pub struct BondIdleHook<'a, I, B: FlashRegion, C: FlashRegion, T: InstantUs> {
    inner: I,
    manager: &'a mut BondManager<B, C>,
    source: Source<'a>,
    clock: &'a T,
    pub last_flush: FlushResult,
}

impl<'a, I, B: FlashRegion, C: FlashRegion, T: InstantUs> BondIdleHook<'a, I, B, C, T> {
    pub fn new(
        inner: I,
        manager: &'a mut BondManager<B, C>,
        queue: &'a BondQueue,
        clock: &'a T,
    ) -> Self {
        Self {
            inner,
            manager,
            source: Source::Queue(queue),
            clock,
            last_flush: FlushResult::Idle,
        }
    }

    /// Report verified saves and terminal errors to the enrollment owner.
    pub fn for_single(
        inner: I,
        manager: &'a mut BondManager<B, C>,
        enrollment: &'a SingleBond,
        clock: &'a T,
    ) -> Self {
        Self {
            inner,
            manager,
            source: Source::Single(enrollment),
            clock,
            last_flush: FlushResult::Idle,
        }
    }

    fn flush(&mut self, deadline: Option<u32>) {
        self.last_flush = match self.source {
            Source::Queue(queue) => self.manager.flush(queue, self.clock, deadline),
            Source::Single(state) => state.flush(self.manager, self.clock, deadline),
        };
    }

    pub fn into_inner(self) -> I {
        self.inner
    }
}

impl<I: IdleHook, B: FlashRegion, C: FlashRegion, T: InstantUs> IdleHook
    for BondIdleHook<'_, I, B, C, T>
{
    fn on_idle(&mut self, soft: &mut SoftRunner, until_us: u32, deadline_us: Option<u32>) {
        self.flush(deadline_us);
        self.inner.on_idle(soft, until_us, deadline_us);
    }

    fn on_adv_tick(&mut self, soft: &mut SoftRunner) {
        self.flush(None);
        self.inner.on_adv_tick(soft);
    }

    fn after_close(&mut self, soft: &mut SoftRunner) {
        self.flush(None);
        self.inner.after_close(soft);
    }

    fn on_event(&mut self, event: PeripheralEvent) {
        self.inner.on_event(event);
    }
}

#[cfg(test)]
mod tests {
    use core::future::poll_fn;
    use core::mem::MaybeUninit;
    use core::task::Poll;

    use wchble::hci::{peripheral, BleResources, FutureIdle};

    use super::*;

    const TEST_SLOTS: [u32; 2] = [0, 512];

    #[derive(Clone)]
    struct MemFlash {
        data: [u8; 1024],
        fail_next_erase: bool,
        fail_read: Option<u32>,
        truncate: Option<usize>,
    }

    impl MemFlash {
        fn new() -> Self {
            Self {
                data: [0xFF; 1024],
                fail_next_erase: false,
                fail_read: None,
                truncate: None,
            }
        }
    }

    impl FlashRegion for MemFlash {
        fn page_size(&self) -> usize {
            256
        }
        fn read(&mut self, offset: u32, out: &mut [u8]) -> Result<(), FlashError> {
            if self.fail_read == Some(u32::MAX)
                || self
                    .fail_read
                    .is_some_and(|at| (offset..offset + out.len() as u32).contains(&at))
            {
                return Err(FlashError::Timeout);
            }
            let start = offset as usize;
            let end = start + out.len();
            if end > self.data.len() {
                return Err(FlashError::OutOfRange);
            }
            out.copy_from_slice(&self.data[start..end]);
            Ok(())
        }
        fn erase(&mut self, offset: u32) -> Result<(), FlashError> {
            if core::mem::take(&mut self.fail_next_erase) {
                return Err(FlashError::Timeout);
            }
            let start = (offset as usize) & !255;
            if start + 256 > self.data.len() {
                return Err(FlashError::OutOfRange);
            }
            self.data[start..start + 256].fill(0xFF);
            Ok(())
        }
        fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
            let start = offset as usize;
            let end = start + data.len();
            if end > self.data.len() {
                return Err(FlashError::OutOfRange);
            }
            if let Some(n) = self.truncate.take() {
                self.data[start..start + n].copy_from_slice(&data[..n]);
                return Err(FlashError::Timeout);
            }
            for (dst, &src) in self.data[start..end].iter_mut().zip(data) {
                *dst &= src;
            }
            Ok(())
        }
    }

    struct StepClock {
        now: Cell<u32>,
    }

    impl StepClock {
        fn new(start: u32) -> Self {
            Self {
                now: Cell::new(start),
            }
        }
    }

    impl InstantUs for StepClock {
        fn now_us(&self) -> u32 {
            self.now.get()
        }
        fn delay_us(&self, us: u32) {
            self.now.set(self.now.get().wrapping_add(us));
        }
    }

    fn sample_bond() -> BondInformation {
        BondInformation::new(
            Identity {
                addr: Address::new(AddrKind::RANDOM, BdAddr::new([1, 2, 3, 4, 5, 0xC1])),
                irk: IdentityResolvingKey::new(0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10),
            },
            LongTermKey::from_le_bytes([0xAA; 16]),
            SecurityLevel::EncryptedAuthenticated,
            true,
        )
    }

    fn strict_manager() -> BondManager<MemFlash> {
        BondManager::new(
            LocalIdentity::random([1, 2, 3, 4, 5, 0xc0]),
            DualCopyStore::new(MemFlash::new(), TEST_SLOTS),
        )
    }

    fn with_irk() -> BondManager<MemFlash> {
        let mut mgr = strict_manager();
        assert_eq!(mgr.load_boot_strict().bond_status, BondLoadStatus::Empty);
        mgr.set_local_irk([0x55; 16]);
        mgr.persist_irk().unwrap();
        let boot = mgr.load_boot_strict();
        assert_eq!(boot.bond_status, BondLoadStatus::Valid { count: 0 });
        assert_eq!(boot.local_irk, [0x55; 16]);
        mgr
    }

    fn enrolled() -> BondManager<MemFlash> {
        let mut mgr = with_irk();
        let enrollment = SingleBond::new(mgr.boot_bonds()).unwrap();
        let bond = sample_bond();
        assert!(enrollment.confirm(&bond));
        assert!(!enrollment.verified(core::slice::from_ref(&bond), mgr.boot_bonds()));
        assert_eq!(
            enrollment.flush(&mut mgr, &StepClock::new(0), None),
            FlushResult::SavedBonds
        );
        assert_eq!(
            mgr.load_boot_strict().bond_status,
            BondLoadStatus::Valid { count: 1 }
        );
        assert!(enrollment.verified(&[bond], mgr.boot_bonds()));
        mgr
    }

    #[test]
    fn strict_boot_blocks_unknown_slots_and_recovers_after_io_returns() {
        let mut mgr = enrolled();
        let saved = mgr.bond_store.region().data;
        for failure in [Some(512), Some(536), Some(0), Some(u32::MAX)] {
            mgr.bond_store.region().fail_read = failure;
            let boot = mgr.load_boot_strict();
            assert_eq!(boot.bond_status, BondLoadStatus::IoError);
            assert!(boot.writes_blocked);
            assert!(mgr.persist_irk().is_err());
            let q = BondQueue::new();
            q.queue_bonds(&[]);
            assert_eq!(
                mgr.flush(&q, &StepClock::new(0), None),
                FlushResult::Blocked
            );
            assert_eq!(mgr.bond_store.region().data, saved);
            mgr.bond_store.region().fail_read = None;
            assert_eq!(
                mgr.load_boot_strict().bond_status,
                BondLoadStatus::Valid { count: 1 }
            );
            assert_eq!(to_bond(&mgr.boot_bonds()[0]), sample_bond());
        }
        // CRC failure on the latest copy must not expose the older IRK-only snapshot.
        mgr.bond_store.region().data[550] ^= 1;
        assert_eq!(mgr.load_boot_strict().bond_status, BondLoadStatus::Corrupt);
        assert!(mgr.persist_irk().is_err());
    }

    #[test]
    fn strict_boot_blocks_torn_first_enrollment_including_partial_header() {
        for written in [1, 16, 40, 80] {
            let mut mgr = with_irk();
            mgr.bond_store.region().truncate = Some(written);
            let q = BondQueue::new();
            q.queue_bonds(&[sample_bond()]);
            assert!(matches!(
                mgr.flush(&q, &StepClock::new(0), None),
                FlushResult::Error(_)
            ));
            let mut reboot = BondManager::new(mgr.local_identity, mgr.bond_store);
            let boot = reboot.load_boot_strict();
            assert_eq!(boot.bond_status, BondLoadStatus::Corrupt);
            assert!(boot.writes_blocked);
            assert!(reboot.persist_irk().is_err());
        }
    }

    #[test]
    fn repair_cannot_replace_registration_or_reopen_filter() {
        let mut mgr = enrolled();
        let state = SingleBond::new(mgr.boot_bonds()).unwrap();
        let mut temporary = sample_bond();
        temporary.is_bonded = false;
        temporary.ltk = LongTermKey::from_le_bytes([0xBB; 16]);
        assert!(!state.confirm(&temporary));
        assert!(!state.matches_host(&[temporary]));
        // Disconnect discards the temporary key. Restore before advertising.
        let mut host = Vec::<BondInformation, 1>::new();
        assert!(state.reconcile(state.matches_host(&host), |original| {
            host.push(original).unwrap();
            state.matches_host(&host)
        }));
        assert_eq!(host[0], sample_bond());
        let peer = state.peer().unwrap();
        let mut filter = wchble::ll::privacy::Privacy::new();
        filter
            .fal_add(peer.kind.into_inner(), peer.addr.into_inner())
            .unwrap();
        filter.set_filter_policy(2);
        assert!(filter.admit(peer.addr.into_inner(), true));
        assert!(!filter.admit([9, 2, 3, 4, 5, 0xc1], true));
        let mut other = sample_bond();
        other.identity.addr = Address::random([9, 2, 3, 4, 5, 0xc1]);
        assert!(!state.confirm(&other));
        assert!(!state.has_pending());
        mgr.load_boot_strict();
        assert!(state.verified(&host, mgr.boot_bonds()));
        let mut stale = mgr.boot_bonds()[0];
        stale.ltk[0] ^= 1;
        assert!(!state.verified(&host, &[stale]));
        assert!(!state.reconcile(false, |_| false));
        assert!(!state.reconcile(true, |_| true));
        assert!(!state.verified(&host, mgr.boot_bonds()));
    }

    #[test]
    fn full_event_queue_cannot_promote_an_unconfirmed_host_entry() {
        let mut mgr = with_irk();
        let state = SingleBond::new(mgr.boot_bonds()).unwrap();
        let mut events = heapless::Deque::<ConnectionEvent, 2>::new();
        for _ in 0..2 {
            events.push_back(ConnectionEvent::PassKeyInput).unwrap();
        }
        let host = [sample_bond()];
        assert!(events
            .push_back(ConnectionEvent::PairingComplete {
                security_level: host[0].security_level,
                bond: Some(host[0].clone())
            })
            .is_err());
        assert!(!state.verified(&host, mgr.boot_bonds()));
        assert!(!state.reconcile(state.matches_host(&host), |_| unreachable!()));
        assert!(!state.reconcile(true, |_| unreachable!()));
        assert!(!state.has_pending());
        assert_eq!(
            mgr.load_boot_strict().bond_status,
            BondLoadStatus::Valid { count: 0 }
        );
        assert!(!state.verified(&[], mgr.boot_bonds()));
    }

    #[test]
    fn exhausted_writes_are_sticky_even_with_an_older_bond() {
        let mut mgr = enrolled();
        let state = SingleBond::new(&[]).unwrap();
        let mut new = sample_bond();
        new.ltk = LongTermKey::from_le_bytes([0xBB; 16]);
        assert!(state.confirm(&new));
        for _ in 0..=WRITE_RETRY_LIMIT {
            mgr.bond_store.region().fail_next_erase = true;
            assert!(matches!(
                state.flush(&mut mgr, &StepClock::new(0), None),
                FlushResult::Error(_)
            ));
        }
        assert!(!state.has_pending());
        assert!(!state.reconcile(true, |_| unreachable!()));
        assert_eq!(
            mgr.load_boot_strict().bond_status,
            BondLoadStatus::Valid { count: 1 }
        );
        assert_eq!(to_bond(&mgr.boot_bonds()[0]), sample_bond());
        assert!(!state.verified(core::slice::from_ref(&new), mgr.boot_bonds()));
        assert!(!state.verified(core::slice::from_ref(&new), &[from_bond(&new)]));
    }

    #[test]
    fn bond_round_trip_and_reboot_load() {
        let local = LocalIdentity::random([0x11, 0x22, 0x33, 0x44, 0x55, 0xC0]);
        let flash = MemFlash::new();
        let clock = StepClock::new(10_000);
        let queue = BondQueue::new();
        let mut mgr = BondManager::new(local, DualCopyStore::new(flash, TEST_SLOTS));

        let boot = mgr.load_boot();
        assert_eq!(boot.bond_status, BondLoadStatus::Empty);
        assert!(!boot.writes_blocked);

        mgr.set_local_irk([0x55; 16]);
        let bond = sample_bond();
        queue.queue_bonds(&[bond.clone()]);
        assert_eq!(mgr.flush(&queue, &clock, None), FlushResult::SavedBonds);
        assert_eq!(mgr.boot_bonds().len(), 1);

        // Simulate reboot using the same flash contents.
        let mut mgr2 = BondManager::new(local, mgr.bond_store);
        let boot2 = mgr2.load_boot();
        assert_eq!(boot2.bond_status, BondLoadStatus::Valid { count: 1 });
        assert_eq!(boot2.local_irk, [0x55; 16]);
        assert_eq!(to_bond(&mgr2.boot_bonds()[0]), bond);
    }

    #[test]
    fn flush_defers_when_deadline_inside_guard_window() {
        let local = LocalIdentity::random([0x11, 0x22, 0x33, 0x44, 0x55, 0xC0]);
        let clock = StepClock::new(1_000);
        let queue = BondQueue::new();
        let mut mgr = BondManager::new(local, DualCopyStore::new(MemFlash::new(), TEST_SLOTS));
        assert_eq!(mgr.load_boot().bond_status, BondLoadStatus::Empty);

        queue.queue_bonds(&[sample_bond()]);
        // Deadline is only 20 ms away (< 60 ms guard): must defer.
        assert_eq!(
            mgr.flush(&queue, &clock, Some(21_000)),
            FlushResult::Deferred
        );
        assert!(queue.has_pending());
        // Deadline 100 ms away: flushes cleanly.
        assert_eq!(
            mgr.flush(&queue, &clock, Some(101_000)),
            FlushResult::SavedBonds
        );
        assert!(!queue.has_pending());
    }

    #[test]
    fn corrupt_flash_fails_closed_and_blocks_writes() {
        let local = LocalIdentity::random([0x11, 0x22, 0x33, 0x44, 0x55, 0xC0]);
        let mut flash = MemFlash::new();
        // Write non-0xFF garbage into slot A header so DualCopyStore sees Untrusted.
        flash.data[0..16].fill(0x12);
        let clock = StepClock::new(0);
        let queue = BondQueue::new();
        let mut mgr = BondManager::new(local, DualCopyStore::new(flash, TEST_SLOTS));

        let boot = mgr.load_boot();
        assert_eq!(boot.bond_status, BondLoadStatus::Corrupt);
        assert!(boot.writes_blocked);

        queue.queue_bonds(&[sample_bond()]);
        assert_eq!(mgr.flush(&queue, &clock, None), FlushResult::Blocked);
        assert!(!queue.has_pending());
    }

    #[test]
    fn delete_and_wipe_semantics() {
        let local = LocalIdentity::random([0x11, 0x22, 0x33, 0x44, 0x55, 0xC0]);
        let clock = StepClock::new(0);
        let queue = BondQueue::new();
        let mut mgr = BondManager::new(local, DualCopyStore::new(MemFlash::new(), TEST_SLOTS));
        mgr.load_boot();

        queue.queue_bonds(&[sample_bond()]);
        assert_eq!(mgr.flush(&queue, &clock, None), FlushResult::SavedBonds);

        queue.request_delete();
        assert_eq!(mgr.flush(&queue, &clock, None), FlushResult::Cleared);
        assert!(mgr.boot_bonds().is_empty());

        // After delete, new bonds can still be saved.
        queue.queue_bonds(&[sample_bond()]);
        assert_eq!(mgr.flush(&queue, &clock, None), FlushResult::SavedBonds);

        // After wipe, further saves are blocked for this boot.
        queue.request_wipe();
        assert_eq!(mgr.flush(&queue, &clock, None), FlushResult::Wiped);
        assert!(mgr.is_wiped());
        queue.queue_bonds(&[sample_bond()]);
        assert_eq!(mgr.flush(&queue, &clock, None), FlushResult::Blocked);
    }

    #[test]
    fn transient_flash_errors_requeue_both_snapshots() {
        let local = LocalIdentity::random([0, 0, 0, 0, 0, 0xc1]);
        let clock = StepClock::new(0);
        let queue = BondQueue::new();
        let mut flash = MemFlash::new();
        flash.fail_next_erase = true;
        let mut mgr = BondManager::with_client_att(
            local,
            DualCopyStore::new(flash.clone(), TEST_SLOTS),
            DualCopyStore::new(flash, TEST_SLOTS),
        );
        mgr.load_boot();
        queue.queue_bonds(&[sample_bond()]);
        let mut rec = ClientAttRecord::empty();
        rec.address = local.address;
        rec.address_kind = 1;
        rec.raw_len = 1;
        queue.queue_client_att(&[rec]);
        for expected in [FlushResult::SavedBonds, FlushResult::SavedClientAtt] {
            assert!(matches!(
                mgr.flush(&queue, &clock, None),
                FlushResult::Error(_)
            ));
            assert!(queue.has_pending());
            assert_eq!(mgr.flush(&queue, &clock, None), expected);
        }
        assert!(!queue.has_pending());
    }

    #[test]
    fn client_att_round_trip_through_bond_manager() {
        let local = LocalIdentity::random([0x11, 0x22, 0x33, 0x44, 0x55, 0xC0]);
        let clock = StepClock::new(0);
        let queue = BondQueue::new();
        let mut mgr = BondManager::with_client_att(
            local,
            DualCopyStore::new(MemFlash::new(), TEST_SLOTS),
            DualCopyStore::new(MemFlash::new(), TEST_SLOTS),
        );
        let boot = mgr.load_boot();
        assert_eq!(boot.client_att_status, Some(BondLoadStatus::Empty));

        let mut rec = ClientAttRecord::empty();
        rec.address_kind = 1;
        rec.address = [1, 2, 3, 4, 5, 0xC1];
        rec.raw_len = 4;
        rec.raw[..4].copy_from_slice(&[0x12, 0x34, 0x01, 0x00]);
        queue.queue_client_att(&[rec]);
        assert_eq!(mgr.flush(&queue, &clock, None), FlushResult::SavedClientAtt);
        assert_eq!(mgr.boot_client_att().len(), 1);
        assert_eq!(mgr.boot_client_att()[0].raw[..4], [0x12, 0x34, 0x01, 0x00]);
    }

    #[test]
    fn bond_idle_hook_flushes_on_adv_tick_and_after_close() {
        let local = LocalIdentity::random([0x11, 0x22, 0x33, 0x44, 0x55, 0xC0]);
        let clock = StepClock::new(0);
        let queue = BondQueue::new();
        let mut mgr = BondManager::new(local, DualCopyStore::new(MemFlash::new(), TEST_SLOTS));
        mgr.load_boot();

        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let mut fut = core::pin::pin!(poll_fn(|_| Poll::<()>::Pending));
        let inner = FutureIdle {
            future: fut.as_mut(),
            clock: &clock,
        };
        let mut hook = BondIdleHook::new(inner, &mut mgr, &queue, &clock);

        queue.queue_bonds(&[sample_bond()]);
        hook.on_adv_tick(runner.soft_mut());
        assert_eq!(hook.last_flush, FlushResult::SavedBonds);

        queue.request_delete();
        hook.after_close(runner.soft_mut());
        assert_eq!(hook.last_flush, FlushResult::Cleared);
    }
}
