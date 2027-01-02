//! Reusable Central BLE runner over [`LinkTable`].
//!
//! Provides a `StaticCell`-friendly [`CentralResources`] container and a
//! [`central()`] constructor returning `(SoftController, CentralRunner)` so
//! Central applications (such as HOGP hosts and BLE dongles) can run passive
//! scanning, initiating, and `1..=N` concurrent [`CentralLink`] connections
//! without duplicating the radio scheduling loop.

use core::cell::Cell;
use core::mem::MaybeUninit;

use crate::hci::link::{AesFromKey, LinkExtras, RunnerHost};
use crate::hci::peripheral::{earlier, reached, IdleHook, RunnerExtras};
use crate::hci::runner::{CreateConnRequest, SoftRunner};
use crate::hci::transport::{LinkKey, MAX_LINKS};
use crate::hci::SoftController;
use crate::ll::conn::{valid_access_address, ConnectParams};
use crate::ll::ctrl::FEATURE_LE_CSA2;
use crate::ll::link::central::{self, CentralLink};
use crate::ll::link::{self, Control, RxResult};
use crate::ll::privacy::is_resolvable;
use crate::ll::scan as ll_scan;
use crate::ll::sched::{
    BackgroundKind, BackgroundWindow, Decision, EventOutcome, LinkId, LinkTable, ScheduledLink,
    WorkId,
};
use crate::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use crate::rf::{LinkRadio, PhyMode, Response};
use crate::time::InstantUs;

const ADV_CHANNELS: [u8; 3] = [37, 38, 39];
const SWITCH_GUARD_US: u32 = 500;
const SCAN_CAPTURE_TIMEOUT_US: u32 = 700;
const SCAN_EXIT_US: u32 = 500;
/// Idle gap between back-to-back scan fragments. Kept strictly above
/// [`crate::hci::peripheral::FutureIdle`]'s 2,000 µs guard so the standard
/// idle hook can pump HCI and poll the Host during continuous scanning.
const SCAN_IDLE_US: u32 = 3_000;
const MIN_SCAN_US: u32 = 2_000;
const IDLE_SLICE_US: u32 = 5_000;
const CONNECT_IND_LEN: usize = 36;
/// `T_IFS` (150 µs) + LE 1M airtime for `CONNECT_IND` (10 framing octets + 34 payload octets).
const CONNECT_IND_END_US: u32 = 150 + 80 + 8 * (CONNECT_IND_LEN as u32 - 2);
/// Floor for the exit allowance reserved after an initiating scan fragment:
/// covers `T_IFS` + `CONNECT_IND` airtime (`CONNECT_IND_END_US + 8`) plus stop
/// overhead; backends with longer completion waits report a larger value via
/// [`LinkRadio::connect_ind_exit_us`].
const INITIATE_EXIT_US: u32 = CONNECT_IND_END_US + 8 + 240;
/// Default worst-case initiating exit allowance matching [`LinkRadio::connect_ind_exit_us`].
const DEFAULT_INITIATE_EXIT_US: u32 = 1_000;
const CONNECT_CHANNEL_MAP: [u8; 5] = [0xff, 0xff, 0xff, 0xff, 0x1f];
const HCI_HARDWARE_FAILURE: u8 = 0x03;

/// Maximum finite duration supported by wrapping 32-bit microsecond
/// comparisons (`i32::MAX as u32`, ~35.7 minutes).
pub const MAX_DURATION_US: u32 = i32::MAX as u32;

/// Maximum single-channel scan/initiate RX slice that leaves room for capture
/// timeout and radio exit within [`MAX_DURATION_US`].
pub const MAX_SCAN_WINDOW_US: u32 =
    MAX_DURATION_US - (SCAN_CAPTURE_TIMEOUT_US + 200 + DEFAULT_INITIATE_EXIT_US);

#[derive(Clone, Copy)]
struct SlotRecord {
    id: LinkId,
    access_addr: u32,
    initial_key: LinkKey,
}

struct PendingConnection {
    params: ConnectParams,
    peer_identity: Option<(u8, [u8; 6])>,
    connect_done: u32,
    local_features: [u8; 8],
}

struct RunnerState<const N: usize> {
    slots: [Option<SlotRecord>; N],
    bg_work: Option<(WorkId, u32)>,
    initiator: Option<Initiator>,
    scan_ch: u8,
    /// Pending scan cooldown `(target_us, max_delay_us)`; `None` means ready.
    next_scan: Option<(u32, u32)>,
    scan_window_elapsed_us: u32,
    scan_generation: u32,
    /// Last observed `clock.now_us()` timestamp so unsigned forward elapsed time
    /// across long gaps between finite runs expires wrapped deadlines accurately.
    last_clock_us: Option<u32>,
    /// Set after a scan fragment completes; cleared once `IdleHook::on_idle`
    /// receives a slot at least [`SCAN_IDLE_US`] wide so `FutureIdle` cannot
    /// be starved when a tight link interval repeatedly cuts scan gaps short.
    need_host_idle: bool,
    /// Set when a link closes while other links remain active, so unbounded
    /// `IdleHook::after_close` work (such as `BondIdleHook::after_close` ->
    /// `flush(None)`) is deferred until no links remain.
    pending_after_close: bool,
    /// Set when `LinkExtras::after_close` was deferred while other links
    /// remained active, so unbounded close work in `extras` waits until empty.
    pending_extras_after_close: bool,
    stop_unconfirmed: bool,
    /// Link whose retirement must finish once `recover_quiescent` confirms idle:
    /// `(id, explicit_reason)`. `None` derives `0x3e` (establishing) or `0x1f`
    /// (established) for an in-flight `StopTimeout`; `Some(reason)` preserves
    /// the scheduler close reason from `Decision::Close` / `Decision::Invalid`.
    pending_retire: Option<(LinkId, Option<u8>)>,
    /// Submitted `CONNECT_IND` whose trailing `radio.stop()` failed; resolved on
    /// `recover_quiescent` (continuing establishment if still viable or failing
    /// once with `0x3e`) so one Host request never transmits a second `CONNECT_IND`.
    pending_connect_after_fault: Option<PendingConnection>,
}

impl<const N: usize> RunnerState<N> {
    const fn new() -> Self {
        Self {
            slots: [None; N],
            bg_work: None,
            initiator: None,
            scan_ch: 0,
            next_scan: None,
            scan_window_elapsed_us: 0,
            scan_generation: 0,
            last_clock_us: None,
            need_host_idle: false,
            pending_after_close: false,
            pending_extras_after_close: false,
            stop_unconfirmed: false,
            pending_retire: None,
            pending_connect_after_fault: None,
        }
    }

    // Freeze the resolution that selected this AdvA before dropping the
    // initiator. A stop fault can delay link creation until recovery.
    fn finish_initiation(
        &mut self,
        params: ConnectParams,
        connect_done: u32,
        local_features: [u8; 8],
    ) -> PendingConnection {
        let peer_identity = self
            .initiator
            .as_ref()
            .and_then(|init| init.resolved_identity(params.peer_random, params.peer_addr));
        self.initiator = None;
        self.scan_window_elapsed_us = 0;
        PendingConnection {
            params,
            peer_identity,
            connect_done,
            local_features,
        }
    }
}

/// Static resources for [`CentralRunner`]: soft controller, multi-link table,
/// and DMA buffers.
///
/// Defaults `N` to [`MAX_LINKS`]. Placed at 32-byte alignment with `tx` at
/// offset 0 so `CONNECT_IND` satisfies CH585 LLE 32-byte DMA fetch alignment
/// without reserving a separate buffer. Initialize via
/// [`CentralResources::init_in_place`] inside a `StaticCell`.
#[repr(C, align(32))]
pub struct CentralResources<A: AesFromKey = crate::crypto::Aes128, const N: usize = MAX_LINKS> {
    tx: DmaBuf<MAX_PDU>,
    rx: DmaBuf<RX_DMA_MIN>,
    soft: MaybeUninit<SoftRunner>,
    links: MaybeUninit<LinkTable<CentralLink<A>, N>>,
    state: RunnerState<N>,
}

impl<A: AesFromKey, const N: usize> CentralResources<A, N> {
    /// Initialize `slot` in place with zero stack temporaries.
    pub fn init_in_place(slot: &mut MaybeUninit<Self>) -> &mut Self {
        const { assert!(N <= MAX_LINKS, "CentralResources N exceeds MAX_LINKS") };
        let ptr = slot.as_mut_ptr();
        // SAFETY: `ptr` points to valid, uninitialized `CentralResources`.
        // `DmaBuf<M>` is `#[repr(transparent)]` over `[u8; M]`, and
        // `SoftRunner::new_in_place` / `LinkTable::new_in_place` initialize
        // their fields without stack copies.
        unsafe {
            core::ptr::write_bytes(core::ptr::addr_of_mut!((*ptr).tx), 0, 1);
            core::ptr::write_bytes(core::ptr::addr_of_mut!((*ptr).rx), 0, 1);
            SoftRunner::new_in_place(core::ptr::addr_of_mut!((*ptr).soft).cast());
            LinkTable::<CentralLink<A>, N>::new_in_place(
                core::ptr::addr_of_mut!((*ptr).links).cast(),
                SWITCH_GUARD_US,
            );
            core::ptr::addr_of_mut!((*ptr).state).write(RunnerState::new());
            &mut *ptr
        }
    }

    /// Borrow the underlying [`SoftRunner`] mutably.
    #[inline(always)]
    pub fn soft_mut(&mut self) -> &mut SoftRunner {
        // SAFETY: `init_in_place` always initializes `soft`.
        unsafe { self.soft.assume_init_mut() }
    }

    /// Borrow the underlying [`SoftRunner`].
    #[inline(always)]
    pub fn soft(&self) -> &SoftRunner {
        // SAFETY: `init_in_place` always initializes `soft`.
        unsafe { self.soft.assume_init_ref() }
    }

    /// True if a prior radio stop was unconfirmed; while faulted,
    /// [`CentralRunner::run`] refuses to rearm the radio or touch DMA buffers
    /// until [`CentralRunner::recover_quiescent`] confirms idle.
    #[inline(always)]
    pub fn is_faulted(&self) -> bool {
        // SAFETY: `init_in_place` always initializes `links`.
        let links = unsafe { self.links.assume_init_ref() };
        self.state.stop_unconfirmed || links.is_faulted()
    }
}

/// Construct the Host-facing [`SoftController`] and radio-side [`CentralRunner`].
pub fn central<A: AesFromKey, const N: usize>(
    resources: &mut CentralResources<A, N>,
) -> (SoftController, CentralRunner<'_, A, N>) {
    (crate::hci::new(), CentralRunner { resources })
}

/// Return reason for [`CentralRunner::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CentralOutcome {
    /// Configured `duration_us` elapsed cleanly and the radio was stopped.
    BudgetElapsed,
    /// Radio failed to stop cleanly or rejected channel setup. Check
    /// [`CentralRunner::is_faulted`] to see whether hardware idle remains
    /// unconfirmed.
    RadioFault,
}

/// Configuration for [`CentralRunner::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CentralConfig {
    /// LE features passed to [`CentralLink::new`]. Pass the same mask to
    /// [`SoftRunner::set_le_features`].
    pub local_features: [u8; 8],
    /// Optional finite run budget in microseconds (`None` runs forever).
    ///
    /// Must be at most [`MAX_DURATION_US`] (`i32::MAX as u32`, ~35.7 minutes)
    /// because budget checks use wrapping half-range `u32` comparisons.
    pub duration_us: Option<u32>,
    /// Maximum single-channel passive-scan / initiating RX slice in µs.
    ///
    /// Must be in `1..=MAX_SCAN_WINDOW_US`.
    pub scan_window_us: u32,
    /// Timeout for a pending `LE Create Connection` request in µs.
    ///
    /// Must be at most [`MAX_DURATION_US`] (`i32::MAX as u32`, ~35.7 minutes).
    pub initiator_timeout_us: u32,
}

impl CentralConfig {
    /// Build a default infinite-run configuration for `local_features`.
    pub const fn new(local_features: [u8; 8]) -> Self {
        Self {
            local_features,
            duration_us: None,
            scan_window_us: 15_000,
            initiator_timeout_us: 6_000_000,
        }
    }

    /// Set a finite run budget in microseconds (`<= MAX_DURATION_US`).
    pub const fn with_duration_us(mut self, duration_us: u32) -> Self {
        assert!(
            duration_us <= MAX_DURATION_US,
            "CentralConfig::duration_us exceeds half the u32 microsecond range"
        );
        self.duration_us = Some(duration_us);
        self
    }

    fn validate(&self) {
        if let Some(duration_us) = self.duration_us {
            assert!(
                duration_us <= MAX_DURATION_US,
                "CentralConfig::duration_us exceeds half the u32 microsecond range"
            );
        }
        assert!(
            self.initiator_timeout_us <= MAX_DURATION_US,
            "CentralConfig::initiator_timeout_us exceeds half the u32 microsecond range"
        );
        assert!(
            self.scan_window_us >= 1 && self.scan_window_us <= MAX_SCAN_WINDOW_US,
            "CentralConfig::scan_window_us out of supported range"
        );
    }
}

const RESOLVED_RPA_CACHE: usize = 4;

/// Keep AES work outside the scan turnaround. Duplicate observations do
/// not consume another slot or advance the FIFO replacement cursor.
#[derive(Default)]
struct ResolutionCache<T> {
    entries: [Option<T>; RESOLVED_RPA_CACHE],
    next: u8,
}

impl<T: PartialEq> ResolutionCache<T> {
    fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().flatten()
    }

    fn insert(&mut self, entry: T) {
        if self.iter().any(|old| old == &entry) {
            return;
        }
        let idx = usize::from(self.next);
        self.entries[idx] = Some(entry);
        self.next = ((idx + 1) % RESOLVED_RPA_CACHE) as u8;
    }
}

struct Initiator {
    generation: u32,
    request: CreateConnRequest,
    params: ConnectParams,
    deadline_us: u32,
    resolved: ResolutionCache<([u8; 6], u8, [u8; 6])>,
    // Each resolved TargetA is valid only for the corresponding AdvA and TxAdd.
    directed_resolved: ResolutionCache<(bool, [u8; 6], [u8; 6])>,
}

impl Initiator {
    #[inline(always)]
    fn accepts_peer(&self, soft: &SoftRunner, kind: u8, addr: [u8; 6]) -> bool {
        if self.request.use_accept_list {
            soft.filter_accept_contains(kind, addr)
        } else {
            kind == u8::from(self.request.peer_random) && addr == self.request.peer_addr
        }
    }

    // Only accepted identities enter this request's cache. The filter accept
    // list cannot change during filtered initiation.
    #[inline(always)]
    fn resolved_identity(&self, random: bool, addr: [u8; 6]) -> Option<(u8, [u8; 6])> {
        if !random {
            return None;
        }
        self.resolved
            .iter()
            .find_map(|&(rpa, kind, identity)| (addr == rpa).then_some((kind, identity)))
    }

    #[inline(always)]
    fn adv_matches(&self, soft: &SoftRunner, adv_random: bool, adv_addr: [u8; 6]) -> bool {
        let kind = u8::from(adv_random);
        (self.accepts_peer(soft, kind, adv_addr) && !soft.blocks_identity(kind, adv_addr))
            || self.resolved_identity(adv_random, adv_addr).is_some()
    }

    fn target_matches(
        &self,
        own_random: bool,
        own_addr: [u8; 6],
        target_random: bool,
        adv_random: bool,
        adv_addr: [u8; 6],
        target_addr: [u8; 6],
    ) -> bool {
        (target_random == own_random && target_addr == own_addr)
            || (target_random
                && self
                    .directed_resolved
                    .iter()
                    .any(|entry| *entry == (adv_random, adv_addr, target_addr)))
    }
}

enum HotScan {
    Missed,
    Rx {
        len: u8,
    },
    Connected {
        adv_addr: [u8; 6],
        adv_random: bool,
        chsel: bool,
        connect_done: u32,
    },
    /// `CONNECT_IND` was already submitted on air, then `radio.stop()` failed.
    ConnectedStopUnconfirmed {
        adv_addr: [u8; 6],
        adv_random: bool,
        chsel: bool,
        connect_done: u32,
    },
    /// Channel setup failed before RX/TX DMA was armed; radio remains idle.
    ChannelErr,
    /// Hardware stop could not be confirmed before any `CONNECT_IND` TX.
    StopUnconfirmed,
}

enum ScanResult {
    Continue,
    Connect(ConnectParams, u32),
    ConnectStopUnconfirmed(ConnectParams, u32),
    ChannelErr,
    StopUnconfirmed,
}

/// Central radio runner owning [`CentralResources`].
pub struct CentralRunner<'a, A: AesFromKey = crate::crypto::Aes128, const N: usize = MAX_LINKS> {
    resources: &'a mut CentralResources<A, N>,
}

impl<'a, A: AesFromKey, const N: usize> CentralRunner<'a, A, N> {
    /// Borrow the underlying [`SoftRunner`] mutably.
    #[inline(always)]
    pub fn soft_mut(&mut self) -> &mut SoftRunner {
        self.resources.soft_mut()
    }

    /// Borrow the underlying [`SoftRunner`].
    #[inline(always)]
    pub fn soft(&self) -> &SoftRunner {
        self.resources.soft()
    }

    /// True if an unconfirmed radio stop has latched the runner faulted.
    #[inline(always)]
    pub fn is_faulted(&self) -> bool {
        self.resources.is_faulted()
    }

    /// Attempt to confirm the radio idle after an unconfirmed stop and clear
    /// the fault latch so scheduling can resume.
    ///
    /// Returns `true` only once `radio.stop(clock)` confirms idle. On `false`
    /// the runner stays faulted without rearming or touching DMA buffers. Any
    /// link that was in flight when the stop failed is retired cleanly once
    /// quiescence is confirmed.
    ///
    /// # Safety
    ///
    /// `radio` must be the same radio whose stop was unconfirmed, and its
    /// [`LinkRadio::stop`] must truthfully confirm that hardware DMA against
    /// `self`'s buffers has ceased.
    #[inline(never)]
    pub unsafe fn recover_quiescent<R, C>(&mut self, radio: &mut R, clock: &C) -> bool
    where
        R: LinkRadio,
        C: InstantUs,
    {
        if !self.is_faulted() {
            return true;
        }
        if !radio.stop(clock) {
            return false;
        }
        let res = &mut *self.resources;
        // SAFETY: `init_in_place` initializes both `links` and `soft`.
        let links = unsafe { res.links.assume_init_mut() };
        let soft = unsafe { res.soft.assume_init_mut() };
        let state = &mut res.state;

        let now = clock.now_us();
        state.stop_unconfirmed = false;
        if links.is_faulted() {
            let _ = links.recover_quiescent(now);
        }
        if let Some((id, explicit_reason)) = state.pending_retire.take() {
            let _ = links.discard(id);
            let slot = id.slot();
            let reason = explicit_reason.unwrap_or_else(|| match state.slots[usize::from(slot)] {
                Some(rec) if soft.bridge_slot(slot).link_key() == rec.initial_key => 0x3e,
                _ => 0x1f,
            });
            close_slot(soft, &mut state.slots, slot, reason);
            state.pending_after_close = true;
            state.pending_extras_after_close = true;
            state.scan_window_elapsed_us = 0;
            state.need_host_idle = false;
        }
        reconcile_clock_gap_quiescent(links, soft, state, now);
        if let Some(pending) = state.pending_connect_after_fault.take() {
            let establish_limit_us = u32::from(pending.params.interval) * 1250 * 6;
            let connect_done = pending.connect_done;
            if now.wrapping_sub(connect_done) < establish_limit_us && links.len() < N {
                open_central_link(links, soft, &mut state.slots, pending, now);
            } else {
                let status = if now.wrapping_sub(connect_done) < establish_limit_us {
                    0x09
                } else {
                    0x3e
                };
                let _ = soft.connection_failed(status);
            }
            state.scan_window_elapsed_us = 0;
            state.need_host_idle = false;
        }
        state.next_scan = None;
        state.last_clock_us = Some(now);
        soft.radio_stop_confirmed();
        true
    }

