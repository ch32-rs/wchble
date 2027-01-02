//! High-level BLE peripheral resource bundle and radio runner.
//!
//! Provides a `StaticCell`-friendly [`BleResources`] container and a
//! [`peripheral()`] constructor returning `(SoftController, PeripheralRunner)`
//! alongside a cooperative [`IdleHook`] for polling the Host and flushing
//! persistent storage during radio idle windows.

use core::cell::Cell;
use core::future::Future;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::task::{Context, Waker};

use crate::ll::conn::{ConnError, ConnectParams};
use crate::ll::link::{self, Control, RxResult, X1Snapshot};
use crate::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use crate::rf::{LinkRadio, PhyMode, Response};
use crate::time::InstantUs;

#[inline(always)]
pub(super) fn reached(now: u32, target: u32) -> bool {
    now.wrapping_sub(target) < 0x8000_0000
}

#[inline(always)]
pub(super) fn earlier(a: u32, b: u32) -> u32 {
    if reached(a, b) {
        b
    } else {
        a
    }
}

/// Deliver `after_close` hooks for a link retired by
/// [`PeripheralRunner::recover_quiescent`] once no live link or Reset is
/// pending.
#[inline(never)]
fn flush_pending_after_close<I, E>(
    soft: &mut SoftRunner,
    state: &mut RunnerState,
    idle: &mut I,
    extras: &mut E,
) where
    I: IdleHook,
    E: LinkExtras,
{
    if !state.pending_after_close {
        return;
    }
    if soft.reset_generation() != state.hooks_reset_gen {
        // A successful HCI Reset (idle or RF-confirmed) superseded the
        // retired link's close hooks.
        state.pending_extras_after_close = false;
        state.pending_after_close = false;
        return;
    }
    if soft.bridge_slot(0).is_connected() || soft.reset_pending() {
        return;
    }
    let extras_after_close = state.pending_extras_after_close;
    state.pending_extras_after_close = false;
    state.pending_after_close = false;
    if extras_after_close {
        extras.after_close(soft);
    }
    idle.after_close(soft);
}

use super::connection::{ConnectionInfo, RadioRequest};
use super::controller::SoftController;
use super::link::{AesFromKey, LinkExtras, RunnerHost};
use super::runner::SoftRunner;

/// HCI status for a Reset the RF owner could not carry out.
const HCI_HARDWARE_FAILURE: u8 = 0x03;

/// Fault latch persisted across [`PeripheralRunner::run`] calls.
struct RunnerState {
    /// An unconfirmed radio stop latches the runner faulted until
    /// [`PeripheralRunner::recover_quiescent`] observes idle.
    stop_unconfirmed: bool,
    /// A [`link::Session`] initialized in `self.session` that is still live.
    /// On a stop fault the session is kept in place until recovery drops it.
    session_live: bool,
    /// A link retired by [`PeripheralRunner::recover_quiescent`] still owes
    /// its `IdleHook::after_close` (and extras) notification on the next run.
    pending_after_close: bool,
    pending_extras_after_close: bool,
    /// [`SoftRunner::reset_generation`] when the pending hooks were queued;
    /// a later successful HCI Reset supersedes them.
    hooks_reset_gen: u32,
}

impl RunnerState {
    const fn new() -> Self {
        Self {
            stop_unconfirmed: false,
            session_live: false,
            pending_after_close: false,
            pending_extras_after_close: false,
            hooks_reset_gen: 0,
        }
    }
}

/// Static-storage bundle for a single-link BLE peripheral.
///
/// Holds the [`SoftRunner`], an uninitialized [`link::Session`] slot, and the
/// four DMA buffers required by the radio engine. Initialize via
/// [`BleResources::init_in_place`] inside a `StaticCell` so large controller
/// state is constructed directly in `.bss` without touching the stack.
pub struct BleResources<A: AesFromKey = crate::crypto::Aes128> {
    soft: MaybeUninit<SoftRunner>,
    session: MaybeUninit<link::Session<A>>,
    rx: DmaBuf<RX_DMA_MIN>,
    tx: DmaBuf<MAX_PDU>,
    adv: DmaBuf<40>,
    rsp: DmaBuf<40>,
    state: RunnerState,
}

impl<A: AesFromKey> BleResources<A> {
    /// Initialize `slot` in place with zero stack temporaries.
    ///
    /// Leaves `session` uninitialized until a connection is established.
    pub fn init_in_place<'a>(slot: &'a mut MaybeUninit<Self>) -> &'a mut Self {
        let ptr = slot.as_mut_ptr();
        // SAFETY: `ptr` points to valid, uninitialized `BleResources` storage.
        // `DmaBuf<N>` is `#[repr(align(4))]` over `[u8; N]`, so zeroing its
        // bytes produces valid `DmaBuf` values, and `SoftRunner::new_in_place`
        // initializes `soft` in place without stack temporaries.
        unsafe {
            core::ptr::write_bytes(core::ptr::addr_of_mut!((*ptr).rx), 0, 1);
            core::ptr::write_bytes(core::ptr::addr_of_mut!((*ptr).tx), 0, 1);
            core::ptr::write_bytes(core::ptr::addr_of_mut!((*ptr).adv), 0, 1);
            core::ptr::write_bytes(core::ptr::addr_of_mut!((*ptr).rsp), 0, 1);
            SoftRunner::new_in_place(core::ptr::addr_of_mut!((*ptr).soft).cast());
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
    /// [`PeripheralRunner::run`] refuses to rearm the radio or touch DMA
    /// buffers until [`PeripheralRunner::recover_quiescent`] confirms idle.
    #[inline(always)]
    pub fn is_faulted(&self) -> bool {
        self.state.stop_unconfirmed
    }
}

/// Construct the Host-facing [`SoftController`] and radio-side [`PeripheralRunner`].
pub fn peripheral<'a, A: AesFromKey>(
    resources: &'a mut BleResources<A>,
) -> (SoftController, PeripheralRunner<'a, A>) {
    (crate::hci::new(), PeripheralRunner { resources })
}

/// High-level state transitions reported to [`IdleHook::on_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeripheralState {
    Advertising,
    Connected,
    Stopped,
}

/// Return reason for [`PeripheralRunner::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeripheralOutcome {
    /// Configured `duration_us` elapsed cleanly and the radio was stopped.
    BudgetElapsed,
    /// Failed to build a scan response PDU; the radio was stopped cleanly.
    BuildScanRspFailed,
    /// Radio failed to stop cleanly, or channel setup failed before arming
    /// DMA. Check [`PeripheralRunner::is_faulted`] to distinguish an
    /// unconfirmed stop from a radio that stayed idle.
    RadioFault,
}

/// Diagnostic and lifecycle events emitted by [`PeripheralRunner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeripheralEvent {
    State(PeripheralState),
    RadioReset,
    DisconnectRequest(u8),
    AdvTxAttempt,
    AdvTxOk,
    AdvTxErr,
    AdvRxCrcErr {
        channel: u8,
        header: u8,
        air_len: u8,
        end_us: u32,
    },
    AdvRxIgnored,
    ScanReqAllowed,
    ScanRspSent(Response),
    ScanRspLate,
    ScanRspErr,
    ConnectIndSeen,
    ConnectAdmitted {
        channel: u8,
        header: u8,
        len: u8,
        params: ConnectParams,
        end_us: u32,
        admit_us: u32,
    },
    ConnectRejected {
        admit_us: u32,
    },
    ConnectParseErr {
        channel: u8,
        header: u8,
        len: u8,
        err: ConnError,
        end_us: u32,
    },
    BuildScanRspFailed,
    RadioFault,
}

/// Static configuration for [`PeripheralRunner::run`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeripheralConfig {
    pub local_features: [u8; 8],
    /// Optional finite run budget in microseconds (`None` runs forever).
    pub duration_us: Option<u32>,
    /// Advertising RX window length in microseconds.
    pub adv_rx_window_us: u32,
    /// Advertising RX capture timeout in microseconds.
    pub adv_capture_timeout_us: u32,
    /// Idle slice duration when advertising is disabled.
    pub disabled_idle_us: u32,
    /// Request an owner-initiated LL_TERMINATE_IND before `duration_us` expires.
    pub terminate_before_budget: bool,
    /// Maximum random advertising interval jitter in microseconds (`0` disables).
    pub adv_jitter_us: u32,
}

impl PeripheralConfig {
    /// Build a default infinite-run configuration for `local_features`.
    pub const fn new(local_features: [u8; 8]) -> Self {
        Self {
            local_features,
            duration_us: None,
            adv_rx_window_us: 600,
            adv_capture_timeout_us: 700,
            disabled_idle_us: 5_000,
            terminate_before_budget: true,
            adv_jitter_us: 10_000,
        }
    }

    /// Set a finite run budget in microseconds.
    pub const fn with_duration_us(mut self, duration_us: u32) -> Self {
        self.duration_us = Some(duration_us);
        self
    }

