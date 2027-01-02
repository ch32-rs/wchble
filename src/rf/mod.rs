//! L0 radio HAL — MMIO, init/cal, basic TX/RX, ISR hooks.
//!
//! Chip-specific bases and DevInit tables live under [`family`].

pub mod analog;
pub mod family;
pub mod isr;
pub mod regs;
pub mod timing;
pub mod txrx;

use crate::time::InstantUs;
use crate::{Error, Result};

/// BLE channel index 0..=39.
pub type Channel = u8;

/// Radio completion / progress events delivered by the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum RfEvent {
    TxDone,
    RxStart,
    RxDone,
    RxTimeout,
    HwErr,
}

/// Callback invoked by the backend's ISR or polling path.
pub type RfCallback = fn(RfEvent, u32);

/// PHY mode indices aligned with NimBLE `ble_phy.h` / `wch_rf_phy_mode_set`.
///
/// Discriminants matter: RFCTRL bit mapping keys off these values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[repr(u8)]
pub enum PhyMode {
    /// LE Coded S=2 (500 kbps). NimBLE `BLE_PHY_MODE_CODED_500KBPS`.
    RateCodedS2 = 0,
    /// LE 1M.
    Rate1m = 1,
    /// LE 2M.
    Rate2m = 2,
    /// LE Coded S=8 (125 kbps). NimBLE `BLE_PHY_MODE_CODED_125KBPS`.
    RateCodedS8 = 3,
}

/// Chip-agnostic radio surface. Implementations are selected by chip features.
pub trait Radio {
    /// Bring up BB/LLE/RFEND and run initial calibration.
    fn init<T: InstantUs>(&mut self, clock: &T) -> Result<()>;

    /// Periodic RF calibration when the engine is idle.
    fn recalibrate<T: InstantUs>(&mut self, clock: &T) -> Result<()>;

    /// Force radio idle / shutdown envelope.
    fn shut(&mut self);

    fn set_channel(&mut self, channel: Channel) -> Result<()>;
    fn channel(&self) -> Channel;

    fn set_aa_crc(&mut self, access_address: u32, crc_init: u32);
    fn set_phy(&mut self, tx: PhyMode, rx: PhyMode);
    fn set_whiten_disabled(&mut self, disabled: bool);
    fn set_encrypt(&mut self, enabled: bool);

    fn set_callback(&mut self, cb: Option<RfCallback>);

    /// Blocking/basic TX; `start_cputime` is an optional absolute µs deadline base.
    ///
    /// # Safety
    ///
    /// The LLE DMAs `frame` while the transmission is in flight, so the
    /// caller must keep it valid and unmodified until the DMA has ended.
    ///
    /// - `Ok`: the DMA has completed; the borrow may end.
    /// - `Err(Late)`: no transmission started; no DMA is in flight, but
    ///   `TXBUFPTR` may still name `frame` until the next call.
    /// - `Err(InvalidState | Unsupported)`: this frame was rejected before TX.
    /// - `Err(Timeout | Busy)`: a transmission may have started and the LLE
    ///   may still be reading `frame` (or a TX bounce inside the radio); keep
    ///   both at the same address until `stop` confirms idle, and do not
    ///   reuse, move or drop the radio otherwise.
    unsafe fn tx_basic<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        timeout_half_us: u32,
        start_cputime: Option<u32>,
    ) -> Result<()>;

    /// Arm RX for `window_half_us`; completion via the callback or a poll hook.
    ///
    /// # Safety
    ///
    /// The backend DMAs through `rxbuf` after this call returns. The caller
    /// must keep `rxbuf` valid and exclusively owned until the window completes
    /// (the ISR, or a poll-driven backend's poll hook, observes
    /// `RX_DONE`/`CLEAR_ARM`) or the engine has been shut down. Keep the radio
    /// at the same address while the engine can access its DMA storage.
    /// If the engine remains active after RX, keep both the radio and its
    /// buffers in place until idle is confirmed or the device resets.
    ///
    /// Re-arming while a window is still armed is allowed only while the old
    /// buffer is still live: the implementation force-stops the old window,
    /// waits for the LLE to report idle, and only then points `RXBUFPTR` at
    /// the new buffer. If the engine does not idle within the bound it
    /// returns `Err(Busy)` without touching `RXBUFPTR`, so the old buffer's
    /// obligation is unchanged.
    ///
    /// Re-arm only from thread context, or from an ISR that cannot preempt the
    /// BLE interrupt. Masking cannot terminate an ISR that is already running;
    /// a higher-priority ISR that re-arms here can have the old BLE ISR resume
    /// and publish into the new window.
    ///
    /// On `Err(Busy)` the old buffer's ownership obligation is unchanged.
    /// Implementations that mask interrupt lines while arming (CH573) return
    /// with them still masked — the next successful arm re-enables them.
    unsafe fn rx_basic<T: InstantUs>(
        &mut self,
        clock: &T,
        rxbuf: &mut [u8],
        window_half_us: u32,
    ) -> Result<()>;

    fn rssi(&self) -> i8;
    fn crc_ok(&self) -> bool;
}

