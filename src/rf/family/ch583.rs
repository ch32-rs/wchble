//! CH582/CH583 BLE RF backend (LE 1M and LE 2M PHY) and DataFlash driver.
//! Poll-driven: service completions with [`Ch583Radio::poll`].
//!
//! The active MMIO path uses the public ch32fun iSLER CH582/CH583 sequence.
//! The recorded DevInit tables below retain their original provenance and are
//! kept as reference values. See `LICENSE-ch32fun` for the iSLER license.
//!
//! Map (from `BLE_IPCoreInit` immediates + SFR):
//! - BB    `0x4000_C100`
//! - LLE   `0x4000_C200`
//! - AES   `0x4000_C300`
//! - RFEND `0x4000_D000`
//! - IRQs BB=`BLEB`=20, LLE=`BLEL`=21
//!
//! Tables are the CH5xx **"old tables"** bucket — closest to open V208 among
//! CH57/58/59.
//!
//! Certainty legend on table constants:
//! - [`Certainty::FromClosedDisasm`] — recovered from `objs_CH583`; not yet
//!   exercised on our hardware.
//! - [`Certainty::Unverified`] — shape known, value or side-effects unclear.

use core::cell::Cell;
use critical_section::Mutex;

use crate::rf::analog::{self, AnalogInit, CAL_TIMEOUT_US};
use crate::rf::family::tables::{BbDevInit, Certainty, LleDevInit, RegInit, RfendInit};
use crate::rf::isr::IsrState;
use crate::rf::regs::{self, autocfg, bb, lle, rfctrl, rssi};
use crate::rf::txrx::{tx_frame_valid, HalfUs, RX_DMA_MIN};
use crate::rf::{Channel, LinkRadio, PhyMode, Radio, Response, RfCallback, RfEvent, RxState};
use crate::time::InstantUs;
use crate::{Error, Result};

/// Baseband register block base.
pub const BB_BASE: usize = 0x4000_C100;
/// Link-layer engine base (BB + 0x100).
pub const LLE_BASE: usize = 0x4000_C200;
/// AES engine base (BB + 0x200).
pub const AES_BASE: usize = 0x4000_C300;
/// RF frontend / analog base (BB + 0xF00).
pub const RFEND_BASE: usize = 0x4000_D000;

/// BB interrupt number (`BLEB_IRQn`).
pub const IRQ_BB: u8 = 20;
/// LLE interrupt number (`BLEL_IRQn`).
pub const IRQ_LLE: u8 = 21;

use Certainty::FromClosedDisasm as Disasm;

/// `LLE_DevInit` absolute stores (disasm of `objs_CH583/lle.o`).
///
/// UNCERTAIN on silicon:
/// - Relocated store to `LLE+0x74` (RX buffer pointer) — needs live buffer addr.
/// - PFIC unmask at end of closed `LLE_DevInit` must stay in **HAL**, not here.
pub const LLE_DEV_INIT: LleDevInit = LleDevInit {
    stores: &[
        RegInit::new(0x14, 0x8c, Disasm),
        RegInit::new(0x1c, 0x76, Disasm), // V208 open uses 0x6C — probe turnaround
        RegInit::new(0x24, 0x8c, Disasm),
        RegInit::new(0x2c, 0x3c, Disasm),
        RegInit::new(0x34, 0x8c, Disasm),
        RegInit::new(0x3c, 0x3c, Disasm),
        RegInit::new(0x44, 0x8c, Disasm),
        RegInit::new(0x4c, 0x76, Disasm), // V208 open uses 0x6C
        RegInit::new(0x08, 0xffff, Disasm),
        RegInit::new(0x0c, 0xf00f, Disasm),
    ],
    // Closed body does RMW on +0x04 (`andi -0x1f`); exact intent UNCERTAIN.
    crc_aa_cfg_clear_mask: Some(0xffff_ffe0),
};

/// `BB_DevInit` highlights (`objs_CH583/bb.o`).
///
/// UNCERTAIN on silicon:
/// - Power packing into `BB+0x2C` (reads a config byte at runtime).
/// - SYS writes around `0x40001040` / `0x40001022` in closed body — platform?
/// - PFIC unmask (IRQ 20) belongs in HAL.
pub const BB_DEV_INIT: BbDevInit = BbDevInit {
    cfg34: RegInit::new(0x34, 0x1d0, Disasm), // 464 — matches V208 open
    cfg20: Some(RegInit::new(0x20, 0x90083, Disasm)),
    irqstat: None,
    cfg3c: None,
    set_bit23: true,
    set_bit28: true,
    certainty: Disasm,
};

/// RFEND reset / WaitTune / VCO markers.
///
/// UNCERTAIN on silicon:
/// - Full `RFEND_DevInit` bit soup after `+0x28=0x480` (long sequence, not yet
///   transcribed into a store list).
/// - `TXCtune` band interpolation math (3-band; large function).
/// - Whether WaitTune countdown is hardware-decrement of `LLE+0x64` (assumed).
pub const RFEND_INIT: RfendInit = RfendInit {
    // Pulse `RFEND+0x0C = 0x1101` (same immediate class as V208 open `rf_reset`).
    reset_pulse: Some(RegInit::new(0x0c, 0x1101, Disasm)),
    dev_init_0x28: RegInit::new(0x28, 0x480, Disasm),
    wait_tune_half_us: RegInit::new(0x64, 6000, Disasm), // loaded via LLE base
    vco_mhz: &[2401, 2440, 2480],
    certainty: Disasm,
};

const RF1: usize = 1;
const RF2: usize = 2;
const RF3: usize = 3;
const RF10: usize = 10;
const RF11: usize = 11;
const RF_TXTUNE_CTRL: usize = 14;
const RF20: usize = 20;
const RF22: usize = 22;
const RF_TXCTUNE_CO_CTRL: usize = 36;
const RF_TXCTUNE_GA_CTRL: usize = 37;
const RF_RXTUNE: usize = 39;
const RF_TXCTUNE_CO: usize = 40;
const RF_TXCTUNE_GA: usize = 50;

const DEVMODE_TUNE: u16 = 0xdd;
const DEVMODE_TX: u16 = 0xda;
const DEVMODE_RX: u16 = 0xd9;
const TX_POWER_0_DBM: u32 = 0x12;
const TX_SETTLE_US: u32 = 100;

const CHANNEL_MAP: [u8; 40] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 0, 11, 39,
];

#[inline(always)]
unsafe fn rf_r(i: usize) -> u32 {
    regs::read(RFEND_BASE, i * 4)
}
#[inline(always)]
unsafe fn rf_w(i: usize, v: u32) {
    regs::write(RFEND_BASE, i * 4, v)
}

unsafe fn set_mode(mode: u16) {
    if mode != 0 {
        regs::write(
            BB_BASE,
            bb::RFCTRL,
            (regs::read(BB_BASE, bb::RFCTRL) & 0xffff_fe7f) | 0x0000_0100,
        );
        rf_w(RF2, rf_r(RF2) | 0x0033_0000);
    } else {
        regs::write(
            BB_BASE,
            bb::RFCTRL,
            (regs::read(BB_BASE, bb::RFCTRL) & 0xffff_fe7f) | 0x0000_0080,
        );
        rf_w(RF2, rf_r(RF2) & 0xffcd_ffff);
    }
    let m = if mode == 0 { 0x80 } else { mode as u32 };
    regs::write(LLE_BASE, lle::MODE, m);
}