    /// Control whether `PeripheralRunner` initiates `LL_TERMINATE_IND` before
    /// the finite run budget expires.
    pub const fn with_terminate_before_budget(mut self, enabled: bool) -> Self {
        self.terminate_before_budget = enabled;
        self
    }

    /// Set the maximum random advertising interval jitter in microseconds.
    pub const fn with_adv_jitter_us(mut self, jitter_us: u32) -> Self {
        self.adv_jitter_us = jitter_us;
        self
    }

    /// Set the idle slice duration when advertising is disabled.
    pub const fn with_disabled_idle_us(mut self, disabled_idle_us: u32) -> Self {
        self.disabled_idle_us = disabled_idle_us;
        self
    }
}

/// Cooperative idle hook invoked by [`PeripheralRunner`] between advertising
/// events and inside connection idle gaps (after the LL stack frame unwinds).
pub trait IdleHook {
    /// Poll the Host / flush storage until `until_us`.
    ///
    /// `deadline_us` is `Some(rf_deadline)` inside a connection idle gap and
    /// `None` between advertising events.
    fn on_idle(&mut self, soft: &mut SoftRunner, until_us: u32, deadline_us: Option<u32>);

    /// Called once per advertising loop iteration before building PDUs.
    #[inline(always)]
    fn on_adv_tick(&mut self, _soft: &mut SoftRunner) {}

    /// Called after a connection closes and its session has been dropped.
    ///
    /// Also called for a budget-finished one-shot session
    /// (`with_terminate_before_budget(false)`), after the final stop confirms
    /// idle; the Host-facing link may still be connected in that case.
    #[inline(always)]
    fn after_close(&mut self, _soft: &mut SoftRunner) {}

    /// Observe peripheral lifecycle and advertising events.
    #[inline(always)]
    fn on_event(&mut self, _event: PeripheralEvent) {}
}

#[inline(never)]
fn poll_host_once<F: Future>(future: Pin<&mut F>) -> bool {
    let mut cx = Context::from_waker(Waker::noop());
    future.poll(&mut cx).is_ready()
}

// Keep HCI dispatch temporaries off the stack during Host polling.
#[inline(never)]
fn pump_controller_once(soft: &mut SoftRunner) {
    soft.pump_once();
}

/// Pump [`SoftRunner`] and poll `future` up to `max_polls` times while at least
/// `guard_us` remains before `until_us`. Returns `true` if `future` completed.
pub fn pump_and_poll<F: Future, C: InstantUs>(
    soft: &mut SoftRunner,
    mut future: Pin<&mut F>,
    clock: &C,
    until_us: u32,
    guard_us: u32,
    max_polls: usize,
) -> bool {
    let mut completed = false;
    for _ in 0..max_polls {
        let now = clock.now_us();
        if reached(now.wrapping_add(guard_us), until_us) {
            break;
        }
        pump_controller_once(soft);
        if poll_host_once(future.as_mut()) {
            completed = true;
        }
        if reached(clock.now_us(), until_us) {
            break;
        }
    }
    completed
}

/// Minimal [`IdleHook`] that pumps [`SoftRunner`] and polls an async Host future.
pub struct FutureIdle<'a, F: Future, C: InstantUs> {
    pub future: Pin<&'a mut F>,
    pub clock: &'a C,
}

impl<F: Future, C: InstantUs> IdleHook for FutureIdle<'_, F, C> {
    fn on_idle(&mut self, soft: &mut SoftRunner, until_us: u32, _deadline_us: Option<u32>) {
        pump_and_poll(soft, self.future.as_mut(), self.clock, until_us, 2_000, 4);
    }
}

/// Radio-side peripheral runner owning [`BleResources`].
pub struct PeripheralRunner<'a, A: AesFromKey = crate::crypto::Aes128> {
    resources: &'a mut BleResources<A>,
}