    /// Run passive scanning, initiating, and `CentralLink` scheduling until
    /// `config.duration_us` elapses or the radio faults.
    ///
    /// Link table, slot mappings, and initiator state live in
    /// [`CentralResources`] and persist across finite runs so callers can
    /// resume cleanly after [`CentralOutcome::BudgetElapsed`].
    ///
    /// # Safety
    ///
    /// `radio`'s [`LinkRadio::stop`] must truthfully confirm that the hardware
    /// can no longer read TX or write RX storage.
    ///
    /// If this call returns [`CentralOutcome::RadioFault`] with
    /// [`Self::is_faulted`] `true`, hardware idle is still unconfirmed: the
    /// caller must keep both `radio` and the [`CentralResources`] backing
    /// `self` valid, unmodified, and at the same addresses — without moving,
    /// reusing, or dropping either — until [`Self::recover_quiescent`] confirms
    /// idle or the device resets.
    #[inline(never)]
    pub unsafe fn run<R, C, I, E>(
        &mut self,
        radio: &mut R,
        clock: &C,
        idle: &mut I,
        extras: &mut E,
        config: CentralConfig,
    ) -> CentralOutcome
    where
        R: LinkRadio,
        C: InstantUs,
        I: IdleHook,
        E: LinkExtras<Aes = A>,
    {
        config.validate();
        let res = &mut *self.resources;
        // SAFETY: `init_in_place` always initializes `links` and `soft`.
        let links = unsafe { res.links.assume_init_mut() };
        let soft = unsafe { res.soft.assume_init_mut() };
        let state = &mut res.state;

        if state.stop_unconfirmed || links.is_faulted() {
            state.stop_unconfirmed = true;
            return CentralOutcome::RadioFault;
        }

        let started = clock.now_us();
        let finish = config.duration_us.map(|d| started.wrapping_add(d));

        loop {
            let now = clock.now_us();
            if (0..MAX_LINKS as u8).any(|s| soft.bridge_slot(s).is_resetting()) {
                if !reset_all(links, soft, state, radio, clock) {
                    state.last_clock_us = Some(clock.now_us());
                    return CentralOutcome::RadioFault;
                }
                state.last_clock_us = Some(clock.now_us());
                continue;
            }

            if !reconcile_clock_gap(links, soft, state, radio, clock, now) {
                return CentralOutcome::RadioFault;
            }

            if config
                .duration_us
                .is_some_and(|d| now.wrapping_sub(started) >= d)
            {
                return finish_budget(links, soft, state, radio, clock);
            }

            let resetting = soft.reset_pending();

            if links.is_empty() && !resetting {
                if state.pending_extras_after_close {
                    state.pending_extras_after_close = false;
                    extras.after_close(soft);
                }
                if state.pending_after_close {
                    state.pending_after_close = false;
                    idle.after_close(soft);
                }
            }

            match soft.pending_connect() {
                None => {
                    if state.initiator.take().is_some() {
                        state.scan_window_elapsed_us = 0;
                        state.next_scan = None;
                        state.need_host_idle = false;
                        if let Some((id, _)) = state.bg_work.take() {
                            let _ = links.remove_background(id);
                        }
                    }
                }
                Some(request) => {
                    let generation = soft.pending_connect_generation();
                    if state
                        .initiator
                        .as_ref()
                        .is_some_and(|i| i.generation != generation || i.request != request)
                    {
                        state.initiator = None;
                    }
                    if !resetting && links.len() >= N {
                        state.initiator = None;
                        state.scan_window_elapsed_us = 0;
                        state.next_scan = None;
                        if let Some((id, _)) = state.bg_work.take() {
                            let _ = links.remove_background(id);
                        }
                        soft.clear_pending_connect();
                        let _ = soft.connection_failed(0x09);
                    } else if state.initiator.is_none() {
                        if let Some((id, _)) = state.bg_work.take() {
                            let _ = links.remove_background(id);
                        }
                        state.initiator = prepare_initiator(
                            soft,
                            &config,
                            &state.slots,
                            request,
                            generation,
                            now,
                        );
                        state.scan_window_elapsed_us = 0;
                        state.next_scan = None;
                    }
                }
            }
            if let Some(init) = state.initiator.as_ref() {
                if reached(now, init.deadline_us) {
                    state.initiator = None;
                    state.scan_window_elapsed_us = 0;
                    state.next_scan = None;
                    if let Some((id, _)) = state.bg_work.take() {
                        let _ = links.remove_background(id);
                    }
                    soft.clear_pending_connect();
                    let _ = soft.connection_failed(0x3e);
                }
            }

            let can_connect = !resetting && state.initiator.is_some() && links.len() < N;
            let scan_gen = soft.scan_enable_generation();
            if scan_gen != state.scan_generation {
                state.scan_generation = scan_gen;
                if !can_connect {
                    state.scan_window_elapsed_us = 0;
                    state.next_scan = None;
                    state.need_host_idle = false;
                    if let Some((id, _)) = state.bg_work.take() {
                        let _ = links.remove_background(id);
                    }
                }
            }
            let want_scan = !resetting && (soft.scan_state().enabled || can_connect);
            let (hci_interval_us, hci_window_us) = match state.initiator.as_ref() {
                Some(init) if can_connect => (
                    u32::from(init.request.scan_interval_slots).saturating_mul(625),
                    u32::from(init.request.scan_window_slots).saturating_mul(625),
                ),
                _ => {
                    let scan = soft.scan_state();
                    (
                        u32::from(scan.interval_slots).saturating_mul(625),
                        u32::from(scan.window_slots).saturating_mul(625),
                    )
                }
            };

            clear_stale_next_scan(&mut state.next_scan, now);

            if !want_scan {
                state.scan_window_elapsed_us = 0;
                state.next_scan = None;
                state.need_host_idle = false;
                if let Some((id, _)) = state.bg_work.take() {
                    let _ = links.remove_background(id);
                }
            } else if state.bg_work.is_none() && state.next_scan.is_none() {
                let overhead = SCAN_CAPTURE_TIMEOUT_US + 200;
                let exit_us = if can_connect {
                    radio.connect_ind_exit_us().max(INITIATE_EXIT_US)
                } else {
                    SCAN_EXIT_US
                };
                let max_window = MAX_DURATION_US.saturating_sub(overhead.saturating_add(exit_us));
                let mut rx_us = if hci_window_us == 0 {
                    config.scan_window_us
                } else {
                    hci_window_us
                        .saturating_sub(state.scan_window_elapsed_us)
                        .max(1)
                        .min(config.scan_window_us)
                }
                .min(max_window.max(1));
                let mut fits = max_window > 0;
                let mut end_us = now.wrapping_add(rx_us + overhead);

                if can_connect {
                    if let Some(init) = state.initiator.as_ref() {
                        if reached(now, init.deadline_us) {
                            fits = false;
                        } else {
                            let rem = init.deadline_us.wrapping_sub(now);
                            rx_us = rx_us.min(rem);
                            let max_span = rx_us.saturating_add(overhead).min(rem);
                            end_us = now.wrapping_add(max_span);
                        }
                    }
                }
                if fits {
                    if let Some(prepare) = links.earliest_active_prepare() {
                        let cap = prepare.wrapping_sub(SWITCH_GUARD_US + exit_us);
                        if reached(now, cap) {
                            fits = false;
                        } else {
                            let avail = cap.wrapping_sub(now);
                            if avail < MIN_SCAN_US + overhead {
                                fits = false;
                            } else {
                                rx_us = rx_us.min(avail - overhead);
                                let max_span =
                                    rx_us.saturating_add(overhead).min(end_us.wrapping_sub(now));
                                end_us = now.wrapping_add(max_span);
                            }
                        }
                    }
                }
                if fits {
                    if let Some(f) = finish {
                        if reached(now, f) {
                            fits = false;
                        } else {
                            let rem = f.wrapping_sub(now);
                            if rem <= exit_us + 200 {
                                fits = false;
                            } else {
                                let max_end_span = rem - exit_us;
                                let cur_span = end_us.wrapping_sub(now);
                                if cur_span > max_end_span {
                                    if !can_connect && max_end_span <= overhead + 200 {
                                        fits = false;
                                    } else {
                                        end_us = now.wrapping_add(max_end_span);
                                        rx_us = if can_connect {
                                            rx_us.min(max_end_span)
                                        } else {
                                            rx_us.min(max_end_span.saturating_sub(overhead).max(1))
                                        };
                                    }
                                }
                            }
                        }
                    }
                }
                if fits && end_us != now {
                    let window = BackgroundWindow {
                        kind: BackgroundKind::Scanning,
                        start_us: now,
                        end_us,
                        exit_us,
                        priority: 0,
                    };
                    if let Ok(id) = links.insert_background(window, now) {
                        state.bg_work = Some((id, rx_us));
                    }
                }
            }

            let now = clock.now_us();
            let horizon = now.wrapping_add(u32::MAX / 4);
            let step_finish = match finish {
                Some(f) if reached(now, f) => now,
                Some(f) if f.wrapping_sub(now) <= u32::MAX / 4 => f,
                _ => horizon,
            };
            match links.select(now, step_finish) {
                Decision::Run { ticket, .. } => {
                    if links.begin(ticket, now).is_err() {
                        let _ = links.cancel(ticket);
                        continue;
                    }
                    let slot = ticket.id().slot();
                    let (control, served, idle_at, idle_gap, extras_after_close) =
                        step_central_link(
                            links.link_mut(ticket.id()).expect("dispatched link"),
                            slot,
                            soft,
                            extras,
                            radio,
                            clock,
                            &mut res.rx,
                            &mut res.tx,
                            ticket.hard_end_us(),
                        );
                    let outcome = EventOutcome::Done {
                        consumed_event: served,
                        idle_at_us: idle_at,
                    };
                    match control {
                        Control::Continue => {
                            let _ = links.complete(ticket, outcome);
                            if let Some((mut deadline, mut until)) = idle_gap {
                                let now = clock.now_us();
                                if let Some(prepare) = links.earliest_active_prepare() {
                                    deadline = earlier(deadline, prepare);
                                    until = cap_deadline(now, until, deadline);
                                }
                                if let Some(init) = state.initiator.as_ref() {
                                    until = cap_deadline(now, until, init.deadline_us);
                                }
                                if let Some(f) = finish {
                                    until = cap_deadline(now, until, f);
                                }
                                if !reached(now, until) && until.wrapping_sub(now) >= SCAN_IDLE_US {
                                    state.need_host_idle = false;
                                }
                                idle.on_idle(soft, until, Some(deadline));
                            } else if state.need_host_idle && want_scan {
                                // A link event preempted the post-scan idle gap;
                                // preserve a full `SCAN_IDLE_US` slot for `FutureIdle`.
                                ensure_min_scan_idle(&mut state.next_scan, idle_at, SCAN_IDLE_US);
                            }
                        }
                        Control::Closed(reason) => {
                            let _ = links.complete(ticket, outcome);
                            let _ = links.discard(ticket.id());
                            close_slot(soft, &mut state.slots, slot, reason);
                            if links.is_empty() {
                                if extras_after_close || state.pending_extras_after_close {
                                    state.pending_extras_after_close = false;
                                    extras.after_close(soft);
                                }
                                state.pending_after_close = false;
                                idle.after_close(soft);
                            } else {
                                state.pending_extras_after_close |= extras_after_close;
                                state.pending_after_close = true;
                            }
                            state.scan_window_elapsed_us = 0;
                            state.next_scan = None;
                            state.need_host_idle = false;
                            if let Some((id, _)) = state.bg_work.take() {
                                let _ = links.remove_background(id);
                            }
                        }
                        Control::Reset => {
                            let _ = links.complete(ticket, outcome);
                            if !reset_all(links, soft, state, radio, clock) {
                                state.last_clock_us = Some(clock.now_us());
                                return CentralOutcome::RadioFault;
                            }
                        }
                        Control::Finish => {
                            let _ = links.complete(ticket, outcome);
                        }
                        Control::StopTimeout => {
                            let _ = links.complete(ticket, EventOutcome::StopUnconfirmed);
                            mark_stop_unconfirmed(state, soft, Some((ticket.id(), None)));
                            state.last_clock_us = Some(clock.now_us());
                            return CentralOutcome::RadioFault;
                        }
                    }
                }
                Decision::RunBackground { ticket, .. } => {
                    let Some((_, rx_us)) = state.bg_work.take() else {
                        let _ = links.cancel_background(ticket);
                        continue;
                    };
                    if links.begin_background(ticket, now).is_err() {
                        let _ = links.cancel_background(ticket);
                        continue;
                    }
                    let frag_start = clock.now_us();
                    let channel = ADV_CHANNELS[usize::from(state.scan_ch)];
                    state.scan_ch = (state.scan_ch + 1) % 3;
                    let init_slot = if can_connect {
                        state.initiator.as_mut()
                    } else {
                        None
                    };
                    let result = run_scan_fragment(
                        radio,
                        clock,
                        soft,
                        extras,
                        &mut res.rx,
                        &mut res.tx,
                        channel,
                        rx_us,
                        ticket.end_us(),
                        ticket.hard_end_us(),
                        config.local_features,
                        init_slot,
                    );
                    let idle_at = clock.now_us();
                    let bg_outcome = match result {
                        ScanResult::StopUnconfirmed | ScanResult::ConnectStopUnconfirmed(_, _) => {
                            EventOutcome::StopUnconfirmed
                        }
                        _ => EventOutcome::Done {
                            consumed_event: false,
                            idle_at_us: idle_at,
                        },
                    };
                    let _ = links.complete_background(ticket, bg_outcome);
                    match result {
                        ScanResult::Continue => {
                            let frag_us = idle_at.wrapping_sub(frag_start);
                            let sleep = if hci_window_us > 0 {
                                state.scan_window_elapsed_us =
                                    state.scan_window_elapsed_us.saturating_add(frag_us);
                                if state.scan_window_elapsed_us >= hci_window_us {
                                    state.scan_window_elapsed_us = 0;
                                    hci_interval_us
                                        .saturating_sub(hci_window_us)
                                        .max(SCAN_IDLE_US)
                                } else {
                                    SCAN_IDLE_US
                                }
                            } else {
                                SCAN_IDLE_US
                            };
                            state.next_scan = Some((idle_at.wrapping_add(sleep), sleep));
                            state.need_host_idle = true;
                        }
                        ScanResult::ChannelErr => {
                            state.last_clock_us = Some(idle_at);
                            return CentralOutcome::RadioFault;
                        }
                        ScanResult::StopUnconfirmed => {
                            mark_stop_unconfirmed(state, soft, None);
                            state.last_clock_us = Some(idle_at);
                            return CentralOutcome::RadioFault;
                        }
                        ScanResult::ConnectStopUnconfirmed(params, connect_done) => {
                            state.pending_connect_after_fault = Some(state.finish_initiation(
                                params,
                                connect_done,
                                config.local_features,
                            ));
                            soft.clear_pending_connect();
                            mark_stop_unconfirmed(state, soft, None);
                            state.last_clock_us = Some(idle_at);
                            return CentralOutcome::RadioFault;
                        }
                        ScanResult::Connect(params, connect_done) => {
                            let pending = state.finish_initiation(
                                params,
                                connect_done,
                                config.local_features,
                            );
                            open_central_link(links, soft, &mut state.slots, pending, idle_at);
                            soft.clear_pending_connect();
                            state.next_scan =
                                Some((idle_at.wrapping_add(SCAN_IDLE_US), SCAN_IDLE_US));
                            state.need_host_idle = true;
                        }
                    }
                }
                Decision::Skipped { .. } => {}
                Decision::BackgroundMissed { .. } => {
                    state.bg_work = None;
                }
                decision @ (Decision::Close { .. } | Decision::Invalid { .. }) => {
                    let (id, reason) = match decision {
                        Decision::Close { id, reason, .. } => (id, reason),
                        Decision::Invalid { id, .. } => (id, 0x3e),
                        _ => unreachable!(),
                    };
                    if !radio.stop(clock) {
                        mark_stop_unconfirmed(state, soft, Some((id, Some(reason))));
                        state.last_clock_us = Some(clock.now_us());
                        return CentralOutcome::RadioFault;
                    }
                    let _ = links.discard(id);
                    close_slot(soft, &mut state.slots, id.slot(), reason);
                    if links.is_empty() {
                        state.pending_extras_after_close = false;
                        extras.after_close(soft);
                        state.pending_after_close = false;
                        idle.after_close(soft);
                    } else {
                        state.pending_extras_after_close = true;
                        state.pending_after_close = true;
                    }
                    state.scan_window_elapsed_us = 0;
                    state.next_scan = None;
                    state.need_host_idle = false;
                    if let Some((id, _)) = state.bg_work.take() {
                        let _ = links.remove_background(id);
                    }
                }
                Decision::Busy { .. } => {
                    let now = clock.now_us();
                    let mut until = now.wrapping_add(100);
                    if let Some(init) = state.initiator.as_ref() {
                        until = cap_deadline(now, until, init.deadline_us);
                    }
                    if let Some(f) = finish {
                        until = cap_deadline(now, until, f);
                    }
                    let rf_deadline = links
                        .earliest_active_prepare()
                        .map_or(Some(until), |p| Some(earlier(p, until)));
                    idle.on_idle(soft, until, rf_deadline);
                }
                Decision::Idle { until_us } => {
                    let now = clock.now_us();
                    let rf_deadline = links
                        .earliest_active_prepare()
                        .map(|p| earlier(p, until_us));
                    let mut idle_until = earlier(until_us, now.wrapping_add(IDLE_SLICE_US));
                    if want_scan {
                        if let Some((target, _)) = state.next_scan {
                            if !reached(now, target) {
                                idle_until = earlier(idle_until, target);
                            }
                        }
                    }
                    if let Some(init) = state.initiator.as_ref() {
                        idle_until = cap_deadline(now, idle_until, init.deadline_us);
                    }
                    if let Some(f) = finish {
                        idle_until = cap_deadline(now, idle_until, f);
                    }
                    let until = if reached(now, idle_until) {
                        now
                    } else {
                        idle_until
                    };
                    if !reached(now, until) && until.wrapping_sub(now) >= SCAN_IDLE_US {
                        state.need_host_idle = false;
                    }
                    idle.on_idle(soft, until, rf_deadline);
                }
                Decision::Budget => {
                    return finish_budget(links, soft, state, radio, clock);
                }
                Decision::Faulted => {
                    mark_stop_unconfirmed(state, soft, None);
                    state.last_clock_us = Some(clock.now_us());
                    return CentralOutcome::RadioFault;
                }
                Decision::Exhausted => {
                    if !radio.stop(clock) {
                        mark_stop_unconfirmed(state, soft, None);
                    }
                    state.last_clock_us = Some(clock.now_us());
                    return CentralOutcome::RadioFault;
                }
            }
        }
    }
}

#[inline(always)]
fn clear_stale_next_scan(next_scan: &mut Option<(u32, u32)>, now: u32) {
    if let Some((target, max_delay)) = *next_scan {
        let ahead = target.wrapping_sub(now);
        if ahead == 0 || ahead > max_delay {
            *next_scan = None;
        }
    }
}