/// Synthesise one channel and return `(nGA << 24) | nCO`.
unsafe fn txctune(clock: &impl InstantUs, channel: u8) -> Result<u32> {
    rf_w(RF1, rf_r(RF1) & !1);
    let map = CHANNEL_MAP[channel as usize] as u32;
    rf_w(
        RF_TXTUNE_CTRL,
        (rf_r(RF_TXTUNE_CTRL) & 0xfffe_00ff) | (0xbf00 + (map << 8)),
    );
    rf_w(RF1, rf_r(RF1) | 1);

    // iSLER's CH582/CH583 tune loop polls both ready bits in RF36.
    analog::wait_tune(clock, LLE_BASE, RFEND_BASE, 8000)?;

    let n_co = rf_r(RF_TXCTUNE_CO_CTRL) & 0x3f;
    let n_ga = (rf_r(RF_TXCTUNE_GA_CTRL) >> 10) & 0x7f;
    Ok((n_ga << 24) | n_co)
}

unsafe fn tx_tune(clock: &impl InstantUs) -> Result<()> {
    rf_w(RF1, rf_r(RF1) & 0xffff_feff);
    rf_w(RF10, rf_r(RF10) & 0xffff_efff);
    rf_w(RF11, rf_r(RF11) & 0xffff_ffef);
    rf_w(RF2, rf_r(RF2) | 0x0002_0000);
    rf_w(RF1, rf_r(RF1) | 0x10);

    // Calibrate at both band edges and near the middle, then interpolate.
    let low = txctune(clock, 37)?;
    let high = txctune(clock, 39)?;
    let middle = txctune(clock, 18)?;

    let n_co = |t: u32| t & 0x3f;
    let n_ga = |t: u32| (t >> 24) & 0x7f;

    let d_co_0140 = n_co(low).wrapping_sub(n_co(middle));
    let d_co_4080 = n_co(middle).wrapping_sub(n_co(high));
    let points: u32 = 20;
    let mut co = [0u8; 40];
    let mut f = 0;
    while f < points {
        let tune = d_co_0140.wrapping_mul(points - f) / points;
        co[f as usize] = (tune | (tune << 4)) as u8;
        f += 1;
    }
    while f < 2 * points {
        let tune = d_co_4080.wrapping_mul(f - points) / points;
        co[f as usize] = (tune | (tune << 4)) as u8;
        f += 1;
    }
    for i in 0..10 {
        let b = i * 4;
        rf_w(
            RF_TXCTUNE_CO + i,
            u32::from_le_bytes([co[b], co[b + 1], co[b + 2], co[b + 3]]),
        );
    }

    // iSLER notes this GA interpolation is not what EVT does; it is kept for
    // parity with the reference implementation (a BLE monitor reads better
    // without it, but 1M advertising works either way).
    let d_ga_0140 = n_ga(low).wrapping_sub(n_ga(middle));
    let d_ga_4080 = n_ga(middle).wrapping_sub(n_ga(high));
    let points: u32 = 6;
    let mut ga = [0u8; 12];
    let mut f = 1;
    while f < points {
        let tune = d_ga_0140.wrapping_mul(points - f) / points;
        ga[f as usize] = (tune | (tune << 4)) as u8;
        f += 1;
    }
    while f < 2 * points - 1 {
        let tune = d_ga_4080.wrapping_mul(f - points) / points;
        ga[f as usize] = (tune | (tune << 4)) as u8;
        f += 1;
    }
    for i in 0..3 {
        let b = i * 4;
        rf_w(
            RF_TXCTUNE_GA + i,
            u32::from_le_bytes([ga[b], ga[b + 1], ga[b + 2], ga[b + 3]]),
        );
    }

    rf_w(RF1, rf_r(RF1) & !0x10);
    rf_w(RF1, rf_r(RF1) & !1);
    rf_w(RF10, rf_r(RF10) | 0x1000);
    rf_w(RF11, rf_r(RF11) | 0x10);
    rf_w(
        RF_TXTUNE_CTRL,
        (rf_r(RF_TXTUNE_CTRL) & 0xffff_ffc0) | (middle & 0x3f),
    );
    rf_w(
        RF_TXTUNE_CTRL,
        (rf_r(RF_TXTUNE_CTRL) & 0x80ff_ffff) | (middle & 0x7f00_0000),
    );
    rf_w(RF1, rf_r(RF1) | 0x100);
    Ok(())
}

unsafe fn rx_tune(clock: &impl InstantUs) -> Result<()> {
    rf_w(RF20, rf_r(RF20) & 0xfffe_ffff);
    rf_w(RF2, rf_r(RF2) | 0x0020_0000);
    rf_w(RF3, (rf_r(RF3) & !0x10) | 0x10);
    rf_w(RF1, rf_r(RF1) | 0x1000);

    regs::write(LLE_BASE, lle::WINDOW, 100);
    let started = clock.now_us();
    while regs::read(LLE_BASE, lle::WINDOW) != 0 && rf_r(RF_RXTUNE) & 0x100 != 0 {
        if clock.now_us().wrapping_sub(started) >= CAL_TIMEOUT_US {
            return Err(Error::Timeout);
        }
    }

    let filter = rf_r(RF_RXTUNE) & 0x1f;
    rf_w(RF20, rf_r(RF20) | 0x0001_0000);
    rf_w(RF20, (rf_r(RF20) & !0x1f) | filter);
    rf_w(RF2, rf_r(RF2) & !0x0020_0000);

    rf_w(RF22, rf_r(RF22) & !0x0001_0000);
    rf_w(RF2, rf_r(RF2) | 0x0001_0000);
    rf_w(RF3, (rf_r(RF3) & !0x100) | 0x100);
    rf_w(RF1, (rf_r(RF1) & !0x0001_0000) | 0x0010_0000);
    Ok(())
}

unsafe fn tune(clock: &impl InstantUs) -> Result<()> {
    set_mode(DEVMODE_TUNE);
    let result = tx_tune(clock).and_then(|()| rx_tune(clock));
    set_mode(0);
    result
}

/// CH582/CH583 LLE command bits and timer offset.
mod lle583 {
    pub const RX: u32 = 1;
    pub const TX: u32 = 2;
    pub const STOP: u32 = 8;
    pub const ACTIVE: u32 = RX | TX;
    /// LLE + 0x6c loads the RX window timer (TMR2) on this family.
    pub const TMR2: usize = super::lle::CALLOAD;
}

/// CH582/CH583 LLE `IRQSTAT` flags (W1C).
mod lle583_irq {
    pub const RX_DONE: u32 = 1;
    pub const TX_DONE: u32 = 2;
    pub const TMR2_EXPIRED: u32 = 1 << 15;
    pub const RX_EVENTS: u32 = RX_DONE | TMR2_EXPIRED;
    pub const TRANSFER: u32 = RX_EVENTS | TX_DONE;
}