impl<'a, A: AesFromKey> PeripheralRunner<'a, A> {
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
    /// Returns `true` immediately when the runner is not faulted, without
    /// probing the radio. Otherwise returns `true` only once
    /// `radio.stop(clock)` confirms idle. On `false` the runner stays faulted
    /// without rearming or touching DMA buffers. A link or session still open
    /// when the stop failed is retired cleanly once quiescence is confirmed,
    /// and its `after_close` hooks run on the next [`Self::run`] (unless a
    /// successful HCI Reset supersedes them first).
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
        res.state.stop_unconfirmed = false;
        // SAFETY: `init_in_place` always initializes `soft`.
        let soft = unsafe { res.soft.assume_init_mut() };
        soft.radio_stop_confirmed();
        let had_session = res.state.session_live;
        if had_session {
            res.state.session_live = false;
            // SAFETY: the faulted session was initialized by `init_session`
            // and kept in place until `stop` confirmed idle.
            unsafe { core::ptr::drop_in_place(res.session.as_mut_ptr()) };
        }
        let reset_gen = soft.reset_generation();
        if soft.bridge_slot(0).is_connected() {
            soft.close_link_slot(0, 0x1f);
            res.state.pending_after_close = true;
            res.state.pending_extras_after_close = true;
            res.state.hooks_reset_gen = reset_gen;
        } else if had_session {
            // Session accepted on air but never published to the Host: no
            // Disconnection Complete, but both close hooks are still owed.
            res.state.pending_after_close = true;
            res.state.pending_extras_after_close = true;
            res.state.hooks_reset_gen = reset_gen;
        }
        true
    }

    /// Latch an unconfirmed radio stop and tell the Host side to refuse
    /// Resets until [`Self::recover_quiescent`] confirms idle.
    #[inline(never)]
    fn latch_fault(&mut self) {
        let res = &mut *self.resources;
        res.state.stop_unconfirmed = true;
        // SAFETY: `init_in_place` always initializes `soft`.
        let soft = unsafe { res.soft.assume_init_mut() };
        soft.mark_radio_stop_unconfirmed(HCI_HARDWARE_FAILURE);
    }

    /// Run the BLE peripheral advertising and connection loop.
    ///
    /// A finite `duration_us` bounds one run. With
    /// [`PeripheralConfig::with_terminate_before_budget`] enabled, the runner
    /// tries to close a connection still open at the budget first
    /// (`LL_TERMINATE_IND` when a link can send it, otherwise a local close),
    /// so the actual exit may run past the budget. With it disabled, an open
    /// connection is a one-shot run: the session is dropped after the final
    /// stop and the Host-facing link is left as it was, so another `run`
    /// cannot resume it.
    ///
    /// # Safety
    ///
    /// `radio`'s [`LinkRadio::stop`] must truthfully confirm that the hardware
    /// can no longer read TX or write RX storage.
    ///
    /// If this call returns [`PeripheralOutcome::RadioFault`] with
    /// [`Self::is_faulted`] `true`, hardware idle is still unconfirmed: the
    /// caller must keep both `radio` (including any internal DMA bounce
    /// storage) and the [`BleResources`] backing `self` valid, unmodified, and
    /// at the same addresses — without moving, reusing, or dropping either —
    /// until [`Self::recover_quiescent`] confirms idle or the device resets.
    /// Host-side [`Self::soft_mut`] pumping (for example to answer a Reset) is
    /// allowed; re-entering `run` while faulted returns
    /// [`PeripheralOutcome::RadioFault`] without touching the radio or DMA
    /// buffers.
    #[inline(never)]
    pub unsafe fn run<R, C, I, E>(
        &mut self,
        radio: &mut R,
        clock: &C,
        idle: &mut I,
        extras: &mut E,
        config: PeripheralConfig,
    ) -> PeripheralOutcome
    where
        R: LinkRadio,
        C: InstantUs,
        I: IdleHook,
        E: LinkExtras<Aes = A>,
    {
        if self.is_faulted() {
            return PeripheralOutcome::RadioFault;
        }
        let finish = config
            .duration_us
            .map(|budget| clock.now_us().wrapping_add(budget));
        let outcome = match self.advertise(radio, clock, idle, extras, &config, finish) {
            AdvertiseOutcome::Done(outcome) => outcome,
            AdvertiseOutcome::ChannelErr => {
                idle.on_event(PeripheralEvent::State(PeripheralState::Stopped));
                return PeripheralOutcome::RadioFault;
            }
            AdvertiseOutcome::StopUnconfirmed => {
                self.latch_fault();
                return PeripheralOutcome::RadioFault;
            }
            AdvertiseOutcome::BudgetFinished => {
                // Single final stop for a session whose budget expired
                // without closing it. On failure the retained session is
                // retired by `recover_quiescent`.
                if !radio.stop(clock) {
                    self.latch_fault();
                    idle.on_event(PeripheralEvent::RadioFault);
                    return PeripheralOutcome::RadioFault;
                }
                let res = &mut *self.resources;
                if res.state.session_live {
                    res.state.session_live = false;
                    // SAFETY: the session was initialized by `init_session`
                    // and kept in place until `stop` confirmed idle.
                    unsafe { core::ptr::drop_in_place(res.session.as_mut_ptr()) };
                }
                // SAFETY: `init_in_place` always initializes `soft`.
                idle.after_close(unsafe { res.soft.assume_init_mut() });
                idle.on_event(PeripheralEvent::State(PeripheralState::Stopped));
                return PeripheralOutcome::BudgetElapsed;
            }
        };
        if !radio.stop(clock) {
            self.latch_fault();
            idle.on_event(PeripheralEvent::RadioFault);
            return PeripheralOutcome::RadioFault;
        }
        idle.on_event(PeripheralEvent::State(PeripheralState::Stopped));
        outcome
    }

    fn advertise<R, C, I, E>(
        &mut self,
        radio: &mut R,
        clock: &C,
        idle: &mut I,
        extras: &mut E,
        config: &PeripheralConfig,
        finish: Option<u32>,
    ) -> AdvertiseOutcome
    where
        R: LinkRadio,
        C: InstantUs,
        I: IdleHook,
        E: LinkExtras<Aes = A>,
    {
        let mut rng = clock.now_us() | 1;
        while finish.is_none_or(|f| !reached(clock.now_us(), f)) {
            // SAFETY: `init_in_place` always initializes `soft`.
            let soft = unsafe { self.resources.soft.assume_init_mut() };
            if let Some(request) = soft.bridge.take_radio_request() {
                match request {
                    RadioRequest::Reset => {
                        if !radio.stop(clock) {
                            idle.on_event(PeripheralEvent::RadioFault);
                            return AdvertiseOutcome::StopUnconfirmed;
                        }
                        soft.bridge.reset_finished();
                        soft.reset_radio_stopped();
                        // Complete the acknowledged Reset now so the old
                        // advertising state cannot be rearmed while Reset
                        // completion is pending.
                        soft.pump_once();
                        idle.on_event(PeripheralEvent::RadioReset);
                    }
                    RadioRequest::Disconnect { reason } => {
                        idle.on_event(PeripheralEvent::DisconnectRequest(reason));
                    }
                }
            }
            flush_pending_after_close(soft, &mut self.resources.state, idle, extras);
            idle.on_event(PeripheralEvent::State(PeripheralState::Advertising));
            idle.on_adv_tick(soft);
            if soft.adv_enabled() {
                soft.poll_privacy(clock.now_us());
            }
            let Some(adv_len) = soft.build_adv_pdu(&mut self.resources.adv.0) else {
                let until = clock.now_us().wrapping_add(config.disabled_idle_us);
                let until = finish.map_or(until, |f| earlier(f, until));
                idle.on_idle(soft, until, None);
                continue;
            };
            let Some(rsp_len) = soft.ll.adv.build_scan_rsp(&mut self.resources.rsp.0) else {
                idle.on_event(PeripheralEvent::BuildScanRspFailed);
                return AdvertiseOutcome::Done(PeripheralOutcome::BuildScanRspFailed);
            };
            let channel_map = soft.ll.adv.channel_map;
            let event_start = clock.now_us();
            radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
            radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
            let mut connected = false;
            for channel in [37u8, 38, 39] {
                if channel_map & (1 << (channel - 37)) == 0 {
                    continue;
                }
                if finish.is_some_and(|f| reached(clock.now_us(), f)) {
                    break;
                }
                match self.advertise_on_channel(
                    radio, clock, idle, extras, config, adv_len, rsp_len, channel, finish,
                ) {
                    AdvStep::Continue => {}
                    AdvStep::EndEvent => break,
                    AdvStep::ChannelErr => return AdvertiseOutcome::ChannelErr,
                    AdvStep::Fault => return AdvertiseOutcome::StopUnconfirmed,
                    AdvStep::Connect(params, end) => {
                        match self
                            .run_connection(radio, clock, idle, extras, config, params, end, finish)
                        {
                            ConnectionEnd::StopUnconfirmed => {
                                return AdvertiseOutcome::StopUnconfirmed;
                            }
                            ConnectionEnd::BudgetFinished => {
                                // `run` owns the single final stop and the
                                // deferred close notification.
                                return AdvertiseOutcome::BudgetFinished;
                            }
                            ConnectionEnd::Closed => {}
                        }
                        if !radio.stop(clock) {
                            idle.on_event(PeripheralEvent::RadioFault);
                            return AdvertiseOutcome::StopUnconfirmed;
                        }
                        idle.on_event(PeripheralEvent::State(PeripheralState::Advertising));
                        radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
                        radio.set_aa_crc(0x8e89_bed6, 0x55_5555);
                        connected = true;
                        break;
                    }
                }
            }
            if connected {
                continue;
            }
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            // SAFETY: `init_in_place` always initializes `soft`.
            let soft = unsafe { self.resources.soft.assume_init_mut() };
            let jitter = if config.adv_jitter_us == 0 {
                0
            } else {
                rng % (config.adv_jitter_us + 1)
            };
            let interval_us = soft.adv_interval_us() + jitter;
            let next = event_start.wrapping_add(interval_us);
            while !reached(clock.now_us(), next)
                && finish.is_none_or(|f| !reached(clock.now_us(), f))
            {
                let idle_until = finish.map_or(next, |f| earlier(f, next));
                idle.on_idle(soft, idle_until, None);
                if !soft.adv_enabled() {
                    break;
                }
            }
        }
        AdvertiseOutcome::Done(PeripheralOutcome::BudgetElapsed)
    }

    #[cfg_attr(highcode_hot_ll, link_section = ".highcode")]
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn advertise_on_channel<R, C, I, E>(
        &mut self,
        radio: &mut R,
        clock: &C,
        idle: &mut I,
        extras: &mut E,
        config: &PeripheralConfig,
        adv_len: usize,
        rsp_len: usize,
        channel: u8,
        finish: Option<u32>,
    ) -> AdvStep
    where
        R: LinkRadio,
        C: InstantUs,
        I: IdleHook,
        E: LinkExtras<Aes = A>,
    {
        // SAFETY: `init_in_place` always initializes `soft`.
        let soft = unsafe { self.resources.soft.assume_init_mut() };
        let own_addr = soft.ll.adv.own_addr;
        let random_addr = soft.ll.adv.random_addr;
        if radio.set_channel(channel).is_err() {
            idle.on_event(PeripheralEvent::RadioFault);
            return AdvStep::ChannelErr;
        }
        idle.on_event(PeripheralEvent::AdvTxAttempt);
        // SAFETY: `tx_basic` completes the DMA, starts none on `Late`, or
        // returns an error after which `stop` must confirm idle before the
        // frame is reused; `adv` lives for the entire call and the failed
        // stop latches the fault below.
        if unsafe { radio.tx_basic(clock, &self.resources.adv.0[..adv_len], 10_000, None) }.is_err()
        {
            idle.on_event(PeripheralEvent::AdvTxErr);
            if !radio.stop(clock) {
                idle.on_event(PeripheralEvent::RadioFault);
                return AdvStep::Fault;
            }
            return AdvStep::Continue;
        }
        idle.on_event(PeripheralEvent::AdvTxOk);

        let rx_until = clock.now_us().wrapping_add(config.adv_rx_window_us);
        let rx_expires = finish.unwrap_or_else(|| rx_until.wrapping_add(100_000));
        let packet = {
            let idle_until = Cell::new(None);
            let runner_extras = RunnerExtras {
                inner: extras,
                idle_until: &idle_until,
                after_close_deferred: None,
            };
            let mut host = RunnerHost::new(soft, runner_extras);
            let mut arm_times = [0; 2];
            receive_adv(
                radio,
                clock,
                &mut host,
                &mut self.resources.rx,
                rx_until,
                rx_expires,
                config.adv_capture_timeout_us,
                &mut arm_times,
                channel,
                idle,
            )
        };
        let packet = match packet {
            AdvRx::Packet(p) => p,
            AdvRx::None => return AdvStep::Continue,
            AdvRx::Fault => return AdvStep::Fault,
        };

        let pdu = &self.resources.rx.0[..packet.len];
        if soft.ll.adv.validate_scan_req(pdu, packet.crc_ok) {
            let scanner = [pdu[2], pdu[3], pdu[4], pdu[5], pdu[6], pdu[7]];
            if soft.scan_request_allowed(scanner, pdu[0] & 0x40 != 0) {
                idle.on_event(PeripheralEvent::ScanReqAllowed);
                let start = packet.end.wrapping_add(radio.response_lead_us());
                // SAFETY: `rsp` is owned by `self.resources` and unchanged.
                match unsafe { radio.respond(clock, &self.resources.rsp.0[..rsp_len], start) } {
                    Ok(resp) => idle.on_event(PeripheralEvent::ScanRspSent(resp)),
                    Err(crate::Error::Late) => idle.on_event(PeripheralEvent::ScanRspLate),
                    Err(_) => idle.on_event(PeripheralEvent::ScanRspErr),
                }
            }
            if !radio.stop(clock) {
                idle.on_event(PeripheralEvent::RadioFault);
                return AdvStep::Fault;
            }
        } else if pdu[0] & 0x0f == 5 {
            if !radio.stop(clock) {
                idle.on_event(PeripheralEvent::RadioFault);
                return AdvStep::Fault;
            }
            idle.on_event(PeripheralEvent::ConnectIndSeen);
            match ConnectParams::parse(pdu, packet.crc_ok, own_addr, random_addr) {
                Ok(params) => {
                    let started = clock.now_us();
                    let accepted = soft.admit_connection(params.peer_addr, params.peer_random);
                    let admit_us = clock.now_us().wrapping_sub(started);
                    if !accepted {
                        idle.on_event(PeripheralEvent::ConnectRejected { admit_us });
                        return AdvStep::EndEvent;
                    }
                    idle.on_event(PeripheralEvent::ConnectAdmitted {
                        channel,
                        header: pdu[0],
                        len: pdu[1],
                        params,
                        end_us: packet.end,
                        admit_us,
                    });
                    return AdvStep::Connect(params, packet.end);
                }
                Err(err) => {
                    idle.on_event(PeripheralEvent::ConnectParseErr {
                        channel,
                        header: pdu[0],
                        len: pdu[1],
                        err,
                        end_us: packet.end,
                    });
                }
            }
        } else {
            idle.on_event(PeripheralEvent::AdvRxIgnored);
            if !radio.stop(clock) {
                idle.on_event(PeripheralEvent::RadioFault);
                return AdvStep::Fault;
            }
        }
        AdvStep::Continue
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn run_connection<R, C, I, E>(
        &mut self,
        radio: &mut R,
        clock: &C,
        idle: &mut I,
        extras: &mut E,
        config: &PeripheralConfig,
        params: ConnectParams,
        end: u32,
        finish: Option<u32>,
    ) -> ConnectionEnd
    where
        R: LinkRadio,
        C: InstantUs,
        I: IdleHook,
        E: LinkExtras<Aes = A>,
    {
        let began = clock.now_us();
        let soft = unsafe { self.resources.soft.assume_init_mut() };
        let session_ptr = self.resources.session.as_mut_ptr();
        // SAFETY: `session_ptr` points to valid uninitialized storage and no
        // previous session is live.
        let session = unsafe {
            init_session(session_ptr, soft, params, end, began, config.local_features);
            &mut *session_ptr
        };
        self.resources.state.session_live = true;
        if soft.ll.adv.random_addr && crate::ll::privacy::is_resolvable(soft.ll.adv.own_addr) {
            session.set_own_rpa(soft.ll.adv.own_addr);
        }

        let idle_until = Cell::new(None);
        let runner_extras = RunnerExtras {
            inner: extras,
            idle_until: &idle_until,
            after_close_deferred: None,
        };
        let mut host = RunnerHost::new(soft, runner_extras);
        radio.set_aa_crc(params.access_addr, params.crc_init);
        idle.on_event(PeripheralEvent::State(PeripheralState::Connected));

        let schedule = if config.terminate_before_budget {
            finish.map(|finish_us| {
                let budget = if reached(began, finish_us) {
                    0
                } else {
                    finish_us.wrapping_sub(began)
                };
                link::budget_schedule(began, budget, params.timeout, params.interval)
            })
        } else {
            None
        };
        let step_finish = if config.terminate_before_budget {
            schedule.map(|(_, sf)| sf)
        } else {
            finish
        };
        let mut terminating = false;
        let mut budget_finished = false;

        let ok = loop {
            if let Some((terminate_at, _)) = schedule {
                if !terminating && reached(clock.now_us(), terminate_at) {
                    session.request_owner_terminate(&mut host, clock.now_us());
                    terminating = true;
                }
            }
            // SAFETY: `rx` and `tx` are owned by `self.resources`; a
            // `StopTimeout` halts the session with `StopUnconfirmed` and keeps
            // it in place until recovery.
            let control = unsafe {
                step_connection(
                    session,
                    &mut host,
                    radio,
                    clock,
                    &mut self.resources.rx,
                    &mut self.resources.tx,
                    step_finish,
                )
            };
            match control {
                Control::Continue => {
                    if let Some((deadline, mut until)) = host.extras().idle_until.take() {
                        if let Some((terminate_at, _)) = schedule {
                            if !terminating && reached(until, terminate_at) {
                                until = terminate_at;
                            }
                        }
                        idle.on_idle(host.soft_mut(), until, Some(deadline));
                    }
                }
                Control::Closed(_) | Control::Reset => break true,
                Control::Finish => {
                    if config.terminate_before_budget {
                        if !link::close_session(&mut host, radio, clock, &*session, 0x16) {
                            idle.on_event(PeripheralEvent::RadioFault);
                            break false;
                        }
                    } else {
                        // Budget ended without closing the Host-facing link.
                        budget_finished = true;
                    }
                    break true;
                }
                Control::StopTimeout => {
                    idle.on_event(PeripheralEvent::RadioFault);
                    break false;
                }
            }
        };

        if !ok {
            // Keep the session in place until `recover_quiescent` confirms
            // idle; it is then dropped and its close hooks are delivered.
            return ConnectionEnd::StopUnconfirmed;
        }
        if budget_finished {
            // Keep the session in place until `run` stops the radio and
            // confirms idle once.
            return ConnectionEnd::BudgetFinished;
        }
        // SAFETY: `session_ptr` was initialized by `init_session` and is no longer borrowed.
        unsafe { core::ptr::drop_in_place(session_ptr) };
        self.resources.state.session_live = false;
        idle.after_close(self.resources.soft_mut());
        ConnectionEnd::Closed
    }
}