#[inline(always)]
fn ensure_min_scan_idle(next_scan: &mut Option<(u32, u32)>, now: u32, min_delay: u32) {
    clear_stale_next_scan(next_scan, now);
    match *next_scan {
        Some((target, _)) if target.wrapping_sub(now) >= min_delay => {}
        _ => *next_scan = Some((now.wrapping_add(min_delay), min_delay)),
    }
}

#[inline(always)]
fn cap_deadline(now: u32, until: u32, deadline: u32) -> u32 {
    if reached(now, deadline) {
        now
    } else if reached(now, until) {
        until
    } else if deadline.wrapping_sub(now) < until.wrapping_sub(now) {
        deadline
    } else {
        until
    }
}

#[inline(never)]
fn mark_stop_unconfirmed<const N: usize>(
    state: &mut RunnerState<N>,
    soft: &mut SoftRunner,
    pending_retire: Option<(LinkId, Option<u8>)>,
) {
    state.stop_unconfirmed = true;
    if pending_retire.is_some() {
        state.pending_retire = pending_retire;
    }
    soft.mark_radio_stop_unconfirmed(HCI_HARDWARE_FAILURE);
}

#[inline(never)]
fn finish_budget<A: AesFromKey, R: LinkRadio, C: InstantUs, const N: usize>(
    links: &mut LinkTable<CentralLink<A>, N>,
    soft: &mut SoftRunner,
    state: &mut RunnerState<N>,
    radio: &mut R,
    clock: &C,
) -> CentralOutcome {
    if let Some((id, _)) = state.bg_work.take() {
        let _ = links.remove_background(id);
    }
    let stopped = radio.stop(clock);
    state.last_clock_us = Some(clock.now_us());
    if stopped {
        CentralOutcome::BudgetElapsed
    } else {
        mark_stop_unconfirmed(state, soft, None);
        CentralOutcome::RadioFault
    }
}

/// Account for unsigned forward elapsed time since `state.last_clock_us` so
/// gaps exceeding the signed half-range (~35.8 min) cannot wrap expired
/// initiator, link, or scan deadlines back into the future.
#[inline(never)]
fn reconcile_clock_gap<A, R, C, const N: usize>(
    links: &mut LinkTable<CentralLink<A>, N>,
    soft: &mut SoftRunner,
    state: &mut RunnerState<N>,
    radio: &mut R,
    clock: &C,
    now: u32,
) -> bool
where
    A: AesFromKey,
    R: LinkRadio,
    C: InstantUs,
{
    let Some(last_us) = state.last_clock_us else {
        state.last_clock_us = Some(now);
        return true;
    };
    let elapsed = now.wrapping_sub(last_us);
    if elapsed == 0 {
        return true;
    }

    let mut radio_stopped = false;
    let mut any_closed = false;
    for slot in 0..N {
        let Some(rec) = state.slots[slot] else {
            continue;
        };
        let Some(link) = links.link(rec.id) else {
            continue;
        };
        let window = link.window();
        let remaining = if reached(last_us, window.deadline_us) {
            0
        } else {
            window.deadline_us.wrapping_sub(last_us)
        };
        if elapsed >= remaining && !reached(now, window.deadline_us) {
            if !radio_stopped {
                if !radio.stop(clock) {
                    mark_stop_unconfirmed(
                        state,
                        soft,
                        Some((rec.id, Some(window.deadline_reason))),
                    );
                    return false;
                }
                radio_stopped = true;
            }
            let _ = links.discard(rec.id);
            close_slot(soft, &mut state.slots, slot as u8, window.deadline_reason);
            any_closed = true;
        }
    }
    if any_closed {
        state.pending_after_close = true;
        state.pending_extras_after_close = true;
        state.scan_window_elapsed_us = 0;
        state.next_scan = None;
        state.need_host_idle = false;
        if let Some((id, _)) = state.bg_work.take() {
            let _ = links.remove_background(id);
        }
    }
    reconcile_non_link_gap(links, soft, state, last_us, elapsed);
    state.last_clock_us = Some(now);
    true
}

/// Same elapsed-time reconciliation when the radio is already confirmed idle
/// (inside [`CentralRunner::recover_quiescent`]).
#[inline(never)]
fn reconcile_clock_gap_quiescent<A: AesFromKey, const N: usize>(
    links: &mut LinkTable<CentralLink<A>, N>,
    soft: &mut SoftRunner,
    state: &mut RunnerState<N>,
    now: u32,
) {
    let Some(last_us) = state.last_clock_us else {
        return;
    };
    let elapsed = now.wrapping_sub(last_us);
    if elapsed == 0 {
        return;
    }

    let mut any_closed = false;
    for slot in 0..N {
        let Some(rec) = state.slots[slot] else {
            continue;
        };
        let Some(link) = links.link(rec.id) else {
            continue;
        };
        let window = link.window();
        let remaining = if reached(last_us, window.deadline_us) {
            0
        } else {
            window.deadline_us.wrapping_sub(last_us)
        };
        if elapsed >= remaining && !reached(now, window.deadline_us) {
            let _ = links.discard(rec.id);
            close_slot(soft, &mut state.slots, slot as u8, window.deadline_reason);
            any_closed = true;
        }
    }
    if any_closed {
        state.pending_after_close = true;
        state.pending_extras_after_close = true;
        state.scan_window_elapsed_us = 0;
        state.next_scan = None;
        state.need_host_idle = false;
        if let Some((id, _)) = state.bg_work.take() {
            let _ = links.remove_background(id);
        }
    }
    reconcile_non_link_gap(links, soft, state, last_us, elapsed);
}

#[inline(never)]
fn reconcile_non_link_gap<A: AesFromKey, const N: usize>(
    links: &mut LinkTable<CentralLink<A>, N>,
    soft: &mut SoftRunner,
    state: &mut RunnerState<N>,
    last_us: u32,
    elapsed: u32,
) {
    if let Some(init) = state.initiator.as_ref() {
        let remaining = if reached(last_us, init.deadline_us) {
            0
        } else {
            init.deadline_us.wrapping_sub(last_us)
        };
        if elapsed >= remaining {
            let still_current = soft.pending_connect() == Some(init.request)
                && soft.pending_connect_generation() == init.generation;
            state.initiator = None;
            state.scan_window_elapsed_us = 0;
            state.next_scan = None;
            if let Some((id, _)) = state.bg_work.take() {
                let _ = links.remove_background(id);
            }
            if still_current {
                soft.clear_pending_connect();
                let _ = soft.connection_failed(0x3e);
            }
        }
    }
    if let Some((target, _)) = state.next_scan {
        let remaining = if reached(last_us, target) {
            0
        } else {
            target.wrapping_sub(last_us)
        };
        if elapsed >= remaining {
            state.next_scan = None;
        }
    }
}

/// Step one `CentralLink` out-of-line so its per-event frame never sits on
/// `CentralRunner::run`'s stack while `IdleHook::on_idle` (Trouble Host / SMP)
/// executes.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn step_central_link<A, R, C, E>(
    link: &mut CentralLink<A>,
    slot: u8,
    soft: &mut SoftRunner,
    extras: &mut E,
    radio: &mut R,
    clock: &C,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    hard_end_us: u32,
) -> (Control, bool, u32, Option<(u32, u32)>, bool)
where
    A: AesFromKey,
    R: LinkRadio,
    C: InstantUs,
    E: LinkExtras<Aes = A>,
{
    let idle_until = Cell::new(None);
    let after_close_called = Cell::new(false);
    let mut host = RunnerHost::for_slot(
        slot,
        soft,
        RunnerExtras {
            inner: extras,
            idle_until: &idle_until,
            after_close_deferred: Some(&after_close_called),
        },
    );
    // SAFETY: `rx` and `tx` live in `CentralResources`; any `StopTimeout` halts
    // without reusing them.
    let control = unsafe { central::step(link, &mut host, radio, clock, rx, tx, hard_end_us) };
    (
        control,
        link.take_event_served(),
        clock.now_us(),
        idle_until.get(),
        after_close_called.get(),
    )
}

/// Construct and insert `CentralLink` out-of-line so its stack temporary never
/// stays live in `CentralRunner::run` while `IdleHook::on_idle` executes.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn open_central_link<A: AesFromKey, const N: usize>(
    links: &mut LinkTable<CentralLink<A>, N>,
    soft: &mut SoftRunner,
    slots: &mut [Option<SlotRecord>; N],
    pending: PendingConnection,
    now: u32,
) {
    let params = pending.params;
    let mut central = CentralLink::new(params, pending.connect_done, now, pending.local_features);
    central.set_peer_identity(pending.peer_identity);
    if let Some((octets, time)) = soft.suggested_data_length_explicit() {
        central.set_suggested_data_length(octets, time);
    }
    match links.insert(central) {
        Ok(id) => {
            let slot = id.slot();
            soft.set_link_establishing(slot, true);
            slots[usize::from(slot)] = Some(SlotRecord {
                id,
                access_addr: params.access_addr,
                initial_key: soft.bridge_slot(slot).link_key(),
            });
        }
        Err(_) => {
            let _ = soft.connection_failed(0x09);
        }
    }
}

#[inline(never)]
fn close_slot<const N: usize>(
    soft: &mut SoftRunner,
    slots: &mut [Option<SlotRecord>; N],
    slot: u8,
    reason: u8,
) {
    soft.set_link_establishing(slot, false);
    if let Some(rec) = slots[usize::from(slot)].take() {
        if soft.bridge_slot(slot).link_key() == rec.initial_key {
            let _ = soft.connection_failed(reason);
        } else {
            soft.close_link_slot(slot, reason);
        }
    }
}

#[inline(never)]
fn reset_all<A: AesFromKey, R: LinkRadio, C: InstantUs, const N: usize>(
    links: &mut LinkTable<CentralLink<A>, N>,
    soft: &mut SoftRunner,
    state: &mut RunnerState<N>,
    radio: &mut R,
    clock: &C,
) -> bool {
    if !radio.stop(clock) {
        mark_stop_unconfirmed(state, soft, None);
        return false;
    }
    if let Some((id, _)) = state.bg_work.take() {
        let _ = links.remove_background(id);
    }
    let _ = links.reset();
    state.slots = [None; N];
    state.initiator = None;
    state.scan_window_elapsed_us = 0;
    state.next_scan = None;
    state.need_host_idle = false;
    state.pending_after_close = false;
    state.pending_extras_after_close = false;
    state.pending_retire = None;
    state.pending_connect_after_fault = None;
    soft.clear_pending_connect();
    soft.clear_links_establishing();
    for slot in 0..MAX_LINKS as u8 {
        let bridge = soft.bridge_slot_mut(slot);
        if bridge.is_resetting() {
            bridge.reset_finished();
        }
    }
    soft.reset_radio_stopped();
    true
}

#[inline(never)]
fn prepare_initiator<const N: usize>(
    soft: &mut SoftRunner,
    config: &CentralConfig,
    slots: &[Option<SlotRecord>; N],
    request: CreateConnRequest,
    generation: u32,
    now: u32,
) -> Option<Initiator> {
    let access_addr = loop {
        let aa = soft.rand_u32();
        if valid_access_address(aa) && !slots.iter().flatten().any(|rec| rec.access_addr == aa) {
            break aa;
        }
    };
    let win_size = (request.interval_min.saturating_sub(1).min(8) as u8).max(1);
    let params = ConnectParams {
        peer_addr: request.peer_addr,
        peer_random: request.peer_random,
        chsel: false,
        access_addr,
        crc_init: soft.rand_u32() & 0x00ff_ffff,
        win_size,
        win_offset: 0,
        interval: request.interval_min,
        latency: request.latency,
        timeout: request.timeout,
        channel_map: CONNECT_CHANNEL_MAP,
        hop: 5 + (soft.rand_u32() % 12) as u8,
        sca: 0,
    };
    let (own_addr, own_random) = soft.initiator_addr(&request);
    let mut check = [0u8; CONNECT_IND_LEN];
    if params.build_connect_ind(&mut check, own_addr, own_random) != Some(CONNECT_IND_LEN) {
        soft.clear_pending_connect();
        let _ = soft.connection_failed(0x12);
        return None;
    }

    Some(Initiator {
        generation,
        request,
        params,
        deadline_us: now.wrapping_add(config.initiator_timeout_us),
        resolved: ResolutionCache::default(),
        directed_resolved: ResolutionCache::default(),
    })
}

/// Cold scan wrapper: builds `CONNECT_IND` before RX, delegates the 150 µs
/// T_IFS turnaround to `.highcode` (`scan_rx_hot`), then runs post-stop RPA
/// resolution and scan-report forwarding in normal flash.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn run_scan_fragment<R, C, E>(
    radio: &mut R,
    clock: &C,
    soft: &mut SoftRunner,
    extras: &mut E,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    channel: u8,
    rx_us: u32,
    expires: u32,
    hard_end_us: u32,
    local_features: [u8; 8],
    initiator: Option<&mut Initiator>,
) -> ScanResult
where
    R: LinkRadio,
    C: InstantUs,
    E: LinkExtras,
{
    let own = initiator.as_deref().map(|init| {
        let (own_addr, own_random) = soft.initiator_addr(&init.request);
        let _ = init
            .params
            .build_connect_ind(&mut tx.0, own_addr, own_random);
        (own_addr, own_random)
    });
    let local_csa2 =
        local_features[usize::from(FEATURE_LE_CSA2 / 8)] & (1 << (FEATURE_LE_CSA2 % 8)) != 0;

    let hot = scan_rx_hot(
        radio,
        clock,
        soft,
        extras,
        rx,
        tx,
        channel,
        rx_us,
        expires,
        hard_end_us,
        local_csa2,
        initiator.as_deref(),
        own,
    );

    match hot {
        HotScan::Missed => ScanResult::Continue,
        HotScan::ChannelErr => ScanResult::ChannelErr,
        HotScan::StopUnconfirmed => ScanResult::StopUnconfirmed,
        HotScan::Connected {
            adv_addr,
            adv_random,
            chsel,
            connect_done,
        } => {
            let mut params = initiator.expect("connected requires initiator").params;
            params.chsel = chsel;
            params.peer_addr = adv_addr;
            params.peer_random = adv_random;
            ScanResult::Connect(params, connect_done)
        }
        HotScan::ConnectedStopUnconfirmed {
            adv_addr,
            adv_random,
            chsel,
            connect_done,
        } => {
            let mut params = initiator.expect("connected requires initiator").params;
            params.chsel = chsel;
            params.peer_addr = adv_addr;
            params.peer_random = adv_random;
            ScanResult::ConnectStopUnconfirmed(params, connect_done)
        }
        HotScan::Rx { len } => {
            let len = usize::from(len);
            if let (Some(init), Some((own_addr, own_random))) = (initiator, own) {
                let pdu = &rx.0[..len];
                let header = pdu[0];
                let pdu_type = header & 0x0f;
                let adv_random = header & 0x40 != 0;
                let target_random = header & 0x80 != 0;
                let adv_addr = [pdu[2], pdu[3], pdu[4], pdu[5], pdu[6], pdu[7]];
                let target_addr = (pdu_type == 0x01 && len == 14)
                    .then(|| [pdu[8], pdu[9], pdu[10], pdu[11], pdu[12], pdu[13]]);
                if pdu_type == 0x00 || target_addr.is_some() {
                    if adv_random
                        && is_resolvable(adv_addr)
                        && !init.adv_matches(soft, adv_random, adv_addr)
                    {
                        if let Some((id_kind, identity)) = soft.resolve_peer(adv_addr, true) {
                            // Unrelated resolved advertisers must not evict
                            // the peer we are waiting to hear a second time.
                            if init.accepts_peer(soft, id_kind, identity) {
                                init.resolved.insert((adv_addr, id_kind, identity));
                            }
                        }
                    }
                    if let Some(target) = target_addr {
                        if target_random
                            && is_resolvable(target)
                            && init.adv_matches(soft, adv_random, adv_addr)
                            && !init.target_matches(
                                own_random,
                                own_addr,
                                target_random,
                                adv_random,
                                adv_addr,
                                target,
                            )
                            && soft.directed_target_matches(
                                u8::from(own_random),
                                true,
                                adv_random,
                                Some(adv_addr),
                                target,
                            )
                        {
                            init.directed_resolved
                                .insert((adv_random, adv_addr, target));
                        }
                    }
                }
            }

            if soft.scan_state().enabled {
                if let Some(pdu) = ll_scan::Pdu::parse(&rx.0[..len], true) {
                    let _ = soft.push_adv_report(&pdu, radio.rssi());
                }
            }
            ScanResult::Continue
        }
    }
}

/// Time-critical scan RX and `CONNECT_IND` T_IFS turnaround.
#[cfg_attr(highcode_adv, link_section = ".highcode")]
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn scan_rx_hot<R, C, E>(
    radio: &mut R,
    clock: &C,
    soft: &mut SoftRunner,
    extras: &mut E,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    channel: u8,
    rx_us: u32,
    expires: u32,
    hard_end_us: u32,
    local_csa2: bool,
    initiator: Option<&Initiator>,
    own: Option<([u8; 6], bool)>,
) -> HotScan
where
    R: LinkRadio,
    C: InstantUs,
    E: LinkExtras,
{
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
    radio.set_encrypt(false);
    radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
    if radio.set_channel(channel).is_err() {
        return HotScan::ChannelErr;
    }

    let now = clock.now_us();
    if reached(now, expires) {
        return HotScan::Missed;
    }
    let rx_limit = match initiator {
        Some(init) => {
            if reached(now, init.deadline_us) {
                return HotScan::Missed;
            }
            if init.deadline_us.wrapping_sub(now) < expires.wrapping_sub(now) {
                init.deadline_us
            } else {
                expires
            }
        }
        None => expires,
    };
    let max_span = rx_limit.wrapping_sub(now);
    let rx_span = rx_us.min(max_span);
    let rx_until = now.wrapping_add(rx_span);
    let rx_expires = now.wrapping_add(
        rx_span
            .saturating_add(SCAN_CAPTURE_TIMEOUT_US)
            .min(max_span),
    );
    let received = {
        let idle_until = Cell::new(None);
        let mut host = RunnerHost::new(
            soft,
            RunnerExtras {
                inner: extras,
                idle_until: &idle_until,
                after_close_deferred: None,
            },
        );
        let mut arm_times = [0; 2];
        // SAFETY: `rx` lives in `CentralResources`; on `Packet` the engine may
        // stay primed until stopped below.
        unsafe {
            link::receive_scan(
                radio,
                clock,
                &mut host,
                rx,
                rx_until,
                rx_expires,
                SCAN_CAPTURE_TIMEOUT_US,
                &mut arm_times,
            )
        }
    };

    let packet = match received {
        RxResult::Packet(packet) => packet,
        RxResult::Missed => return HotScan::Missed,
        RxResult::Stopped => return HotScan::StopUnconfirmed,
    };

    if !packet.crc_ok || packet.len > 40 || packet.len < 8 {
        return if radio.stop(clock) {
            HotScan::Missed
        } else {
            HotScan::StopUnconfirmed
        };
    }

    if let (Some(init), Some((own_addr, own_random))) = (initiator, own) {
        let pdu = &rx.0[..packet.len];
        let header = pdu[0];
        let pdu_type = header & 0x0f;
        let adv_random = header & 0x40 != 0;
        let target_random = header & 0x80 != 0;
        let adv_addr = [pdu[2], pdu[3], pdu[4], pdu[5], pdu[6], pdu[7]];
        let target_addr = (pdu_type == 0x01 && packet.len == 14)
            .then(|| [pdu[8], pdu[9], pdu[10], pdu[11], pdu[12], pdu[13]]);
        let target_ok = match target_addr {
            None => true,
            Some(target) => init.target_matches(
                own_random,
                own_addr,
                target_random,
                adv_random,
                adv_addr,
                target,
            ),
        };
        let connect_exit_us = radio.connect_ind_exit_us().max(INITIATE_EXIT_US);
        if (pdu_type == 0x00 || target_addr.is_some())
            && init.adv_matches(soft, adv_random, adv_addr)
            && target_ok
            && !reached(packet.end, init.deadline_us)
            && !reached(clock.now_us(), init.deadline_us)
            && !reached(packet.end, hard_end_us)
            && hard_end_us.wrapping_sub(packet.end) >= connect_exit_us
        {
            let use_chsel = (header & 0x20 != 0) && local_csa2;
            let mut ind_header = (tx.0[0] & !0xa0) | if adv_random { 0x80 } else { 0 };
            if use_chsel {
                ind_header |= 0x20;
            }
            tx.0[0] = ind_header;
            tx.0[8..14].copy_from_slice(&adv_addr);
            // SAFETY: `tx` lives in `CentralResources` (32-byte aligned) and
            // `stop` runs immediately afterward regardless of outcome.
            let resp =
                unsafe { radio.respond_connect_ind(clock, &tx.0[..CONNECT_IND_LEN], packet.end) };
            let done = clock.now_us();
            let connect_done = match resp {
                Ok(Response::Completed) => Some(done),
                Ok(Response::Unconfirmed) => {
                    // Wait for T_IFS + LE 1M CONNECT_IND airtime before stopping
                    // so an early return (e.g. CH592) cannot truncate a live TX.
                    let elapsed = done.wrapping_sub(packet.end);
                    if elapsed < CONNECT_IND_END_US + 8 {
                        clock.delay_us(CONNECT_IND_END_US + 8 - elapsed);
                    }
                    Some(packet.end.wrapping_add(CONNECT_IND_END_US))
                }
                Err(_) => None,
            };
            if !radio.stop(clock) {
                return match connect_done {
                    Some(connect_done) => HotScan::ConnectedStopUnconfirmed {
                        adv_addr,
                        adv_random,
                        chsel: use_chsel,
                        connect_done,
                    },
                    None => HotScan::StopUnconfirmed,
                };
            }
            return match connect_done {
                Some(connect_done) => HotScan::Connected {
                    adv_addr,
                    adv_random,
                    chsel: use_chsel,
                    connect_done,
                },
                None => HotScan::Missed,
            };
        }
    }

    if !radio.stop(clock) {
        return HotScan::StopUnconfirmed;
    }
    HotScan::Rx {
        len: packet.len as u8,
    }
}