// The CH584/585 DMA-footer convention also matched the CH582M CRCInit
// bench test: bit 4 of the fourth byte after the PDU reports failure.
// iSLER leaves this flag unimplemented for CH582/583.
const RX_CRC_ERROR: u8 = 1 << 4;
const RX_FOOTER: usize = 4;
const BB_RX_CAPTURE: u32 = 1 << 6;
const BB_RX_CLEAR_MASK: u32 = (1 << 5) | BB_RX_CAPTURE;
// 2,110 µs covers a max 257-byte LE 1M packet (~2,120 µs including preamble/AA)
// and any LE 2M packet (~1,060 µs). Safe default for both 1M and 2M.
const RX_CAPTURE_RELOAD_HALF_US: u32 = 4_220;
const RFCTRL_MODE_MASK: u32 =
    rfctrl::CODING_MASK | rfctrl::PHY_MASK | rfctrl::WHITEN_OFF | rfctrl::CH_MASK;

static RADIO_TAKEN: Mutex<Cell<bool>> = Mutex::new(Cell::new(false));

/// Polling RF backend for the CH582/CH583 LE 1M and LE 2M PHYs.
pub struct Ch583Radio {
    scratch: &'static mut [u8],
    // The caller keeps this live through completion or cancellation. RXBUFPTR
    // always addresses scratch.
    rx_destination: Option<*mut u8>,
    isr: IsrState,
    channel: Channel,
    access: u32,
    crc_init: u32,
    phy_tx: PhyMode,
    phy_rx: PhyMode,
    whiten_disabled: bool,
    encrypt: bool,
    initialized: bool,
}

// Soft state only; MMIO runs through fixed bases.
unsafe impl Send for Ch583Radio {}

impl Ch583Radio {
    /// Claim the BLE engine once per boot. The firmware must keep the BLE IRQ
    /// masked for polling and avoid accessing the engine through another driver.
    pub fn new(scratch: &'static mut [u8]) -> Result<Self> {
        if scratch.len() < RX_DMA_MIN || (scratch.as_ptr() as usize) & 3 != 0 {
            return Err(Error::InvalidState);
        }
        if critical_section::with(|cs| RADIO_TAKEN.borrow(cs).replace(true)) {
            return Err(Error::Busy);
        }
        Ok(Self {
            scratch,
            rx_destination: None,
            isr: IsrState::default(),
            channel: 37,
            access: 0x8e89_bed6,
            crc_init: 0x55_5555,
            phy_tx: PhyMode::Rate1m,
            phy_rx: PhyMode::Rate1m,
            whiten_disabled: false,
            encrypt: false,
            initialized: false,
        })
    }

    fn check_mode(&self, phy: PhyMode) -> Result<()> {
        if !self.initialized {
            return Err(Error::InvalidState);
        }
        if !matches!(phy, PhyMode::Rate1m | PhyMode::Rate2m) || self.encrypt {
            return Err(Error::Unsupported);
        }
        Ok(())
    }

    /// Encode `BB+0` bits 13:12 for LE 1M or LE 2M.
    ///
    /// LE Coded is rejected by [`Self::check_mode`]; any stray value falls back
    /// to 1M instead of programming coded registers.
    const fn phy_bits(phy: PhyMode) -> u32 {
        match phy {
            PhyMode::Rate2m => rfctrl::PHY_2M,
            PhyMode::Rate1m | PhyMode::RateCodedS2 | PhyMode::RateCodedS8 => rfctrl::PHY_1M,
        }
    }

    /// Value written into `BB+0` under [`RFCTRL_MODE_MASK`] (`0xf07f`).
    const fn rfctrl_value(phy: PhyMode, channel: Channel, whiten_disabled: bool) -> u32 {
        let whiten = if whiten_disabled {
            rfctrl::WHITEN_OFF
        } else {
            0
        };
        Self::phy_bits(phy) | whiten | (channel as u32 & rfctrl::CH_MASK)
    }

    unsafe fn configure_tx_phy(&self, phy: PhyMode) {
        rf_w(RF11, rf_r(RF11) & !2);
        regs::rmw(
            BB_BASE,
            bb::RFCTRL,
            RFCTRL_MODE_MASK,
            Self::rfctrl_value(phy, self.channel, self.whiten_disabled),
        );
        regs::write(BB_BASE, bb::ACCESSADDR, self.access);
        regs::write(BB_BASE, bb::CRCINIT, self.crc_init);
        regs::rmw(LLE_BASE, lle::CRC_AA_CFG, 1, 0);
    }

    unsafe fn configure_rx_phy(&self, phy: PhyMode) {
        self.configure_tx_phy(phy);
        // 1M and 2M share the same demodulator register group on CH582/CH583
        // (matches ch32fun iSLER and CH32V208's 1M/2M table).
        regs::write(BB_BASE, bb::RXCFG10, 0x0037_22d0);
        regs::write(BB_BASE, bb::RXCFG14, 0x0810_1901);
        regs::write(BB_BASE, bb::RXCFG18, 0x0003_1624);
        regs::write(BB_BASE, bb::RXCFG20, 0x0009_0083);
        regs::write(BB_BASE, bb::RXCFG24, 0x0100_6310);
        regs::write(BB_BASE, bb::RXCFG28, 0x28be);
    }

    #[cfg_attr(
        all(target_arch = "riscv32", feature = "small-ram-highcode"),
        link_section = ".highcode"
    )]
    #[inline(never)]
    fn request_idle(&self) {
        unsafe {
            set_mode(0);
            let cmd = regs::read(LLE_BASE, lle::CMD);
            if cmd & lle583::ACTIVE != 0 {
                regs::rmw(LLE_BASE, lle::MODE, 7, 0);
                regs::write(LLE_BASE, lle::CMD, cmd | lle583::STOP);
            }
            regs::write(LLE_BASE, lle583::TMR2, 0);
        }
    }

    #[cfg_attr(
        all(target_arch = "riscv32", feature = "small-ram-highcode"),
        link_section = ".highcode"
    )]
    #[inline(never)]
    fn wait_idle(&self, clock: &impl InstantUs) -> bool {
        let start = clock.now_us();
        loop {
            if unsafe { regs::read(LLE_BASE, lle::CMD) } & lle583::ACTIVE == 0 {
                return true;
            }
            if clock.now_us().wrapping_sub(start) >= 50 {
                return false;
            }
        }
    }

    #[cfg_attr(
        all(target_arch = "riscv32", feature = "small-ram-highcode"),
        link_section = ".highcode"
    )]
    #[inline(never)]
    fn copy_rx_frame(&mut self, destination: *mut u8) {
        dma_fence();
        let len = 2 + usize::from(self.scratch[1]);
        let footer = &self.scratch[len..len + RX_FOOTER];
        self.isr.rx_crc_ok = footer[3] & RX_CRC_ERROR == 0;
        self.isr.last_rx_len = self.scratch[1];
        // SAFETY: `rx_basic` requires a live destination of at least RX_DMA_MIN.
        unsafe {
            core::ptr::copy_nonoverlapping(self.scratch.as_ptr(), destination, len);
        }
    }

    /// Cancel any pending transfer and confirm the engine has returned idle.
    #[cfg_attr(
        all(target_arch = "riscv32", feature = "small-ram-highcode"),
        link_section = ".highcode"
    )]
    #[inline(never)]
    pub fn stop(&mut self, clock: &impl InstantUs) -> bool {
        if !self.initialized {
            return true;
        }
        self.request_idle();
        if !self.wait_idle(clock) {
            return false;
        }
        self.rx_destination = None;
        self.isr.rx_crc_ok = false;
        self.isr.last_rx_len = 0;
        true
    }

    /// Process one latched RX completion or timeout, and return the event.
    ///
    /// The board must leave the BLE IRQ masked when polling, or ensure only one
    /// context owns this radio and acknowledges the LLE status register.
    pub fn poll(&mut self, clock: &impl InstantUs) -> Option<RfEvent> {
        let destination = self.rx_destination?;
        let status = unsafe { regs::read(LLE_BASE, lle::IRQSTAT) };
        if status & lle583_irq::RX_EVENTS == 0 {
            return None;
        }
        self.rx_destination = None;
        let done = status & lle583_irq::RX_DONE != 0;
        if done {
            unsafe { regs::rmw(BB_BASE, bb::AUTOCFG, 0, autocfg::ARM_RX) };
        }
        self.request_idle();
        let idle = self.wait_idle(clock);
        unsafe { regs::write(LLE_BASE, lle::IRQSTAT, status & lle583_irq::TRANSFER) };
        self.isr.rx_crc_ok = false;
        let event = if !idle {
            RfEvent::HwErr
        } else if !done {
            RfEvent::RxTimeout
        } else {
            self.copy_rx_frame(destination);
            RfEvent::RxDone
        };
        self.isr.dispatch(event, status);
        Some(event)
    }
}