/// Receive state a connection-event loop polls between RX arming and capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RxState {
    /// LLE reports RX done or a cleared arm.
    pub done: bool,
    /// BB reports no CRC error for the completed packet.
    pub crc_ok: bool,
    /// A clock capture was latched for this window.
    pub captured: bool,
}

/// Hardware observation for a response. Neither variant implies peer ACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response {
    Completed,
    Unconfirmed,
}

/// Raw receive progress and bounded stop confirmation for the shared link
/// loop. [`Radio`] only arms a window; the loop also needs these primitives so
/// it can run against a fake backend as well as the CH58x/CH59x hardware.
pub trait LinkRadio: Radio {
    // Optional first-window instrumentation. Normal builds have no hooks or
    // diagnostic overhead; the backend owns register access and storage.
    #[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
    fn diag_begin_snapshot(&mut self, _first: bool) {}
    #[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
    fn diag_end_snapshot(&mut self) {}
    #[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
    fn diag_snapshot(&mut self, _second: bool) {}
    #[cfg(all(feature = "ch573-poll-gap", target_arch = "riscv32"))]
    fn diag_snapshot_active(&mut self) -> bool {
        false
    }
    #[cfg(all(feature = "ch573-poll-gap", target_arch = "riscv32"))]
    fn diag_raw_ticks(&mut self) -> u32 {
        0
    }
    #[cfg(all(feature = "ch573-poll-gap", target_arch = "riscv32"))]
    fn diag_save_poll_gap(&mut self, _max_gap: u32, _samples: u32) {}

    /// Clear the BB receive status latch before arming a window.
    fn clear_rx_status(&mut self);
    /// Current receive state for the polling loop.
    fn rx_state(&mut self) -> RxState;
    /// Latch the capture instant and reload the window (once per window).
    fn note_capture(&mut self, now_us: u32);
    /// µs the backend's RX-done flag lags the true on-air end for a frame with
    /// `air_len` payload octets; the response deadline is pulled earlier by it.
    fn rx_done_lag_us(&self, _air_len: u8) -> u32 {
        0
    }
    /// Shut the engine down and wait, bounded, until it reports idle.
    /// `false` means the engine did not confirm idle; `true` must mean it can
    /// no longer read TX or write RX storage.
    fn stop<T: InstantUs>(&mut self, clock: &T) -> bool;

    /// Microseconds added to the RX end before a software response start.
    /// A backend whose LLE sends at T_IFS returns 0.
    fn response_lead_us(&self) -> u32 {
        120
    }

    /// Finalize reception so the RX buffer can be read. With
    /// `for_response`, the backend may keep the engine active for an immediate
    /// response. With `false`, success requires confirmed idle.
    /// The caller must park if idle is required and cannot be confirmed.
    fn finish_rx<T: InstantUs>(&mut self, clock: &T, _for_response: bool) -> bool {
        self.stop(clock)
    }

    /// Attempt the response to the RX that just finished, starting at `start`.
    /// `Completed` means the backend observed TX completion for this frame.
    /// `Unconfirmed` means the backend submitted this frame and may have
    /// transmitted it, but did not observe completion. In the default
    /// scheduled TX path, a `Timeout` can occur before or after submission,
    /// depending on the backend. `Busy` alone does not establish whether this
    /// frame was submitted. A backend that knows it was submitted reports
    /// `Unconfirmed` instead.
    ///
    /// # Safety
    /// After any outcome, call `stop` before reusing the radio or the DMA
    /// buffers. Keep the radio and RX/TX storage valid and at the same
    /// addresses until `stop` confirms idle or the device resets. Do not
    /// modify the TX buffer while DMA may still be reading it.
    unsafe fn respond<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        start: u32,
    ) -> Result<Response> {
        // SAFETY: forwarded from the caller.
        unsafe { self.tx_basic(clock, frame, 0, Some(start)) }.map(|()| Response::Completed)
    }
    /// Whether [`Self::respond_connect_ind`] requires the RX engine to remain
    /// running after advertising reception (hardware T_IFS initiation, e.g.
    /// CH585 `initiate_tx`).
    fn keep_rx_for_initiate(&self) -> bool {
        false
    }

    /// Worst-case microseconds from `rx_end_us` through [`Self::respond_connect_ind`]
    /// (including response lead / `T_IFS`, completion-wait timeout, and any
    /// unconfirmed airtime wait) and the caller's trailing [`Self::stop`].
    ///
    /// Runners reserve at least this duration after an initiating scan window so
    /// a slow or timed-out `CONNECT_IND` cannot overrun a surviving link's
    /// preparation point or a finite run's budget. The 1,000 µs default covers
    /// CH592, CH583, and CH585; backends with longer completion or DMA-drain
    /// waits (e.g. CH32V208, CH573) override this method.
    fn connect_ind_exit_us(&self) -> u32 {
        1_000
    }

    /// Transmit `CONNECT_IND` in response to a connectable advertising PDU
    /// ending at `rx_end_us`.
    ///
    /// Defaults to [`Self::respond`] scheduled at
    /// `rx_end_us + self.response_lead_us()`, mapping a post-submission
    /// [`Error::Timeout`] to [`Response::Unconfirmed`] so callers consume the
    /// pending connection request once instead of retrying with another peer.
    /// Backends whose LLE starts `CONNECT_IND` at hardware T_IFS from an active
    /// RX window (or whose [`Self::respond`] uses a longer completion guard)
    /// override this alongside [`Self::keep_rx_for_initiate`] /
    /// [`Self::connect_ind_exit_us`].
    ///
    /// # Safety
    /// Same DMA lifetime and `stop` obligations as [`Self::respond`].
    unsafe fn respond_connect_ind<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        rx_end_us: u32,
    ) -> Result<Response> {
        let start = rx_end_us.wrapping_add(self.response_lead_us());
        // SAFETY: forwarded from the caller.
        match unsafe { self.respond(clock, frame, start) } {
            Ok(resp) => Ok(resp),
            Err(Error::Timeout) => Ok(Response::Unconfirmed),
            Err(err) => Err(err),
        }
    }
}