/// How [`PeripheralRunner::run_connection`] left the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionEnd {
    /// The session is dropped and `IdleHook::after_close` has run (through
    /// `close_session` or a link-level Reset).
    Closed,
    /// The session budget ended without closing the Host link; the session
    /// stays live until `run` stops the radio and confirms idle.
    BudgetFinished,
    /// A radio stop could not be confirmed; the session stays live for
    /// [`PeripheralRunner::recover_quiescent`].
    StopUnconfirmed,
}

enum AdvStep {
    Continue,
    EndEvent,
    Connect(ConnectParams, u32),
    /// Channel setup failed before RX/TX DMA was armed; the radio stays idle.
    ChannelErr,
    /// A radio stop could not be confirmed.
    Fault,
}

/// Result of [`PeripheralRunner::advertise`] distinguishing an idle radio
/// from an unconfirmed stop.
enum AdvertiseOutcome {
    Done(PeripheralOutcome),
    ChannelErr,
    StopUnconfirmed,
    /// The session budget expired without closing the connection; `run` owns
    /// the final stop and session cleanup.
    BudgetFinished,
}

enum AdvRx {
    Packet(link::Received),
    None,
    Fault,
}

#[cfg_attr(highcode_adv, link_section = ".highcode")]
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn receive_adv<R, C, I, E>(
    radio: &mut R,
    clock: &C,
    host: &mut RunnerHost<'_, RunnerExtras<'_, E>>,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    until: u32,
    expires: u32,
    capture_timeout_us: u32,
    arm_times: &mut [u32; 2],
    channel: u8,
    idle: &mut I,
) -> AdvRx
where
    R: LinkRadio,
    C: InstantUs,
    I: IdleHook,
    E: LinkExtras,
{
    // SAFETY: `rx` is owned by `BleResources`. A miss after arm stops the engine.
    // A packet leaves a primed engine running; the caller stops it.
    let received = unsafe {
        link::receive_advertising(
            radio,
            clock,
            host,
            rx,
            until,
            expires,
            capture_timeout_us,
            arm_times,
        )
    };
    match received {
        RxResult::Packet(packet) if packet.len <= 40 => {
            if !packet.crc_ok {
                idle.on_event(PeripheralEvent::AdvRxCrcErr {
                    channel,
                    header: rx.0[0],
                    air_len: packet.air_len,
                    end_us: packet.end,
                });
            }
            AdvRx::Packet(packet)
        }
        RxResult::Packet(_) => {
            idle.on_event(PeripheralEvent::AdvRxIgnored);
            if !radio.stop(clock) {
                idle.on_event(PeripheralEvent::RadioFault);
                return AdvRx::Fault;
            }
            AdvRx::None
        }
        RxResult::Missed => AdvRx::None,
        RxResult::Stopped => {
            idle.on_event(PeripheralEvent::RadioFault);
            AdvRx::Fault
        }
    }
}

#[inline(never)]
unsafe fn init_session<A: AesFromKey>(
    session: *mut link::Session<A>,
    soft: &mut SoftRunner,
    params: ConnectParams,
    end: u32,
    began: u32,
    local_features: [u8; 8],
) {
    let mut enc_rsp_random = [0u8; 12];
    soft.fill_random(&mut enc_rsp_random);
    session.write(link::Session::new(
        params,
        soft.ll.adv.chsel,
        end,
        began,
        enc_rsp_random,
        local_features,
    ));
    if let Some((octets, time)) = soft.suggested_data_length_explicit() {
        (&mut *session).set_suggested_data_length(octets, time);
    }
}