#[inline(always)]
fn dma_fence() {
    #[cfg(target_arch = "riscv32")]
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack));
    }
    #[cfg(not(target_arch = "riscv32"))]
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

impl AnalogInit for Ch583Radio {
    fn rfend_dev_init<T: InstantUs>(&mut self, _clock: &T) -> Result<()> {
        unsafe { rf_w(RF10, 0x480) };
        Ok(())
    }

    fn calibrate<T: InstantUs>(&mut self, clock: &T) -> Result<()> {
        if !self.stop(clock) {
            return Err(Error::Busy);
        }
        unsafe { tune(clock) }
    }
}

impl Radio for Ch583Radio {
    fn init<T: InstantUs>(&mut self, clock: &T) -> Result<()> {
        if self.initialized {
            return Err(Error::InvalidState);
        }
        self.rfend_dev_init(clock)?;
        unsafe {
            regs::write(LLE_BASE, lle::GUARD, 0xf00f);
            regs::write(LLE_BASE, lle::RXBUFPTR, self.scratch.as_mut_ptr() as u32);
            regs::write(LLE_BASE, lle::IRQSTAT, u32::MAX);
            regs::rmw(BB_BASE, bb::RFCTRL, 0, 0x1080_0000);
            regs::write(BB_BASE, bb::CFG34, 0x1d0);
            regs::write(
                BB_BASE,
                bb::AUTOCFG,
                (TX_POWER_0_DBM << autocfg::CFG_SHIFT) | 0x8001_0e78,
            );
            regs::write(BB_BASE, bb::RXCFG20, 0x0009_0083);
        }
        self.calibrate(clock)?;
        unsafe { regs::write(LLE_BASE, lle::IRQSTAT, u32::MAX) };
        self.initialized = true;
        Ok(())
    }

    fn recalibrate<T: InstantUs>(&mut self, clock: &T) -> Result<()> {
        self.check_mode(PhyMode::Rate1m)?;
        self.calibrate(clock)
    }

    fn shut(&mut self) {
        if self.initialized {
            self.request_idle();
        }
        self.rx_destination = None;
        self.isr.rx_crc_ok = false;
        self.isr.last_rx_len = 0;
    }

    fn set_channel(&mut self, channel: Channel) -> Result<()> {
        if channel > 39 {
            return Err(Error::InvalidState);
        }
        self.channel = channel;
        Ok(())
    }

    fn channel(&self) -> Channel {
        self.channel
    }

    fn set_aa_crc(&mut self, access_address: u32, crc_init: u32) {
        self.access = access_address;
        self.crc_init = crc_init & 0x00ff_ffff;
    }

    fn set_phy(&mut self, tx: PhyMode, rx: PhyMode) {
        self.phy_tx = tx;
        self.phy_rx = rx;
    }

    fn set_whiten_disabled(&mut self, disabled: bool) {
        self.whiten_disabled = disabled;
    }

    fn set_encrypt(&mut self, enabled: bool) {
        self.encrypt = enabled;
    }

    fn set_callback(&mut self, cb: Option<RfCallback>) {
        self.isr.callback = cb;
    }

    /// For scheduled TX, the caller supplies a deadline with enough lead for
    /// radio setup and settling. The CH582M RF smoke uses 180 µs of lead.
    unsafe fn tx_basic<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        timeout_half_us: HalfUs,
        start_cputime: Option<u32>,
    ) -> Result<()> {
        self.check_mode(self.phy_tx)?;
        if !tx_frame_valid(frame) || timeout_half_us == 0 {
            return Err(Error::InvalidState);
        }
        if !self.stop(clock) {
            return Err(Error::Busy);
        }

        self.scratch[..frame.len()].copy_from_slice(frame);
        self.configure_tx_phy(self.phy_tx);
        regs::write(LLE_BASE, lle::IRQSTAT, lle583_irq::TRANSFER);
        regs::write(LLE_BASE, lle::TXBUFPTR, self.scratch.as_mut_ptr() as u32);
        set_mode(DEVMODE_TX);

        if let Some(start) = start_cputime {
            loop {
                let elapsed = clock.now_us().wrapping_sub(start) as i32;
                if elapsed >= 0 {
                    if elapsed > 10 {
                        self.shut();
                        return Err(Error::Late);
                    }
                    break;
                }
            }
        } else {
            clock.delay_us(TX_SETTLE_US);
        }

        let started = clock.now_us();
        dma_fence();
        regs::rmw(BB_BASE, bb::RFCTRL, 0, 0x0080_0000);
        regs::rmw(BB_BASE, bb::AUTOCFG, autocfg::ARM_MASK, 0);
        regs::write(LLE_BASE, lle::CMD, lle583::TX);
        let timeout_us = timeout_half_us.div_ceil(2);
        loop {
            let status = regs::read(LLE_BASE, lle::IRQSTAT);
            if status & lle583_irq::TX_DONE != 0 {
                regs::write(LLE_BASE, lle::IRQSTAT, lle583_irq::TX_DONE);
                if !self.stop(clock) {
                    return Err(Error::Busy);
                }
                self.isr.dispatch(RfEvent::TxDone, status);
                return Ok(());
            }
            if clock.now_us().wrapping_sub(started) >= timeout_us {
                return Err(if self.stop(clock) {
                    Error::Timeout
                } else {
                    Error::Busy
                });
            }
        }
    }

    /// Completion is serviced by [`Ch583Radio::poll`], which copies the frame
    /// into `rxbuf` and dispatches the callback.
    unsafe fn rx_basic<T: InstantUs>(
        &mut self,
        clock: &T,
        rxbuf: &mut [u8],
        window_half_us: HalfUs,
    ) -> Result<()> {
        self.check_mode(self.phy_rx)?;
        if rxbuf.len() < RX_DMA_MIN || window_half_us == 0 {
            return Err(Error::InvalidState);
        }
        if !self.stop(clock) {
            return Err(Error::Busy);
        }
        self.rx_destination = Some(rxbuf.as_mut_ptr());
        self.isr.rx_crc_ok = false;
        self.configure_rx_phy(self.phy_rx);
        regs::write(LLE_BASE, lle::IRQSTAT, lle583_irq::TRANSFER);
        regs::write(LLE_BASE, lle::RXBUFPTR, self.scratch.as_mut_ptr() as u32);
        regs::write(LLE_BASE, lle583::TMR2, window_half_us);
        set_mode(DEVMODE_RX);
        dma_fence();
        regs::write(LLE_BASE, lle::CMD, lle583::RX);
        Ok(())
    }

    fn rssi(&self) -> i8 {
        unsafe { (regs::read(BB_BASE, bb::RSSICFO) >> rssi::SHIFT) as u8 as i8 }
    }

    fn crc_ok(&self) -> bool {
        self.isr.rx_crc_ok
    }
}