#[cfg(all(test, not(target_arch = "riscv32")))]
mod tests {
    extern crate std;

    use core::future::poll_fn;
    use core::task::Poll;
    use std::rc::Rc;
    use std::vec;
    use std::vec::Vec;

    use super::*;
    use crate::hci::link::NoopExtras;
    use crate::hci::peripheral::FutureIdle;
    use crate::hci::transport::{self, PacketKind};
    use crate::ll::ctrl::feature_bits;
    use crate::ll::link::tests::{FakeClock, FakeRadio};
    use crate::ll::privacy::rpa_from;

    const OWN_ADDR: [u8; 6] = [0x11, 0x22, 0x33, 0x44, 0x55, 0xc0];
    const PEER_A: [u8; 6] = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xc1];
    const PEER_B: [u8; 6] = [0x10, 0x20, 0x30, 0x40, 0x50, 0xc2];
    const FEATURES: [u8; 8] = feature_bits(&[FEATURE_LE_CSA2]);

    struct StepIdle<F> {
        clock: FakeClock,
        step: F,
    }

    impl<F: FnMut(&mut SoftRunner)> IdleHook for StepIdle<F> {
        fn on_idle(&mut self, soft: &mut SoftRunner, until_us: u32, _deadline: Option<u32>) {
            soft.pump_once();
            (self.step)(soft);
            soft.pump_once();
            let now = self.clock.now();
            if !reached(now, until_us) {
                self.clock.advance(until_us.wrapping_sub(now));
            } else {
                self.clock.advance(100);
            }
        }
    }

    fn adv_ind(addr: [u8; 6], chsel: bool) -> Vec<u8> {
        let mut p = vec![0x40 | if chsel { 0x20 } else { 0 }, 9];
        p.extend_from_slice(&addr);
        p.extend_from_slice(&[2, 1, 6]);
        p
    }

    fn adv_direct(adv: [u8; 6], target: [u8; 6]) -> Vec<u8> {
        let mut p = vec![0xe1, 12];
        p.extend_from_slice(&adv);
        p.extend_from_slice(&target);
        p
    }

    fn cmd(soft: &mut SoftRunner, opcode: u16, params: &[u8]) {
        let pkt = transport::command_packet(opcode, params).unwrap();
        transport::try_send_host_packet(pkt).unwrap();
        soft.pump_once();
    }

    fn setup_cmd(soft: &mut SoftRunner, opcode: u16, params: &[u8]) {
        cmd(soft, opcode, params);
        while transport::try_receive_controller_packet().is_some() {}
    }

    fn create_conn_with_scan(
        soft: &mut SoftRunner,
        scan_interval_slots: u16,
        scan_window_slots: u16,
        policy: u8,
        peer: [u8; 6],
    ) {
        let mut p = Vec::with_capacity(25);
        p.extend_from_slice(&scan_interval_slots.to_le_bytes());
        p.extend_from_slice(&scan_window_slots.to_le_bytes());
        p.push(policy);
        p.push(1); // peer random
        p.extend_from_slice(&peer);
        p.push(1); // own random
        p.extend_from_slice(&80u16.to_le_bytes()); // 100 ms interval
        p.extend_from_slice(&80u16.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&40u16.to_le_bytes()); // 400 ms supervision timeout
        p.extend_from_slice(&0u16.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        cmd(soft, 0x200d, &p);
    }

    fn create_conn(soft: &mut SoftRunner, policy: u8, peer: [u8; 6]) {
        create_conn_with_scan(soft, 0x0010, 0x0010, policy, peer);
    }

    #[test]
    fn scan_fragment_responds_before_stop_and_stops_on_every_exit() {
        let _guard = crate::hci::test_lock::lock();
        assert!(core::mem::align_of::<CentralResources>() >= 32);

        for (window, connects) in [
            (FakeRadio::frame(adv_ind(PEER_A, true)), true),
            (FakeRadio::frame(adv_direct(PEER_A, OWN_ADDR)), true),
            (FakeRadio::frame(adv_ind(PEER_B, true)), false),
            (FakeRadio::bad_frame(adv_ind(PEER_A, true)), false),
            (FakeRadio::missed(), false),
        ] {
            for stop_ok in [true, false] {
                transport::drain_channels_for_test();
                let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
                let res = CentralResources::init_in_place(&mut slot);
                assert_eq!(res.tx.0.as_ptr() as usize % 32, 0);
                let (_ctrl, mut runner) = central(res);
                setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
                create_conn(runner.soft_mut(), 0, PEER_A);
                let req = runner.soft().pending_connect().unwrap();
                let gen = runner.soft().pending_connect_generation();
                let cfg = CentralConfig::new(FEATURES);
                let mut init = prepare_initiator(runner.soft_mut(), &cfg, &[None; 1], req, gen, 0);

                let clock = FakeClock::new(100);
                let stops = Rc::new(Cell::new(0));
                let mut radio = FakeRadio::new(&clock, stops.clone());
                radio.set_primed(true);
                radio.set_stop_ok(stop_ok);
                radio.push(window.clone());

                let res = &mut *runner.resources;
                let soft = unsafe { res.soft.assume_init_mut() };
                let hard_end = 5_000 + radio.connect_ind_exit_us().max(INITIATE_EXIT_US);
                let out = run_scan_fragment(
                    &mut radio,
                    &clock,
                    soft,
                    &mut NoopExtras::<crate::crypto::Aes128>::default(),
                    &mut res.rx,
                    &mut res.tx,
                    38,
                    1_000,
                    5_000,
                    hard_end,
                    FEATURES,
                    init.as_mut(),
                );
                assert_eq!(stops.get(), 1);
                if !stop_ok {
                    if connects {
                        assert!(matches!(
                            out,
                            ScanResult::ConnectStopUnconfirmed(p, _) if p.peer_addr == PEER_A
                        ));
                    } else {
                        assert!(matches!(out, ScanResult::StopUnconfirmed));
                    }
                } else if connects {
                    let (ch, start, end, stopped_at_tx) = radio.response.unwrap();
                    assert_eq!((ch, start, stopped_at_tx), (38, end + 120, 0));
                    assert!(radio.sent[0][0] & 0x20 != 0);
                    assert!(matches!(out, ScanResult::Connect(p, _) if p.peer_addr == PEER_A));
                } else {
                    assert!(radio.response.is_none());
                    assert!(matches!(out, ScanResult::Continue));
                }
            }
        }
    }

    #[test]
    fn central_runner_connects_and_resets() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        setup_cmd(
            runner.soft_mut(),
            0x200b,
            &[0, 0x10, 0x00, 0x10, 0x00, 1, 0],
        );
        setup_cmd(runner.soft_mut(), 0x200c, &[1, 0]);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops.clone());
        radio.set_primed(true);
        // 1) passive scan report, 2) connect PEER_A + empty reply, 3) optional 2nd link PEER_B.
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));
        let want_links = MAX_LINKS.min(2);
        if want_links == 2 {
            radio.push(FakeRadio::frame(adv_ind(PEER_B, false)));
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));
        }

        let mut handles = Vec::new();
        let mut saw_report = false;
        let mut reset_done = false;
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |soft: &mut SoftRunner| {
                        while let Some(pkt) = transport::try_receive_controller_packet() {
                            let b = pkt.payload();
                            if pkt.kind != PacketKind::Event {
                                continue;
                            }
                            if b[0] == 0x3e && b[2] == 0x02 && !saw_report {
                                saw_report = true;
                                create_conn(soft, 0, PEER_A);
                            } else if b[0] == 0x3e && b[2] == 0x01 && b[3] == 0 {
                                handles.push(u16::from_le_bytes([b[4], b[5]]));
                                if handles.len() < want_links {
                                    create_conn(soft, 0, PEER_B);
                                } else {
                                    cmd(soft, 0x0c03, &[]);
                                }
                            } else if b[0] == 0x0e && b[3] == 0x03 && b[4] == 0x0c {
                                reset_done = true;
                            }
                        }
                    },
                },
                &mut NoopExtras::default(),
                CentralConfig::new(FEATURES).with_duration_us(80_000),
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        assert!(!runner.is_faulted());
        assert!(saw_report && reset_done);
        assert_eq!(handles.len(), want_links);
        if want_links == 2 {
            assert_ne!(handles[0], handles[1]);
        }

        radio.set_stop_ok(false);
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {},
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(5_000),
                )
            },
            CentralOutcome::RadioFault
        );
        assert!(runner.is_faulted());
    }

    #[test]
    fn initiator_cancel_timeout_rpa_and_scan_duty_cycle() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);

        // Duty cycle: 100 ms interval / 10 ms window over 250 ms -> <= 4 slices.
        setup_cmd(
            runner.soft_mut(),
            0x200b,
            &[0, 0xa0, 0x00, 0x10, 0x00, 1, 0],
        );
        setup_cmd(runner.soft_mut(), 0x200c, &[1, 0]);
        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops.clone());
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |_: &mut SoftRunner| {},
                },
                &mut NoopExtras::default(),
                CentralConfig::new(FEATURES).with_duration_us(250_000),
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        assert!(
            stops.get() <= 5,
            "duty cycle armed too often: {}",
            stops.get()
        );

        // Cancel (0x02), timeout (0x3e), then FAL + peer/local directed RPA connect (0x00).
        setup_cmd(runner.soft_mut(), 0x200c, &[0, 0]);
        let (peer_irk, local_irk) = ([0x42u8; 16], [0x77u8; 16]);
        let mut rl = vec![1];
        rl.extend_from_slice(&PEER_A);
        rl.extend_from_slice(&peer_irk);
        rl.extend_from_slice(&local_irk);
        setup_cmd(runner.soft_mut(), 0x2027, &rl);
        setup_cmd(runner.soft_mut(), 0x202d, &[1]);
        let mut fal = vec![1];
        fal.extend_from_slice(&PEER_A);
        setup_cmd(runner.soft_mut(), 0x2011, &fal);

        create_conn(runner.soft_mut(), 0, PEER_B);
        cmd(runner.soft_mut(), 0x200e, &[]);
        let mut statuses = Vec::new();
        let mut cfg = CentralConfig::new(FEATURES).with_duration_us(80_000);
        cfg.initiator_timeout_us = 20_000;
        let _ = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |soft: &mut SoftRunner| {
                        while let Some(pkt) = transport::try_receive_controller_packet() {
                            let b = pkt.payload();
                            if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                statuses.push(b[3]);
                                if statuses == [0x02] {
                                    create_conn(soft, 0, PEER_B);
                                }
                            }
                        }
                    },
                },
                &mut NoopExtras::default(),
                cfg,
            )
        };

        let peer_rpa = rpa_from(&peer_irk, [0x11, 0x22, 0x73]);
        let local_rpa = rpa_from(&local_irk, [0x33, 0x44, 0x55]);
        radio.push(FakeRadio::frame(adv_direct(peer_rpa, local_rpa)));
        radio.push(FakeRadio::frame(adv_direct(peer_rpa, local_rpa)));
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));
        create_conn(runner.soft_mut(), 1, [0; 6]);
        let _ = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |_: &mut SoftRunner| {
                        while let Some(pkt) = transport::try_receive_controller_packet() {
                            let b = pkt.payload();
                            if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                statuses.push(b[3]);
                            }
                        }
                    },
                },
                &mut NoopExtras::default(),
                CentralConfig::new(FEATURES).with_duration_us(80_000),
            )
        };
        assert_eq!(statuses, vec![0x02, 0x3e, 0x00]);
    }

    #[test]
    fn unconfirmed_stop_blocks_rearming_and_buffer_reuse_in_both_paths() {
        let _guard = crate::hci::test_lock::lock();

        // Path 1: failed stop after scan / CONNECT_IND turnaround.
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            create_conn(runner.soft_mut(), 0, PEER_A);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops.clone());
            radio.set_primed(true);
            radio.set_stop_ok(false);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

            let outcome = unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {},
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(20_000),
                )
            };
            assert_eq!(outcome, CentralOutcome::RadioFault);
            assert!(runner.is_faulted());

            let armed = radio.windows_armed.len();
            let sent = radio.sent.len();
            let stop_count = stops.get();
            let tx_snapshot = runner.resources.tx.0;
            let rx_snapshot = runner.resources.rx.0;
            assert!(armed >= 1 && sent >= 1);

            // Re-entering `run` while faulted must not rearm or touch DMA buffers.
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(20_000),
                    )
                },
                CentralOutcome::RadioFault
            );
            assert_eq!(radio.windows_armed.len(), armed);
            assert_eq!(radio.sent.len(), sent);
            assert_eq!(stops.get(), stop_count);
            assert_eq!(runner.resources.tx.0, tx_snapshot);
            assert_eq!(runner.resources.rx.0, rx_snapshot);

            // Recovery refuses to clear the fault until `stop` confirms idle.
            assert!(!unsafe { runner.recover_quiescent(&mut radio, &clock) });
            assert!(runner.is_faulted());
            assert_eq!(radio.windows_armed.len(), armed);
            assert_eq!(runner.resources.tx.0, tx_snapshot);
            assert_eq!(runner.resources.rx.0, rx_snapshot);

            radio.set_stop_ok(true);
            assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
            assert!(!runner.is_faulted());
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(10_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
        }

        // Path 2: failed stop inside `central::step` on an active connection.
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            create_conn(runner.soft_mut(), 0, PEER_A);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops.clone());
            radio.set_primed(true);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));

            // Establish the link in a clean finite run.
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                while transport::try_receive_controller_packet().is_some() {}
                            },
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(80_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(runner.soft().bridge_slot(0).is_connected());

            // Next connection event cannot confirm stop -> StopTimeout -> faulted.
            radio.set_stop_ok(false);
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(200_000),
                    )
                },
                CentralOutcome::RadioFault
            );
            assert!(runner.is_faulted());

            let armed = radio.windows_armed.len();
            let sent = radio.sent.len();
            let stop_count = stops.get();
            let tx_snapshot = runner.resources.tx.0;
            let rx_snapshot = runner.resources.rx.0;

            // HCI Reset fails with Hardware Failure (0x03) while unconfirmed.
            cmd(runner.soft_mut(), 0x0c03, &[]);
            let mut reset_status = None;
            while let Some(pkt) = transport::try_receive_controller_packet() {
                let b = pkt.payload();
                if pkt.kind == PacketKind::Event && b[0] == 0x0e && b[3] == 0x03 && b[4] == 0x0c {
                    reset_status = Some(b[5]);
                }
            }
            assert_eq!(reset_status, Some(0x03));

            // Subsequent `run` refuses to rearm or touch DMA buffers.
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(100_000),
                    )
                },
                CentralOutcome::RadioFault
            );
            assert_eq!(radio.windows_armed.len(), armed);
            assert_eq!(radio.sent.len(), sent);
            assert_eq!(stops.get(), stop_count);
            assert_eq!(runner.resources.tx.0, tx_snapshot);
            assert_eq!(runner.resources.rx.0, rx_snapshot);

            // Recovery retires the faulted link cleanly once idle is confirmed.
            assert!(!unsafe { runner.recover_quiescent(&mut radio, &clock) });
            radio.set_stop_ok(true);
            assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
            assert!(!runner.is_faulted());
            assert!(!runner.soft().bridge_slot(0).is_connected());
            runner.soft_mut().pump_once();
            let mut disconnect_reason = None;
            while let Some(pkt) = transport::try_receive_controller_packet() {
                let b = pkt.payload();
                if pkt.kind == PacketKind::Event && b[0] == 0x05 {
                    disconnect_reason = Some(b[5]);
                }
            }
            assert_eq!(disconnect_reason, Some(0x1f));
        }
    }

    #[test]
    fn finite_runs_preserve_connected_and_establishing_links() {
        let _guard = crate::hci::test_lock::lock();

        // 1) Established link with 400 ms supervision resumes across an 80 ms run
        //    and times out cleanly on a subsequent 600 ms run with no replies.
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            create_conn(runner.soft_mut(), 0, PEER_A);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops.clone());
            radio.set_primed(true);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));

            let mut conn_complete = Vec::new();
            let mut disconnects = Vec::new();
            let outcome = unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                    conn_complete.push(b[3]);
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(80_000),
                )
            };
            assert_eq!(outcome, CentralOutcome::BudgetElapsed);
            assert_eq!(conn_complete, vec![0x00]);
            assert!(runner.soft().bridge_slot(0).is_connected());
            let tx_after_first = radio.sent.len();
            assert_eq!(tx_after_first, 2);

            let outcome = unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event && b[0] == 0x05 {
                                    disconnects.push((b[2], b[5]));
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(600_000),
                )
            };
            assert_eq!(outcome, CentralOutcome::BudgetElapsed);
            assert!(
                radio.sent.len() > tx_after_first,
                "expected continued polling across runs, got {}",
                radio.sent.len()
            );
            assert!(!runner.soft().bridge_slot(0).is_connected());
            assert_eq!(disconnects, vec![(0x00, 0x08)]);
        }

        // 2) Budget ending between CONNECT_IND and the first data event:
        //    resuming delivers either establishment success (0x00) or failure (0x3e).
        for peer_replies in [true, false] {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            create_conn(runner.soft_mut(), 0, PEER_A);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops.clone());
            radio.set_primed(true);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

            // 2 ms budget ends after CONNECT_IND (~200 µs) and before the first data event (~7 ms).
            let mut statuses = Vec::new();
            let outcome = unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                    statuses.push(b[3]);
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(2_000),
                )
            };
            assert_eq!(outcome, CentralOutcome::BudgetElapsed);
            assert!(radio.response.is_some());
            assert_eq!(radio.sent.len(), 1);
            assert!(statuses.is_empty());
            assert!(!runner.soft().bridge_slot(0).is_connected());

            if peer_replies {
                radio.push(FakeRadio::frame(vec![0x01, 0x00]));
            }
            let resume_budget = if peer_replies { 40_000 } else { 700_000 };
            let outcome = unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                    statuses.push(b[3]);
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(resume_budget),
                )
            };
            assert_eq!(outcome, CentralOutcome::BudgetElapsed);
            assert!(radio.sent.len() > 1);
            if peer_replies {
                assert_eq!(statuses, vec![0x00]);
                assert!(runner.soft().bridge_slot(0).is_connected());
            } else {
                assert_eq!(statuses, vec![0x3e]);
                assert!(!runner.soft().bridge_slot(0).is_connected());
            }
        }
    }

    #[test]
    fn future_idle_receives_report_and_disables_continuous_scan() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        // Continuous legacy passive scanning: 10 ms interval == 10 ms window.
        setup_cmd(
            runner.soft_mut(),
            0x200b,
            &[0, 0x10, 0x00, 0x10, 0x00, 1, 0],
        );
        setup_cmd(runner.soft_mut(), 0x200c, &[1, 0]);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops.clone());
        radio.set_primed(true);
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

        let mut polls = 0u32;
        let mut saw_report = false;
        let mut disable_sent = false;
        let mut disable_acked = false;
        let mut fut = core::pin::pin!(poll_fn(|_| {
            polls += 1;
            while let Some(pkt) = transport::try_receive_controller_packet() {
                let b = pkt.payload();
                if pkt.kind != PacketKind::Event {
                    continue;
                }
                if b[0] == 0x3e && b[2] == 0x02 {
                    saw_report = true;
                    if !disable_sent {
                        let cmd_pkt = transport::command_packet(0x200c, &[0, 0]).unwrap();
                        if transport::try_send_host_packet(cmd_pkt).is_ok() {
                            disable_sent = true;
                        }
                    }
                } else if b[0] == 0x0e && b[3] == 0x0c && b[4] == 0x20 && b[5] == 0x00 {
                    disable_acked = true;
                }
            }
            if disable_acked {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }));
        let mut idle = FutureIdle {
            future: fut.as_mut(),
            clock: &clock,
        };

        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut NoopExtras::default(),
                CentralConfig::new(FEATURES).with_duration_us(80_000),
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        assert!(polls > 0, "FutureIdle never polled Host");
        assert!(saw_report, "Host never received LE Advertising Report");
        assert!(disable_acked, "Host never received Scan Disable complete");
        assert!(!runner.soft().scan_state().enabled);

        // With a concurrent active link (when MAX_LINKS >= 2), continuous scanning
        // still yields usable FutureIdle polls without overrunning link deadlines.
        if MAX_LINKS >= 2 {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            setup_cmd(
                runner.soft_mut(),
                0x200b,
                &[0, 0x10, 0x00, 0x10, 0x00, 1, 0],
            );
            // Establish link 0 with 15 ms (12 slots) interval.
            let mut p = Vec::with_capacity(25);
            p.extend_from_slice(&0x0010u16.to_le_bytes());
            p.extend_from_slice(&0x0010u16.to_le_bytes());
            p.push(0);
            p.push(1);
            p.extend_from_slice(&PEER_A);
            p.push(1);
            p.extend_from_slice(&12u16.to_le_bytes()); // 15 ms interval
            p.extend_from_slice(&12u16.to_le_bytes());
            p.extend_from_slice(&0u16.to_le_bytes());
            p.extend_from_slice(&40u16.to_le_bytes());
            p.extend_from_slice(&0u16.to_le_bytes());
            p.extend_from_slice(&0u16.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x200d, &p);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops);
            radio.set_primed(true);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));
            // Next scan window after link 0 establishes sees PEER_B, followed
            // by peer replies for link 0's remaining events within 80 ms.
            radio.push(FakeRadio::frame(adv_ind(PEER_B, true)));
            for _ in 0..8 {
                radio.push(FakeRadio::frame(vec![0x01, 0x00]));
            }

            let mut link_up = false;
            let mut scan_enabled = false;
            let mut saw_peer_b = false;
            let mut disable_sent = false;
            let mut disable_acked = false;
            let mut fut = core::pin::pin!(poll_fn(|_| {
                while let Some(pkt) = transport::try_receive_controller_packet() {
                    let b = pkt.payload();
                    if pkt.kind != PacketKind::Event {
                        continue;
                    }
                    if b[0] == 0x3e && b[2] == 0x01 && b[3] == 0x00 {
                        link_up = true;
                        if !scan_enabled {
                            let cmd_pkt = transport::command_packet(0x200c, &[1, 0]).unwrap();
                            if transport::try_send_host_packet(cmd_pkt).is_ok() {
                                scan_enabled = true;
                            }
                        }
                    } else if b[0] == 0x3e && b[2] == 0x02 {
                        saw_peer_b = true;
                        if !disable_sent {
                            let cmd_pkt = transport::command_packet(0x200c, &[0, 0]).unwrap();
                            if transport::try_send_host_packet(cmd_pkt).is_ok() {
                                disable_sent = true;
                            }
                        }
                    } else if b[0] == 0x0e
                        && b[3] == 0x0c
                        && b[4] == 0x20
                        && b[5] == 0x00
                        && disable_sent
                    {
                        disable_acked = true;
                    }
                }
                if disable_acked {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }));
            let mut idle = FutureIdle {
                future: fut.as_mut(),
                clock: &clock,
            };
            let outcome = unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut idle,
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(80_000),
                )
            };
            assert_eq!(outcome, CentralOutcome::BudgetElapsed);
            assert!(link_up && saw_peer_b && disable_acked);
            assert!(!runner.soft().scan_state().enabled);
            let links = unsafe { runner.resources.links.assume_init_ref() };
            assert_eq!(links.overruns(), 0, "scanning overran active link deadline");
        }
    }

    #[test]
    fn hci_reset_during_establishment_retires_link_without_stale_complete() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        create_conn(runner.soft_mut(), 0, PEER_A);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops.clone());
        radio.set_primed(true);
        // 1) Matching ADV triggers CONNECT_IND; 2) Peer data reply ready if the link were NOT retired.
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));

        let mut reset_sent = false;
        let mut saw_pending_reset = false;
        let mut reset_complete = false;
        let mut conn_completes = Vec::new();
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |soft: &mut SoftRunner| {
                        // Right after CONNECT_IND is sent, pending_connect is cleared while the
                        // bridge is still disconnected (establishing phase). Issue HCI Reset here.
                        if !reset_sent && soft.pending_connect().is_none() {
                            reset_sent = true;
                            cmd(soft, 0x0c03, &[]);
                            if soft.reset_pending() {
                                saw_pending_reset = true;
                            }
                        }
                        while let Some(pkt) = transport::try_receive_controller_packet() {
                            let b = pkt.payload();
                            if pkt.kind != PacketKind::Event {
                                continue;
                            }
                            if b[0] == 0x0e && b[3] == 0x03 && b[4] == 0x0c {
                                assert_eq!(b[5], 0x00);
                                reset_complete = true;
                            } else if b[0] == 0x3e && b[2] == 0x01 {
                                conn_completes.push(b[3]);
                            }
                        }
                    },
                },
                &mut NoopExtras::default(),
                CentralConfig::new(FEATURES).with_duration_us(80_000),
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        assert!(reset_sent);
        assert!(
            saw_pending_reset,
            "Reset must wait for the establishing link instead of taking the idle path"
        );
        assert!(reset_complete);
        assert_eq!(
            radio.sent.len(),
            1,
            "no data-channel TX may occur after Reset retires an establishing link"
        );
        assert!(
            conn_completes.is_empty(),
            "stale Connection Complete emitted after Reset: {conn_completes:?}"
        );
        assert!(!runner.soft().bridge_slot(0).is_connected());
    }

    #[test]
    fn initiator_timeout_bounds_rx_and_rejects_late_advertisement() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        // 10 ms scan interval / 10 ms scan window, 1 ms initiator timeout.
        create_conn_with_scan(runner.soft_mut(), 0x0010, 0x0010, 0, PEER_A);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops.clone());
        radio.set_primed(true);
        // Advertisement finishes around 5,007 µs — well past the 1 ms initiator deadline.
        radio.push(FakeRadio::delayed_frame(adv_ind(PEER_A, true), 4_850));

        let mut statuses = Vec::new();
        let mut cfg = CentralConfig::new(FEATURES).with_duration_us(20_000);
        cfg.initiator_timeout_us = 1_000;
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |_: &mut SoftRunner| {
                        while let Some(pkt) = transport::try_receive_controller_packet() {
                            let b = pkt.payload();
                            if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                statuses.push(b[3]);
                            }
                        }
                    },
                },
                &mut NoopExtras::default(),
                cfg,
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        assert!(
            radio.response.is_none(),
            "late adv must not schedule CONNECT_IND"
        );
        assert!(
            radio.sent.is_empty(),
            "late adv must not transmit CONNECT_IND"
        );
        assert_eq!(statuses, vec![0x3e]);

        // Also check idle bound: 100 ms scan interval / 10 ms scan window with 15 ms timeout
        // must time out near 15 ms instead of sleeping through the 90 ms duty-cycle gap.
        statuses.clear();
        let t0 = clock.now();
        let mut timeout_at = None;
        create_conn_with_scan(runner.soft_mut(), 0x00a0, 0x0010, 0, PEER_A);
        let mut cfg2 = CentralConfig::new(FEATURES).with_duration_us(60_000);
        cfg2.initiator_timeout_us = 15_000;
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |_: &mut SoftRunner| {
                        while let Some(pkt) = transport::try_receive_controller_packet() {
                            let b = pkt.payload();
                            if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                statuses.push(b[3]);
                                timeout_at.get_or_insert(clock.now());
                            }
                        }
                    },
                },
                &mut NoopExtras::default(),
                cfg2,
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        assert_eq!(statuses, vec![0x3e]);
        let elapsed = timeout_at.unwrap().wrapping_sub(t0);
        assert!(
            elapsed < 25_000,
            "initiator timeout delayed past idle bound: {elapsed} µs"
        );
    }

    #[test]
    fn stale_scan_timestamp_refreshed_after_half_range_idle() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        setup_cmd(
            runner.soft_mut(),
            0x200b,
            &[0, 0x10, 0x00, 0x10, 0x00, 1, 0],
        );

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops.clone());
        radio.set_primed(true);

        // Run once with scanning disabled so initial timestamps are seeded near 0.
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {},
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(5_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );

        // Jump the clock past half the u32 microsecond range (~40 minutes = 2.4e9 µs > 2^31).
        clock.advance(2_400_000_000);
        setup_cmd(runner.soft_mut(), 0x200c, &[1, 0]);
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

        let mut saw_report = false;
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |_: &mut SoftRunner| {
                        while let Some(pkt) = transport::try_receive_controller_packet() {
                            let b = pkt.payload();
                            if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x02 {
                                saw_report = true;
                            }
                        }
                    },
                },
                &mut NoopExtras::default(),
                CentralConfig::new(FEATURES).with_duration_us(20_000),
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        assert!(
            saw_report,
            "passive scan stalled after 40-minute clock jump past half range"
        );

        // Also test jumping past half range while a cooldown timestamp is active
        // between two finite runs.
        clock.advance(2_400_000_000);
        radio.push(FakeRadio::frame(adv_ind(PEER_B, true)));
        let mut saw_second = false;
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |_: &mut SoftRunner| {
                        while let Some(pkt) = transport::try_receive_controller_packet() {
                            let b = pkt.payload();
                            if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x02 {
                                saw_second = true;
                            }
                        }
                    },
                },
                &mut NoopExtras::default(),
                CentralConfig::new(FEATURES).with_duration_us(20_000),
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        assert!(
            saw_second,
            "stale scan cooldown stalled after second 40-minute clock jump"
        );

        // Also test a 40-minute idle jump inside a single infinite (`duration_us: None`)
        // `run` call while scanning is disabled, then enabling passive scanning in the
        // same run. Once the report is received, reject the next `set_channel` so the
        // infinite run exits via `ChannelErr` (leaving `!runner.is_faulted()`).
        struct ExitOnChannel<'a> {
            inner: &'a mut FakeRadio,
            exit: Rc<Cell<bool>>,
        }
        impl crate::rf::Radio for ExitOnChannel<'_> {
            fn init<T: InstantUs>(&mut self, c: &T) -> crate::Result<()> {
                self.inner.init(c)
            }
            fn recalibrate<T: InstantUs>(&mut self, c: &T) -> crate::Result<()> {
                self.inner.recalibrate(c)
            }
            fn shut(&mut self) {
                self.inner.shut()
            }
            fn set_channel(&mut self, ch: crate::rf::Channel) -> crate::Result<()> {
                if self.exit.get() {
                    return Err(crate::Error::InvalidState);
                }
                self.inner.set_channel(ch)
            }
            fn channel(&self) -> crate::rf::Channel {
                self.inner.channel()
            }
            fn set_aa_crc(&mut self, aa: u32, crc: u32) {
                self.inner.set_aa_crc(aa, crc)
            }
            fn set_phy(&mut self, tx: PhyMode, rx: PhyMode) {
                self.inner.set_phy(tx, rx)
            }
            fn set_whiten_disabled(&mut self, d: bool) {
                self.inner.set_whiten_disabled(d)
            }
            fn set_encrypt(&mut self, e: bool) {
                self.inner.set_encrypt(e)
            }
            fn set_callback(&mut self, cb: Option<crate::rf::RfCallback>) {
                self.inner.set_callback(cb)
            }
            unsafe fn tx_basic<T: InstantUs>(
                &mut self,
                c: &T,
                f: &[u8],
                t: u32,
                s: Option<u32>,
            ) -> crate::Result<()> {
                unsafe { self.inner.tx_basic(c, f, t, s) }
            }
            unsafe fn rx_basic<T: InstantUs>(
                &mut self,
                c: &T,
                buf: &mut [u8],
                w: u32,
            ) -> crate::Result<()> {
                unsafe { self.inner.rx_basic(c, buf, w) }
            }
            fn rssi(&self) -> i8 {
                self.inner.rssi()
            }
            fn crc_ok(&self) -> bool {
                self.inner.crc_ok()
            }
        }
        impl LinkRadio for ExitOnChannel<'_> {
            fn clear_rx_status(&mut self) {
                self.inner.clear_rx_status()
            }
            fn rx_state(&mut self) -> crate::rf::RxState {
                self.inner.rx_state()
            }
            fn note_capture(&mut self, now_us: u32) {
                self.inner.note_capture(now_us)
            }
            fn stop<T: InstantUs>(&mut self, c: &T) -> bool {
                self.inner.stop(c)
            }
            fn finish_rx<T: InstantUs>(&mut self, c: &T, for_response: bool) -> bool {
                self.inner.finish_rx(c, for_response)
            }
            unsafe fn respond<T: InstantUs>(
                &mut self,
                c: &T,
                frame: &[u8],
                start: u32,
            ) -> crate::Result<crate::rf::Response> {
                unsafe { self.inner.respond(c, frame, start) }
            }
        }

        setup_cmd(runner.soft_mut(), 0x200c, &[0, 0]);
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        let exit = Rc::new(Cell::new(false));
        let mut exit_radio = ExitOnChannel {
            inner: &mut radio,
            exit: exit.clone(),
        };
        let mut jumped = false;
        let mut saw_in_run = false;
        let outcome = unsafe {
            runner.run(
                &mut exit_radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |soft: &mut SoftRunner| {
                        if !jumped {
                            jumped = true;
                            clock.advance(2_400_000_000);
                            cmd(soft, 0x200c, &[1, 0]);
                        }
                        while let Some(pkt) = transport::try_receive_controller_packet() {
                            let b = pkt.payload();
                            if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x02 {
                                saw_in_run = true;
                                exit.set(true);
                            }
                        }
                    },
                },
                &mut NoopExtras::default(),
                CentralConfig::new(FEATURES),
            )
        };
        assert_eq!(outcome, CentralOutcome::RadioFault);
        assert!(
            !runner.is_faulted(),
            "set_channel error before arming must not latch stop_unconfirmed"
        );
        assert!(
            saw_in_run,
            "passive scan stalled after 40-minute idle jump inside an infinite run"
        );
    }

    #[test]
    fn unconfirmed_connect_ind_waits_for_airtime_before_stop() {
        let _guard = crate::hci::test_lock::lock();
        for stop_ok in [true, false] {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            create_conn(runner.soft_mut(), 0, PEER_A);
            let req = runner.soft().pending_connect().unwrap();
            let gen = runner.soft().pending_connect_generation();
            let cfg = CentralConfig::new(FEATURES);
            let mut init = prepare_initiator(runner.soft_mut(), &cfg, &[None; 1], req, gen, 0);

            let clock = FakeClock::new(100);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops.clone());
            radio.set_primed(true);
            radio.set_stop_ok(stop_ok);
            radio.set_response_unconfirmed(true);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

            let res = &mut *runner.resources;
            let soft = unsafe { res.soft.assume_init_mut() };
            let hard_end = 5_000 + radio.connect_ind_exit_us().max(INITIATE_EXIT_US);
            let out = run_scan_fragment(
                &mut radio,
                &clock,
                soft,
                &mut NoopExtras::<crate::crypto::Aes128>::default(),
                &mut res.rx,
                &mut res.tx,
                38,
                1_000,
                5_000,
                hard_end,
                FEATURES,
                init.as_mut(),
            );
            assert_eq!(stops.get(), 1);
            let (_, _, rx_end, _) = radio.response.unwrap();
            let waited = radio.last_stop_us().wrapping_sub(rx_end);
            assert!(
                waited >= CONNECT_IND_END_US + 8,
                "stop() ran too early during unconfirmed CONNECT_IND: {waited} µs"
            );
            if stop_ok {
                assert!(matches!(
                    out,
                    ScanResult::Connect(p, done)
                        if p.peer_addr == PEER_A && done == rx_end.wrapping_add(CONNECT_IND_END_US)
                ));
            } else {
                assert!(matches!(
                    out,
                    ScanResult::ConnectStopUnconfirmed(p, done)
                        if p.peer_addr == PEER_A && done == rx_end.wrapping_add(CONNECT_IND_END_US)
                ));
            }
        }
    }

    #[test]
    fn failed_stop_on_scheduled_close_retires_link_on_recovery_and_allows_reconnect() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        create_conn(runner.soft_mut(), 0, PEER_A);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops.clone());
        radio.set_primed(true);
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));

        // Establish slot 0 with a 400 ms supervision timeout.
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while transport::try_receive_controller_packet().is_some() {}
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(80_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert!(runner.soft().bridge_slot(0).is_connected());

        // Jump past the 400 ms supervision timeout so `select()` emits `Decision::Close`,
        // then fail `radio.stop()` while handling that closure.
        clock.advance(500_000);
        radio.set_stop_ok(false);
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {},
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(20_000),
                )
            },
            CentralOutcome::RadioFault
        );
        assert!(runner.is_faulted());

        // Confirm idle via `recover_quiescent`: the pending closure must be discarded
        // and reported with the original 0x08 supervision timeout reason.
        radio.set_stop_ok(true);
        assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert!(!runner.is_faulted());
        assert!(!runner.soft().bridge_slot(0).is_connected());
        let links = unsafe { runner.resources.links.assume_init_ref() };
        assert_eq!(links.len(), 0, "pending close leaked slot in LinkTable");

        runner.soft_mut().pump_once();
        let mut disconnect_reason = None;
        while let Some(pkt) = transport::try_receive_controller_packet() {
            let b = pkt.payload();
            if pkt.kind == PacketKind::Event && b[0] == 0x05 {
                disconnect_reason = Some(b[5]);
            }
        }
        assert_eq!(disconnect_reason, Some(0x08));

        // On this single-link runner, reconnecting without Reset must now succeed.
        radio.push(FakeRadio::frame(adv_ind(PEER_B, false)));
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));
        create_conn(runner.soft_mut(), 0, PEER_B);
        let mut reconnected = false;
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event
                                    && b[0] == 0x3e
                                    && b[2] == 0x01
                                    && b[3] == 0x00
                                {
                                    reconnected = true;
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(80_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert!(reconnected);
        assert!(runner.soft().bridge_slot(0).is_connected());
    }

    #[test]
    fn idle_hook_receives_rf_deadline_while_links_active() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        struct DeadlineRecorder {
            clock: FakeClock,
            before_link: Vec<Option<u32>>,
            during_establishing: Vec<Option<u32>>,
            during_link: Vec<(u32, Option<u32>)>,
            after_close: Vec<Option<u32>>,
            phase: u8,
            connect_issued: bool,
            reset_issued: bool,
        }

        impl IdleHook for DeadlineRecorder {
            fn on_idle(&mut self, soft: &mut SoftRunner, until_us: u32, deadline: Option<u32>) {
                soft.pump_once();
                while let Some(pkt) = transport::try_receive_controller_packet() {
                    let b = pkt.payload();
                    if pkt.kind != PacketKind::Event {
                        continue;
                    }
                    if b[0] == 0x3e && b[2] == 0x01 && b[3] == 0x00 {
                        self.phase = 1;
                    } else if b[0] == 0x0e && b[3] == 0x03 && b[4] == 0x0c {
                        self.phase = 2;
                    }
                }
                match self.phase {
                    0 if !self.connect_issued => {
                        self.before_link.push(deadline);
                        self.connect_issued = true;
                        create_conn(soft, 0, PEER_A);
                    }
                    0 if soft.pending_connect().is_none() => {
                        self.during_establishing.push(deadline);
                    }
                    0 => {}
                    1 => {
                        self.during_link.push((self.clock.now(), deadline));
                        if self.during_link.len() >= 3 && !self.reset_issued {
                            self.reset_issued = true;
                            cmd(soft, 0x0c03, &[]);
                        }
                    }
                    _ => self.after_close.push(deadline),
                }
                soft.pump_once();
                let now = self.clock.now();
                if !reached(now, until_us) {
                    self.clock.advance(until_us.wrapping_sub(now));
                } else {
                    self.clock.advance(100);
                }
            }
        }

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        radio.set_primed(true);
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));

        let mut hook = DeadlineRecorder {
            clock: clock.clone(),
            before_link: Vec::new(),
            during_establishing: Vec::new(),
            during_link: Vec::new(),
            after_close: Vec::new(),
            phase: 0,
            connect_issued: false,
            reset_issued: false,
        };
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut hook,
                &mut NoopExtras::default(),
                CentralConfig::new(FEATURES).with_duration_us(120_000),
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        assert!(!hook.before_link.is_empty());
        assert!(hook.before_link.iter().all(Option::is_none));
        assert!(!hook.during_establishing.is_empty());
        assert!(hook.during_establishing.iter().all(Option::is_some));
        assert!(hook.during_link.len() >= 3);
        for &(now, deadline) in &hook.during_link {
            let d = deadline.expect("active link idle gap must carry an RF deadline");
            let remaining = d.wrapping_sub(now);
            assert!(
                remaining <= 105_000,
                "RF deadline exceeds 100 ms connection interval: {remaining} µs"
            );
        }
        assert!(!hook.after_close.is_empty());
        assert!(hook.after_close.iter().all(Option::is_none));
    }

    #[test]
    fn identical_retry_after_cancel_gets_fresh_initiator_timeout() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        create_conn(runner.soft_mut(), 0, PEER_A);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        radio.set_primed(true);

        // First run consumes 15 ms of the 20 ms initiator timeout (deadline at 20 ms).
        let mut cfg = CentralConfig::new(FEATURES).with_duration_us(15_000);
        cfg.initiator_timeout_us = 20_000;
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while transport::try_receive_controller_packet().is_some() {}
                        },
                    },
                    &mut NoopExtras::default(),
                    cfg,
                )
            },
            CentralOutcome::BudgetElapsed
        );

        // Cancel and immediately retry with identical parameters before the
        // outer loop observes `pending_connect() == None`, then advance past
        // the cancelled attempt's original 20 ms deadline (to t = 25 ms).
        setup_cmd(runner.soft_mut(), 0x200e, &[]);
        create_conn(runner.soft_mut(), 0, PEER_A);
        clock.advance(10_000);

        // Run 10 ms (t = 25..35 ms) with no advertisement: the retried attempt
        // has a fresh 20 ms timeout (deadline at 45 ms) and must NOT expire yet.
        let mut statuses = Vec::new();
        let mut cfg2 = CentralConfig::new(FEATURES).with_duration_us(10_000);
        cfg2.initiator_timeout_us = 20_000;
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                    statuses.push(b[3]);
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    cfg2,
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert_eq!(
            statuses,
            vec![0x02],
            "expected only the 0x02 cancel event and no premature 0x3e timeout: {statuses:?}"
        );

        // Advertisement arrives at t ~ 35 ms (within the fresh 45 ms deadline) -> connects.
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));
        let mut cfg3 = CentralConfig::new(FEATURES).with_duration_us(40_000);
        cfg3.initiator_timeout_us = 20_000;
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                    statuses.push(b[3]);
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    cfg3,
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert_eq!(statuses, vec![0x02, 0x00]);
        assert!(runner.soft().bridge_slot(0).is_connected());
    }

    #[test]
    fn after_close_is_deferred_while_another_link_is_active() {
        if MAX_LINKS < 2 {
            return;
        }
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        struct CloseHook {
            clock: FakeClock,
            handles: Vec<u16>,
            disconnects: Vec<(u16, u8)>,
            second_issued: bool,
            disc0_issued: bool,
            disc1_issued: bool,
            after_close_calls: usize,
            after_close_while_connected: usize,
        }

        impl IdleHook for CloseHook {
            fn on_idle(&mut self, soft: &mut SoftRunner, until_us: u32, _deadline: Option<u32>) {
                soft.pump_once();
                while let Some(pkt) = transport::try_receive_controller_packet() {
                    let b = pkt.payload();
                    if pkt.kind != PacketKind::Event {
                        continue;
                    }
                    if b[0] == 0x3e && b[2] == 0x01 && b[3] == 0x00 {
                        let h = u16::from_le_bytes([b[4], b[5]]);
                        self.handles.push(h);
                        if self.handles.len() == 1 && !self.second_issued {
                            self.second_issued = true;
                            create_conn(soft, 0, PEER_B);
                        } else if self.handles.len() == 2 && !self.disc0_issued {
                            self.disc0_issued = true;
                            let mut p = [0u8; 3];
                            p[0..2].copy_from_slice(&self.handles[0].to_le_bytes());
                            p[2] = 0x13;
                            cmd(soft, 0x0406, &p);
                        }
                    } else if b[0] == 0x05 {
                        let h = u16::from_le_bytes([b[3], b[4]]);
                        self.disconnects.push((h, b[5]));
                        if self.disconnects.len() == 1 && !self.disc1_issued {
                            self.disc1_issued = true;
                            let mut p = [0u8; 3];
                            p[0..2].copy_from_slice(&self.handles[1].to_le_bytes());
                            p[2] = 0x13;
                            cmd(soft, 0x0406, &p);
                        }
                    }
                }
                soft.pump_once();
                let now = self.clock.now();
                if !reached(now, until_us) {
                    self.clock.advance(until_us.wrapping_sub(now));
                } else {
                    self.clock.advance(100);
                }
            }

            fn after_close(&mut self, soft: &mut SoftRunner) {
                self.after_close_calls += 1;
                if soft.any_link_connected() {
                    self.after_close_while_connected += 1;
                }
            }
        }

        let mut slot = MaybeUninit::<CentralResources>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        create_conn(runner.soft_mut(), 0, PEER_A);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        radio.set_primed(true);
        // Event 0 on each link establishes (`0x05` ACKs SN=0), event 1 sends
        // the automatic LL_FEATURE_REQ (`0x09` ACKs SN=1), and event 2 sends
        // each link's local LL_TERMINATE_IND (`0x05` ACKs SN=0) so both close
        // via `central::close` -> `Control::Closed(0x16)` (exercising
        // `RunnerExtras::after_close` deferral while Link 1 is still active).
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        radio.push(FakeRadio::frame(vec![0x05, 0x00]));
        radio.push(FakeRadio::frame(adv_ind(PEER_B, false)));
        radio.push(FakeRadio::frame(vec![0x05, 0x00]));
        radio.push(FakeRadio::frame(vec![0x09, 0x00]));
        radio.push(FakeRadio::frame(vec![0x09, 0x00]));
        radio.push(FakeRadio::frame(vec![0x05, 0x00]));
        radio.push(FakeRadio::frame(vec![0x05, 0x00]));

        #[derive(Default)]
        struct CloseExtras {
            after_close_calls: usize,
            after_close_while_connected: usize,
        }
        impl LinkExtras for CloseExtras {
            type Aes = crate::crypto::Aes128;

            fn after_close(&mut self, soft: &mut SoftRunner) {
                self.after_close_calls += 1;
                if soft.any_link_connected() {
                    self.after_close_while_connected += 1;
                }
            }
        }

        let mut hook = CloseHook {
            clock: clock.clone(),
            handles: Vec::new(),
            disconnects: Vec::new(),
            second_issued: false,
            disc0_issued: false,
            disc1_issued: false,
            after_close_calls: 0,
            after_close_while_connected: 0,
        };
        let mut extras = CloseExtras::default();
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut hook,
                &mut extras,
                CentralConfig::new(FEATURES).with_duration_us(1_000_000),
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        assert_eq!(hook.handles.len(), 2);
        assert_eq!(
            hook.disconnects,
            vec![(hook.handles[0], 0x16), (hook.handles[1], 0x16)],
            "both links should close via local terminate (Control::Closed(0x16))"
        );
        assert_eq!(
            hook.after_close_while_connected, 0,
            "IdleHook::after_close must not run while another link is still active"
        );
        assert_eq!(
            hook.after_close_calls, 1,
            "deferred IdleHook::after_close should run once no active links remain"
        );
        assert_eq!(
            extras.after_close_while_connected, 0,
            "LinkExtras::after_close must not run while another link is still active"
        );
        assert_eq!(
            extras.after_close_calls, 1,
            "deferred LinkExtras::after_close should run once no active links remain"
        );
    }

    #[test]
    fn reenabling_scan_with_new_params_resets_previous_cooldown() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        // Slow duty cycle: 10.24 s (0x4000 slots) interval, 2.5 ms (0x0004 slots) window.
        setup_cmd(
            runner.soft_mut(),
            0x200b,
            &[0, 0x00, 0x40, 0x04, 0x00, 1, 0],
        );
        setup_cmd(runner.soft_mut(), 0x200c, &[1, 0]);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        radio.set_primed(true);

        // Run one 15 ms slice: completes the 2.5 ms window and enters a ~10.237 s cooldown.
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {},
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(15_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        let windows_after_first = radio.windows_armed.len();
        assert_eq!(windows_after_first, 1);

        // An ordinary pause and resume within the SAME scan session must still
        // respect the ~10.24 s duty cycle without arming another RX window.
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {},
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(15_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert_eq!(
            radio.windows_armed.len(),
            windows_after_first,
            "ordinary resume within one scan session must keep respecting the duty cycle"
        );

        // Between finite runs, disable scanning, configure continuous 2.5 ms / 2.5 ms
        // (`0x0004/0x0004`) scanning, and re-enable it. The runner must discard the
        // previous session's ~10 s cooldown and resume RX promptly.
        setup_cmd(runner.soft_mut(), 0x200c, &[0, 0]);
        setup_cmd(
            runner.soft_mut(),
            0x200b,
            &[0, 0x04, 0x00, 0x04, 0x00, 1, 0],
        );
        setup_cmd(runner.soft_mut(), 0x200c, &[1, 0]);
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

        let mut saw_report = false;
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x02 {
                                    saw_report = true;
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(15_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert!(
            radio.windows_armed.len() > windows_after_first,
            "re-enabled scan should arm RX windows promptly"
        );
        assert!(
            saw_report,
            "re-enabled continuous scan inherited the previous ~10 s cooldown"
        );
    }

    #[test]
    fn failed_stop_after_connect_ind_does_not_transmit_second_connect_ind_on_recovery() {
        let _guard = crate::hci::test_lock::lock();

        // 1) Failure AFTER respond_connect_ind returned Completed: one Host
        //    request with FAL policy 1 containing A and B must never send a
        //    second CONNECT_IND to B after recover_quiescent, and must deliver
        //    exactly one terminal outcome (both when A replies and when A stays silent).
        for peer_a_replies in [true, false] {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            let mut fal_a = vec![1];
            fal_a.extend_from_slice(&PEER_A);
            setup_cmd(runner.soft_mut(), 0x2011, &fal_a);
            let mut fal_b = vec![1];
            fal_b.extend_from_slice(&PEER_B);
            setup_cmd(runner.soft_mut(), 0x2011, &fal_b);
            // Single LE Create Connection using FAL (policy 1).
            create_conn(runner.soft_mut(), 1, [0; 6]);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops);
            radio.set_primed(true);
            radio.set_stop_ok(false);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(10_000),
                    )
                },
                CentralOutcome::RadioFault
            );
            assert!(runner.is_faulted());
            let connect_inds_before: Vec<_> = radio
                .sent
                .iter()
                .filter(|f| f.len() == CONNECT_IND_LEN)
                .cloned()
                .collect();
            assert_eq!(connect_inds_before.len(), 1);
            assert_eq!(&connect_inds_before[0][8..14], &PEER_A);

            radio.set_stop_ok(true);
            assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
            assert!(!runner.is_faulted());

            // Feed B's ADV_IND (if passive scanning were enabled or initiator
            // leaked, B could match FAL) — or A's data reply on event 0.
            if peer_a_replies {
                radio.push(FakeRadio::frame(vec![0x01, 0x00]));
            } else if MAX_LINKS >= 2 {
                // On multi-link, enable passive scanning too so B's ADV_IND is
                // received at t < 6 ms before A's event 0; no second CONNECT_IND may leave.
                setup_cmd(
                    runner.soft_mut(),
                    0x200b,
                    &[0, 0x10, 0x00, 0x10, 0x00, 1, 0],
                );
                setup_cmd(runner.soft_mut(), 0x200c, &[1, 0]);
                radio.push(FakeRadio::frame(adv_ind(PEER_B, true)));
            }

            let mut completes = Vec::new();
            let resume_us = if peer_a_replies { 40_000 } else { 700_000 };
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                while let Some(pkt) = transport::try_receive_controller_packet() {
                                    let b = pkt.payload();
                                    if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01
                                    {
                                        let mut addr = [0u8; 6];
                                        addr.copy_from_slice(&b[8..14]);
                                        completes.push((b[3], addr));
                                    }
                                }
                            },
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(resume_us),
                    )
                },
                CentralOutcome::BudgetElapsed
            );

            let connect_inds: Vec<_> = radio
                .sent
                .iter()
                .filter(|f| f.len() == CONNECT_IND_LEN)
                .cloned()
                .collect();
            assert_eq!(
                connect_inds.len(),
                1,
                "one LE Create Connection must never send a second CONNECT_IND after recovery"
            );
            assert_eq!(&connect_inds[0][8..14], &PEER_A);
            if peer_a_replies {
                assert_eq!(completes, vec![(0x00, PEER_A)]);
                assert!(runner.soft().bridge_slot(0).is_connected());
            } else {
                assert_eq!(completes, vec![(0x3e, [0; 6])]);
                assert!(!runner.soft().bridge_slot(0).is_connected());
            }
        }

        // 1c) If establishment with A already expired before recover_quiescent,
        //     recovery reports a single 0x3e failure without retrying with B.
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            let mut fal_a = vec![1];
            fal_a.extend_from_slice(&PEER_A);
            setup_cmd(runner.soft_mut(), 0x2011, &fal_a);
            let mut fal_b = vec![1];
            fal_b.extend_from_slice(&PEER_B);
            setup_cmd(runner.soft_mut(), 0x2011, &fal_b);
            create_conn(runner.soft_mut(), 1, [0; 6]);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops);
            radio.set_primed(true);
            radio.set_stop_ok(false);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(10_000),
                    )
                },
                CentralOutcome::RadioFault
            );
            // Advance past A's 6 * 100 ms = 600 ms establishment window before recovery.
            clock.advance(700_000);
            radio.set_stop_ok(true);
            assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });

            let mut completes = Vec::new();
            let drain_completes = |out: &mut Vec<u8>| {
                while let Some(pkt) = transport::try_receive_controller_packet() {
                    let b = pkt.payload();
                    if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                        out.push(b[3]);
                    }
                }
            };
            runner.soft_mut().pump_once();
            drain_completes(&mut completes);

            cmd(
                runner.soft_mut(),
                0x200b,
                &[0, 0x10, 0x00, 0x10, 0x00, 1, 0],
            );
            cmd(runner.soft_mut(), 0x200c, &[1, 0]);
            radio.push(FakeRadio::frame(adv_ind(PEER_B, true)));

            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                drain_completes(&mut completes);
                            },
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(10_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            let connect_inds: Vec<_> = radio
                .sent
                .iter()
                .filter(|f| f.len() == CONNECT_IND_LEN)
                .cloned()
                .collect();
            assert_eq!(connect_inds.len(), 1);
            assert_eq!(&connect_inds[0][8..14], &PEER_A);
            assert_eq!(completes, vec![0x3e]);
        }

        // 2) Contrast: stop() fails BEFORE any CONNECT_IND TX (e.g. after a
        //    non-matching peer's advertisement). The initiator must survive
        //    recovery and still connect to B with one CONNECT_IND.
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            let mut fal_b = vec![1];
            fal_b.extend_from_slice(&PEER_B);
            setup_cmd(runner.soft_mut(), 0x2011, &fal_b);
            create_conn(runner.soft_mut(), 1, [0; 6]);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops);
            radio.set_primed(true);
            radio.set_stop_ok(false);
            // PEER_A is NOT in FAL -> stop() fails before any TX is submitted.
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(10_000),
                    )
                },
                CentralOutcome::RadioFault
            );
            assert!(runner.is_faulted());
            assert!(radio.sent.is_empty(), "no CONNECT_IND was submitted yet");

            radio.set_stop_ok(true);
            assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });

            radio.push(FakeRadio::frame(adv_ind(PEER_B, true)));
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));
            let mut completes = Vec::new();
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                while let Some(pkt) = transport::try_receive_controller_packet() {
                                    let b = pkt.payload();
                                    if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01
                                    {
                                        let mut addr = [0u8; 6];
                                        addr.copy_from_slice(&b[8..14]);
                                        completes.push((b[3], addr));
                                    }
                                }
                            },
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(40_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            let connect_inds: Vec<_> = radio
                .sent
                .iter()
                .filter(|f| f.len() == CONNECT_IND_LEN)
                .cloned()
                .collect();
            assert_eq!(connect_inds.len(), 1);
            assert_eq!(&connect_inds[0][8..14], &PEER_B);
            assert_eq!(completes, vec![(0x00, PEER_B)]);
        }
    }

    #[test]
    fn short_run_ending_before_first_anchor_preserves_event_for_immediate_resume() {
        let _guard = crate::hci::test_lock::lock();

        // 1) Immediate resume: first run ends at 6,300 µs (between prepare and
        //    first anchor of a 100 ms link). Resuming immediately for 40 ms
        //    must serve event 0 and establish the link.
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            create_conn(runner.soft_mut(), 0, PEER_A);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops);
            radio.set_primed(true);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(6_300),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert_eq!(radio.sent.len(), 1, "only CONNECT_IND should be sent");

            radio.push(FakeRadio::frame(vec![0x01, 0x00]));
            let mut statuses = Vec::new();
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                while let Some(pkt) = transport::try_receive_controller_packet() {
                                    let b = pkt.payload();
                                    if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01
                                    {
                                        statuses.push(b[3]);
                                    }
                                }
                            },
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(40_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(
                radio.sent.len() >= 2,
                "first connection event was skipped despite immediate resume"
            );
            assert_eq!(statuses, vec![0x00]);
            assert!(runner.soft().bridge_slot(0).is_connected());
        }

        // 2) Genuinely late resume past the first anchor still skips event 0
        //    and establishes on event 1 (~100 ms later).
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            create_conn(runner.soft_mut(), 0, PEER_A);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops);
            radio.set_primed(true);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(6_300),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert_eq!(radio.sent.len(), 1);

            // Advance 3 ms past the first anchor (~6.5 ms) before resuming.
            clock.advance(3_000);
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));
            let mut statuses = Vec::new();
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                while let Some(pkt) = transport::try_receive_controller_packet() {
                                    let b = pkt.payload();
                                    if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01
                                    {
                                        statuses.push(b[3]);
                                    }
                                }
                            },
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(40_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert_eq!(
                radio.sent.len(),
                1,
                "genuinely missed event 0 should be skipped, leaving event 1 at +100 ms"
            );
            assert!(statuses.is_empty());

            // Resuming past event 1 establishes the link.
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                while let Some(pkt) = transport::try_receive_controller_packet() {
                                    let b = pkt.payload();
                                    if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01
                                    {
                                        statuses.push(b[3]);
                                    }
                                }
                            },
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(100_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert_eq!(statuses, vec![0x00]);
            assert!(runner.soft().bridge_slot(0).is_connected());
        }
    }

    #[test]
    fn failed_reset_restores_accepted_disconnect_for_recovery() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        create_conn(runner.soft_mut(), 0, PEER_A);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        radio.set_primed(true);
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        radio.push(FakeRadio::frame(vec![0x05, 0x00]));

        let mut handle = None;
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event
                                    && b[0] == 0x3e
                                    && b[2] == 0x01
                                    && b[3] == 0x00
                                {
                                    handle = Some(u16::from_le_bytes([b[4], b[5]]));
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(40_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        let handle = handle.expect("link established");

        // Accept HCI Disconnect (0x13), then before the next LL step send HCI
        // Reset and force stop() to fail in reset_all.
        let mut disc_params = [0u8; 3];
        disc_params[0..2].copy_from_slice(&handle.to_le_bytes());
        disc_params[2] = 0x13;
        cmd(runner.soft_mut(), 0x0406, &disc_params);
        let mut disc_status = None;
        while let Some(pkt) = transport::try_receive_controller_packet() {
            let b = pkt.payload();
            if pkt.kind == PacketKind::Event && b[0] == 0x0f && b[4] == 0x06 && b[5] == 0x04 {
                disc_status = Some(b[2]);
            }
        }
        assert_eq!(disc_status, Some(0x00));
        assert!(runner.soft().bridge_slot(0).is_disconnecting());

        cmd(runner.soft_mut(), 0x0c03, &[]);
        radio.set_stop_ok(false);
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {},
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(10_000),
                )
            },
            CentralOutcome::RadioFault
        );
        assert!(runner.is_faulted());

        radio.set_stop_ok(true);
        assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert!(runner.soft().bridge_slot(0).is_disconnecting());

        // Event 1 sends automatic LL_FEATURE_REQ (SN=1, ACKed by 0x09); event 2
        // sends the restored LL_TERMINATE_IND (SN=0, ACKed by 0x05) -> 0x16.
        radio.push(FakeRadio::frame(vec![0x09, 0x00]));
        radio.push(FakeRadio::frame(vec![0x05, 0x00]));
        let mut reset_statuses = Vec::new();
        let mut disconnects = Vec::new();
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind != PacketKind::Event {
                                    continue;
                                }
                                if b[0] == 0x0e && b[3] == 0x03 && b[4] == 0x0c {
                                    reset_statuses.push(b[5]);
                                } else if b[0] == 0x05 {
                                    disconnects.push((u16::from_le_bytes([b[3], b[4]]), b[5]));
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(300_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert_eq!(reset_statuses, vec![HCI_HARDWARE_FAILURE]);
        assert_eq!(disconnects, vec![(handle, 0x16)]);
        assert!(!runner.soft().bridge_slot(0).is_disconnecting());
        assert!(!runner.soft().bridge_slot(0).is_connected());
    }

    #[test]
    fn long_gap_between_finite_runs_expires_initiator_and_established_link() {
        let _guard = crate::hci::test_lock::lock();
        const FORTY_MINUTES_US: u32 = 2_400_000_000;

        // 1) Initiator timeout (20 ms): 15 ms run -> 40 min gap -> 15 ms run
        //    with matching ADV_IND must report 0x3e without transmitting CONNECT_IND.
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            create_conn(runner.soft_mut(), 0, PEER_A);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops);
            radio.set_primed(true);

            let mut cfg = CentralConfig::new(FEATURES).with_duration_us(15_000);
            cfg.initiator_timeout_us = 20_000;
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                while transport::try_receive_controller_packet().is_some() {}
                            },
                        },
                        &mut NoopExtras::default(),
                        cfg,
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(radio.sent.is_empty());

            clock.advance(FORTY_MINUTES_US);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));

            let mut statuses = Vec::new();
            let mut cfg2 = CentralConfig::new(FEATURES).with_duration_us(15_000);
            cfg2.initiator_timeout_us = 20_000;
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                while let Some(pkt) = transport::try_receive_controller_packet() {
                                    let b = pkt.payload();
                                    if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01
                                    {
                                        statuses.push(b[3]);
                                    }
                                }
                            },
                        },
                        &mut NoopExtras::default(),
                        cfg2,
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(
                radio.sent.is_empty(),
                "expired initiator must not transmit CONNECT_IND after 40 min gap"
            );
            assert_eq!(statuses, vec![0x3e]);
            assert!(!runner.soft().bridge_slot(0).is_connected());
        }

        // 2) Established link (400 ms supervision): 80 ms run -> 40 min gap ->
        //    600 ms run must disconnect with reason 0x08.
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            create_conn(runner.soft_mut(), 0, PEER_A);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops);
            radio.set_primed(true);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));

            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                while transport::try_receive_controller_packet().is_some() {}
                            },
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(80_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(runner.soft().bridge_slot(0).is_connected());

            clock.advance(FORTY_MINUTES_US);

            let mut disconnects = Vec::new();
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {
                                while let Some(pkt) = transport::try_receive_controller_packet() {
                                    let b = pkt.payload();
                                    if pkt.kind == PacketKind::Event && b[0] == 0x05 {
                                        disconnects.push((b[2], b[5]));
                                    }
                                }
                            },
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(600_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(!runner.soft().bridge_slot(0).is_connected());
            assert_eq!(disconnects, vec![(0x00, 0x08)]);
        }
    }

    #[test]
    fn unconfirmed_connect_ind_at_scan_boundary_has_zero_overruns() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        create_conn(runner.soft_mut(), 0, PEER_A);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        radio.set_primed(true);
        radio.set_response_unconfirmed(true);
        radio.push(FakeRadio::delayed_frame(adv_ind(PEER_A, true), 838));

        let mut cfg = CentralConfig::new(FEATURES).with_duration_us(2_000);
        cfg.initiator_timeout_us = 1_000;
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |_: &mut SoftRunner| {},
                },
                &mut NoopExtras::default(),
                cfg,
            )
        };
        assert_eq!(outcome, CentralOutcome::BudgetElapsed);
        let (_, _, rx_end, _) = radio
            .response
            .expect("boundary ADV_IND should still connect");
        assert!(
            radio.last_stop_us().wrapping_sub(rx_end) >= CONNECT_IND_END_US + 8,
            "full unconfirmed airtime wait must complete before stop()"
        );
        let links = unsafe { runner.resources.links.assume_init_ref() };
        assert_eq!(
            links.overruns(),
            0,
            "unconfirmed CONNECT_IND turnaround must fit inside the scan reservation"
        );
    }

    #[test]
    fn initiator_enforces_network_privacy_mode_for_policy_0_and_policy_1() {
        let _guard = crate::hci::test_lock::lock();
        let peer_irk = [0x5au8; 16];
        let peer_rpa = rpa_from(&peer_irk, [0x44, 0x55, 0x66]);

        // 1) Policy 0: raw identity address is rejected in Network Privacy Mode,
        //    while a valid RPA from the peer's IRK resolves and connects.
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            let mut rl = vec![1];
            rl.extend_from_slice(&PEER_A);
            rl.extend_from_slice(&peer_irk);
            rl.extend_from_slice(&[0u8; 16]);
            setup_cmd(runner.soft_mut(), 0x2027, &rl);
            setup_cmd(runner.soft_mut(), 0x202d, &[1]); // Address Resolution Enable
            create_conn(runner.soft_mut(), 0, PEER_A);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops);
            radio.set_primed(true);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(10_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(
                radio.sent.is_empty(),
                "Network Privacy Mode must reject raw identity advertisements on policy 0"
            );

            // RPA resolves on the first observation and connects on the second.
            radio.push(FakeRadio::frame(adv_ind(peer_rpa, true)));
            radio.push(FakeRadio::frame(adv_ind(peer_rpa, true)));
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(50_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(runner.soft().bridge_slot(0).is_connected());
        }

        // 2) Policy 1 (FAL): raw identity address is rejected in Network Privacy
        //    Mode, then accepted once switched to Device Privacy Mode (mode = 1).
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            let mut rl = vec![1];
            rl.extend_from_slice(&PEER_A);
            rl.extend_from_slice(&peer_irk);
            rl.extend_from_slice(&[0u8; 16]);
            setup_cmd(runner.soft_mut(), 0x2027, &rl);
            let mut fal = vec![1];
            fal.extend_from_slice(&PEER_A);
            setup_cmd(runner.soft_mut(), 0x2011, &fal);
            setup_cmd(runner.soft_mut(), 0x202d, &[1]);
            create_conn(runner.soft_mut(), 1, [0; 6]);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut radio = FakeRadio::new(&clock, stops);
            radio.set_primed(true);
            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));

            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(10_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(
                radio.sent.is_empty(),
                "Network Privacy Mode must reject raw identity advertisements on policy 1 (FAL)"
            );

            // Switch peer A to Device Privacy Mode (cancel/disable not needed:
            // cancel initiator briefly so 0x204e is accepted while idle, then retry).
            setup_cmd(runner.soft_mut(), 0x200e, &[]);
            let mut mode = [0u8; 8];
            mode[0] = 1;
            mode[1..7].copy_from_slice(&PEER_A);
            mode[7] = 1; // Device Privacy Mode
            setup_cmd(runner.soft_mut(), 0x204e, &mode);
            create_conn(runner.soft_mut(), 1, [0; 6]);

            radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(40_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(runner.soft().bridge_slot(0).is_connected());
        }
    }

    #[test]
    #[should_panic(expected = "duration_us")]
    fn duration_past_half_range_is_rejected() {
        let _ = CentralConfig::new(FEATURES).with_duration_us(MAX_DURATION_US + 1);
    }

    #[test]
    #[should_panic(expected = "initiator_timeout_us")]
    fn initiator_timeout_past_half_range_is_rejected() {
        let _guard = crate::hci::test_lock::lock();
        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        let mut cfg = CentralConfig::new(FEATURES).with_duration_us(1_000);
        cfg.initiator_timeout_us = MAX_DURATION_US + 1;
        let _ = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |_: &mut SoftRunner| {},
                },
                &mut NoopExtras::default(),
                cfg,
            )
        };
    }

    #[test]
    #[should_panic(expected = "scan_window_us")]
    fn zero_scan_window_is_rejected() {
        let _guard = crate::hci::test_lock::lock();
        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        let mut cfg = CentralConfig::new(FEATURES).with_duration_us(1_000);
        cfg.scan_window_us = 0;
        let _ = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut StepIdle {
                    clock: clock.clone(),
                    step: |_: &mut SoftRunner| {},
                },
                &mut NoopExtras::default(),
                cfg,
            )
        };
    }

    #[test]
    fn scheduled_backend_timeout_consumes_connect_once_without_retrying_peer_b() {
        use crate::rf::{Radio, RfCallback, RxState};

        struct TimeoutAfterSubmitRadio {
            inner: FakeRadio,
            timeout_once: bool,
        }

        impl Radio for TimeoutAfterSubmitRadio {
            fn init<T: InstantUs>(&mut self, clock: &T) -> crate::Result<()> {
                self.inner.init(clock)
            }
            fn recalibrate<T: InstantUs>(&mut self, clock: &T) -> crate::Result<()> {
                self.inner.recalibrate(clock)
            }
            fn shut(&mut self) {
                self.inner.shut()
            }
            fn set_channel(&mut self, channel: crate::rf::Channel) -> crate::Result<()> {
                self.inner.set_channel(channel)
            }
            fn channel(&self) -> crate::rf::Channel {
                self.inner.channel()
            }
            fn set_aa_crc(&mut self, access_address: u32, crc_init: u32) {
                self.inner.set_aa_crc(access_address, crc_init)
            }
            fn set_phy(&mut self, tx: PhyMode, rx: PhyMode) {
                self.inner.set_phy(tx, rx)
            }
            fn set_whiten_disabled(&mut self, disabled: bool) {
                self.inner.set_whiten_disabled(disabled)
            }
            fn set_encrypt(&mut self, enabled: bool) {
                self.inner.set_encrypt(enabled)
            }
            fn set_callback(&mut self, cb: Option<RfCallback>) {
                self.inner.set_callback(cb)
            }
            unsafe fn tx_basic<T: InstantUs>(
                &mut self,
                clock: &T,
                frame: &[u8],
                timeout_half_us: u32,
                start_cputime: Option<u32>,
            ) -> crate::Result<()> {
                unsafe {
                    self.inner
                        .tx_basic(clock, frame, timeout_half_us, start_cputime)
                }
            }
            unsafe fn rx_basic<T: InstantUs>(
                &mut self,
                clock: &T,
                rxbuf: &mut [u8],
                window_half_us: u32,
            ) -> crate::Result<()> {
                unsafe { self.inner.rx_basic(clock, rxbuf, window_half_us) }
            }
            fn rssi(&self) -> i8 {
                self.inner.rssi()
            }
            fn crc_ok(&self) -> bool {
                self.inner.crc_ok()
            }
        }

        // Inherits the default `LinkRadio::respond_connect_ind` implementation.
        impl LinkRadio for TimeoutAfterSubmitRadio {
            fn clear_rx_status(&mut self) {
                self.inner.clear_rx_status()
            }
            fn rx_state(&mut self) -> RxState {
                self.inner.rx_state()
            }
            fn note_capture(&mut self, now_us: u32) {
                self.inner.note_capture(now_us)
            }
            fn stop<T: InstantUs>(&mut self, clock: &T) -> bool {
                self.inner.stop(clock)
            }
            fn finish_rx<T: InstantUs>(&mut self, clock: &T, for_response: bool) -> bool {
                self.inner.finish_rx(clock, for_response)
            }
            unsafe fn respond<T: InstantUs>(
                &mut self,
                clock: &T,
                frame: &[u8],
                start: u32,
            ) -> crate::Result<Response> {
                if self.timeout_once {
                    self.timeout_once = false;
                    // Commit the frame on air, then report post-submission Timeout.
                    self.inner.sent.push(frame.to_vec());
                    clock.delay_us(400);
                    return Err(crate::Error::Timeout);
                }
                unsafe { self.inner.respond(clock, frame, start) }
            }
        }

        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        let mut fal_a = vec![1];
        fal_a.extend_from_slice(&PEER_A);
        setup_cmd(runner.soft_mut(), 0x2011, &fal_a);
        let mut fal_b = vec![1];
        fal_b.extend_from_slice(&PEER_B);
        setup_cmd(runner.soft_mut(), 0x2011, &fal_b);
        create_conn(runner.soft_mut(), 1, [0; 6]);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut inner = FakeRadio::new(&clock, stops);
        inner.set_primed(true);
        inner.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        // Peer A replies on its first event; if pending_connect had survived the
        // Timeout, a second scan would have connected to Peer B instead.
        inner.push(FakeRadio::frame(vec![0x01, 0x00]));
        let mut radio = TimeoutAfterSubmitRadio {
            inner,
            timeout_once: true,
        };

        let mut completes = Vec::new();
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                    let mut addr = [0u8; 6];
                                    addr.copy_from_slice(&b[8..14]);
                                    completes.push((b[3], addr));
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(40_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        let connect_inds: Vec<_> = radio
            .inner
            .sent
            .iter()
            .filter(|f| f.len() == CONNECT_IND_LEN)
            .cloned()
            .collect();
        assert_eq!(
            connect_inds.len(),
            1,
            "scheduled backend Timeout after submit must consume pending_connect once"
        );
        assert_eq!(&connect_inds[0][8..14], &PEER_A);
        assert_eq!(completes, vec![(0x00, PEER_A)]);
    }

    #[test]
    fn backend_connect_ind_exit_wait_is_reserved_against_live_links_and_budget() {
        use crate::rf::{Radio, RfCallback, RxState};

        struct SlowExitRadio {
            inner: FakeRadio,
            exit_us: u32,
            wait_us: u32,
            slow_peer: [u8; 6],
            slow_waits: usize,
        }

        impl Radio for SlowExitRadio {
            fn init<T: InstantUs>(&mut self, clock: &T) -> crate::Result<()> {
                self.inner.init(clock)
            }
            fn recalibrate<T: InstantUs>(&mut self, clock: &T) -> crate::Result<()> {
                self.inner.recalibrate(clock)
            }
            fn shut(&mut self) {
                self.inner.shut()
            }
            fn set_channel(&mut self, channel: crate::rf::Channel) -> crate::Result<()> {
                self.inner.set_channel(channel)
            }
            fn channel(&self) -> crate::rf::Channel {
                self.inner.channel()
            }
            fn set_aa_crc(&mut self, access_address: u32, crc_init: u32) {
                self.inner.set_aa_crc(access_address, crc_init)
            }
            fn set_phy(&mut self, tx: PhyMode, rx: PhyMode) {
                self.inner.set_phy(tx, rx)
            }
            fn set_whiten_disabled(&mut self, disabled: bool) {
                self.inner.set_whiten_disabled(disabled)
            }
            fn set_encrypt(&mut self, enabled: bool) {
                self.inner.set_encrypt(enabled)
            }
            fn set_callback(&mut self, cb: Option<RfCallback>) {
                self.inner.set_callback(cb)
            }
            unsafe fn tx_basic<T: InstantUs>(
                &mut self,
                clock: &T,
                frame: &[u8],
                timeout_half_us: u32,
                start_cputime: Option<u32>,
            ) -> crate::Result<()> {
                unsafe {
                    self.inner
                        .tx_basic(clock, frame, timeout_half_us, start_cputime)
                }
            }
            unsafe fn rx_basic<T: InstantUs>(
                &mut self,
                clock: &T,
                rxbuf: &mut [u8],
                window_half_us: u32,
            ) -> crate::Result<()> {
                unsafe { self.inner.rx_basic(clock, rxbuf, window_half_us) }
            }
            fn rssi(&self) -> i8 {
                self.inner.rssi()
            }
            fn crc_ok(&self) -> bool {
                self.inner.crc_ok()
            }
        }

        impl LinkRadio for SlowExitRadio {
            fn clear_rx_status(&mut self) {
                self.inner.clear_rx_status()
            }
            fn rx_state(&mut self) -> RxState {
                self.inner.rx_state()
            }
            fn note_capture(&mut self, now_us: u32) {
                self.inner.note_capture(now_us)
            }
            fn stop<T: InstantUs>(&mut self, clock: &T) -> bool {
                self.inner.stop(clock)
            }
            fn finish_rx<T: InstantUs>(&mut self, clock: &T, for_response: bool) -> bool {
                self.inner.finish_rx(clock, for_response)
            }
            fn connect_ind_exit_us(&self) -> u32 {
                self.exit_us
            }
            unsafe fn respond_connect_ind<T: InstantUs>(
                &mut self,
                clock: &T,
                frame: &[u8],
                rx_end_us: u32,
            ) -> crate::Result<Response> {
                if frame.len() == CONNECT_IND_LEN && frame[8..14] == self.slow_peer {
                    self.slow_waits += 1;
                    self.inner.sent.push(frame.to_vec());
                    clock.delay_us(self.wait_us);
                    return Ok(Response::Unconfirmed);
                }
                unsafe { self.inner.respond_connect_ind(clock, frame, rx_end_us) }
            }
        }

        let _guard = crate::hci::test_lock::lock();

        // 1) Finite budget shorter than the backend's connect_ind_exit_us (5 ms):
        //    no initiating scan is armed, so the finite run cannot be overrun.
        {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            create_conn(runner.soft_mut(), 0, PEER_A);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut inner = FakeRadio::new(&clock, stops);
            inner.set_primed(true);
            inner.push(FakeRadio::frame(adv_ind(PEER_A, true)));
            let mut radio = SlowExitRadio {
                inner,
                exit_us: 5_000,
                wait_us: 4_500,
                slow_peer: PEER_A,
                slow_waits: 0,
            };

            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |_: &mut SoftRunner| {},
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(4_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert!(
                radio.inner.windows_armed.is_empty(),
                "must not arm initiating scan when budget is shorter than connect_ind_exit_us"
            );
            let links = unsafe { runner.resources.links.assume_init_ref() };
            assert_eq!(links.overruns(), 0);
        }

        // 2) Live link on multi-link with a 5 ms backend exit reservation and a
        //    4.5 ms completion wait: PEER_B initiates inside the gap with 0 overruns.
        if MAX_LINKS >= 2 {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources>::uninit();
            let res = CentralResources::init_in_place(&mut slot);
            let (_ctrl, mut runner) = central(res);
            setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
            // Link 0 with 15 ms (12 slots) interval.
            let mut p = Vec::with_capacity(25);
            p.extend_from_slice(&0x0010u16.to_le_bytes());
            p.extend_from_slice(&0x0010u16.to_le_bytes());
            p.push(0);
            p.push(1);
            p.extend_from_slice(&PEER_A);
            p.push(1);
            p.extend_from_slice(&12u16.to_le_bytes());
            p.extend_from_slice(&12u16.to_le_bytes());
            p.extend_from_slice(&0u16.to_le_bytes());
            p.extend_from_slice(&40u16.to_le_bytes());
            p.extend_from_slice(&0u16.to_le_bytes());
            p.extend_from_slice(&0u16.to_le_bytes());
            setup_cmd(runner.soft_mut(), 0x200d, &p);

            let clock = FakeClock::new(0);
            let stops = Rc::new(Cell::new(0));
            let mut inner = FakeRadio::new(&clock, stops);
            inner.set_primed(true);
            inner.push(FakeRadio::frame(adv_ind(PEER_A, true)));
            inner.push(FakeRadio::frame(vec![0x01, 0x00]));
            inner.push(FakeRadio::frame(adv_ind(PEER_B, true)));
            for _ in 0..8 {
                inner.push(FakeRadio::frame(vec![0x01, 0x00]));
            }
            let mut radio = SlowExitRadio {
                inner,
                exit_us: 5_000,
                wait_us: 4_500,
                slow_peer: PEER_B,
                slow_waits: 0,
            };

            let mut handles = Vec::new();
            let mut second_issued = false;
            assert_eq!(
                unsafe {
                    runner.run(
                        &mut radio,
                        &clock,
                        &mut StepIdle {
                            clock: clock.clone(),
                            step: |soft: &mut SoftRunner| {
                                while let Some(pkt) = transport::try_receive_controller_packet() {
                                    let b = pkt.payload();
                                    if pkt.kind == PacketKind::Event
                                        && b[0] == 0x3e
                                        && b[2] == 0x01
                                        && b[3] == 0x00
                                    {
                                        handles.push(u16::from_le_bytes([b[4], b[5]]));
                                        if !second_issued {
                                            second_issued = true;
                                            create_conn(soft, 0, PEER_B);
                                        }
                                    }
                                }
                            },
                        },
                        &mut NoopExtras::default(),
                        CentralConfig::new(FEATURES).with_duration_us(80_000),
                    )
                },
                CentralOutcome::BudgetElapsed
            );
            assert_eq!(
                radio.slow_waits, 1,
                "PEER_B should have taken the 4.5 ms wait"
            );
            assert_eq!(handles.len(), 2);
            let links = unsafe { runner.resources.links.assume_init_ref() };
            assert_eq!(
                links.overruns(),
                0,
                "slow backend connect_ind_exit_us must prevent overrunning a surviving link"
            );
        }
    }

    #[test]
    fn resolution_cache_deduplicates_and_evicts_in_fifo_order() {
        let mut cache = ResolutionCache::default();
        for value in [1, 2, 1, 3, 4] {
            cache.insert(value);
        }
        assert_eq!(cache.entries, [Some(1), Some(2), Some(3), Some(4)]);
        cache.insert(5);
        assert_eq!(cache.entries, [Some(5), Some(2), Some(3), Some(4)]);
    }

    #[test]
    fn directed_cache_binds_target_to_advertiser_and_address_type() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();
        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let soft = res.soft_mut();
        setup_cmd(soft, 0x2005, &OWN_ADDR);
        create_conn(soft, 0, PEER_A);
        let req = soft.pending_connect().unwrap();
        let generation = soft.pending_connect_generation();
        let mut init = prepare_initiator(
            soft,
            &CentralConfig::new(FEATURES),
            &[None; 1],
            req,
            generation,
            0,
        )
        .unwrap();
        let target = rpa_from(&[0x77; 16], [0x33, 0x44, 0x55]);
        init.directed_resolved.insert((true, PEER_A, target));
        assert!(init.target_matches(true, OWN_ADDR, true, true, PEER_A, target));
        assert!(!init.target_matches(true, OWN_ADDR, true, true, PEER_B, target));
        assert!(!init.target_matches(true, OWN_ADDR, true, false, PEER_A, target));
        assert!(!init.target_matches(true, OWN_ADDR, false, true, PEER_A, target));
    }

    fn alternating_rpa_peers(policy: u8, directed: bool) {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let local_irk = [0x77u8; 16];
        let irk_a = [0x21u8; 16];
        let irk_b = [0x42u8; 16];
        let rpa_a = rpa_from(&irk_a, [0x11, 0x22, 0x73]);
        let rpa_b = rpa_from(&irk_b, [0x44, 0x55, 0x66]);

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);

        let mut rl_a = vec![1];
        rl_a.extend_from_slice(&PEER_A);
        rl_a.extend_from_slice(&irk_a);
        rl_a.extend_from_slice(&local_irk);
        setup_cmd(runner.soft_mut(), 0x2027, &rl_a);

        let mut rl_b = vec![1];
        rl_b.extend_from_slice(&PEER_B);
        rl_b.extend_from_slice(&irk_b);
        rl_b.extend_from_slice(&local_irk);
        setup_cmd(runner.soft_mut(), 0x2027, &rl_b);
        setup_cmd(runner.soft_mut(), 0x202d, &[1]);

        let mut fal_a = vec![1];
        fal_a.extend_from_slice(&PEER_A);
        setup_cmd(runner.soft_mut(), 0x2011, &fal_a);
        let mut fal_b = vec![1];
        fal_b.extend_from_slice(&PEER_B);
        setup_cmd(runner.soft_mut(), 0x2011, &fal_b);

        let peer = if policy == 0 { PEER_A } else { [0; 6] };
        create_conn(runner.soft_mut(), policy, peer);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        radio.set_primed(true);
        // A must match again after B. Directed advertising requires both
        // the peer resolution and the corresponding local TargetA to survive.
        let target_a = rpa_from(&local_irk, [0x33, 0x44, 0x55]);
        let target_b = rpa_from(&local_irk, [0x66, 0x77, 0x48]);
        for (peer, target) in [(rpa_a, target_a), (rpa_b, target_b), (rpa_a, target_a)] {
            let pdu = if directed {
                adv_direct(peer, target)
            } else {
                adv_ind(peer, true)
            };
            radio.push(FakeRadio::frame(pdu));
        }
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));

        let mut completes = Vec::new();
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x01 {
                                    completes.push(b[3]);
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(40_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert_eq!(completes, vec![0x00]);
        assert!(runner.soft().bridge_slot(0).is_connected());
        let connect_inds: Vec<_> = radio
            .sent
            .iter()
            .filter(|f| f.len() == CONNECT_IND_LEN)
            .collect();
        assert_eq!(connect_inds.len(), 1);
        assert_eq!(&connect_inds[0][8..14], &rpa_a);
    }

    #[test]
    fn policy_1_connects_when_two_rpa_peers_alternate() {
        alternating_rpa_peers(1, false);
    }

    #[test]
    fn policy_0_connects_when_two_rpa_peers_alternate() {
        alternating_rpa_peers(0, false);
    }

    #[test]
    fn directed_rpa_peers_alternate_under_both_policies() {
        for policy in [0, 1] {
            alternating_rpa_peers(policy, true);
        }
    }

    #[test]
    fn create_connection_when_n_slots_full_fails_immediately_with_limit_exceeded() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        create_conn(runner.soft_mut(), 0, PEER_A);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        radio.set_primed(true);
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));

        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while transport::try_receive_controller_packet().is_some() {}
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(40_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert!(runner.soft().bridge_slot(0).is_connected());
        let connect_inds_before = radio
            .sent
            .iter()
            .filter(|f| f.len() == CONNECT_IND_LEN)
            .count();
        assert_eq!(connect_inds_before, 1);

        // Single-link HCI rejects at command dispatch. With a spare HCI
        // slot, this one-link runner must promptly report 0x09 after a
        // successful Command Status, before the initiator can time out.
        create_conn(runner.soft_mut(), 0, PEER_B);
        radio.push(FakeRadio::frame(adv_ind(PEER_B, true)));

        let mut cmd_statuses = Vec::new();
        let mut conn_statuses = Vec::new();
        let mut drain_events = || {
            while let Some(pkt) = transport::try_receive_controller_packet() {
                let b = pkt.payload();
                if pkt.kind != PacketKind::Event {
                    continue;
                }
                if b[0] == 0x0f && b[4] == 0x0d && b[5] == 0x20 {
                    cmd_statuses.push(b[2]);
                } else if b[0] == 0x3e && b[2] == 0x01 {
                    conn_statuses.push(b[3]);
                }
            }
        };
        drain_events();

        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| drain_events(),
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(10_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );

        if MAX_LINKS == 1 {
            assert_eq!(cmd_statuses, vec![0x0c]);
            assert!(conn_statuses.is_empty());
        } else {
            assert_eq!(cmd_statuses, vec![0x00]);
            assert_eq!(conn_statuses, vec![0x09]);
        }
        assert!(runner.soft().pending_connect().is_none());
        let connect_inds_after = radio
            .sent
            .iter()
            .filter(|f| f.len() == CONNECT_IND_LEN)
            .count();
        assert_eq!(connect_inds_after, 1);
    }

    // Passive scanning alongside a live link requires a free HCI slot.
    #[cfg(not(single_link))]
    #[test]
    fn closing_link_clears_stale_background_scan_work() {
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
        let res = CentralResources::init_in_place(&mut slot);
        let (_ctrl, mut runner) = central(res);
        setup_cmd(runner.soft_mut(), 0x2001, &0x001fu64.to_le_bytes());
        setup_cmd(runner.soft_mut(), 0x2005, &OWN_ADDR);
        create_conn(runner.soft_mut(), 0, PEER_A);

        let clock = FakeClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = FakeRadio::new(&clock, stops);
        radio.set_primed(true);
        radio.push(FakeRadio::frame(adv_ind(PEER_A, true)));
        radio.push(FakeRadio::frame(vec![0x01, 0x00]));

        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while transport::try_receive_controller_packet().is_some() {}
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(40_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert!(runner.soft().bridge_slot(0).is_connected());

        // Create Connection disables scanning. Start it after establishment.
        setup_cmd(
            runner.soft_mut(),
            0x200b,
            &[0, 0x20, 0x00, 0x20, 0x00, 1, 0],
        );
        setup_cmd(runner.soft_mut(), 0x200c, &[1, 0]);
        assert!(runner.soft().scan_state().enabled);
        runner.resources.state.scan_generation = runner.soft().scan_enable_generation();

        // At the supervision deadline the scheduler will close the link before
        // dispatching the queued scan. Model a window whose end lies beyond
        // the next run budget. Reusing it would prevent any new scan from fitting.
        clock.advance(500_000);
        let now = clock.now();
        let rx_us = 14_000;
        let window = BackgroundWindow {
            kind: BackgroundKind::Scanning,
            start_us: now,
            end_us: now.wrapping_add(rx_us + SCAN_CAPTURE_TIMEOUT_US + 200),
            exit_us: SCAN_EXIT_US,
            priority: 0,
        };
        // SAFETY: init_in_place initialized the link table above.
        let links = unsafe { runner.resources.links.assume_init_mut() };
        let id = links.insert_background(window, now).unwrap();
        runner.resources.state.bg_work = Some((id, rx_us));
        radio.push(FakeRadio::frame(adv_ind(PEER_B, true)));

        let mut saw_report = false;
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut StepIdle {
                        clock: clock.clone(),
                        step: |_: &mut SoftRunner| {
                            while let Some(pkt) = transport::try_receive_controller_packet() {
                                let b = pkt.payload();
                                if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x02 {
                                    saw_report = true;
                                }
                            }
                        },
                    },
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(10_000),
                )
            },
            CentralOutcome::BudgetElapsed
        );
        assert!(!runner.soft().bridge_slot(0).is_connected());
        assert!(
            saw_report,
            "expected a fresh passive scan after link closure"
        );
    }

    #[test]
    fn resolved_scan_report_survives_rpa_rotation_through_connection_complete() {
        let _guard = crate::hci::test_lock::lock();
        for kind in [0, 1] {
            transport::drain_channels_for_test();
            let mut slot = MaybeUninit::<CentralResources<crate::crypto::Aes128, 1>>::uninit();
            let (_ctrl, mut runner) = central(CentralResources::init_in_place(&mut slot));
            let soft = runner.soft_mut();
            setup_cmd(soft, 0x2001, &0x21fu64.to_le_bytes());
            setup_cmd(soft, 0x2005, &OWN_ADDR);
            for (k, address, irk) in [
                (kind, PEER_A, 0x21),
                (kind ^ 1, PEER_A, 0x42),
                (0, [0x43; 6], 0x43),
                (0, [0x44; 6], 0x44),
                (0, [0x45; 6], 0x45),
            ] {
                let mut rl = vec![k];
                rl.extend_from_slice(&address);
                rl.extend_from_slice(&[irk; 16]);
                rl.extend_from_slice(&[0; 16]);
                setup_cmd(soft, 0x2027, &rl);
            }
            setup_cmd(soft, 0x202d, &[1]);
            setup_cmd(soft, 0x200b, &[0, 16, 0, 16, 0, 1, 0]);
            setup_cmd(soft, 0x200c, &[1, 1]);
            let old = rpa_from(&[0x21; 16], [1, 2, 0x43]);
            let current = rpa_from(&[0x21; 16], [3, 4, 0x45]);
            let other = rpa_from(&[0x42; 16], [5, 6, 0x47]);
            let pdu = adv_ind(old, true);
            assert!(soft.push_adv_report(&ll_scan::Pdu::parse(&pdu, true).unwrap(), -45));
            soft.pump_once();
            let report = transport::try_receive_controller_packet().unwrap();
            let b = report.payload();
            assert_eq!(b[5], kind + 2);
            assert_eq!(b[6..12], PEER_A);
            setup_cmd(soft, 0x200c, &[0, 0]);
            let mut cmd_data = [
                16, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 80, 0, 80, 0, 0, 0, 40, 0, 0, 0, 0, 0,
            ];
            cmd_data[5..12].copy_from_slice(&b[5..12]);
            setup_cmd(soft, 0x200d, &cmd_data);
            assert!(soft.pending_connect().is_some());
            let clock = FakeClock::new(0);
            let mut radio = FakeRadio::new(&clock, Rc::new(Cell::new(0)));
            radio.set_primed(true);
            // Four other resolvable peers between the target advertisements
            // must not evict the only resolution this direct request needs.
            for addr in [
                current,
                other,
                other,
                rpa_from(&[0x43; 16], [1, 3, 0x45]),
                rpa_from(&[0x44; 16], [1, 4, 0x45]),
                rpa_from(&[0x45; 16], [1, 5, 0x45]),
                current,
            ] {
                radio.push(FakeRadio::frame(adv_ind(addr, true)));
            }
            radio.push(FakeRadio::frame(vec![0x01, 0x00]));
            let mut events = Vec::new();
            let mut idle = StepIdle {
                clock: clock.clone(),
                step: |_: &mut SoftRunner| {
                    while let Some(pkt) = transport::try_receive_controller_packet() {
                        let b = pkt.payload();
                        if pkt.kind == PacketKind::Event && b[0] == 0x3e && b[2] == 0x0a {
                            events.push(b.to_vec());
                        }
                    }
                },
            };
            let outcome = unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut idle,
                    &mut NoopExtras::default(),
                    CentralConfig::new(FEATURES).with_duration_us(80_000),
                )
            };
            assert_eq!(outcome, CentralOutcome::BudgetElapsed);
            let sent = radio
                .sent
                .iter()
                .filter(|v| v.len() == CONNECT_IND_LEN)
                .collect::<Vec<_>>();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0][8..14], current);
            assert_ne!(sent[0][0] & 0x80, 0);
            assert!(runner.soft().bridge_slot(0).is_connected());
            assert_eq!(events.len(), 1);
            let ev = &events[0];
            assert_eq!(ev[3], 0);
            assert_eq!(ev[7], kind + 2);
            assert_eq!(ev[8..14], PEER_A);
            assert_eq!(ev[14..20], [0; 6]);
            assert_eq!(ev[20..26], current);
        }
    }
}