#[inline(never)]
unsafe fn step_connection<E: LinkExtras, R: LinkRadio, C: InstantUs>(
    session: &mut link::Session<E::Aes>,
    host: &mut RunnerHost<'_, RunnerExtras<'_, E>>,
    radio: &mut R,
    clock: &C,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    budget_finish: Option<u32>,
) -> Control {
    match budget_finish {
        Some(finish) => unsafe { link::step_budget(session, host, radio, clock, rx, tx, finish) },
        None => {
            let horizon = clock.now_us().wrapping_add(u32::MAX / 4);
            unsafe { link::step(session, host, radio, clock, rx, tx, horizon) }
        }
    }
}

pub(super) struct RunnerExtras<'a, E: LinkExtras> {
    pub(super) inner: &'a mut E,
    pub(super) idle_until: &'a Cell<Option<(u32, u32)>>,
    pub(super) after_close_deferred: Option<&'a Cell<bool>>,
}

impl<E: LinkExtras> LinkExtras for RunnerExtras<'_, E> {
    type Aes = E::Aes;

    #[inline(always)]
    fn local_features(&self) -> [u8; 8] {
        self.inner.local_features()
    }
    #[inline(always)]
    fn allows_feature_request(&self) -> bool {
        self.inner.allows_feature_request()
    }
    #[inline(always)]
    fn stat_inc(&mut self, slot: usize) {
        self.inner.stat_inc(slot);
    }
    #[inline(always)]
    fn stat_put(&mut self, slot: usize, value: u32) {
        self.inner.stat_put(slot, value);
    }
    #[inline(always)]
    fn stat_get(&self, slot: usize) -> u32 {
        self.inner.stat_get(slot)
    }
    #[inline(always)]
    fn sec_inc(&mut self, slot: usize) {
        self.inner.sec_inc(slot);
    }
    #[inline(always)]
    fn sec_put(&mut self, slot: usize, value: u32) {
        self.inner.sec_put(slot, value);
    }
    #[inline(always)]
    fn trace(
        &mut self,
        now_us: u32,
        kind: u32,
        event: u16,
        channel: u8,
        header: u8,
        len: u8,
        a: u32,
        b: u32,
    ) {
        self.inner
            .trace(now_us, kind, event, channel, header, len, a, b);
    }
    #[inline(always)]
    fn diag_acl_raw(&mut self, llid: u8, payload: &[u8], ciphertext: bool) {
        self.inner.diag_acl_raw(llid, payload, ciphertext);
    }
    #[inline(always)]
    fn diag_acl_tx(&mut self, llid: u8, payload: &[u8]) {
        self.inner.diag_acl_tx(llid, payload);
    }
    #[inline(always)]
    fn diag_acl_acked(&mut self) {
        self.inner.diag_acl_acked();
    }
    #[inline(always)]
    fn diag_acl_plain(&mut self, llid: u8, payload: &[u8]) {
        self.inner.diag_acl_plain(llid, payload);
    }
    #[inline(always)]
    fn diag_control_opcode(&mut self, opcode: u8) {
        self.inner.diag_control_opcode(opcode);
    }
    #[inline(always)]
    fn note_bad_pdu(&mut self, header: u8, len: usize) {
        self.inner.note_bad_pdu(header, len);
    }
    #[inline(always)]
    fn note_rx_frame(&mut self, len: usize) {
        self.inner.note_rx_frame(len);
    }
    #[inline(always)]
    fn note_rx_oversize(&mut self) {
        self.inner.note_rx_oversize();
    }
    #[inline(always)]
    fn note_start_req_queued(&mut self) {
        self.inner.note_start_req_queued();
    }
    #[inline(always)]
    fn note_start_rsp_queued(&mut self) {
        self.inner.note_start_rsp_queued();
    }
    #[inline(always)]
    fn diag_skipped_event(&mut self) {
        self.inner.diag_skipped_event();
    }
    #[inline(always)]
    fn resolve_peer(&mut self, soft: &mut SoftRunner, info: &mut ConnectionInfo) {
        self.inner.resolve_peer(soft, info);
    }
    #[inline(always)]
    fn published_connection(&mut self, soft: &mut SoftRunner) {
        self.inner.published_connection(soft);
    }
    #[inline(always)]
    fn publish_x1(&mut self, snapshot: &X1Snapshot) {
        self.inner.publish_x1(snapshot);
    }
    #[inline(always)]
    fn idle_gap(&mut self, _soft: &mut SoftRunner, deadline: u32, until: u32) {
        self.idle_until.set(Some((deadline, until)));
    }
    #[inline(always)]
    fn after_close(&mut self, soft: &mut SoftRunner) {
        if let Some(flag) = self.after_close_deferred {
            flag.set(true);
        } else {
            self.inner.after_close(soft);
        }
    }
    #[inline(always)]
    fn on_disconnect_request(&mut self, reason: u8) {
        self.inner.on_disconnect_request(reason);
    }
    #[inline(always)]
    fn pre_iteration(&mut self) {
        self.inner.pre_iteration();
    }
}

#[cfg(test)]
mod tests {
    use core::future::poll_fn;
    use core::task::Poll;

    use super::*;
    use crate::hci::NoopExtras;
    use crate::rf::{Channel, Radio, RfCallback, RxState};
    use crate::{Error, Result};

    #[test]
    fn peripheral_forwards_acl_fragment_and_completion_diagnostics() {
        #[derive(Default)]
        struct Observer {
            starts: usize,
            continuations: usize,
            completions: usize,
        }
        impl LinkExtras for Observer {
            type Aes = crate::crypto::Aes128;

            fn diag_acl_tx(&mut self, llid: u8, payload: &[u8]) {
                match llid {
                    2 => self.starts += 1,
                    1 => self.continuations += 1,
                    _ => panic!("unexpected LLID"),
                }
                assert_eq!(payload, &[llid; 4]);
            }

            fn diag_acl_acked(&mut self) {
                self.completions += 1;
            }
        }
        let mut observer = Observer::default();
        let mut extras = RunnerExtras {
            inner: &mut observer,
            idle_until: &Cell::new(None),
            after_close_deferred: None,
        };
        for llid in [2, 1, 1] {
            extras.diag_acl_tx(llid, &[llid; 4]);
            extras.diag_acl_acked();
        }
        assert_eq!((observer.starts, observer.continuations), (1, 2));
        assert_eq!(observer.completions, 3);
    }