impl LinkRadio for Ch583Radio {
    fn response_lead_us(&self) -> u32 {
        // On CH582M at 1M, a 120 µs command delay measured 156 µs from the end
        // of SCAN_REQ to the start of SCAN_RSP. With RX frame copy deferred
        // out of `rx_state()` to `finish_rx()`, `packet.end` no longer lags by
        // the DMA copy, so 120 µs targets 150 µs T_IFS.
        120
    }

    fn rx_done_lag_us(&self, _air_len: u8) -> u32 {
        // Safe default for 1M and 2M; tune on hardware if 2M empty-PDU lag
        // (e.g. CH32V208's 5 µs offset) is observed on the sniffer.
        0
    }

    fn clear_rx_status(&mut self) {
        unsafe {
            let status = regs::read(LLE_BASE, lle::IRQSTAT);
            regs::write(LLE_BASE, lle::IRQSTAT, status & lle583_irq::TRANSFER);
            regs::rmw(BB_BASE, bb::IRQSTAT, BB_RX_CLEAR_MASK, 0);
        }
        self.isr.rx_crc_ok = false;
        self.isr.last_rx_len = 0;
    }

    fn rx_state(&mut self) -> RxState {
        let status = unsafe { regs::read(LLE_BASE, lle::IRQSTAT) };
        let done = status & lle583_irq::RX_DONE != 0;
        if done {
            dma_fence();
            let len = 2 + usize::from(self.scratch[1]);
            self.isr.rx_crc_ok = self
                .scratch
                .get(len + 3)
                .is_some_and(|b| b & RX_CRC_ERROR == 0);
            self.isr.last_rx_len = self.scratch[1];
        }
        let bb_status = unsafe { regs::read(BB_BASE, bb::IRQSTAT) };
        RxState {
            done,
            crc_ok: self.isr.rx_crc_ok,
            captured: bb_status & BB_RX_CAPTURE != 0,
        }
    }

    fn note_capture(&mut self, _now_us: u32) {
        unsafe {
            regs::rmw(BB_BASE, bb::IRQSTAT, BB_RX_CLEAR_MASK, 0);
            regs::write(LLE_BASE, lle583::TMR2, RX_CAPTURE_RELOAD_HALF_US);
        }
    }

    #[cfg_attr(
        all(target_arch = "riscv32", feature = "small-ram-highcode"),
        link_section = ".highcode"
    )]
    #[inline(never)]
    fn finish_rx<T: InstantUs>(&mut self, clock: &T, _for_response: bool) -> bool {
        if let Some(destination) = self.rx_destination.take() {
            self.copy_rx_frame(destination);
        }
        self.stop(clock)
    }

    fn stop<T: InstantUs>(&mut self, clock: &T) -> bool {
        Ch583Radio::stop(self, clock)
    }

    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    unsafe fn respond<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        start: u32,
    ) -> Result<Response> {
        self.check_mode(self.phy_tx)?;
        if !tx_frame_valid(frame) {
            return Err(Error::InvalidState);
        }
        if unsafe { regs::read(LLE_BASE, lle::CMD) } & lle583::ACTIVE != 0
            && !Ch583Radio::stop(self, clock)
        {
            return Err(Error::Busy);
        }
        let tx_ptr = if (frame.as_ptr() as usize) & 3 == 0 {
            frame.as_ptr() as u32
        } else {
            self.scratch[..frame.len()].copy_from_slice(frame);
            self.scratch.as_mut_ptr() as u32
        };
        if self.phy_tx != self.phy_rx {
            unsafe { self.configure_tx_phy(self.phy_tx) };
        }
        unsafe {
            regs::write(LLE_BASE, lle::IRQSTAT, lle583_irq::TRANSFER);
            regs::write(LLE_BASE, lle::TXBUFPTR, tx_ptr);
            set_mode(DEVMODE_TX);
        }
        loop {
            let elapsed = clock.now_us().wrapping_sub(start) as i32;
            if elapsed >= 0 {
                if elapsed > 10 {
                    self.shut();
                    return Err(Error::Late);
                }
                break;
            }
        }
        let started = clock.now_us();
        dma_fence();
        unsafe {
            regs::rmw(BB_BASE, bb::RFCTRL, 0, 0x0080_0000);
            regs::rmw(BB_BASE, bb::AUTOCFG, autocfg::ARM_MASK, 0);
            regs::write(LLE_BASE, lle::CMD, lle583::TX);
        }
        loop {
            let status = unsafe { regs::read(LLE_BASE, lle::IRQSTAT) };
            if status & lle583_irq::TX_DONE != 0 {
                unsafe { regs::write(LLE_BASE, lle::IRQSTAT, lle583_irq::TX_DONE) };
                if !Ch583Radio::stop(self, clock) {
                    return Err(Error::Busy);
                }
                self.isr.dispatch(RfEvent::TxDone, status);
                return Ok(Response::Completed);
            }
            if clock.now_us().wrapping_sub(started) >= 10_000 {
                return Err(if Ch583Radio::stop(self, clock) {
                    Error::Timeout
                } else {
                    Error::Busy
                });
            }
        }
    }
}

/// AES-128 block engine for CH582/CH583.
///
/// The register block at [`AES_BASE`] is shared with the RF IP and is only
/// usable after [`Ch583Radio::init`]. The key and encrypt mode stay loaded;
/// callers that share the block with RF traffic must call [`AesEngine::reload`]
/// before each operation.
#[cfg(feature = "controller")]
pub use aes_block::Ch583Aes;

#[cfg(feature = "controller")]
mod aes_block {
    use super::AES_BASE;
    use crate::crypto::{AesEngine, AesEngineError};
    use crate::rf::regs;