/// Placeholder backend when no chip feature is selected.
#[derive(Debug, Default)]
pub struct UnselectedRadio;

impl Radio for UnselectedRadio {
    fn init<T: InstantUs>(&mut self, _clock: &T) -> Result<()> {
        Err(Error::Unsupported)
    }

    fn recalibrate<T: InstantUs>(&mut self, _clock: &T) -> Result<()> {
        Err(Error::Unsupported)
    }

    fn shut(&mut self) {}

    fn set_channel(&mut self, _channel: Channel) -> Result<()> {
        Err(Error::Unsupported)
    }

    fn channel(&self) -> Channel {
        0xff
    }

    fn set_aa_crc(&mut self, _access_address: u32, _crc_init: u32) {}
    fn set_phy(&mut self, _tx: PhyMode, _rx: PhyMode) {}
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
        Err(Error::Unsupported)
    }

    unsafe fn rx_basic<T: InstantUs>(
        &mut self,
        _clock: &T,
        _rxbuf: &mut [u8],
        _window_half_us: u32,
    ) -> Result<()> {
        Err(Error::Unsupported)
    }

    fn rssi(&self) -> i8 {
        0
    }

    fn crc_ok(&self) -> bool {
        false
    }
}

/// Active radio type for the enabled chip feature.
///
/// Exactly one chip feature may be enabled (`lib.rs` rejects combinations), so
/// each alias is gated on its own feature and a single fallback covers "none".
#[cfg(feature = "ch32v208")]
pub type Backend = family::ch32v208::Ch32v208Radio;

#[cfg(feature = "ch572")]
pub type Backend = family::ch572::Ch572Radio;

#[cfg(feature = "ch573")]
pub type Backend = family::ch573::Ch573Radio;

#[cfg(feature = "ch583")]
pub type Backend = family::ch583::Ch583Radio;

#[cfg(feature = "ch585")]
pub type Backend = family::ch585::Ch585Radio;

#[cfg(feature = "ch592")]
pub type Backend = family::ch592::Ch592Radio;

#[cfg(feature = "ch595")]
pub type Backend = family::ch595::Ch595Radio;

#[cfg(not(any(
    feature = "ch32v208",
    feature = "ch572",
    feature = "ch573",
    feature = "ch583",
    feature = "ch585",
    feature = "ch592",
    feature = "ch595",
)))]
pub type Backend = UnselectedRadio;

/// Construct the feature-selected radio backend when it implements [`Default`].
///
/// CH32V208 / CH582/583 / CH585 / CH592 / CH573 need a DMA RX scratch — use [`new_radio_with_dma`].
#[cfg(not(any(
    feature = "ch32v208",
    feature = "ch573",
    feature = "ch583",
    feature = "ch585",
    feature = "ch592"
)))]
pub fn new_radio() -> Backend {
    Backend::default()
}

/// Construct the feature-selected backend with an explicit RX DMA scratch.
///
/// The LLE DMAs through `RXBUFPTR`, so the buffer must be 4-byte aligned (see
/// [`txrx::DmaBuf`]); stub backends ignore it until their MMIO path lands.
/// The `ch583` backend claims the BLE engine once per boot and needs the
/// platform's `critical-section` implementation.
pub fn new_radio_with_dma(rx_dma: &'static mut [u8]) -> Result<Backend> {
    backend_new(rx_dma)
}

#[cfg(any(
    feature = "ch32v208",
    feature = "ch573",
    feature = "ch583",
    feature = "ch585",
    feature = "ch592"
))]
fn backend_new(rx_dma: &'static mut [u8]) -> Result<Backend> {
    Backend::new(rx_dma)
}

#[cfg(not(any(
    feature = "ch32v208",
    feature = "ch573",
    feature = "ch583",
    feature = "ch585",
    feature = "ch592"
)))]
fn backend_new(_rx_dma: &'static mut [u8]) -> Result<Backend> {
    Ok(Backend::default())
}