    struct FakeClock {
        now: Cell<u32>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self { now: Cell::new(0) }
        }
    }

    impl InstantUs for FakeClock {
        fn now_us(&self) -> u32 {
            let cur = self.now.get();
            self.now.set(cur.wrapping_add(1_000));
            cur
        }

        fn delay_us(&self, us: u32) {
            self.now.set(self.now.get().wrapping_add(us));
        }
    }

    /// Idle hook that only counts `after_close` notifications.
    struct HookIdle {
        closes: u32,
    }

    impl IdleHook for HookIdle {
        fn on_idle(&mut self, _soft: &mut SoftRunner, _until_us: u32, _deadline: Option<u32>) {}
        fn after_close(&mut self, _soft: &mut SoftRunner) {
            self.closes += 1;
        }
    }

    /// Extras that only count `after_close` notifications.
    #[derive(Default)]
    struct HookExtras {
        closes: u32,
    }

    impl LinkExtras for HookExtras {
        type Aes = crate::crypto::Aes128;
        fn after_close(&mut self, _soft: &mut SoftRunner) {
            self.closes += 1;
        }
    }

    fn test_connection_info() -> ConnectionInfo {
        ConnectionInfo {
            handle: 1,
            role: crate::ll::Role::Peripheral,
            peer_address_type: 0,
            peer_address: [1, 2, 3, 4, 5, 6],
            interval: 6,
            latency: 0,
            supervision_timeout: 400,
            master_clock_accuracy: 0,
            peer_rpa: None,
            local_rpa: None,
            peer_identity: None,
        }
    }

    fn test_connect_params() -> ConnectParams {
        ConnectParams::parse(
            &crate::ll::conn::tests::connect_pdu(),
            true,
            [0xc0; 6],
            true,
        )
        .unwrap()
    }

    struct FakeRadio {
        stop_ok: bool,
        channel_err: bool,
        stop_calls: u32,
        tx_calls: u32,
        ops: u32,
    }

    impl FakeRadio {
        fn new(stop_ok: bool) -> Self {
            Self {
                stop_ok,
                channel_err: false,
                stop_calls: 0,
                tx_calls: 0,
                ops: 0,
            }
        }
    }

    impl Radio for FakeRadio {
        fn init<T: InstantUs>(&mut self, _clock: &T) -> Result<()> {
            Ok(())
        }
        fn recalibrate<T: InstantUs>(&mut self, _clock: &T) -> Result<()> {
            Ok(())
        }
        fn shut(&mut self) {}
        fn set_channel(&mut self, _channel: Channel) -> Result<()> {
            self.ops += 1;
            if self.channel_err {
                Err(Error::InvalidState)
            } else {
                Ok(())
            }
        }
        fn channel(&self) -> Channel {
            37
        }
        fn set_aa_crc(&mut self, _access_address: u32, _crc_init: u32) {
            self.ops += 1;
        }
        fn set_phy(&mut self, _tx: PhyMode, _rx: PhyMode) {
            self.ops += 1;
        }
        fn set_whiten_disabled(&mut self, _disabled: bool) {}
        fn set_encrypt(&mut self, _enabled: bool) {}
        fn set_callback(&mut self, _cb: Option<RfCallback>) {}
        unsafe fn tx_basic<T: InstantUs>(
            &mut self,
            _clock: &T,
            _frame: &[u8],
            _timeout_half_us: u32,
            _start_cputime: Option<u32>,
        ) -> Result<()> {
            self.ops += 1;
            self.tx_calls += 1;
            Err(Error::Timeout)
        }
        unsafe fn rx_basic<T: InstantUs>(
            &mut self,
            _clock: &T,
            _rxbuf: &mut [u8],
            _window_half_us: u32,
        ) -> Result<()> {
            self.ops += 1;
            Err(Error::Timeout)
        }
        fn rssi(&self) -> i8 {
            -50
        }
        fn crc_ok(&self) -> bool {
            false
        }
    }

    impl LinkRadio for FakeRadio {
        fn clear_rx_status(&mut self) {}
        fn rx_state(&mut self) -> RxState {
            RxState::default()
        }
        fn note_capture(&mut self, _now_us: u32) {}
        fn stop<T: InstantUs>(&mut self, _clock: &T) -> bool {
            self.ops += 1;
            self.stop_calls += 1;
            self.stop_ok
        }
    }

    #[test]
    fn advertising_channel_responds_before_stop_and_stops_on_every_exit() {
        extern crate std;
        use crate::hci::transport::{self, Packet};
        use crate::ll::link::tests::{FakeClock, FakeRadio};
        use bt_hci::transport::PacketKind;
        use std::rc::Rc;
        let _guard = crate::hci::test_lock::lock();

        let scan = [
            0x83, 12, 1, 2, 3, 4, 5, 6, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0, 0xc0,
        ];
        let mut other = scan;
        other[8] ^= 1;
        let connect = crate::ll::conn::tests::connect_pdu();
        let mut oversized = [0; 41];
        oversized[1] = 39;
        for (frame, filtered, reply, connects) in [
            (&scan[..], false, true, false),
            (&scan, true, false, false),
            (&other, false, false, false),
            (&connect[..], false, false, true),
            (&oversized[..], false, false, false),
        ] {
            for stop_ok in [true, false] {
                transport::drain_channels_for_test();
                let mut slot = MaybeUninit::<BleResources>::uninit();
                let resources = BleResources::init_in_place(&mut slot);
                let (_controller, mut runner) = peripheral(resources);
                let soft = runner.soft_mut();
                if filtered {
                    soft.require_empty_scan_filter();
                    let params = [
                        6, 0x20, 15, 0xa0, 0, 0xa0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7, 1,
                    ];
                    transport::try_send_host_packet(
                        Packet::from_bytes(PacketKind::Cmd, &params).unwrap(),
                    )
                    .unwrap();
                    pollster::block_on(soft.serve_one());
                    assert!(!soft.scan_request_allowed([1, 2, 3, 4, 5, 6], false));
                    transport::drain_channels_for_test();
                }
                let adv = &mut soft.ll.adv;
                adv.own_addr = [0xc0; 6];
                adv.random_addr = true;
                adv.enabled = true;
                let adv = *adv;
                let adv_len = adv.build_adv_ind(&mut runner.resources.adv.0).unwrap();
                let rsp_len = adv.build_scan_rsp(&mut runner.resources.rsp.0).unwrap();
                let clock = FakeClock::new(100);
                let stops = Rc::new(Cell::new(0));
                let mut radio = FakeRadio::new(&clock, stops.clone());
                radio.set_primed(true);
                radio.set_stop_ok(stop_ok);
                radio.push(FakeRadio::frame(frame.to_vec()));
                let mut fut = core::pin::pin!(poll_fn(|_| Poll::<()>::Pending));
                let mut idle = FutureIdle {
                    future: fut.as_mut(),
                    clock: &clock,
                };
                let step = runner.advertise_on_channel(
                    &mut radio,
                    &clock,
                    &mut idle,
                    &mut NoopExtras::default(),
                    &PeripheralConfig::new([0; 8]),
                    adv_len,
                    rsp_len,
                    38,
                    None,
                );
                assert_eq!(stops.get(), 1);
                if reply {
                    let (channel, start, end, stopped) = radio.response.unwrap();
                    assert_eq!(
                        (channel, start, stopped),
                        (38, end + radio.response_lead_us(), 0)
                    );
                    assert_eq!(
                        radio.sent.last().unwrap(),
                        &runner.resources.rsp.0[..rsp_len]
                    );
                } else {
                    assert!(radio.response.is_none());
                    assert_eq!(radio.sent.len(), 1);
                }
                if !stop_ok {
                    assert!(matches!(step, AdvStep::Fault));
                } else if connects {
                    assert!(matches!(step, AdvStep::Connect(_, _)));
                } else {
                    assert!(matches!(step, AdvStep::Continue));
                }
            }
        }
    }

    #[test]
    fn ble_resources_init_in_place_and_budgeted_run() {
        let _guard = crate::hci::test_lock::lock();
        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let clock = FakeClock::new();
        let mut radio = FakeRadio::new(true);
        let mut fut = core::pin::pin!(poll_fn(|_| Poll::<()>::Pending));
        let mut idle = FutureIdle {
            future: fut.as_mut(),
            clock: &clock,
        };
        let mut extras = NoopExtras::default();
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8]).with_duration_us(10_000),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::BudgetElapsed);
        assert!(radio.stop_calls >= 1);
    }

    #[test]
    fn peripheral_runner_reports_radio_fault_when_stop_fails() {
        let _guard = crate::hci::test_lock::lock();
        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let clock = FakeClock::new();
        let mut radio = FakeRadio::new(false);
        let mut fut = core::pin::pin!(poll_fn(|_| Poll::<()>::Pending));
        let mut idle = FutureIdle {
            future: fut.as_mut(),
            clock: &clock,
        };
        let mut extras = NoopExtras::default();
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8]).with_duration_us(10_000),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::RadioFault);
        assert!(runner.is_faulted());
    }

    #[test]
    fn unconfirmed_stop_blocks_peripheral_reentry_and_recovers() {
        extern crate std;
        use crate::hci::transport::{self, PacketKind};
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();
        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let clock = FakeClock::new();
        let mut radio = FakeRadio::new(false);
        let soft = runner.soft_mut();
        soft.ll.adv.enabled = true;
        soft.ll.adv.channel_map = 7;
        assert!(soft.ll.adv.set_adv_data(3, &[2, 1, 1]));
        assert!(soft.ll.adv.set_scan_rsp(3, &[2, 1, 7]));
        let mut fut = core::pin::pin!(poll_fn(|_| Poll::<()>::Pending));
        let mut idle = FutureIdle {
            future: fut.as_mut(),
            clock: &clock,
        };
        let mut extras = NoopExtras::default();
        let cfg = PeripheralConfig::new([0; 8]).with_duration_us(100_000);

        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        let outcome = unsafe { runner.run(&mut radio, &clock, &mut idle, &mut extras, cfg) };
        assert_eq!(outcome, PeripheralOutcome::RadioFault);
        assert!(runner.is_faulted());
        assert_eq!(radio.tx_calls, 1);
        assert_eq!(radio.stop_calls, 1);
        let adv_snapshot = runner.resources.adv.0;
        let rsp_snapshot = runner.resources.rsp.0;
        let ops_snapshot = radio.ops;
        assert_eq!(adv_snapshot[10], 1);

        // HCI Reset is refused with Hardware Failure while idle is unconfirmed.
        let pkt = transport::command_packet(0x0c03, &[]).unwrap();
        transport::try_send_host_packet(pkt).unwrap();
        let _ = runner.soft_mut().pump_once();
        let mut reset_status = None;
        while let Some(pkt) = transport::try_receive_controller_packet() {
            let b = pkt.payload();
            if pkt.kind == PacketKind::Event && b[0] == 0x0e && b[3] == 0x03 && b[4] == 0x0c {
                reset_status = Some(b[5]);
            }
        }
        assert_eq!(reset_status, Some(0x03));

        // Re-entering `run` while faulted must not touch the radio or rebuild
        // either advertising buffer.
        assert!(runner.soft_mut().ll.adv.set_adv_data(3, &[2, 1, 2]));
        assert!(runner.soft_mut().ll.adv.set_scan_rsp(3, &[2, 1, 8]));
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        let outcome = unsafe { runner.run(&mut radio, &clock, &mut idle, &mut extras, cfg) };
        assert_eq!(outcome, PeripheralOutcome::RadioFault);
        assert!(runner.is_faulted());
        assert_eq!(radio.ops, ops_snapshot);
        assert_eq!(radio.tx_calls, 1);
        assert_eq!(radio.stop_calls, 1);
        assert_eq!(runner.resources.adv.0, adv_snapshot);
        assert_eq!(runner.resources.rsp.0, rsp_snapshot);

        // Recovery keeps refusing until `stop` confirms idle.
        assert!(!unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert!(runner.is_faulted());
        assert_eq!(runner.resources.adv.0, adv_snapshot);

        radio.stop_ok = true;
        assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert!(!runner.is_faulted());

        // Once recovered, the runner rearms and rebuilds the frames.
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8]).with_duration_us(10_000),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::BudgetElapsed);
        assert!(radio.tx_calls >= 2);
        assert_eq!(runner.resources.adv.0[10], 2);
        assert_eq!(runner.resources.rsp.0[10], 8);
    }

    #[test]
    fn recovery_retires_interrupted_link_and_runs_after_close() {
        extern crate std;
        use crate::hci::transport::{self, PacketKind};

        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();

        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let clock = FakeClock::new();
        let mut radio = FakeRadio::new(false);
        let mut idle = HookIdle { closes: 0 };
        let mut extras = HookExtras::default();
        runner
            .soft_mut()
            .bridge_slot_mut(0)
            .connected(test_connection_info())
            .unwrap();
        let soft = runner.soft_mut();
        soft.ll.adv.enabled = true;
        soft.ll.adv.channel_map = 7;
        assert!(soft.ll.adv.set_adv_data(3, &[2, 1, 1]));

        let cfg = PeripheralConfig::new([0; 8]).with_duration_us(100_000);
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        assert_eq!(
            unsafe { runner.run(&mut radio, &clock, &mut idle, &mut extras, cfg) },
            PeripheralOutcome::RadioFault
        );
        assert!(runner.is_faulted());
        assert!(runner.soft().bridge_slot(0).is_connected());

        // The live link stays until quiescence is confirmed.
        assert!(!unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert!(runner.soft().bridge_slot(0).is_connected());

        radio.stop_ok = true;
        assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert!(!runner.is_faulted());
        assert!(!runner.soft().bridge_slot(0).is_connected());
        assert_eq!((idle.closes, extras.closes), (0, 0));

        // Retiring the link queues Disconnection Complete (0x1f).
        let mut reasons = std::vec::Vec::new();
        for _ in 0..8 {
            let _ = runner.soft_mut().pump_once();
            while let Some(pkt) = transport::try_receive_controller_packet() {
                let b = pkt.payload();
                if pkt.kind == PacketKind::Event && b[0] == 0x05 {
                    reasons.push(b[5]);
                }
            }
        }
        assert_eq!(reasons, std::vec![0x1f]);

        // The next run delivers the deferred after_close hooks once.
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8]).with_duration_us(10_000),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::BudgetElapsed);
        assert_eq!((idle.closes, extras.closes), (1, 1));
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8]).with_duration_us(10_000),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::BudgetElapsed);
        assert_eq!((idle.closes, extras.closes), (1, 1));
    }

    #[test]
    fn unpublished_session_fault_keeps_close_hooks_on_recovery() {
        extern crate std;
        use crate::hci::transport::{self, PacketKind};
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();
        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let clock = FakeClock::new();
        let mut radio = FakeRadio::new(false);
        let mut idle = HookIdle { closes: 0 };
        let mut extras = HookExtras::default();
        let began = clock.now_us();
        // SAFETY: the session slot is uninitialized and no previous session
        // is live; `init_session` writes a fresh session in place.
        unsafe {
            init_session(
                runner.resources.session.as_mut_ptr(),
                runner.soft_mut(),
                test_connect_params(),
                began.wrapping_add(624),
                began,
                [0; 8],
            );
        }
        runner.resources.state.session_live = true;
        let soft = runner.soft_mut();
        soft.ll.adv.enabled = true;
        soft.ll.adv.channel_map = 7;
        assert!(soft.ll.adv.set_adv_data(3, &[2, 1, 1]));

        let cfg = PeripheralConfig::new([0; 8]).with_duration_us(100_000);
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        assert_eq!(
            unsafe { runner.run(&mut radio, &clock, &mut idle, &mut extras, cfg) },
            PeripheralOutcome::RadioFault
        );
        assert!(runner.is_faulted());
        assert!(runner.resources.state.session_live);
        assert!(!runner.soft().bridge_slot(0).is_connected());
        assert_eq!((idle.closes, extras.closes), (0, 0));

        // A Reset during the faulted window fails 0x03 and leaves the
        // deferred hooks owed.
        let pkt = transport::command_packet(0x0c03, &[]).unwrap();
        transport::try_send_host_packet(pkt).unwrap();
        let _ = runner.soft_mut().pump_once();
        let mut reset_status = None;
        while let Some(pkt) = transport::try_receive_controller_packet() {
            let b = pkt.payload();
            if pkt.kind == PacketKind::Event && b[0] == 0x0e && b[3] == 0x03 && b[4] == 0x0c {
                reset_status = Some(b[5]);
            }
        }
        assert_eq!(reset_status, Some(0x03));

        // The session stays live until idle is confirmed.
        assert!(!unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert!(runner.resources.state.session_live);
        assert_eq!((idle.closes, extras.closes), (0, 0));

        radio.stop_ok = true;
        assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert!(!runner.is_faulted());
        assert!(!runner.resources.state.session_live);
        assert!(!runner.soft().bridge_slot(0).is_connected());
        assert_eq!((idle.closes, extras.closes), (0, 0));

        // Both close hooks are delivered once on the next run.
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8]).with_duration_us(10_000),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::BudgetElapsed);
        assert_eq!((idle.closes, extras.closes), (1, 1));

        // The link was never published, so no Host Disconnection Complete
        // (0x05) was ever queued.
        let _ = runner.soft_mut().pump_once();
        while let Some(pkt) = transport::try_receive_controller_packet() {
            let b = pkt.payload();
            assert!(!(pkt.kind == PacketKind::Event && b[0] == 0x05));
        }
    }

    #[test]
    fn budget_finished_unpublished_session_fault_delivers_hooks_on_recovery() {
        extern crate std;
        use crate::hci::transport;
        use crate::ll::link::tests::{FakeClock as LinkClock, FakeRadio as LinkRadio};
        use std::rc::Rc;

        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();
        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let clock = LinkClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = LinkRadio::new(&clock, stops.clone());
        let soft = runner.soft_mut();
        soft.ll.adv.own_addr = [0xc0; 6];
        soft.ll.adv.random_addr = true;
        soft.ll.adv.enabled = true;
        soft.ll.adv.channel_map = 7;
        assert!(soft.ll.adv.set_adv_data(3, &[2, 1, 1]));
        assert!(soft.ll.adv.set_scan_rsp(3, &[2, 1, 7]));
        radio.push(LinkRadio::frame(
            crate::ll::conn::tests::connect_pdu().to_vec(),
        ));

        let mut idle = HookIdle { closes: 0 };
        let mut extras = HookExtras::default();
        // (1) advertising RX finish, (2) CONNECT_IND stop, (3) the final
        // budget stop fails; recovery's stop then succeeds by default.
        radio.push_stop_result(true);
        radio.push_stop_result(true);
        radio.push_stop_result(false);
        // The budget expires after CONNECT_IND is parsed (~328 us) but
        // before `step_budget` can start the first data event (~331 us).
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8])
                    .with_duration_us(328)
                    .with_terminate_before_budget(false),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::RadioFault);
        assert!(runner.is_faulted());
        assert!(runner.resources.state.session_live);
        assert!(!runner.soft().bridge_slot(0).is_connected());
        assert_eq!(stops.get(), 3);
        assert_eq!((idle.closes, extras.closes), (0, 0));

        // Recovery retires the unpublished session and delivers both hooks
        // exactly once on the next run.
        assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert!(!runner.is_faulted());
        assert!(!runner.resources.state.session_live);
        assert_eq!((idle.closes, extras.closes), (0, 0));

        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8]).with_duration_us(10_000),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::BudgetElapsed);
        assert_eq!((idle.closes, extras.closes), (1, 1));

        let _ = runner.soft_mut().pump_once();
        while let Some(pkt) = transport::try_receive_controller_packet() {
            let b = pkt.payload();
            assert!(
                !(pkt.kind == crate::hci::transport::PacketKind::Event && b[0] == 0x05),
                "unpublished session must not queue Disconnection Complete"
            );
        }
    }

    #[test]
    fn budget_finished_session_stops_radio_once() {
        extern crate std;
        use crate::ll::link::tests::{FakeClock as LinkClock, FakeRadio as LinkRadio};
        use std::rc::Rc;

        let _guard = crate::hci::test_lock::lock();
        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let clock = LinkClock::new(0);
        let stops = Rc::new(Cell::new(0));
        let mut radio = LinkRadio::new(&clock, stops.clone());
        let soft = runner.soft_mut();
        soft.ll.adv.own_addr = [0xc0; 6];
        soft.ll.adv.random_addr = true;
        soft.ll.adv.enabled = true;
        soft.ll.adv.channel_map = 7;
        assert!(soft.ll.adv.set_adv_data(3, &[2, 1, 1]));
        assert!(soft.ll.adv.set_scan_rsp(3, &[2, 1, 7]));
        radio.push(LinkRadio::frame(
            crate::ll::conn::tests::connect_pdu().to_vec(),
        ));

        let mut idle = HookIdle { closes: 0 };
        let mut extras = HookExtras::default();
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8])
                    .with_duration_us(328)
                    .with_terminate_before_budget(false),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::BudgetElapsed);
        assert!(!runner.is_faulted());
        assert!(!runner.resources.state.session_live);
        // RX finish, CONNECT_IND stop, and one single final budget stop.
        assert_eq!(stops.get(), 3);
        assert_eq!((idle.closes, extras.closes), (1, 0));
    }

    #[test]
    fn idle_reset_supersedes_retired_link_close_hooks() {
        extern crate std;
        use crate::hci::transport::{self, PacketKind};
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();
        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let clock = FakeClock::new();
        let mut radio = FakeRadio::new(false);
        let mut idle = HookIdle { closes: 0 };
        let mut extras = HookExtras::default();
        runner
            .soft_mut()
            .bridge_slot_mut(0)
            .connected(test_connection_info())
            .unwrap();
        let soft = runner.soft_mut();
        soft.ll.adv.enabled = true;
        soft.ll.adv.channel_map = 7;
        assert!(soft.ll.adv.set_adv_data(3, &[2, 1, 1]));

        // Fault while connected, recover: the retired link owes its close
        // hooks on the next run.
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut idle,
                    &mut extras,
                    PeripheralConfig::new([0; 8]).with_duration_us(100_000),
                )
            },
            PeripheralOutcome::RadioFault
        );
        radio.stop_ok = true;
        assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert_eq!((idle.closes, extras.closes), (0, 0));

        // No active RF role: HCI Reset completes synchronously and supersedes
        // the retired link's deferred hooks.
        runner.soft_mut().ll.adv.enabled = false;
        let generation = runner.soft().reset_generation();
        let pkt = transport::command_packet(0x0c03, &[]).unwrap();
        transport::try_send_host_packet(pkt).unwrap();
        let _ = runner.soft_mut().pump_once();
        let _ = runner.soft_mut().pump_once();
        assert_eq!(runner.soft().reset_generation(), generation.wrapping_add(1));
        let mut statuses = std::vec::Vec::new();
        while let Some(pkt) = transport::try_receive_controller_packet() {
            let b = pkt.payload();
            if pkt.kind == PacketKind::Event && b[0] == 0x0e && b[3] == 0x03 && b[4] == 0x0c {
                statuses.push(b[5]);
            }
        }
        assert_eq!(statuses, std::vec![0x00]);

        for _ in 0..2 {
            // SAFETY: FakeRadio never touches memory after `stop`; buffers
            // outlive the call.
            let outcome = unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut idle,
                    &mut extras,
                    PeripheralConfig::new([0; 8]).with_duration_us(10_000),
                )
            };
            assert_eq!(outcome, PeripheralOutcome::BudgetElapsed);
        }
        assert_eq!((idle.closes, extras.closes), (0, 0));
    }

    #[test]
    fn rf_confirmed_reset_supersedes_retired_link_close_hooks() {
        extern crate std;
        use crate::hci::transport::{self, PacketKind};
        let _guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();
        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let clock = FakeClock::new();
        let mut radio = FakeRadio::new(false);
        let mut idle = HookIdle { closes: 0 };
        let mut extras = HookExtras::default();
        runner
            .soft_mut()
            .bridge_slot_mut(0)
            .connected(test_connection_info())
            .unwrap();
        let soft = runner.soft_mut();
        soft.ll.adv.enabled = true;
        soft.ll.adv.channel_map = 7;
        assert!(soft.ll.adv.set_adv_data(3, &[2, 1, 1]));
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        assert_eq!(
            unsafe {
                runner.run(
                    &mut radio,
                    &clock,
                    &mut idle,
                    &mut extras,
                    PeripheralConfig::new([0; 8]).with_duration_us(100_000),
                )
            },
            PeripheralOutcome::RadioFault
        );
        radio.stop_ok = true;
        assert!(unsafe { runner.recover_quiescent(&mut radio, &clock) });
        assert_eq!((idle.closes, extras.closes), (0, 0));

        // Advertising is still enabled, so the queued Reset needs RF
        // confirmation; the runner completes it before rearming anything.
        let pkt = transport::command_packet(0x0c03, &[]).unwrap();
        transport::try_send_host_packet(pkt).unwrap();
        let _ = runner.soft_mut().pump_once();
        assert!(runner.soft().reset_pending());
        let generation = runner.soft().reset_generation();
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8]).with_duration_us(10_000),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::BudgetElapsed);
        assert_eq!(runner.soft().reset_generation(), generation.wrapping_add(1));
        assert!(!runner.soft().reset_pending());
        let mut statuses = std::vec::Vec::new();
        while let Some(pkt) = transport::try_receive_controller_packet() {
            let b = pkt.payload();
            if pkt.kind == PacketKind::Event && b[0] == 0x0e && b[3] == 0x03 && b[4] == 0x0c {
                statuses.push(b[5]);
            }
        }
        assert_eq!(statuses, std::vec![0x00]);
        assert_eq!((idle.closes, extras.closes), (0, 0));

        // The superseded hooks never replay on a later run.
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        let outcome = unsafe {
            runner.run(
                &mut radio,
                &clock,
                &mut idle,
                &mut extras,
                PeripheralConfig::new([0; 8]).with_duration_us(10_000),
            )
        };
        assert_eq!(outcome, PeripheralOutcome::BudgetElapsed);
        assert_eq!((idle.closes, extras.closes), (0, 0));
    }

    #[test]
    fn channel_setup_failure_does_not_latch_unconfirmed_stop() {
        let _guard = crate::hci::test_lock::lock();
        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let (_controller, mut runner) = peripheral(resources);
        let clock = FakeClock::new();
        let mut radio = FakeRadio::new(false);
        radio.channel_err = true;
        let soft = runner.soft_mut();
        soft.ll.adv.enabled = true;
        soft.ll.adv.channel_map = 7;
        assert!(soft.ll.adv.set_adv_data(3, &[2, 1, 1]));
        let mut fut = core::pin::pin!(poll_fn(|_| Poll::<()>::Pending));
        let mut idle = FutureIdle {
            future: fut.as_mut(),
            clock: &clock,
        };
        let mut extras = NoopExtras::default();
        let cfg = PeripheralConfig::new([0; 8]).with_duration_us(100_000);

        // Channel setup failed before any DMA was armed: RadioFault without a
        // unconfirmed stop latch.
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        assert_eq!(
            unsafe { runner.run(&mut radio, &clock, &mut idle, &mut extras, cfg) },
            PeripheralOutcome::RadioFault
        );
        assert!(!runner.is_faulted());
        assert_eq!((radio.tx_calls, radio.stop_calls), (0, 0));

        // Once the channel sets up, a failed TX stop latches as usual.
        radio.channel_err = false;
        // SAFETY: FakeRadio never touches memory after `stop`; buffers
        // outlive the call.
        assert_eq!(
            unsafe { runner.run(&mut radio, &clock, &mut idle, &mut extras, cfg) },
            PeripheralOutcome::RadioFault
        );
        assert!(runner.is_faulted());
        assert_eq!((radio.tx_calls, radio.stop_calls), (1, 1));
    }

    #[test]
    fn pump_and_poll_stops_at_guard_and_max_polls() {
        let _guard = crate::hci::test_lock::lock();
        let mut slot = MaybeUninit::<BleResources>::uninit();
        let resources = BleResources::init_in_place(&mut slot);
        let clock = FakeClock::new();
        let mut polls = 0usize;
        let mut fut = core::pin::pin!(poll_fn(|_| {
            polls += 1;
            if polls >= 2 {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }));
        let completed = pump_and_poll(resources.soft_mut(), fut.as_mut(), &clock, 20_000, 2_000, 4);
        assert!(completed);
        assert_eq!(polls, 4);
    }

    #[test]
    fn earlier_picks_earliest_across_wrap() {
        assert_eq!(earlier(10, 20), 10);
        assert_eq!(earlier(20, 10), 10);
        assert_eq!(earlier(u32::MAX - 5, 5), u32::MAX - 5);
        assert_eq!(earlier(5, u32::MAX - 5), u32::MAX - 5);
    }

    #[test]
    fn peripheral_config_builders_set_parity_options() {
        let cfg = PeripheralConfig::new([1; 8])
            .with_duration_us(50_000)
            .with_terminate_before_budget(false)
            .with_adv_jitter_us(0)
            .with_disabled_idle_us(3_000);
        assert_eq!(cfg.local_features, [1; 8]);
        assert_eq!(cfg.duration_us, Some(50_000));
        assert!(!cfg.terminate_before_budget);
        assert_eq!(cfg.adv_jitter_us, 0);
        assert_eq!(cfg.disabled_idle_us, 3_000);
    }
}