    const CFG: usize = 0x00;
    const DATA: usize = 0x18;
    const KEY: usize = 0x28;
    const RESET: u32 = 0x100;
    const MODE_ENCRYPT: u32 = 0;
    const START: u32 = 0x1;
    const TIMEOUT_SPINS: u32 = 200_000;

    #[derive(Debug)]
    pub struct Ch583Aes {
        key: [u8; 16],
    }

    impl Ch583Aes {
        /// Load a session key. Call [`Ch583Radio::init`] first.
        pub fn new(key: &[u8; 16]) -> Self {
            let mut engine = Self { key: *key };
            engine.load();
            engine
        }

        /// Rewrite the key/mode registers after RF use has displaced them.
        #[cfg_attr(
            all(target_arch = "riscv32", not(feature = "small-ram")),
            link_section = ".highcode"
        )]
        fn load(&mut self) {
            unsafe {
                regs::write(AES_BASE, CFG, RESET);
                regs::write(AES_BASE, CFG, MODE_ENCRYPT);
                for i in 0..4 {
                    regs::write(AES_BASE, KEY + 4 * i, le_word(&self.key[4 * i..]));
                }
            }
        }
    }

    fn le_word(bytes: &[u8]) -> u32 {
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    #[cfg(feature = "controller")]
    impl crate::hci::link::AesFromKey for Ch583Aes {
        fn from_key(key: &[u8; 16]) -> Self {
            Self::new(key)
        }
    }

    impl AesEngine for Ch583Aes {
        fn reload(&mut self) {
            self.load();
        }

        #[cfg_attr(
            all(target_arch = "riscv32", not(feature = "small-ram")),
            link_section = ".highcode"
        )]
        fn encrypt_block(&mut self, block: &mut [u8; 16]) -> Result<(), AesEngineError> {
            unsafe {
                for i in 0..4 {
                    regs::write(AES_BASE, DATA + 4 * i, le_word(&block[4 * i..]));
                }
                regs::write(AES_BASE, CFG, regs::read(AES_BASE, CFG) | START);
                let mut spins = 0u32;
                while regs::read(AES_BASE, CFG) & START != 0 {
                    spins += 1;
                    if spins > TIMEOUT_SPINS {
                        return Err(AesEngineError::Timeout);
                    }
                    core::hint::spin_loop();
                }
                for i in 0..4 {
                    let word = regs::read(AES_BASE, DATA + 4 * i);
                    block[4 * i..4 * i + 4].copy_from_slice(&word.to_le_bytes());
                }
            }
            Ok(())
        }
    }
}

/// DataFlash (EEPROM) backend for the CH582/CH583 serial flash engine.
///
/// The 32 KiB region at [`DATAFLASH_START`] (`0x0007_0000..0x0007_8000`) is
/// separate from the 448 KiB code flash and survives image downloads, making it
/// suitable for bond storage. Like CH585, every access runs through the serial
/// flash command engine (`0x4000_1804`/`0x4000_1806`, safe-access
/// `0x4000_1040`/`0x4000_1044`, commands `0x81` 256-byte erase, `0x02`
/// byte program, `0x0B` read). Unlike CH585, ISP583 addresses DataFlash with
/// the engine's `0x0008_0000` frame bit set (`0x000F_0000 + offset`).
///
/// The safe-access window is only a few system clocks wide and flash fetches
/// fault while the engine is busy, so the whole unlock -> command -> lock
/// sequence runs from `.highcode` RAM with interrupts masked.
#[derive(Debug, Default, Clone, Copy)]
pub struct Ch583DataFlash;

/// First DataFlash byte in the CPU address space.
pub const DATAFLASH_START: u32 = 0x0007_0000;
/// One past the last DataFlash byte in the CPU address space.
pub const DATAFLASH_END: u32 = 0x0007_8000;
/// ISP583 engine frame bit for DataFlash commands.
pub const DATAFLASH_FRAME_OFFSET: u32 = 0x0008_0000;

mod dataflash {
    use super::{DATAFLASH_END, DATAFLASH_FRAME_OFFSET, DATAFLASH_START};

    pub(super) const PAGE_SIZE: usize = 256;
    const FLASH_DATA: usize = 0x4000_1804;
    const FLASH_CTRL: usize = 0x4000_1806;
    const SAFE_ACCESS_SIG: usize = 0x4000_1040;
    const GLOB_ROM_CFG: usize = 0x4000_1044;
    /// `0x81` erases one 256-byte DataFlash page, `0x02` programs byte-wise,
    /// and `0x0B` reads through the engine.
    pub(super) const CMD_ERASE_SECTOR: u8 = 0x81;
    pub(super) const CMD_PROGRAM: u8 = 0x02;
    pub(super) const CMD_READ: u8 = 0x0B;
    const STATUS_DONE: u8 = 0x00;
    const STATUS_REJECTED: u8 = 0x02;
    const COMMAND_ATTEMPTS: u32 = 4;
    const SETTLE_SPINS: u32 = 0x2000;
    const WAIT_SPINS: u32 = 0x80000;
    /// Interrupt-enable bit in `mstatus`.
    #[cfg(target_arch = "riscv32")]
    const MSTATUS_MIE: usize = 1 << 3;

    #[inline(always)]
    pub(super) const fn engine_addr(offset: u32) -> u32 {
        (DATAFLASH_START + offset) | DATAFLASH_FRAME_OFFSET
    }

    #[inline(always)]
    pub(super) const fn in_range(offset: u32, len: usize) -> bool {
        let size = DATAFLASH_END - DATAFLASH_START;
        offset <= size && len <= (size - offset) as usize
    }

    #[inline(always)]
    unsafe fn r8(addr: usize) -> u8 {
        unsafe { core::ptr::read_volatile(addr as *const u8) }
    }

    #[inline(always)]
    unsafe fn w8(addr: usize, value: u8) {
        unsafe { core::ptr::write_volatile(addr as *mut u8, value) }
    }

    #[inline(always)]
    unsafe fn beg(command: u8) {
        unsafe {
            w8(FLASH_CTRL, 0);
            w8(FLASH_CTRL, 5);
            #[cfg(target_arch = "riscv32")]
            core::arch::asm!("nop; nop");
            w8(FLASH_DATA, command);
        }
    }

    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    unsafe fn wait_ready() -> Result<(), crate::storage::FlashError> {
        let mut spins = WAIT_SPINS;
        while (unsafe { r8(FLASH_CTRL) } as i8) < 0 {
            spins -= 1;
            if spins == 0 {
                return Err(crate::storage::FlashError::Timeout);
            }
        }
        Ok(())
    }

    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    pub(super) unsafe fn end() -> Result<(), crate::storage::FlashError> {
        let ready = unsafe { wait_ready() };
        unsafe { w8(FLASH_CTRL, 0) };
        ready
    }

    #[inline(always)]
    pub(super) unsafe fn read_byte() -> Result<u8, crate::storage::FlashError> {
        unsafe { wait_ready()? };
        Ok(unsafe { r8(FLASH_DATA) })
    }

    #[inline(always)]
    pub(super) unsafe fn out(value: u8) -> Result<(), crate::storage::FlashError> {
        unsafe { wait_ready()? };
        unsafe { w8(FLASH_DATA, value) };
        Ok(())
    }

    /// Start a command at engine address `addr`; read commands append two dummy bytes.
    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    pub(super) unsafe fn send_addr(
        command: u8,
        addr: u32,
        read_frame: bool,
    ) -> Result<(), crate::storage::FlashError> {
        unsafe {
            if !read_frame {
                beg(6);
                end()?;
            }
            beg(command);
            let frame = [(addr >> 16) as u8, (addr >> 8) as u8, addr as u8, 0, 0];
            let len = if read_frame { 5 } else { 3 };
            let mut index = 0;
            while index < len {
                out(frame[index])?;
                index += 1;
            }
        }
        Ok(())
    }

    /// Poll command 5 until completion (`Ok(true)`), rejection (`Ok(false)`),
    /// or timeout.
    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    unsafe fn poll_status() -> Result<bool, crate::storage::FlashError> {
        unsafe {
            let mut spins = WAIT_SPINS;
            loop {
                end()?;
                beg(5);
                let _ = read_byte()?;
                let status = read_byte()?;
                end()?;
                if status == STATUS_DONE {
                    return Ok(true);
                }
                if status == STATUS_REJECTED {
                    return Ok(false);
                }
                spins -= 1;
                if spins == 0 {
                    return Err(crate::storage::FlashError::Timeout);
                }
            }
        }
    }

    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    unsafe fn settle() {
        for _ in 0..SETTLE_SPINS {
            unsafe { core::hint::black_box(r8(FLASH_CTRL)) };
        }
    }

    /// Issue a command closure and retry on transient `0x02` rejection.
    #[inline(always)]
    pub(super) unsafe fn run_checked(
        mut issue: impl FnMut() -> Result<(), crate::storage::FlashError>,
    ) -> core::result::Result<(), crate::storage::FlashError> {
        let mut attempt = 1;
        loop {
            issue()?;
            match unsafe { poll_status() } {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    if attempt == COMMAND_ATTEMPTS {
                        return Err(crate::storage::FlashError::Busy);
                    }
                    attempt += 1;
                    unsafe { settle() };
                }
                Err(error) => return Err(error),
            }
        }
    }

    #[cfg(target_arch = "riscv32")]
    #[inline(always)]
    unsafe fn disable_interrupts() -> usize {
        let mstatus: usize;
        unsafe {
            core::arch::asm!("csrrci {}, mstatus, 8", out(reg) mstatus);
        }
        mstatus & MSTATUS_MIE
    }

    #[cfg(not(target_arch = "riscv32"))]
    #[inline(always)]
    unsafe fn disable_interrupts() -> usize {
        0
    }

    #[cfg(target_arch = "riscv32")]
    #[inline(always)]
    unsafe fn restore_interrupts(saved: usize) {
        if saved != 0 {
            unsafe {
                core::arch::asm!("csrs mstatus, {}", in(reg) saved);
            }
        }
    }

    #[cfg(not(target_arch = "riscv32"))]
    #[inline(always)]
    unsafe fn restore_interrupts(_saved: usize) {}

    #[inline(always)]
    unsafe fn unlock_and_reset() -> Result<(), crate::storage::FlashError> {
        unsafe {
            w8(SAFE_ACCESS_SIG, 0x57);
            w8(SAFE_ACCESS_SIG, 0xA8);
            w8(GLOB_ROM_CFG, r8(GLOB_ROM_CFG) | 0xE0);
            w8(SAFE_ACCESS_SIG, 0x00);
            w8(FLASH_CTRL, 0x04);
            beg(0xFF);
            end()
        }
    }

    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    unsafe fn lock() {
        unsafe {
            w8(SAFE_ACCESS_SIG, 0x57);
            w8(SAFE_ACCESS_SIG, 0xA8);
            w8(GLOB_ROM_CFG, r8(GLOB_ROM_CFG) & 0x10);
            w8(SAFE_ACCESS_SIG, 0x00);
        }
    }

    /// Open the flash safe-access window; the caller must call [`leave`].
    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    pub(super) unsafe fn enter() -> Result<usize, crate::storage::FlashError> {
        unsafe {
            let saved = disable_interrupts();
            if let Err(error) = unlock_and_reset() {
                leave(saved);
                return Err(error);
            }
            Ok(saved)
        }
    }

    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    pub(super) unsafe fn leave(saved: usize) {
        unsafe {
            lock();
            restore_interrupts(saved);
        }
    }
}

impl Ch583DataFlash {
    /// Offset of the two bond slots: the last two DataFlash pages, away from
    /// the vendor bond block at offset `0x7000`.
    pub const BOND_SLOTS: [u32; 2] = [0x7E00, 0x7F00];

    /// Offset of the two client-ATT slots: two pages directly below
    /// [`Self::BOND_SLOTS`].
    pub const CLIENT_ATT_SLOTS: [u32; 2] = [0x7C00, 0x7D00];
}

impl crate::storage::FlashRegion for Ch583DataFlash {
    fn page_size(&self) -> usize {
        dataflash::PAGE_SIZE
    }

    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    fn read(
        &mut self,
        offset: u32,
        out: &mut [u8],
    ) -> core::result::Result<(), crate::storage::FlashError> {
        if !dataflash::in_range(offset, out.len()) {
            return Err(crate::storage::FlashError::OutOfRange);
        }
        if out.is_empty() {
            return Ok(());
        }
        unsafe {
            let saved = dataflash::enter()?;
            let result = (|| {
                let mut read = 0usize;
                while read < out.len() {
                    let at = dataflash::engine_addr(offset + read as u32);
                    let to_boundary =
                        dataflash::PAGE_SIZE - (at as usize & (dataflash::PAGE_SIZE - 1));
                    let chunk = core::cmp::min(out.len() - read, to_boundary);
                    dataflash::send_addr(dataflash::CMD_READ, at, true)?;
                    for byte in &mut out[read..read + chunk] {
                        *byte = dataflash::read_byte()?;
                    }
                    dataflash::end()?;
                    read += chunk;
                }
                Ok(())
            })();
            dataflash::leave(saved);
            result
        }
    }

    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    fn erase(&mut self, offset: u32) -> core::result::Result<(), crate::storage::FlashError> {
        let aligned = offset & !(dataflash::PAGE_SIZE as u32 - 1);
        if !dataflash::in_range(aligned, dataflash::PAGE_SIZE) {
            return Err(crate::storage::FlashError::OutOfRange);
        }
        let target = dataflash::engine_addr(aligned);
        unsafe {
            let saved = dataflash::enter()?;
            let result = dataflash::run_checked(|| {
                dataflash::send_addr(dataflash::CMD_ERASE_SECTOR, target, false)
            });
            dataflash::leave(saved);
            result
        }
    }

    #[cfg_attr(target_arch = "riscv32", link_section = ".highcode")]
    #[inline(never)]
    fn program(
        &mut self,
        offset: u32,
        data: &[u8],
    ) -> core::result::Result<(), crate::storage::FlashError> {
        if !dataflash::in_range(offset, data.len()) {
            return Err(crate::storage::FlashError::OutOfRange);
        }
        if data.is_empty() {
            return Ok(());
        }
        unsafe {
            let saved = dataflash::enter()?;
            let result = (|| {
                let mut written = 0usize;
                while written < data.len() {
                    let at = dataflash::engine_addr(offset + written as u32);
                    let to_boundary =
                        dataflash::PAGE_SIZE - (at as usize & (dataflash::PAGE_SIZE - 1));
                    let chunk = core::cmp::min(data.len() - written, to_boundary);
                    let slice = &data[written..written + chunk];
                    dataflash::run_checked(|| {
                        dataflash::send_addr(dataflash::CMD_PROGRAM, at, false)?;
                        for &byte in slice {
                            dataflash::out(byte)?;
                        }
                        Ok(())
                    })?;
                    written += chunk;
                }
                Ok(())
            })();
            dataflash::leave(saved);
            result
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::{boxed::Box, vec};

    use super::*;
    use crate::storage::FlashRegion;

    fn test_radio(initialized: bool) -> Ch583Radio {
        let scratch = Box::leak(vec![0u8; RX_DMA_MIN].into_boxed_slice());
        Ch583Radio {
            scratch,
            rx_destination: None,
            isr: IsrState::default(),
            channel: 37,
            access: 0x8e89_bed6,
            crc_init: 0x55_5555,
            phy_tx: PhyMode::Rate1m,
            phy_rx: PhyMode::Rate1m,
            whiten_disabled: false,
            encrypt: false,
            initialized,
        }
    }

    #[test]
    fn check_mode_accepts_1m_and_2m_and_rejects_coded_or_unsupported() {
        let uninit = test_radio(false);
        assert_eq!(uninit.check_mode(PhyMode::Rate1m), Err(Error::InvalidState));
        assert_eq!(uninit.check_mode(PhyMode::Rate2m), Err(Error::InvalidState));

        let mut radio = test_radio(true);
        assert_eq!(radio.check_mode(PhyMode::Rate1m), Ok(()));
        assert_eq!(radio.check_mode(PhyMode::Rate2m), Ok(()));
        assert_eq!(
            radio.check_mode(PhyMode::RateCodedS2),
            Err(Error::Unsupported)
        );
        assert_eq!(
            radio.check_mode(PhyMode::RateCodedS8),
            Err(Error::Unsupported)
        );

        radio.set_whiten_disabled(true);
        assert_eq!(radio.check_mode(PhyMode::Rate1m), Ok(()));
        assert_eq!(radio.check_mode(PhyMode::Rate2m), Ok(()));
        radio.set_whiten_disabled(false);

        radio.set_encrypt(true);
        assert_eq!(radio.check_mode(PhyMode::Rate1m), Err(Error::Unsupported));
        assert_eq!(radio.check_mode(PhyMode::Rate2m), Err(Error::Unsupported));
    }

    #[test]
    fn rfctrl_encoding_matches_1m_and_2m_phy_bits() {
        assert_eq!(RFCTRL_MODE_MASK, 0xf07f);
        assert_eq!(Ch583Radio::phy_bits(PhyMode::Rate1m), rfctrl::PHY_1M);
        assert_eq!(Ch583Radio::phy_bits(PhyMode::Rate2m), rfctrl::PHY_2M);
        assert_eq!(
            Ch583Radio::rfctrl_value(PhyMode::Rate1m, 37, false),
            0x1000 | 37
        );
        assert_eq!(Ch583Radio::rfctrl_value(PhyMode::Rate2m, 12, false), 12);
        assert_eq!(
            Ch583Radio::rfctrl_value(PhyMode::Rate2m, 19, true),
            rfctrl::WHITEN_OFF | 19
        );

        // Simulate BB+0 RMW transitioning 1M ch 37 -> 2M ch 12 -> 1M ch 39
        // while preserving upper init/TX bits and DIR bits.
        let base = 0x1080_0100u32;
        let reg_1m =
            (base & !RFCTRL_MODE_MASK) | Ch583Radio::rfctrl_value(PhyMode::Rate1m, 37, false);
        assert_eq!(reg_1m & rfctrl::PHY_MASK, rfctrl::PHY_1M);
        assert_eq!(reg_1m & rfctrl::CH_MASK, 37);
        assert_eq!(reg_1m & !RFCTRL_MODE_MASK, base);

        let reg_2m =
            (reg_1m & !RFCTRL_MODE_MASK) | Ch583Radio::rfctrl_value(PhyMode::Rate2m, 12, false);
        assert_eq!(reg_2m & rfctrl::PHY_MASK, rfctrl::PHY_2M);
        assert_eq!(reg_2m & rfctrl::CODING_MASK, 0);
        assert_eq!(reg_2m & rfctrl::CH_MASK, 12);
        assert_eq!(reg_2m & !RFCTRL_MODE_MASK, base);

        let reg_back =
            (reg_2m & !RFCTRL_MODE_MASK) | Ch583Radio::rfctrl_value(PhyMode::Rate1m, 39, false);
        assert_eq!(reg_back & rfctrl::PHY_MASK, rfctrl::PHY_1M);
        assert_eq!(reg_back & rfctrl::CH_MASK, 39);
    }

    #[test]
    fn set_phy_tracks_asymmetric_tx_and_rx() {
        let mut radio = test_radio(true);
        radio.set_phy(PhyMode::Rate2m, PhyMode::Rate1m);
        assert_eq!(radio.phy_tx, PhyMode::Rate2m);
        assert_eq!(radio.phy_rx, PhyMode::Rate1m);
        assert_eq!(radio.check_mode(radio.phy_tx), Ok(()));
        assert_eq!(radio.check_mode(radio.phy_rx), Ok(()));
    }

    #[test]
    fn dataflash_geometry_and_frame_addressing() {
        let flash = Ch583DataFlash;
        assert_eq!(flash.page_size(), 256);
        assert_eq!(DATAFLASH_END - DATAFLASH_START, 32 * 1024);

        assert!(dataflash::in_range(0, 256));
        assert!(dataflash::in_range(0x7F00, 256));
        assert!(!dataflash::in_range(0x7F00, 257));
        assert!(!dataflash::in_range(0x8000, 1));
        assert!(!dataflash::in_range(u32::MAX, 1));

        assert_eq!(dataflash::engine_addr(0), 0x000F_0000);
        assert_eq!(dataflash::engine_addr(0x7E00), 0x000F_7E00);
        assert_eq!(dataflash::engine_addr(0x7F00), 0x000F_7F00);

        for slot in Ch583DataFlash::BOND_SLOTS
            .into_iter()
            .chain(Ch583DataFlash::CLIENT_ATT_SLOTS)
        {
            assert_eq!(slot as usize % flash.page_size(), 0);
            assert!(dataflash::in_range(slot, flash.page_size()));
        }
        assert_ne!(Ch583DataFlash::BOND_SLOTS[0], Ch583DataFlash::BOND_SLOTS[1]);
        assert_ne!(
            Ch583DataFlash::CLIENT_ATT_SLOTS[0],
            Ch583DataFlash::CLIENT_ATT_SLOTS[1]
        );
    }
}
