//! CH573 LE 1M radio for advertising, scanning, single-link Peripheral
//! and Central events, and Direct Test Mode.
//!
//! The shared link loop schedules the response from the RX timestamp.
//! The start deadline and the length-dependent TX completion timeout
//! are separate. Bounded DLE stages Host data before RX in `ll::link`.
//! The P5 example documents the measured 124-octet limit and SRAM budget.
//!
//! Tables recovered from `CH573EVT/EXAM/BLE/LIB/libCH57xBLE.a`
//! (`lle.o` / `bb.o` / `rfend.o` / `dma.o` / `ip.o` / `rf_fh.o`).
//!
//! Map (same CH5xx window as CH583/585/592):
//! - DMA   `0x4000_C000`  ← buffer pointers live here (not on LLE)
//! - BB    `0x4000_C100`
//! - LLE   `0x4000_C200`
//! - AES   `0x4000_C300`
//! - RFEND `0x4000_D000`
//! - IRQs BB=`BLEB`=20, LLE=`BLEL`=21 (PAC / vector table)
//!
//! Hard constraint: SRAM is only `0x2000_3800..0x2000_8000` (18 KiB), and DMA
//! reaches just the high 16 KiB (`0x2000_4000..0x2000_8000`) because pointer
//! registers keep the low 14 bits. Low-SRAM buffers alias and read back
//! garbage.

use crate::rf::analog::{self, AnalogInit};
use crate::rf::family::caps::FamilyCaps;
use crate::rf::family::tables::{self, BbDevInit, Certainty, LleDevInit, RegInit, RfendInit};
use crate::rf::isr::IsrState;
use crate::rf::regs::{self, autocfg, bb, lle, lle_cmd, lle_irq, lle_mode, rfctrl, rfend};
use crate::rf::txrx::{tx_frame_valid, RX_DMA_MIN};
use crate::rf::{Channel, LinkRadio, PhyMode, Radio, RfCallback, RxState};
use crate::time::InstantUs;
use crate::{Error, Result};

/// Separate DMA register block (`gptrDMAReg` from `BLE_IPCoreInit`).
pub const DMA_BASE: usize = 0x4000_C000;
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

/// Inclusive start of the DMA-reachable SRAM window.
///
/// CH573 DMA address registers keep only the low 14 bits, so the engine reaches
/// `0x2000_4000 | (reg & 0x3FFF)` = the last 16 KiB of the 18 KiB SRAM. Buffers
/// below `0x4000` alias and read back garbage (see ch5xx-hal `docs/dma-window.md`).
pub const SRAM_START: usize = 0x2000_4000;
/// Exclusive end of the SRAM window.
pub const SRAM_END: usize = 0x2000_8000;

use Certainty::FromClosedDisasm as Disasm;

/// DMA-block offsets (`dma.o` / `RF_Tx` / `RF_Rx` / `ll_scan`).
///
/// `DMA_DevInit` seeds `+0x10/+0x14` from `gBleIPPara[0x14]` and
/// `+0x18/+0x1c` from `gBleIPPara[0x18]`; `llScanCreateCore` shows `[0x14]` is
/// the TX buffer and `[0x18]` the RX buffer the stack parses.
mod dma_reg {
    pub const CTRL: usize = 0x00;
    pub const CFG08: usize = 0x08;
    pub const CFG0C: usize = 0x0c;
    pub const TXBUFPTR: usize = 0x10;
    /// BLE stack TX buffer (`ll_scan` SCAN_REQ / `ll_slave` data TX).
    pub const TXBUFPTR_ALT: usize = 0x14;
    /// BLE stack RX buffer — where received PDUs land.
    pub const RXBUFPTR: usize = 0x18;
    pub const AUX1C: usize = 0x1c;
}

/// CH573 LLE countdown / window used by `RF_Tx` (not V208 `+0x64`).
const LLE_COUNT: usize = 0x60;

/// `LLE_DevInit` absolute stores (`lle.o`).
///
/// Differs from CH583 old tables: timeouts `0x50`/`0x0A`, mask `0xC303`,
/// and an extra `+0x58 = 0xF6`. No `+0x08` clear observed in this body.
/// UNCERTAIN on silicon: PFIC unmask at the end belongs in the HAL.
pub const LLE_DEV_INIT: LleDevInit = LleDevInit {
    stores: &[
        RegInit::new(0x14, 0x50, Disasm),
        RegInit::new(0x1c, 0x0a, Disasm),
        RegInit::new(0x24, 0x8c, Disasm),
        RegInit::new(0x2c, 0x3c, Disasm),
        RegInit::new(0x34, 0x8c, Disasm),
        RegInit::new(0x3c, 0x3c, Disasm),
        RegInit::new(0x44, 0x50, Disasm),
        RegInit::new(0x4c, 0x0a, Disasm),
        RegInit::new(0x58, 0xf6, Disasm),
        RegInit::new(0x0c, 0x0000_c303, Disasm),
    ],
    crc_aa_cfg_clear_mask: None,
};

/// `BB_DevInit` highlights (`bb.o`).
///
/// `BB+0x34 = 0x152` (not CH583/V208 `0x1D0`). Full `BB+0` packing and the
/// SYS SAFE_ACCESS poke stay outside this first apply path.
pub const BB_DEV_INIT: BbDevInit = BbDevInit {
    cfg34: RegInit::new(0x34, 0x152, Disasm),
    cfg20: None,
    irqstat: None,
    cfg3c: None,
    set_bit23: false,
    set_bit28: false,
    certainty: Disasm,
};

/// RFEND markers (`rfend.o`).
///
/// `RFEND_Reset` exists but is a multi-step `+0x0C` bit bang, not a single
/// `0x1101` store. `RFEND_WaitTune` busy-waits a software countdown
/// (`0x249F2`) while polling `RFEND+0x90` — it does **not** load `LLE+0x64`.
/// TXCtune is a large 3-pass calibrate; keep the usual 3-band markers.
pub const RFEND_INIT: RfendInit = RfendInit {
    reset_pulse: None,
    dev_init_0x28: RegInit::new(0x28, 0x480, Disasm),
    // Software poll iterations in `RFEND_WaitTune`, not an LLE+0x64 store.
    wait_tune_half_us: RegInit::new(0x64, 0x0002_49f2, Disasm),
    vco_mhz: &[2401, 2440, 2480],
    certainty: Disasm,
};

/// CH573: buffer pointers are on the DMA block, not LLE.
pub const CAPS: FamilyCaps = FamilyCaps {
    bb_base: BB_BASE,
    lle_base: LLE_BASE,
    aes_base: AES_BASE,
    rfend_base: RFEND_BASE,
    irq_bb: IRQ_BB,
    irq_lle: IRQ_LLE,
    bufptr_base: DMA_BASE,
    tx_bufptr_off: dma_reg::TXBUFPTR,
    rx_bufptr_off: dma_reg::RXBUFPTR,
    sram_start: SRAM_START,
    sram_end: SRAM_END,
    vco_mhz: RFEND_INIT.vco_mhz,
    wait_tune_half_us: RFEND_INIT.wait_tune_half_us.value,
};

/// EVT TX power levels (`CH57xBLE_LIB.h`), ±2 dBm.
///
/// Each variant is the code `LL_SetTxPowerLevel` programs into
/// `BB+0x00[13:8]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum TxPower {
    Minus20Dbm = 0x01,
    Minus14Dbm = 0x03,
    Minus8Dbm = 0x07,
    Minus4Dbm = 0x0b,
    #[default]
    ZeroDbm = 0x14,
    Plus1Dbm = 0x17,
    Plus2Dbm = 0x1a,
    Plus3Dbm = 0x1f,
    Plus4Dbm = 0x25,
    Plus5Dbm = 0x32,
}

impl TxPower {
    /// Raw EVT code as written to the RFCTRL power field.
    pub const fn code(self) -> u8 {
        self as u8
    }
}

/// CH573 LE 1M backend with a separate DMA block and timed link responses.
#[derive(Debug)]
pub struct Ch573Radio {
    channel: Channel,
    phy_tx: PhyMode,
    phy_rx: PhyMode,
    whiten_disabled: bool,
    encrypt: bool,
    tx_power: TxPower,
    access_address: u32,
    crc_init: u32,
    isr: IsrState,
    rx_dma: *mut u8,
    rx_dma_len: usize,
    /// Caller buffer armed by the current RX window.
    rx_buf: *mut u8,
    rx_buf_len: usize,
    /// `BB_IRQLibHandler` reloads `LLE+0x60` once per window.
    rx_reloaded: bool,
    /// `LinkRadio` capture path already reloaded this window.
    link_reloaded: bool,
    /// A scheduled TX can be paired with the next RX arm in this event.
    link_tx_pending: bool,
    /// `FILTMEAS[4:0]` that `RFEND_RXFilter` wrote into `CFG50`.
    rx_filter_code: u8,
    /// Whether `RFEND_RXFilter` saw the measurement-ready bit.
    rx_filter_ok: bool,
}

/// Result of servicing an armed RX window with [`Ch573Radio::rx_poll`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxPoll {
    /// Still listening; poll again.
    Armed,
    /// The window drained without a PDU.
    Timeout,
    /// A PDU completed; `len` is the PDU length byte, `rssi` in dBm.
    ///
    /// `rssi` is the hardware byte at `((len + 5) & 0x1fc) + 2` in the DMA
    /// buffer — the byte vendor `ble_ll_chkcrc` hands to `ll_scan_rx`. On the
    /// board it equals `(BB+0x30 >> 15) as i8` (field `bits[22:15]`, no
    /// calibration), matching cnlohr's iSLER; the V2.20 `BLE_ReadRssi`
    /// helper in `bb.o` shifts by 12 and does not reproduce it.
    ///
    /// `crc_ok` is `BB+0x38` bit5 sampled when `RX_DONE` is seen — exactly the
    /// bit vendor `ble_ll_chkcrc` returns as its CRC status (`(BB+0x38 >> 5)
    /// & 1`), not a software threshold.
    Done { len: u8, rssi: i8, crc_ok: bool },
}

/// `BB+0x38` events the vendor `BB_IRQLibHandler` serves.
const BB_PAYLOAD_EVENT: u32 = 0x40;
const BB_TIMER1_EVENT: u32 = 0x02;
const BB_TIMER2_EVENT: u32 = 0x10;
/// Sticky CRC-error flag; `ble_ll_chkcrc` tests `(BB+0x38 >> 5) & 1`.
const BB_CRC_ERR: u32 = 0x20;
/// Stale BB events a fresh arm must drop. A TX window's GUARD/COUNT leaves
/// TIMER1 asserted; the first poll of the next window would then park it
/// (`MODE=0x45`) and the whole listen stays deaf.
const BB_STALE_EVENTS: u32 = BB_PAYLOAD_EVENT | BB_CRC_ERR | BB_TIMER1_EVENT | BB_TIMER2_EVENT;

// Soft state only; MMIO runs through fixed bases.
unsafe impl Send for Ch573Radio {}

/// Interrupt-enable bit in `mstatus`.
#[cfg(target_arch = "riscv32")]
const MSTATUS_MIE: usize = 1 << 3;

#[cfg(target_arch = "riscv32")]
#[inline(always)]
unsafe fn mask_irq() -> usize {
    let mstatus: usize;
    unsafe { core::arch::asm!("csrrci {}, mstatus, 8", out(reg) mstatus) };
    mstatus & MSTATUS_MIE
}

#[cfg(not(target_arch = "riscv32"))]
#[inline(always)]
unsafe fn mask_irq() -> usize {
    0
}

#[cfg(target_arch = "riscv32")]
#[inline(always)]
unsafe fn unmask_irq(saved: usize) {
    if saved != 0 {
        unsafe { core::arch::asm!("csrsi mstatus, 8") };
    }
}

#[cfg(not(target_arch = "riscv32"))]
#[inline(always)]
unsafe fn unmask_irq(_saved: usize) {}

/// Run `body` inside one SAFE_ACCESS window with interrupts masked.
///
/// An interrupt between the key writes and the protected access ends the
/// window: the write is dropped, and the access that follows may fault.
/// `ch585` wraps every window the same way (`unlocked()`).
#[inline(always)]
unsafe fn safe_access<R>(body: impl FnOnce() -> R) -> R {
    const SAFE_ACCESS: usize = 0x4000_1040;
    unsafe {
        let saved = mask_irq();
        core::ptr::write_volatile(SAFE_ACCESS as *mut u8, 0x57);
        core::ptr::write_volatile(SAFE_ACCESS as *mut u8, 0xa8);
        let out = body();
        core::ptr::write_volatile(SAFE_ACCESS as *mut u8, 0);
        unmask_irq(saved);
        out
    }
}

impl Ch573Radio {
    /// Own a DMA-capable RX scratch; must sit inside [`CAPS`] SRAM.
    pub fn new(rx_dma: &'static mut [u8]) -> Result<Self> {
        let ptr = rx_dma.as_mut_ptr() as usize;
        if rx_dma.len() < RX_DMA_MIN || ptr & 0x3 != 0 || !CAPS.contains_dma(ptr, rx_dma.len()) {
            return Err(Error::InvalidState);
        }
        Ok(Self {
            channel: 0xff,
            phy_tx: PhyMode::Rate1m,
            phy_rx: PhyMode::Rate1m,
            whiten_disabled: false,
            encrypt: false,
            tx_power: TxPower::ZeroDbm,
            access_address: 0x8e89_bed6,
            crc_init: 0x55_5555,
            isr: IsrState::default(),
            rx_dma: rx_dma.as_mut_ptr(),
            rx_dma_len: rx_dma.len(),
            rx_buf: core::ptr::null_mut(),
            rx_buf_len: 0,
            rx_reloaded: false,
            link_reloaded: false,
            link_tx_pending: false,
            rx_filter_code: 0,
            rx_filter_ok: false,
        })
    }

    /// Select the TX power level; [`Radio::init`] programs it.
    ///
    /// The PA tune done at init is bound to the level: on the bench, moving
    /// to a lower level on a running radio left the output inaudible, so
    /// this only records the value. Re-run `init` to change it live.
    pub fn set_tx_power(&mut self, power: TxPower) {
        self.tx_power = power;
    }

    /// Program `RFCTRL[13:8]` and the aux rail rule from `BB_DevInit` /
    /// `LL_SetTxPowerLevel`.
    fn apply_tx_power(&self) {
        const AUX_POWER_ADJ: usize = 0x4000_1022;
        let code = u32::from(self.tx_power.code() & 0x3f);
        unsafe {
            // `BB_DevInit` does `lui 0x1008` → `0x0100_8000` (bit24|bit15);
            // the old `0x1008_0000` (bit28|bit19) was the same digits shifted.
            let v = (regs::read(BB_BASE, bb::RFCTRL) | 0x0100_8000) & !0x0000_3f00 | (code << 8);
            regs::write(BB_BASE, bb::RFCTRL, v);

            // SAFE_ACCESS window: aux rail boost only above 0 dBm.
            safe_access(|| {
                let adj = core::ptr::read_volatile(AUX_POWER_ADJ as *const u16);
                let adj = if code > 0x14 { adj | 0x10 } else { adj & !0x10 };
                core::ptr::write_volatile(AUX_POWER_ADJ as *mut u16, adj);
            });

            // Vendor mirrors the level into RFEND when CFG54 bit9 asks for it.
            if regs::read(RFEND_BASE, rfend::CFG54) & 0x200 != 0 {
                regs::rmw(RFEND_BASE, rfend::CFG10, 0x0000_3f00, code << 8);
            }
        }
    }

    fn lle_dev_init(&mut self) {
        unsafe {
            tables::apply_stores(LLE_BASE, LLE_DEV_INIT.stores);
        }
    }

    /// DMA bufptr fields take a 16-bit offset from `0x2000_0000`.
    fn dma_off(ptr: usize) -> u32 {
        (ptr as u32) & 0xfffc
    }

    /// `DMA_DevInit` enables + seed RX/TX ptrs (`dma.o`).
    ///
    /// EVT seeds +0x10/+0x14 and +0x18/+0x1c from `gBleIPPara` buffers; we
    /// point all four at the owned RX scratch until per-transfer programming.
    fn dma_dev_init(&mut self) {
        let off = Self::dma_off(self.rx_dma as usize);
        unsafe {
            regs::write(DMA_BASE, dma_reg::TXBUFPTR, off);
            regs::write(DMA_BASE, dma_reg::TXBUFPTR_ALT, off);
            regs::write(DMA_BASE, dma_reg::RXBUFPTR, off);
            regs::write(DMA_BASE, dma_reg::AUX1C, off);
            // OR enables in EVT order: +0x08/+0x0c |= 0x2000, then |= 0x1000;
            // +0x00 |= 0x02 then |= 0x20.
            regs::rmw(DMA_BASE, dma_reg::CFG08, 0, 0x2000);
            regs::rmw(DMA_BASE, dma_reg::CFG0C, 0, 0x2000);
            regs::rmw(DMA_BASE, dma_reg::CFG08, 0, 0x1000);
            regs::rmw(DMA_BASE, dma_reg::CFG0C, 0, 0x1000);
            regs::rmw(DMA_BASE, dma_reg::CTRL, 0, 0x02);
            regs::rmw(DMA_BASE, dma_reg::CTRL, 0, 0x20);
        }
        let _ = self.rx_dma_len;
    }

    /// `RFEND_Reset` — pulse `+0x0C` bits with short settles (`rfend.o`).
    fn rfend_reset(&mut self) {
        fn settle() {
            for _ in 0..20 {
                core::hint::spin_loop();
            }
        }
        // Exact EVT order: tone bit12 {1,0,1}, bit0 {1,0,1}, bit8 {1,0,1}.
        for &(mask, val) in &[
            (0, 0x1000u32),
            (0x1000, 0),
            (0, 0x1000),
            (0, 0x1),
            (0x1, 0),
            (0, 0x1),
            (0, 0x100),
            (0x100, 0),
            (0, 0x100),
        ] {
            unsafe { regs::rmw(RFEND_BASE, rfend::CFG0C, mask, val) };
            settle();
        }
    }

    /// Absolute `+0x28` plus the dense RMW block from `RFEND_DevInit`.
    fn rfend_dev_init_abs(&mut self) {
        self.rfend_reset();
        unsafe {
            regs::write(RFEND_BASE, rfend::CFG28, RFEND_INIT.dev_init_0x28.value);

            // +0x48
            regs::rmw(RFEND_BASE, rfend::CFG48, 0x7000_0000, 0x2000_0000);
            regs::rmw(RFEND_BASE, rfend::CFG48, 0x0700_0000, 0x0400_0000);
            regs::rmw(RFEND_BASE, rfend::CFG48, 0x0000_000f, 0x0000_0009);
            regs::rmw(RFEND_BASE, rfend::CFG48, 0x0007_0000, 0);
            regs::rmw(RFEND_BASE, rfend::CFG48, 0, 0x8000_0000);

            // +0x4c
            regs::rmw(RFEND_BASE, rfend::CFG4C, 0x7, 0x3);
            regs::rmw(RFEND_BASE, rfend::CFG4C, 0x70, 0x30);
            regs::rmw(RFEND_BASE, rfend::CFG4C, 0x700, 0x300);
            regs::rmw(RFEND_BASE, rfend::CFG4C, 0x0100_0000, 0);
            regs::rmw(RFEND_BASE, rfend::CFG4C, 0, 0x0200_0000);

            // +0x50 / +0x54
            regs::rmw(RFEND_BASE, rfend::CFG50, 0x0000_f000, 0x0000_4000);
            regs::rmw(RFEND_BASE, rfend::CFG54, 0xf, 0xc);
            regs::rmw(RFEND_BASE, rfend::CFG54, 0, 0x80);
            regs::rmw(RFEND_BASE, rfend::CFG54, 0x0001_0000, 0);

            // +0x3c
            regs::rmw(RFEND_BASE, 0x3c, 0x0000_f000, 0x0000_8000);
            regs::rmw(RFEND_BASE, 0x3c, 0x0700_0000, 0x0200_0000);
            regs::rmw(RFEND_BASE, 0x3c, 0xe000_0000, 0x4000_0000);

            // +0x2c (FREQMODE)
            regs::rmw(RFEND_BASE, rfend::FREQMODE, 0, 0x0070_0000);
            regs::rmw(RFEND_BASE, rfend::FREQMODE, 0x0700_0000, 0);
            regs::rmw(RFEND_BASE, rfend::FREQMODE, 0x0000_3000, 0x0000_2000);
            regs::rmw(RFEND_BASE, rfend::FREQMODE, 0x0003_0000, 0x0002_0000);

            // +0x30
            regs::rmw(RFEND_BASE, rfend::CFG30, 0xf, 0);
            regs::rmw(RFEND_BASE, rfend::CFG30, 0xf0, 0);
            regs::rmw(RFEND_BASE, rfend::CFG30, 0x700, 0);
            regs::rmw(RFEND_BASE, rfend::CFG30, 0, 0x0070_0000);
            regs::rmw(RFEND_BASE, rfend::CFG30, 0x7000_0000, 0x5000_0000);

            // +0x38
            regs::rmw(RFEND_BASE, rfend::CFG38, 0x00f8_0000, 0x0018_0000);
            regs::rmw(RFEND_BASE, rfend::CFG38, 0, 0x8000_0000);

            for _ in 0..100 {
                core::hint::spin_loop();
            }
        }
    }

    /// `BB_DevInit` — RFCTRL power/trig, AUTOCFG, RXCFG18, CFG34, AUX_POWER.
    fn bb_dev_init_abs(&mut self) {
        self.apply_tx_power();
        unsafe {
            regs::write(BB_BASE, bb::AUTOCFG, 0x0001_0e78);
            regs::rmw(BB_BASE, bb::RXCFG18, 0, 0x8000);
            regs::rmw(BB_BASE, bb::RXCFG18, 0x7f80, 0x3500);
            // Vendor's latch also has RXCFG18 bit0 set, but no vendor site ORs
            // it (cal side effect). Ours stays 0; arming preserves whatever it is.
            regs::write(
                BB_BASE,
                BB_DEV_INIT.cfg34.offset as usize,
                BB_DEV_INIT.cfg34.value,
            );
        }
    }

    fn engine_stop(&mut self) {
        unsafe {
            // EVT `ble_ll_hw_api_shut`/`RF_Rx`: drop the mode direction bits,
            // request a forced stop, then wait for the engine to report idle.
            regs::rmw(LLE_BASE, lle::MODE, lle_mode::DIR_MASK, 0);
            regs::rmw(LLE_BASE, lle::CMD, 0, lle_cmd::FORCE_STOP);
            for _ in 0..10_000 {
                let cmd = regs::read(LLE_BASE, lle::CMD);
                if cmd & (lle_cmd::BUSY_MASK | lle_cmd::FORCE_STOP) == 0 {
                    break;
                }
            }
        }
    }

    #[inline(always)]
    fn finish_shutdown(&mut self) {
        unsafe {
            // Only SHUT (bit7): bits[13:8] carry the TX power level on CH573.
            regs::rmw(BB_BASE, bb::RFCTRL, rfctrl::SHUT, rfctrl::SHUT);
            let fectrl = regs::read(RFEND_BASE, rfend::FECTRL);
            regs::write(RFEND_BASE, rfend::FECTRL, fectrl & rfend::FECTRL_SHUT_MASK);
            regs::write(LLE_BASE, lle::MODE, 0);
        }
        self.isr.clear_rx_flags();
        self.rx_buf = core::ptr::null_mut();
        self.rx_buf_len = 0;
        self.rx_reloaded = false;
        isr::armed_store(false);
    }

    /// LLE IRQ flags are plain read/write: clear by writing the bits back as 0.
    fn clear_lle_irq(bits: u32) {
        unsafe {
            let v = regs::read(LLE_BASE, lle::IRQSTAT);
            regs::write(LLE_BASE, lle::IRQSTAT, v & !bits);
        }
    }

    fn program_channel(&mut self, channel: Channel) {
        let whiten = if self.whiten_disabled {
            rfctrl::WHITEN_OFF
        } else {
            0
        };
        unsafe {
            // BLE channel-number mode: clear FREQMODE bits[1:0] (`ll_advertise_tx`).
            regs::rmw(RFEND_BASE, rfend::FREQMODE, 0x3, 0);
            // ADV RXCFG18 (`ll_advertise_tx`): clear bits[26:24], set bit25,
            // low: vendor `andi -0x7d` clears bits[6:2] and keeps bits[1:0].
            regs::rmw(BB_BASE, bb::RXCFG18, 0x0700_0000, 0x0200_0000);
            regs::rmw(BB_BASE, bb::RXCFG18, 0x7c, 0x18);
            let rfctrl_v = regs::read(BB_BASE, bb::RFCTRL);
            // EVT `ble_ll_hw_api_rx` uses `andi -128`: clear bits[6:0], keep bit7.
            // Clearing bit7 here cost ~27 dB of RX level (2026-11-29 same-board A/B).
            let v = (rfctrl_v & !0x7f) | (u32::from(channel) & rfctrl::CH_MASK) | whiten;
            regs::write(BB_BASE, bb::RFCTRL, v);
        }
        self.channel = channel;
    }

    fn apply_aa_crc_regs(&self) {
        unsafe {
            regs::write(BB_BASE, bb::ACCESSADDR, self.access_address);
            regs::write(BB_BASE, bb::CRCINIT, self.crc_init & 0x00ff_ffff);
        }
    }

    /// Clear `RB_SLP_CLK_BLE` so the RF block is clocked (SAFE_ACCESS).
    fn ble_clock_on(&mut self) {
        const SLP_CLK_OFF1: usize = 0x4000_100d;
        unsafe {
            safe_access(|| {
                let v = core::ptr::read_volatile(SLP_CLK_OFF1 as *const u8);
                core::ptr::write_volatile(SLP_CLK_OFF1 as *mut u8, v & !0x80);
            });
        }
    }

    // Bit 9 arrives at TX completion. Keep the legacy guard through the
    // maximum advertising payload, then add 8 us per extra LE 1M octet.
    const fn tx_done_timeout_us(payload_len: u8) -> u32 {
        500 + payload_len.saturating_sub(37) as u32 * 8
    }

    /// 1M airtime window (half-µs).
    fn tx_window_half_us(payload_len: u8) -> u32 {
        // EVT RF_Tx: `(len << 4) + 0x1cc`; ADV paths use `+0x118`, but this
        // stays the wider RF_Tx window on purpose (extra completion margin).
        let air = (u32::from(payload_len) << 4).saturating_add(0x1cc);
        air.max(0x200)
    }

    /// `ll_advertise_tx` count window: airtime plus a short margin, so the
    /// completion lands close to the real end of the advertisement.
    ///
    /// `0x118` is air (`0xA0`) plus the vendor's 60 us margin; the responder
    /// needs the RX arm to follow the advertisement sooner, so it uses `0xF0`
    /// (40 us).
    fn tx_window_half_us_adv(payload_len: u8) -> u32 {
        (u32::from(payload_len) << 4).saturating_add(0x0f0)
    }

    /// `RFEND_TXCtune` — bands `0xC0/0xE7/0xD3` (2401/2480/2440 order).
    fn rf_txctune<T: InstantUs>(&mut self, clock: &T) -> Result<()> {
        /// EVT band codes written to `RFEND+0x38[15:8]`.
        const TXCTUNE_BANDS: [u8; 3] = [0xc0, 0xe7, 0xd3];
        /// Maps loop index → sample slot {2401, 2440, 2480} = {0, 2, 1}.
        const TXCTUNE_SAMPLE_INDEX: [usize; 3] = [0, 2, 1];
        let mut co = [0u8; 3];
        let mut ga = [0u8; 3];

        // EVT `RFEND_WaitTune` polls TUNE_CO ready bits with a software budget
        // (`0x249F2`); it does **not** arm LLE+0x64. Use a wall-clock bound.
        let wait_us = 50_000u32;

        unsafe {
            regs::rmw(RFEND_BASE, rfend::TUNE, 0x100, 0);
            regs::rmw(RFEND_BASE, rfend::CFG28, 0x1000, 0);
            regs::rmw(RFEND_BASE, rfend::FREQMODE, 0x10, 0);
            regs::rmw(RFEND_BASE, rfend::FECTRL, 0, 0x2_0000);
            regs::rmw(RFEND_BASE, rfend::TUNE, 0, rfend::TUNE_FILT);

            for (i, &band) in TXCTUNE_BANDS.iter().enumerate() {
                let sample = TXCTUNE_SAMPLE_INDEX[i];
                regs::rmw(RFEND_BASE, rfend::TUNE, rfend::TUNE_TRIG, 0);
                regs::rmw(
                    RFEND_BASE,
                    rfend::CFG38,
                    !rfend::BANDCODE_MASK,
                    (u32::from(band)) << rfend::BANDCODE_SHIFT,
                );
                regs::rmw(RFEND_BASE, rfend::TUNE, 0, rfend::TUNE_TRIG);
                let started = clock.now_us();
                loop {
                    let st = regs::read(RFEND_BASE, rfend::TUNE_CO);
                    if (st & rfend::TUNE_READY) == rfend::TUNE_READY {
                        break;
                    }
                    if clock.now_us().wrapping_sub(started) >= wait_us {
                        regs::rmw(RFEND_BASE, rfend::TUNE, 0x11, 0);
                        regs::rmw(RFEND_BASE, rfend::CFG28, 0, 0x1000);
                        regs::rmw(RFEND_BASE, rfend::FREQMODE, 0, 0x10);
                        return Err(Error::Timeout);
                    }
                }
                co[sample] = (regs::read(RFEND_BASE, rfend::TUNE_CO) & rfend::TUNE_CO_MASK) as u8;
                ga[sample] = ((regs::read(RFEND_BASE, rfend::TUNE_GA) >> rfend::TUNE_GA_SHIFT)
                    & rfend::TUNE_GA_MASK) as u8;
            }

            let co_low = i32::from(co[0]) - i32::from(co[1]);
            let co_high = i32::from(co[1]) - i32::from(co[2]);
            let ga_low = i32::from(ga[0]) - i32::from(ga[1]);
            let ga_high = i32::from(ga[1]) - i32::from(ga[2]);

            for i in 0..40usize {
                analog::nibble_write(RFEND_BASE, rfend::VCOTAB, i, co_low * (39 - i as i32) / 39);
            }
            for i in 1..=42usize {
                analog::nibble_write(RFEND_BASE, rfend::VCOTAB, 39 + i, co_high * i as i32 / 40);
            }
            for i in 0..10usize {
                analog::nibble_write(
                    RFEND_BASE,
                    rfend::VCOTAB_GA,
                    2 + i,
                    analog::tune_div(ga_high * (10 - i as i32), co_high) | 8,
                );
            }
            analog::nibble_write(RFEND_BASE, rfend::VCOTAB_GA, 12, 0);
            for i in 1..=10usize {
                analog::nibble_write(
                    RFEND_BASE,
                    rfend::VCOTAB_GA,
                    12 + i,
                    analog::tune_div(ga_low * i as i32, co_low),
                );
            }

            regs::rmw(RFEND_BASE, rfend::TUNE, rfend::TUNE_FILT, 0);
            regs::rmw(RFEND_BASE, rfend::TUNE, rfend::TUNE_TRIG, 0);
            regs::rmw(RFEND_BASE, rfend::CFG28, 0, 0x1000);
            regs::rmw(RFEND_BASE, rfend::FREQMODE, 0, 0x10);
            regs::rmw(RFEND_BASE, rfend::CFG38, 0x3f, u32::from(co[1]));
            regs::rmw(
                RFEND_BASE,
                rfend::CFG38,
                0x7f00_0000,
                u32::from(ga[1]) << 24,
            );
        }
        Ok(())
    }

    /// `RFEND_RXFilter` (`rfend.o`): filter code into `CFG50[4:0]`, CAL mode.
    fn rfend_rx_filter<T: InstantUs>(&mut self, clock: &T) -> Result<()> {
        unsafe {
            // EVT clears `CFG50` bit16 (0xFFFEFFFF) before measuring.
            regs::rmw(RFEND_BASE, rfend::CFG50, 0x1_0000, 0);
            regs::rmw(RFEND_BASE, rfend::FECTRL, 0, rfend::FECTRL_RXFILT);
            regs::rmw(RFEND_BASE, rfend::CFG0C, 0, 0x10);
            regs::rmw(RFEND_BASE, rfend::CFG0C, 0x10, 0);
            for _ in 0..4 {
                core::hint::spin_loop();
            }
            // Vendor sets CFG0C bit4 a second time after the settle and leaves
            // it set; without it the measurement code is not stable.
            regs::rmw(RFEND_BASE, rfend::CFG0C, 0, 0x10);
            // EVT sets TUNE bit12 and never clears it.
            regs::rmw(RFEND_BASE, rfend::TUNE, 0, 0x1000);
            let start = clock.now_us();
            while regs::read(RFEND_BASE, rfend::FILTMEAS) & rfend::FILTMEAS_RDY == 0 {
                if clock.now_us().wrapping_sub(start) >= 200_000 {
                    self.rx_filter_ok = false;
                    return Err(Error::Timeout);
                }
            }
            regs::rmw(RFEND_BASE, rfend::CFG50, 0, rfend::CFG50_FILT_EN);
            let code = regs::read(RFEND_BASE, rfend::FILTMEAS);
            regs::rmw(RFEND_BASE, rfend::CFG50, 0x1f, code & rfend::FILTMEAS_MASK);
            self.rx_filter_code = (code & rfend::FILTMEAS_MASK) as u8;
            regs::rmw(RFEND_BASE, rfend::FECTRL, rfend::FECTRL_RXFILT, 0);
        }
        self.rx_filter_ok = true;
        Ok(())
    }

    /// `CFG50[4:0]` written by the last `RFEND_RXFilter`.
    pub fn rx_filter_code(&self) -> u8 {
        self.rx_filter_code
    }

    /// Whether the last `RFEND_RXFilter` reached the ready bit.
    pub fn rx_filter_calibrated(&self) -> bool {
        self.rx_filter_ok
    }

    /// `RFEND_RXAdc` (`rfend.o`, `gModeAdc == 0`): min ADC code into
    /// `CFG58[10:7]`, CAL mode.
    fn rfend_rx_adc<T: InstantUs>(&mut self, clock: &T) -> Result<()> {
        const MEAS: usize = 0x8c;
        let mut min = 0xfu32;
        let mut nonzero = 0u32;
        unsafe {
            // EVT clears `CFG58` bit16 (0xFFFEFFFF) before measuring.
            regs::rmw(RFEND_BASE, rfend::CFG58, 0x1_0000, 0);
            regs::rmw(RFEND_BASE, rfend::FECTRL, 0, rfend::FECTRL_RXADC);
            for _ in 0..16 {
                regs::rmw(RFEND_BASE, rfend::CFG0C, 0x100, 0);
                regs::rmw(RFEND_BASE, rfend::TUNE, 0, rfend::TUNE_RXADC);
                regs::rmw(RFEND_BASE, rfend::CFG0C, 0, 0x100);
                let start = clock.now_us();
                while regs::read(RFEND_BASE, MEAS) & 0x100 == 0 {
                    if clock.now_us().wrapping_sub(start) >= 10_000 {
                        return Err(Error::Timeout);
                    }
                }
                let code = regs::read(RFEND_BASE, MEAS) & 0xf;
                // Stop the ADC sample: vendor clears TUNE bit16, not bit12.
                regs::rmw(RFEND_BASE, rfend::TUNE, rfend::TUNE_RXADC, 0);
                if code != 0xf {
                    nonzero += 1;
                }
                min = min.min(code);
                if nonzero == 3 {
                    break;
                }
            }
            // EVT normalises the min code before storing it.
            let code = if nonzero == 0 {
                0x280 >> 7
            } else if min > 8 {
                min - 3
            } else if min > 4 {
                min - 2
            } else if min > 1 {
                min - 1
            } else if min == 0 {
                3
            } else {
                min
            };
            regs::rmw(RFEND_BASE, rfend::CFG58, 0x780, code << 7);
        }
        Ok(())
    }

    /// `BB_IRQLibHandler` reload value: the payload window grows with the
    /// buffer (`(maxlen + 7) << 4`, EVT `RF_Rx` / `ble_ll_hw_api_rx`).
    fn rx_reload_count(buf_len: usize) -> u32 {
        let max_payload = buf_len.saturating_sub(8).min(0xff) as u32;
        ((max_payload.max(18) + 7) << 4).max(0x1b8)
    }

    /// Buffer offset of the RSSI byte: vendor `ble_ll_chkcrc` finds the status
    /// word at `(len + 5) & 0x1fc` and copies the byte right after it as RSSI.
    fn rx_rssi_off(len: u8) -> usize {
        ((len as usize + 5) & 0x1fc) + 2
    }

    /// Service BB/LLE flags for the window at `buf` and report its state.
    ///
    /// Mirrors EVT `BB_IRQLibHandler` plus the LLE RX branch. The BB payload
    /// event reloads `LLE+0x60`; without that reload the engine never DMAs the
    /// PDU, so this must run repeatedly while a window is open.
    unsafe fn service_window(buf: *mut u8, buf_len: usize, reloaded: &mut bool) -> RxPoll {
        // Free-running listens have no `LLE+0x60` countdown to reload or wait on.
        let free_run = isr::FREE_RUN.load(core::sync::atomic::Ordering::Relaxed);
        unsafe {
            // LLE first, then BB: if a frame completes between the two reads,
            // the BB sample still carries that frame's final CRC bit.
            let st = regs::read(LLE_BASE, lle::IRQSTAT);
            let bb = regs::read(BB_BASE, bb::IRQSTAT);
            if st & (lle_irq::RX_DONE | lle_irq::RX_PKT) != 0 {
                let cap = isr::LINK_CAPTURE_TICKS.load(core::sync::atomic::Ordering::Relaxed);
                if cap != 0 {
                    // SysTick counts down on CH573.
                    isr::LINK_DONE_LAG_TICKS.store(
                        cap.wrapping_sub(now_ticks()),
                        core::sync::atomic::Ordering::Relaxed,
                    );
                }
                // Read the PDU before clearing: once RX_DONE drops the engine
                // may start writing the next frame into the same buffer.
                let (len, rssi) = if buf.is_null() {
                    (0, 0)
                } else {
                    let len = core::ptr::read_volatile(buf.add(1));
                    let off = Self::rx_rssi_off(len);
                    let rssi = if off < buf_len {
                        core::ptr::read_volatile(buf.add(off)) as i8
                    } else {
                        0
                    };
                    (len, rssi)
                };
                // Sample a fresh word: the frame may have completed between
                // the reads above, so the earlier `bb` could predate its CRC.
                let bb = regs::read(BB_BASE, bb::IRQSTAT);
                let crc_ok = bb & BB_CRC_ERR == 0;
                // Publish for the `Radio::rssi`/`crc_ok` accessors on both the
                // ISR and the poll path.
                let bb30 = regs::read(BB_BASE, bb::RSSICFO);
                isr::RSSI.store(rssi, core::sync::atomic::Ordering::Relaxed);
                isr::CRC_OK.store(crc_ok, core::sync::atomic::Ordering::Relaxed);
                isr::BB_DONE.store(bb, core::sync::atomic::Ordering::Relaxed);
                isr::BB30_DONE.store(bb30, core::sync::atomic::Ordering::Relaxed);
                // Vendor-style whole-word `~mask` clear: ones leave the other
                // bits alone, so a bit that asserts after the read survives.
                regs::write(BB_BASE, bb::IRQSTAT, !(BB_PAYLOAD_EVENT | BB_CRC_ERR));
                Self::clear_lle_irq(0xffff);
                return RxPoll::Done { len, rssi, crc_ok };
            }
            if bb & BB_PAYLOAD_EVENT != 0 {
                isr::LINK_CAPTURE_TICKS.store(now_ticks(), core::sync::atomic::Ordering::Relaxed);
                // Clear only the payload event: this driver samples the CRC
                // bit at RX_DONE, and a snapshot-based write could clear a
                // CRC error that asserts before the write lands.
                regs::write(BB_BASE, bb::IRQSTAT, !BB_PAYLOAD_EVENT);
                if !free_run && !*reloaded {
                    regs::write(LLE_BASE, LLE_COUNT, Self::rx_reload_count(buf_len));
                    *reloaded = true;
                }
            }
            if bb & BB_TIMER1_EVENT != 0 {
                // EVT parks the engine in RX briefly (`0x45`) on this timer.
                regs::write(BB_BASE, bb::IRQSTAT, !BB_TIMER1_EVENT);
                for _ in 0..24 {
                    core::hint::spin_loop();
                }
                regs::write(LLE_BASE, lle::MODE, 0x45);
            }
            if bb & BB_TIMER2_EVENT != 0 {
                regs::write(BB_BASE, bb::IRQSTAT, !BB_TIMER2_EVENT);
                regs::write(LLE_BASE, lle::MODE, 0);
            }

            if !free_run && regs::read(LLE_BASE, LLE_COUNT) == 0 {
                return RxPoll::Timeout;
            }
        }
        RxPoll::Armed
    }

    /// Arm a free-running listen immediately after
    /// [`tx_basic`](Radio::tx_basic) (vendor `ble_ll_hw_api_rx` order).
    ///
    /// Unlike [`rx_basic`](Radio::rx_basic) there is no guarded countdown, so
    /// the engine listens as soon as the writes land; the window then has no
    /// hardware end, and the caller must [`shut`](Radio::shut) after its own
    /// timeout. Channel, AA and CRC are kept from the preceding TX.
    ///
    /// # Safety
    /// Same thread-context contract as `rx_basic`: not from an ISR, and only
    /// when the previous window's result has been consumed.
    pub unsafe fn rx_arm_now(&mut self, rxbuf: &mut [u8]) -> Result<()> {
        if rxbuf.is_empty() || rxbuf.as_mut_ptr() as usize & 0x3 != 0 {
            return Err(Error::InvalidState);
        }
        if !CAPS.contains_dma(rxbuf.as_mut_ptr() as usize, rxbuf.len()) {
            return Err(Error::InvalidState);
        }
        if self.channel > 39 {
            return Err(Error::InvalidState);
        }
        // `tx_basic` leaves the lines masked; keep them out while re-arming.
        unsafe {
            mask_ble_lines();
            regs::write(PFIC_BASE, PFIC_IPRR, (1 << 21) | (1 << 20));
        }
        // Only stop an engine that is still busy: the post-TX path must not
        // pay for a stop when TX_DONE already left it idle.
        if unsafe { regs::read(LLE_BASE, lle::CMD) } & lle_cmd::BUSY_MASK != 0 {
            self.engine_stop();
            if unsafe { regs::read(LLE_BASE, lle::CMD) } & lle_cmd::BUSY_MASK != 0 {
                return Err(Error::Busy);
            }
        }
        Self::clear_lle_irq(0xffff);
        unsafe {
            regs::write(BB_BASE, bb::IRQSTAT, !BB_STALE_EVENTS);
            regs::rmw(BB_BASE, bb::AUTOCFG, autocfg::ARM_MASK, 0x2);
            regs::rmw(BB_BASE, bb::RFCTRL, 0, rfctrl::INIT_BIT28);
            let rx_ptr = rxbuf.as_mut_ptr();
            self.rx_buf = rx_ptr;
            self.rx_buf_len = rxbuf.len();
            self.rx_reloaded = true;
            isr::LINK_CAPTURE_TICKS.store(0, core::sync::atomic::Ordering::Relaxed);
            isr::BUF.store(rx_ptr as usize, core::sync::atomic::Ordering::Release);
            isr::BUF_LEN.store(rxbuf.len(), core::sync::atomic::Ordering::Release);
            isr::RELOADED.store(true, core::sync::atomic::Ordering::Release);
            isr::DONE.store(false, core::sync::atomic::Ordering::Release);
            isr::TIMEOUT.store(false, core::sync::atomic::Ordering::Release);
            isr::FREE_RUN.store(true, core::sync::atomic::Ordering::Release);
            isr::armed_store(true);
            regs::write(DMA_BASE, dma_reg::RXBUFPTR, Self::dma_off(rx_ptr as usize));
            // Vendor `ble_ll_hw_api_rx` order: CMD=1 then MODE=0x59.
            regs::write(LLE_BASE, lle::CMD, lle_cmd::START_RX);
            regs::write(LLE_BASE, lle::MODE, lle_mode::RX);
        }
        if isr::INSTALLED.load(core::sync::atomic::Ordering::Acquire) {
            isr::MODE.store(isr::RX, core::sync::atomic::Ordering::Release);
            unsafe { unmask_ble_lines() };
        }
        Ok(())
    }

    /// Poll variant of [`Self::service_window`] for the window armed last.
    ///
    /// Either poll or [`rx_isr_take`], never both: the ISR shares the same
    /// window state. Do not call from an ISR of higher priority than BLE.
    pub unsafe fn rx_poll(&mut self) -> RxPoll {
        let state =
            unsafe { Self::service_window(self.rx_buf, self.rx_buf_len, &mut self.rx_reloaded) };
        if state != RxPoll::Armed {
            isr::armed_store(false);
        }
        state
    }

    /// The current counted polling window has serviced the payload event.
    /// Once reloaded, the caller can timestamp RX_DONE before `rx_poll`
    /// consumes the status and publishes the packet metadata.
    pub fn rx_payload_reloaded(&self) -> bool {
        self.rx_reloaded && !isr::FREE_RUN.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// TX one PDU and arm a free-running listen immediately after it ends.
    ///
    /// The listen opens right after the TX count window, before the SCAN_REQ
    /// of a T_IFS responder can arrive. The vendor arm's stop waits only for
    /// `FORCE_STOP`; waiting on the busy bits costs the margin.
    ///
    /// # Safety
    /// Same thread-context contract as [`Radio::tx_basic`].
    pub unsafe fn tx_then_listen<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        start_cputime: Option<u32>,
        rxbuf: &mut [u8],
    ) -> Result<()> {
        unsafe { self.tx_then_listen_inner(clock, frame, start_cputime, rxbuf, None) }
    }

    /// [`Self::tx_then_listen`] with a counted listen instead of the leftover
    /// TX-kick window.
    ///
    /// The free-running form ends with the TX kick (~200 us after the TX), so
    /// a responder that sends its reply later than that is never heard. A
    /// scanner uses this form for the post-`SCAN_REQ` window.
    ///
    /// # Safety
    /// Same thread-context contract as [`Self::tx_then_listen`].
    pub unsafe fn tx_then_listen_counted<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        start_cputime: Option<u32>,
        rxbuf: &mut [u8],
        window_half_us: u32,
    ) -> Result<()> {
        unsafe {
            self.tx_then_listen_inner(clock, frame, start_cputime, rxbuf, Some(window_half_us))
        }
    }

    unsafe fn tx_then_listen_inner<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        start_cputime: Option<u32>,
        rxbuf: &mut [u8],
        window_half_us: Option<u32>,
    ) -> Result<()> {
        if rxbuf.is_empty() || rxbuf.as_mut_ptr() as usize & 0x3 != 0 {
            return Err(Error::InvalidState);
        }
        if !CAPS.contains_dma(rxbuf.as_mut_ptr() as usize, rxbuf.len()) {
            return Err(Error::InvalidState);
        }
        // The kick window that follows the TX writes straight into the DMA
        // buffer, so point it (and the published state) there first, like
        // vendor `ble_ll_hw_api_rx` running before the advertisement TX.
        unsafe {
            let rx_ptr = rxbuf.as_mut_ptr();
            self.rx_buf = rx_ptr;
            self.rx_buf_len = rxbuf.len();
            self.rx_reloaded = true;
            isr::LINK_CAPTURE_TICKS.store(0, core::sync::atomic::Ordering::Relaxed);
            isr::BUF.store(rx_ptr as usize, core::sync::atomic::Ordering::Release);
            isr::BUF_LEN.store(rxbuf.len(), core::sync::atomic::Ordering::Release);
            regs::write(DMA_BASE, dma_reg::RXBUFPTR, Self::dma_off(rx_ptr as usize));
        }
        // SAFETY: same contract as `tx_window`; ADV count window.
        let rc = unsafe { self.tx_window(clock, frame, start_cputime, true) };
        match rc {
            Ok(()) => {
                // SAFETY: the lines are masked by `tx_window`; single-threaded.
                unsafe { self.finish_chained_rx(rxbuf, window_half_us) }
            }
            Err(e) => {
                isr::armed_store(false);
                self.engine_stop();
                unsafe {
                    regs::write(LLE_BASE, lle::MODE, 0);
                }
                Err(e)
            }
        }
    }

    /// TX one PDU through completion, without the post-TX stop/cleanup.
    ///
    /// Shared by [`Radio::tx_basic`] (adds the cleanup tail) and
    /// [`Self::tx_then_listen`] (arms RX instead). The BLE lines are masked
    /// on success and stay masked.
    // Keep the TX window in `.highcode` on every CH573 build, `small-ram`
    // included; this module is only compiled with `feature = "ch573"`.
    #[cfg_attr(
        all(
            target_arch = "riscv32",
            any(not(feature = "small-ram"), feature = "ch573")
        ),
        link_section = ".highcode"
    )]
    #[inline(never)]
    unsafe fn tx_window<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        start_cputime: Option<u32>,
        adv_timing: bool,
    ) -> Result<()> {
        if !tx_frame_valid(frame) {
            return Err(Error::InvalidState);
        }
        if self.channel > 39 {
            return Err(Error::InvalidState);
        }
        // The engine may still be finishing an RX window; stop it first.
        self.engine_stop();
        if unsafe { regs::read(LLE_BASE, lle::CMD) & lle_cmd::BUSY_MASK } != 0 {
            return Err(Error::Busy);
        }

        // Prefer an aligned in-window frame; else bounce through the caller's
        // RX scratch, which `new` already proved to be DMA-visible. A local
        // bounce buffer would inherit `Ch573Radio`'s (possibly low) address.
        let mut tx_ptr = frame.as_ptr();
        if tx_ptr as usize & 0x3 != 0 || !CAPS.contains_dma(tx_ptr as usize, frame.len()) {
            if frame.len() > self.rx_dma_len {
                return Err(Error::InvalidState);
            }
            // SAFETY: owned scratch, sized `RX_DMA_MIN`, word-aligned; TX
            // stops the engine first, so RX is not writing it.
            unsafe {
                core::ptr::copy_nonoverlapping(frame.as_ptr(), self.rx_dma, frame.len());
            }
            tx_ptr = self.rx_dma;
        }

        // Clear stale completion/arm flags *before* arming; the new window
        // raises bit9 itself and clearing it after the GUARD writes would
        // eat the kick request (intermittent 500 µs timeouts). Bit0 counts
        // too: it is the completion flag the loop below watches.
        Self::clear_lle_irq(
            lle_irq::RX_DONE | lle_irq::TX_DONE | lle_irq::CLEAR_ARM | TX_ARM_EVENT,
        );

        self.program_channel(self.channel);
        self.apply_aa_crc_regs();

        // EVT `RF_Tx` / `ll_hw_api_tx_direct_test` arm:
        // MODE=0x5a → DMA+0x10 → wait COUNT==0 → GUARD=0x8303 →
        // COUNT=airtime → GUARD=0xc303 (fires). No CMD/TX_TRIG.
        let hw_window = if adv_timing {
            Self::tx_window_half_us_adv(frame[1])
        } else {
            Self::tx_window_half_us(frame[1])
        };
        unsafe {
            // EVT only ever sets FECTRL bit17 (0x20000) for RF-on; the wider
            // `FECTRL_RF_ON` mask is a CH585 constant and can gate the PA off.
            regs::rmw(RFEND_BASE, rfend::FECTRL, 0, 0x2_0000);
            regs::write(LLE_BASE, lle::MODE, lle_mode::TX);
            // Advertising keeps the `ll_advertise_tx` pre-arm settle countdown.
            // A scheduled response has an absolute deadline instead; a
            // pre-arm on top of it pushed the air start ~80 us past it.
            let prearm = if start_cputime.is_some() { 0 } else { 0xa0 };
            regs::write(LLE_BASE, LLE_COUNT, prearm);
            // `ll_advertise_tx` stores ADV TXCFG `0x1f` at LLE+0x04.
            regs::write(LLE_BASE, lle::CRC_AA_CFG, 0x1f);
            // Clear AUTOCFG arm bits and RFCTRL bit28 like the ADV path.
            regs::rmw(BB_BASE, bb::AUTOCFG, autocfg::ARM_MASK, 0);
            regs::rmw(BB_BASE, bb::RFCTRL, 0x1000_0000, 0);
            regs::write(DMA_BASE, dma_reg::TXBUFPTR, Self::dma_off(tx_ptr as usize));
        }

        if let Some(start) = start_cputime {
            loop {
                let now = clock.now_us();
                if now.wrapping_sub(start) as i32 >= 0 {
                    if now.wrapping_sub(start) > 10 {
                        return Err(Error::Late);
                    }
                    break;
                }
            }
        }

        // Wait for the pre-arm countdown, then GUARD/COUNT fire.
        let drain_deadline = clock.now_us().wrapping_add(2_000);
        while unsafe { regs::read(LLE_BASE, LLE_COUNT) } != 0 {
            if clock.now_us().wrapping_sub(drain_deadline) as i32 >= 0 {
                break;
            }
        }
        unsafe {
            regs::write(LLE_BASE, lle::GUARD, 0x0000_8303);
            regs::write(LLE_BASE, LLE_COUNT, hw_window);
            regs::write(LLE_BASE, lle::GUARD, 0x0000_c303);
        }
        unsafe {
            // EVT `ll_tx_set_wait_finish` pokes CMD=2 to start the TX.
            regs::write(LLE_BASE, lle::CMD, 0x2);
            isr::TX_START_TICKS.store(now_ticks(), core::sync::atomic::Ordering::Relaxed);
        }

        // TX is polling-only: a level-held BB/LLE event during the window
        // would otherwise re-enter `ble_isr` and fight the poll loop.
        unsafe { mask_ble_lines() };

        // `LLE_IRQLibHandler` kicks the baseband on LLE IRQ bit9 (`0x200`)
        // with COUNT=0x190, AUTOCFG bit1 and RFCTRL bit28. Mirror that from
        // a tight poll. A fixed 500 us timeout truncates long DLE frames.
        let kick_deadline = clock
            .now_us()
            .wrapping_add(Self::tx_done_timeout_us(frame[1]));
        let mut kicked = false;
        loop {
            if unsafe { regs::read(LLE_BASE, lle::IRQSTAT) } & TX_ARM_EVENT != 0 {
                unsafe { tx_kick() };
                Self::clear_lle_irq(TX_ARM_EVENT);
                isr::TX_KICK_TICKS.store(now_ticks(), core::sync::atomic::Ordering::Relaxed);
                isr::TX_KICKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                kicked = true;
                break;
            }
            if clock.now_us().wrapping_sub(kick_deadline) as i32 >= 0 {
                break;
            }
        }
        if !kicked {
            self.engine_stop();
            return Err(Error::Timeout);
        }

        // bit9 is the TX-done signal (`LLE_IRQLibHandler` also kicks the BB
        // on it). Return at once so the stop+arm starts on air end, not after
        // the kicked 200 µs count window: the LLE stays in TX mode there and
        // never reports the frame as received.
        isr::TX_EXIT_TICKS.store(now_ticks(), core::sync::atomic::Ordering::Relaxed);
        // Vendor `ll_rx_wait_tx_dma_finish`: the LLE TX DMA keeps tearing
        // down after bit9 (IRQSTAT[21:16] holds a progress code in 17..25).
        // Arming RX over that window leaves the receiver deaf for the whole
        // listen, so wait it out (bounded by the count and a wall clock).
        let drain = clock.now_us().wrapping_add(2_000);
        loop {
            let code = (unsafe { regs::read(LLE_BASE, lle::IRQSTAT) } >> 16) & 0x3f;
            if !(17..=25).contains(&code) {
                break;
            }
            if unsafe { regs::read(LLE_BASE, LLE_COUNT) } == 0 {
                break;
            }
            if clock.now_us().wrapping_sub(drain) as i32 >= 0 {
                break;
            }
        }
        let _ = (self.phy_tx, hw_window);
        Ok(())
    }

    /// RX arm for the post-TX state (vendor `ble_ll_hw_api_rx`).
    ///
    /// The lines are already masked by [`Self::tx_window`]. A still-busy
    /// engine gets the vendor stop request and a handful of cycles, not an
    /// acknowledgement wait: the busy bits trail the TX count window, and the
    /// queued `CMD=1` takes over once the hardware releases the TX command.
    /// `window_half_us` arms a counted listen; `None` keeps the free-running
    /// form, where the leftover TX-kick count is the only window.
    unsafe fn finish_chained_rx(
        &mut self,
        rxbuf: &mut [u8],
        window_half_us: Option<u32>,
    ) -> Result<()> {
        // Vendor `ble_ll_hw_api_rx`: drop the direction bits, request the stop
        // and continue after a handful of cycles; it never waits for the
        // acknowledgement. The queued `CMD=1` below takes over once the
        // hardware releases the TX command.
        unsafe {
            let cmd = regs::read(LLE_BASE, lle::CMD);
            if cmd & lle_cmd::BUSY_MASK != 0 {
                regs::rmw(LLE_BASE, lle::MODE, lle_mode::DIR_MASK, 0);
                regs::rmw(LLE_BASE, lle::CMD, 0, lle_cmd::FORCE_STOP);
                for _ in 0..4 {
                    core::hint::spin_loop();
                }
            }
            Self::clear_lle_irq(0xffff);
            regs::write(BB_BASE, bb::IRQSTAT, !BB_STALE_EVENTS);
            regs::rmw(BB_BASE, bb::AUTOCFG, autocfg::ARM_MASK, 0x2);
            regs::rmw(BB_BASE, bb::RFCTRL, 0, rfctrl::INIT_BIT28);
            if window_half_us.is_some() {
                // Same RX PHY setup `rx_basic` applies, plus the AA/CRC the
                // vendor writes from its arm arguments.
                regs::rmw(RFEND_BASE, rfend::FECTRL, 0, 0x2_0000);
                regs::rmw(BB_BASE, bb::RXCFG18, 0x0700_0000, 0x0200_0000);
                regs::rmw(BB_BASE, bb::RXCFG18, 0x7c, 0x18);
                regs::rmw(RFEND_BASE, rfend::FREQMODE, rfend::FREQMODE_EN, 0);
                regs::write(LLE_BASE, lle::CRC_AA_CFG, 0x1f);
                regs::write(BB_BASE, bb::ACCESSADDR, self.access_address);
                regs::write(BB_BASE, bb::CRCINIT, self.crc_init & 0x00ff_ffff);
            }
        }
        let rx_ptr = rxbuf.as_mut_ptr();
        self.rx_buf = rx_ptr;
        self.rx_buf_len = rxbuf.len();
        self.rx_reloaded = window_half_us.is_none();
        isr::BUF.store(rx_ptr as usize, core::sync::atomic::Ordering::Release);
        isr::BUF_LEN.store(rxbuf.len(), core::sync::atomic::Ordering::Release);
        isr::RELOADED.store(
            window_half_us.is_none(),
            core::sync::atomic::Ordering::Release,
        );
        isr::DONE.store(false, core::sync::atomic::Ordering::Release);
        isr::TIMEOUT.store(false, core::sync::atomic::Ordering::Release);
        isr::FREE_RUN.store(
            window_half_us.is_none(),
            core::sync::atomic::Ordering::Release,
        );
        isr::armed_store(true);
        unsafe {
            regs::write(DMA_BASE, dma_reg::RXBUFPTR, Self::dma_off(rx_ptr as usize));
            // Vendor order: program the counted window first, then CMD/MODE.
            if let Some(window) = window_half_us {
                regs::write(LLE_BASE, lle::GUARD, 0x0000_8303);
                regs::write(LLE_BASE, LLE_COUNT, window.max(1));
                regs::write(LLE_BASE, lle::GUARD, 0x0000_c303);
            }
            // `ble_ll_hw_api_rx`: CMD=1 then MODE=0x59.
            regs::write(LLE_BASE, lle::CMD, lle_cmd::START_RX);
            regs::write(LLE_BASE, lle::MODE, lle_mode::RX);
        }
        if isr::INSTALLED.load(core::sync::atomic::Ordering::Acquire) {
            isr::MODE.store(isr::RX, core::sync::atomic::Ordering::Release);
            unsafe { unmask_ble_lines() };
        }
        isr::ARM_END_TICKS.store(now_ticks(), core::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

/// Interrupt-path state for [`ble_isr`].
///
/// Only the ISR touches the MMIO; `rx_basic` publishes the buffer and the
/// main loop drains results with [`rx_isr_take`]. Do not mix with `rx_poll`
/// on the same window.
mod isr {
    use core::sync::atomic::{AtomicBool, AtomicI8, AtomicU32, AtomicU8, AtomicUsize, Ordering};

    pub const IDLE: u8 = 0;
    pub const RX: u8 = 1;

    /// Set by [`install_ble_irq`]; until then the polled paths are used.
    pub static INSTALLED: AtomicBool = AtomicBool::new(false);
    pub static MODE: AtomicU8 = AtomicU8::new(IDLE);
    pub static ARMED: AtomicBool = AtomicBool::new(false);
    pub static BUSY: AtomicBool = AtomicBool::new(false);
    pub static BUF: AtomicUsize = AtomicUsize::new(0);
    pub static BUF_LEN: AtomicUsize = AtomicUsize::new(0);
    pub static RELOADED: AtomicBool = AtomicBool::new(false);
    /// Window armed by `rx_arm_now`: no countdown to reload or wait on.
    pub static FREE_RUN: AtomicBool = AtomicBool::new(false);
    /// CRC status sampled at RX_DONE.
    pub static CRC_OK: AtomicBool = AtomicBool::new(false);
    pub static DONE: AtomicBool = AtomicBool::new(false);
    pub static TIMEOUT: AtomicBool = AtomicBool::new(false);
    pub static LEN: AtomicU8 = AtomicU8::new(0);
    pub static RSSI: AtomicI8 = AtomicI8::new(0);
    /// Raw `BB+0x38` / `BB+0x30` sampled at the RX_DONE behind the result.
    pub static BB_DONE: AtomicU32 = AtomicU32::new(0);
    pub static BB30_DONE: AtomicU32 = AtomicU32::new(0);
    /// Bit9 kicks observed so far, so callers can tell a real kick apart.
    pub static TX_KICKS: AtomicU32 = AtomicU32::new(0);
    /// Raw SysTick counts: RX done observed, and the TX bit9 kick.
    pub static RX_DONE_TICKS: AtomicU32 = AtomicU32::new(0);
    pub static TX_KICK_TICKS: AtomicU32 = AtomicU32::new(0);
    /// SysTick count sampled when the TX window reports `TX_DONE`.
    pub static TX_DONE_TICKS: AtomicU32 = AtomicU32::new(0);
    /// SysTick at the `CMD=2` trigger, window exit, and arm completion.
    pub static TX_START_TICKS: AtomicU32 = AtomicU32::new(0);
    pub static TX_EXIT_TICKS: AtomicU32 = AtomicU32::new(0);
    pub static ARM_END_TICKS: AtomicU32 = AtomicU32::new(0);
    /// Every `ble_isr` entry, including ones that find no window armed.
    pub static ENTRIES: AtomicU32 = AtomicU32::new(0);
    /// LinkRadio bring-up budgets: max stop/arm time and capture reloads.
    pub static LINK_STOP_MAX_US: AtomicU32 = AtomicU32::new(0);
    pub static LINK_STOP_TIMEOUT_CMD: AtomicU32 = AtomicU32::new(0);
    pub static LINK_ARM_MAX_US: AtomicU32 = AtomicU32::new(0);
    pub static LINK_ARM_TICKS: AtomicU32 = AtomicU32::new(0);
    /// Scheduled TX bit9 to subsequent RX arm, paired within one event.
    pub static LINK_TX_RX_MAX_TICKS: AtomicU32 = AtomicU32::new(0);
    pub static LINK_TX_RX_SAMPLES: AtomicU32 = AtomicU32::new(0);
    pub static LINK_RELOADS: AtomicU32 = AtomicU32::new(0);
    /// SysTick at the first BB payload event of the current window.
    pub static LINK_CAPTURE_TICKS: AtomicU32 = AtomicU32::new(0);
    /// SysTick delta from that payload event to the LLE RX_DONE read.
    pub static LINK_DONE_LAG_TICKS: AtomicU32 = AtomicU32::new(0);

    #[cfg(feature = "ch573-window-diag")]
    pub static WINDOW_DIAG_SEEN: AtomicBool = AtomicBool::new(false);
    #[cfg(feature = "ch573-window-diag")]
    pub static WINDOW_DIAG_ACTIVE: AtomicBool = AtomicBool::new(false);
    #[cfg(feature = "ch573-window-diag")]
    #[no_mangle]
    pub static WINDOW_DIAG: [AtomicU32; 41] = [const { AtomicU32::new(0) }; 41];

    pub fn entries_add() {
        ENTRIES.fetch_add(1, Ordering::Relaxed);
    }

    pub fn armed_store(on: bool) {
        ARMED.store(on, Ordering::Release);
    }
}

/// PFIC base and interrupt-reset register (word 0 covers IRQs 0..31).
const PFIC_BASE: usize = 0xE000_E000;
const PFIC_ITHRESDR: usize = 0x004;
const PFIC_IRER: usize = 0x180;
const PFIC_IENR: usize = 0x100;
const PFIC_IPRR: usize = 0x280;
/// V3A SysTick free-running down-counter (ticks at HCLK).
const SYSTICK_CNTL: usize = 0xE000_F004;

fn now_ticks() -> u32 {
    unsafe { regs::read(SYSTICK_CNTL, 0) }
}

/// Mask both BLE lines. Once the window is over the LLE line stays asserted
/// by engine state (`LLE+0x08` bit14 / `TICK_CLR`) until the engine stops, so
/// the ISR has to quiet it instead of spinning on it.
///
/// Same sequence as vendor `PFIC_DisableIRQ`: park the threshold, write
/// `IRER`, restore it, then `fence.i` so the mask is visible.
unsafe fn mask_ble_lines() {
    unsafe {
        let thr = regs::read(PFIC_BASE, PFIC_ITHRESDR);
        regs::write(PFIC_BASE, PFIC_ITHRESDR, 0x10);
        regs::write(PFIC_BASE, PFIC_IRER, (1 << 21) | (1 << 20));
        regs::write(PFIC_BASE, PFIC_ITHRESDR, thr);
        #[cfg(target_arch = "riscv32")]
        core::arch::asm!("fence.i", options(nostack, preserves_flags));
    }
}

/// Unmask both BLE lines for the window just armed. Only called when
/// [`install_ble_irq`] has routed them through the VTF slots.
unsafe fn unmask_ble_lines() {
    unsafe { regs::write(PFIC_BASE, PFIC_IENR, (1 << 21) | (1 << 20)) };
}

/// `LLE_IRQLibHandler` kick: start the baseband when the LLE asks (bit9).
const TX_ARM_EVENT: u32 = 0x200;

unsafe fn tx_kick() {
    unsafe {
        regs::write(LLE_BASE, LLE_COUNT, 0x190);
        regs::rmw(BB_BASE, bb::AUTOCFG, 0x3, 0x2);
        regs::rmw(BB_BASE, bb::RFCTRL, 0, 0x1000_0000);
    }
}

/// Service the BLE IP from a `BLEB` (20) / `BLEL` (21) interrupt handler.
///
/// Cheap to call from both handlers: a second entry returns immediately and
/// the still-asserted PFIC line re-fires once the first one finishes. Only
/// windows armed by `rx_basic` are serviced. On `Done`/`Timeout` the handler
/// masks both lines itself; the caller re-enables them before the next window.
pub fn ble_isr() {
    use core::sync::atomic::Ordering;

    isr::entries_add();
    if isr::MODE.load(Ordering::Acquire) != isr::RX {
        unsafe { mask_ble_lines() };
        return;
    }
    if !isr::ARMED.load(Ordering::Acquire) {
        unsafe { mask_ble_lines() };
        return;
    }
    if isr::BUSY.swap(true, Ordering::Acquire) {
        return;
    }
    let buf = isr::BUF.load(Ordering::Relaxed) as *mut u8;
    let buf_len = isr::BUF_LEN.load(Ordering::Relaxed);
    let mut reloaded = isr::RELOADED.load(Ordering::Relaxed);
    // SAFETY: `rx_basic` published this buffer and only one handler runs.
    let state = unsafe {
        let state = Ch573Radio::service_window(buf, buf_len, &mut reloaded);
        if state == RxPoll::Armed {
            // The LLE line is level-held by every low flag, and RX windows
            // leave engine bits (e.g. 0x200) set; keep RX completions pending.
            Ch573Radio::clear_lle_irq(0xfefe);
        }
        state
    };
    isr::RELOADED.store(reloaded, Ordering::Relaxed);
    match state {
        RxPoll::Armed => {}
        RxPoll::Timeout => {
            unsafe { mask_ble_lines() };
            isr::armed_store(false);
            isr::TIMEOUT.store(true, Ordering::Release);
        }
        RxPoll::Done { len, rssi, crc_ok } => {
            unsafe { mask_ble_lines() };
            isr::LEN.store(len, Ordering::Relaxed);
            isr::RSSI.store(rssi, Ordering::Relaxed);
            isr::CRC_OK.store(crc_ok, Ordering::Relaxed);
            isr::RX_DONE_TICKS.store(now_ticks(), Ordering::Relaxed);
            isr::armed_store(false);
            isr::DONE.store(true, Ordering::Release);
        }
    }
    isr::BUSY.store(false, Ordering::Release);
}

// Fast-interrupt entry installed by `install_ble_irq`. The VTF path does no
// hardware register stacking (see `LLE_IRQLibFunction` in `lle.o`), so this
// saves every caller-saved register before calling `ble_isr` and `mret`s.
#[cfg(target_arch = "riscv32")]
core::arch::global_asm!(
    r#"
    .section .highcode, "ax"
    .align 2
    .global __wchble_ch573_ble_vtf
    .type __wchble_ch573_ble_vtf, @function
__wchble_ch573_ble_vtf:
    addi sp, sp, -64
    sw   ra, 60(sp)
    sw   t0, 56(sp)
    sw   t1, 52(sp)
    sw   t2, 48(sp)
    sw   a0, 44(sp)
    sw   a1, 40(sp)
    sw   a2, 36(sp)
    sw   a3, 32(sp)
    sw   a4, 28(sp)
    sw   a5, 24(sp)
    sw   a6, 20(sp)
    sw   a7, 16(sp)
    sw   t3, 12(sp)
    sw   t4,  8(sp)
    sw   t5,  4(sp)
    sw   t6,  0(sp)
    call __wchble_ch573_ble_vtf_body
    lw   ra, 60(sp)
    lw   t0, 56(sp)
    lw   t1, 52(sp)
    lw   t2, 48(sp)
    lw   a0, 44(sp)
    lw   a1, 40(sp)
    lw   a2, 36(sp)
    lw   a3, 32(sp)
    lw   a4, 28(sp)
    lw   a5, 24(sp)
    lw   a6, 20(sp)
    lw   a7, 16(sp)
    lw   t3, 12(sp)
    lw   t4,  8(sp)
    lw   t5,  4(sp)
    lw   t6,  0(sp)
    addi sp, sp, 64
    mret
"#
);

#[cfg(target_arch = "riscv32")]
#[unsafe(no_mangle)]
extern "C" fn __wchble_ch573_ble_vtf_body() {
    ble_isr();
}

#[cfg(target_arch = "riscv32")]
extern "C" {
    fn __wchble_ch573_ble_vtf();
}

/// Route BLE IRQ 20/21 through PFIC fast-interrupt slots 2/3.
///
/// Mirrors `PFIC_FastINT2CFG`/`PFIC_FastINT3CFG`, which the vendor library
/// calls from `LLE_DevInit`/`BB_DevInit`. The entry must live in RAM, so the
/// final binary needs the `highcode` feature. Without this the LLE line
/// re-enters forever while `LLE+0x08` low bits read zero.
///
/// # Safety
/// Call once per boot, before enabling the BLE interrupts.
#[cfg(target_arch = "riscv32")]
pub unsafe fn install_ble_irq() {
    let addr = __wchble_ch573_ble_vtf as *const () as usize as u32;
    unsafe {
        regs::write(PFIC_BASE, 0x44, addr & 0xF000_0000);
        regs::write(PFIC_BASE, 0x68, (21 << 24) | (addr & 0x000F_FFFF));
        regs::write(PFIC_BASE, 0x6c, (20 << 24) | (addr & 0x000F_FFFF));
    }
    isr::INSTALLED.store(true, core::sync::atomic::Ordering::Release);
}

/// Number of [`ble_isr`] entries so far (diagnostics; wraps).
pub fn irq_entries() -> u32 {
    isr::ENTRIES.load(core::sync::atomic::Ordering::Relaxed)
}

/// SysTick count captured when the ISR last reported RX `Done`.
pub fn rx_done_ticks() -> u32 {
    isr::RX_DONE_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// Raw `BB+0x38` sampled at the last RX `Done` (before the clear).
pub fn rx_bb_stat() -> u32 {
    isr::BB_DONE.load(core::sync::atomic::Ordering::Relaxed)
}

/// Raw `BB+0x30` sampled at the last RX `Done`; `rssi` is `>> 15 as i8`.
pub fn rx_bb30() -> u32 {
    isr::BB30_DONE.load(core::sync::atomic::Ordering::Relaxed)
}

/// SysTick count captured at the last TX baseband kick (LLE bit9).
pub fn tx_kick_ticks() -> u32 {
    isr::TX_KICK_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// Number of bit9 TX kicks performed by `tx_basic` so far (diagnostics; wraps).
pub fn tx_kick_count() -> u32 {
    isr::TX_KICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// SysTick count sampled at the last TX window's `TX_DONE` (diagnostics).
pub fn tx_done_ticks() -> u32 {
    isr::TX_DONE_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// SysTick at the TX trigger / window exit / chained-arm end (diagnostics).
pub fn tx_start_ticks() -> u32 {
    isr::TX_START_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}
pub fn tx_exit_ticks() -> u32 {
    isr::TX_EXIT_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}
pub fn arm_end_ticks() -> u32 {
    isr::ARM_END_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// Longest successful `LinkRadio::stop` observed, in µs (bring-up diagnostic).
pub fn link_stop_max_us() -> u32 {
    isr::LINK_STOP_MAX_US.load(core::sync::atomic::Ordering::Relaxed)
}
/// BUSY and FORCE_STOP bits from the last timed-out stop poll, zero until
/// a timeout. Captured before returning control to the RF owner.
pub fn link_stop_timeout_cmd() -> u32 {
    isr::LINK_STOP_TIMEOUT_CMD.load(core::sync::atomic::Ordering::Relaxed)
}
/// Longest `rx_basic` arm observed, in µs. Requires `ch573-window-diag`.
pub fn link_arm_max_us() -> u32 {
    isr::LINK_ARM_MAX_US.load(core::sync::atomic::Ordering::Relaxed)
}
/// SysTick sampled at the last `rx_basic` return. Requires `ch573-window-diag`.
pub fn link_arm_ticks() -> u32 {
    isr::LINK_ARM_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// Maximum scheduled TX to subsequent RX arm, in ticks. Requires `ch573-window-diag`.
pub fn link_tx_rx_max_ticks() -> u32 {
    isr::LINK_TX_RX_MAX_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// Number of paired TX / RX-arm observations. Requires `ch573-window-diag`.
pub fn link_tx_rx_samples() -> u32 {
    isr::LINK_TX_RX_SAMPLES.load(core::sync::atomic::Ordering::Relaxed)
}
/// `LinkRadio` capture reloads performed so far (bring-up diagnostic).
pub fn link_capture_reloads() -> u32 {
    isr::LINK_RELOADS.load(core::sync::atomic::Ordering::Relaxed)
}
/// SysTick delta from the BB payload event to the LLE RX_DONE read.
pub fn link_done_lag_ticks() -> u32 {
    isr::LINK_DONE_LAG_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// Take a result produced by [`ble_isr`], clearing it.
///
/// The next `rx_basic` discards an unconsumed result; take before re-arming.
/// Do not mix with [`Ch573Radio::rx_poll`] on the same window. Thread context
/// only; see `rx_basic` for the re-arm constraint.
pub fn rx_isr_take() -> Option<RxPoll> {
    use core::sync::atomic::Ordering;

    if isr::DONE.swap(false, Ordering::AcqRel) {
        Some(RxPoll::Done {
            len: isr::LEN.load(Ordering::Relaxed),
            rssi: isr::RSSI.load(Ordering::Relaxed),
            crc_ok: isr::CRC_OK.load(Ordering::Relaxed),
        })
    } else if isr::TIMEOUT.swap(false, Ordering::AcqRel) {
        Some(RxPoll::Timeout)
    } else {
        None
    }
}

impl AnalogInit for Ch573Radio {
    fn rfend_dev_init<T: InstantUs>(&mut self, _clock: &T) -> Result<()> {
        self.rfend_dev_init_abs();
        Ok(())
    }

    fn calibrate<T: InstantUs>(&mut self, clock: &T) -> Result<()> {
        // `BLE_RegInit`: put the LLE in CAL mode (0x5d) before TXCtune, then
        // return to idle. Without CAL the VCO tune never executes.
        unsafe { regs::write(LLE_BASE, lle::MODE, lle_mode::CAL) };
        let r = self.rf_txctune(clock);
        // `RFEND_TXFtune`: set TUNE bit8 (still under CAL mode).
        unsafe { regs::rmw(RFEND_BASE, rfend::TUNE, 0, rfend::TUNE_TXFTUNE) };
        // `BLE_RegInit` also runs the RX filter/ADC calibration here; the ADC
        // bias is shared with TX (`FECTRL` bit16 stays set afterwards).
        let _ = self.rfend_rx_filter(clock);
        let _ = self.rfend_rx_adc(clock);
        unsafe { regs::write(LLE_BASE, lle::MODE, 0) };
        // EVT `RFEND_WaitTune` soft-succeeds on counter exhaustion.
        let _ = r;
        Ok(())
    }
}

impl Radio for Ch573Radio {
    fn init<T: InstantUs>(&mut self, clock: &T) -> Result<()> {
        // Order: BLE clk → LLE → DMA → RFEND (reset+RMW) → BB → cal.
        self.ble_clock_on();
        self.lle_dev_init();
        self.dma_dev_init();
        self.rfend_dev_init(clock)?;
        self.bb_dev_init_abs();
        self.calibrate(clock)?;
        // RMW clear only: `LLE+0x08` is plain R/W and its upper half carries
        // the DMA state field, so a full `0xffff` store would clobber it.
        Self::clear_lle_irq(0xffff);
        unsafe {
            regs::write(
                DMA_BASE,
                dma_reg::RXBUFPTR,
                Self::dma_off(self.rx_dma as usize),
            );
        }
        Ok(())
    }

    fn recalibrate<T: InstantUs>(&mut self, clock: &T) -> Result<()> {
        self.calibrate(clock)
    }

    fn shut(&mut self) {
        self.engine_stop();
        self.finish_shutdown();
    }

    fn set_channel(&mut self, channel: Channel) -> Result<()> {
        if channel > 39 {
            return Err(Error::InvalidState);
        }
        self.program_channel(channel);
        Ok(())
    }

    fn channel(&self) -> Channel {
        self.channel
    }

    fn set_aa_crc(&mut self, access_address: u32, crc_init: u32) {
        // The link configures AA/CRC before each event. Do not pair a TX
        // that ended an event with the first arm of the following event.
        self.link_tx_pending = false;
        self.access_address = access_address;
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

    /// TX one PDU with a short busy-poll for the LLE TX-start event.
    ///
    /// Polling only: TX masks the BLE lines, so an installed BLE ISR cannot
    /// race the bit9 kick or the completion flags. The RX ISR shares the
    /// same engine, so call this from thread context.
    unsafe fn tx_basic<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        _timeout_half_us: u32,
        start_cputime: Option<u32>,
    ) -> Result<()> {
        // SAFETY: same contract as `tx_window`; RF_Tx count window.
        let rc = unsafe { self.tx_window(clock, frame, start_cputime, false) };
        self.link_tx_pending = rc.is_ok() && start_cputime.is_some();
        if rc.is_ok() || matches!(rc, Err(Error::Timeout)) {
            self.engine_stop();
            Self::clear_lle_irq(lle_irq::TX_DONE | lle_irq::CLEAR_ARM);
            unsafe {
                regs::write(LLE_BASE, lle::MODE, 0);
            }
        }
        rc
    }

    /// Arm a single RX window (MODE=0x59, CMD=1) and return.
    ///
    /// `Ok` means the engine is listening, **not** that a packet arrived.
    /// Completion is serviced with [`Self::rx_poll`]; the hardware writes the
    /// raw PDU into `DMA+0x18` as `[hdr][len][payload][pad]`, then a status
    /// word plus RSSI byte at `(len + 5) & 0x1fc` (no RSSI prefix).
    ///
    /// Arming masks the BLE lines and drops any unconsumed result from the
    /// previous window (software flags, pending PFIC entry, BB event bits).
    ///
    /// Call from thread context (or an ISR that cannot preempt BLE): masking
    /// only stops new entries, so a preempted BLE ISR could resume after the
    /// re-arm and publish into the new window. On `Err(Busy)` the BLE lines
    /// stay masked; the next successful arm re-enables them.
    #[cfg_attr(
        // Keep out of `.highcode` under CH573 `small-ram`: TX deadline path
        // needs RAM, but RX arming is outside the 150 µs response window and
        // the 18 KiB SRAM budget cannot hold the full RF hot set.
        all(target_arch = "riscv32", not(feature = "small-ram")),
        link_section = ".highcode"
    )]
    #[inline(never)]
    unsafe fn rx_basic<T: InstantUs>(
        &mut self,
        clock: &T,
        rxbuf: &mut [u8],
        window_half_us: u32,
    ) -> Result<()> {
        #[cfg(feature = "ch573-window-diag")]
        let entered = clock.now_us();
        if rxbuf.is_empty() || rxbuf.as_mut_ptr() as usize & 0x3 != 0 {
            return Err(Error::InvalidState);
        }
        if !CAPS.contains_dma(rxbuf.as_mut_ptr() as usize, rxbuf.len()) {
            return Err(Error::InvalidState);
        }
        if self.channel > 39 {
            return Err(Error::InvalidState);
        }
        // Mask before touching state: an ISR from the previous window must not
        // publish into this one. In thread context no entry can be running
        // while we execute; masking only keeps new ones out.
        unsafe {
            mask_ble_lines();
            regs::write(PFIC_BASE, PFIC_IPRR, (1 << 21) | (1 << 20));
        }
        // EVT `ble_ll_hw_api_rx` stops a busy engine and waits for idle.
        self.engine_stop();
        if unsafe { regs::read(LLE_BASE, lle::CMD) & lle_cmd::BUSY_MASK } != 0 {
            return Err(Error::Busy);
        }

        Self::clear_lle_irq(0xffff);
        // The level line can re-pend while `engine_stop` runs; drop it again.
        unsafe { regs::write(PFIC_BASE, PFIC_IPRR, (1 << 21) | (1 << 20)) };
        // Drop per-frame BB bits too; a CRC error left by a window that ended
        // without RX_DONE would otherwise mark the next frame bad. Ones leave
        // the other bits alone (vendor `~mask` style).
        unsafe { regs::write(BB_BASE, bb::IRQSTAT, !BB_STALE_EVENTS) };
        // `ll_slave_process` order: the access address and CRC init land in
        // BB+0x08/BB+0x04 after channel programming, `LLE+0x04` follows the
        // RF config, and GUARD/COUNT always precede `CMD=1`.
        self.program_channel(self.channel);
        self.apply_aa_crc_regs();

        unsafe {
            // EVT `ble_ll_hw_api_rx` only touches RFCTRL bit28 and the channel
            // field; bits[13:8] are the TX power level, so no PHY/DIR write.
            // CH573 RF-on is FECTRL bit17 only; the CH585 constant gates PA.
            regs::rmw(RFEND_BASE, rfend::FECTRL, 0, 0x2_0000);
            regs::rmw(BB_BASE, bb::AUTOCFG, autocfg::ARM_MASK, 0x2);
            regs::rmw(BB_BASE, bb::RFCTRL, 0, rfctrl::INIT_BIT28);
            // Vendor `ble_ll_hw_api_rx`/`ll_slave_process`: clear bits[26:24],
            // set bit25 (0x0200_0000; instruction bytes 37 08 00 02).
            regs::rmw(BB_BASE, bb::RXCFG18, 0x0700_0000, 0x0200_0000);
            // `andi -0x7d` clears bits[6:2] while preserving bits[1:0].
            regs::rmw(BB_BASE, bb::RXCFG18, 0x7c, 0x18);
            #[cfg(feature = "ch573-rx-bit0-diag")]
            regs::rmw(BB_BASE, bb::RXCFG18, 0, 1);
            #[cfg(feature = "ch573-rx-bit0-clear-diag")]
            regs::rmw(BB_BASE, bb::RXCFG18, 1, 0);
            // BLE RX runs in channel-number mode.
            regs::rmw(RFEND_BASE, rfend::FREQMODE, rfend::FREQMODE_EN, 0);
            // Vendor BLE RX uses TX's 0x1f AA/CRC cfg, not `RF_Rx`'s 0x1e.
            regs::write(LLE_BASE, lle::CRC_AA_CFG, 0x1f);
            let rx_ptr = rxbuf.as_mut_ptr();
            self.rx_buf = rx_ptr;
            self.rx_buf_len = rxbuf.len();
            self.rx_reloaded = false;
            self.link_reloaded = false;
            isr::LINK_CAPTURE_TICKS.store(0, core::sync::atomic::Ordering::Relaxed);
            // Publish for the interrupt path; harmless when polling instead.
            isr::BUF.store(rx_ptr as usize, core::sync::atomic::Ordering::Release);
            isr::BUF_LEN.store(rxbuf.len(), core::sync::atomic::Ordering::Release);
            isr::RELOADED.store(false, core::sync::atomic::Ordering::Release);
            // This is a counted window: a previous `tx_then_listen` left the
            // free-running flag set, which would disable the countdown and the
            // payload-event reload for this window.
            isr::FREE_RUN.store(false, core::sync::atomic::Ordering::Release);
            // Keep RSSI/CRC_OK until the next `Done` so the trait accessors
            // report the last completed packet; `DONE` alone gates results.
            // A late Done from the previous window must not leak into this one.
            isr::DONE.store(false, core::sync::atomic::Ordering::Release);
            isr::TIMEOUT.store(false, core::sync::atomic::Ordering::Release);
            isr::armed_store(true);
            regs::write(DMA_BASE, dma_reg::RXBUFPTR, Self::dma_off(rx_ptr as usize));
            // Vendor `ll_slave_process` (state 0xd0) arms the counted window
            // before starting the engine: GUARD 0x8303, COUNT, GUARD 0xc303,
            // then CMD=1, MODE=0x59. A bare COUNT store does not fire.
            regs::write(LLE_BASE, lle::GUARD, 0x0000_8303);
            regs::write(LLE_BASE, LLE_COUNT, window_half_us.max(1));
            regs::write(LLE_BASE, lle::GUARD, 0x0000_c303);
            regs::write(LLE_BASE, lle::CMD, lle_cmd::START_RX);
            regs::write(LLE_BASE, lle::MODE, lle_mode::RX);
            #[cfg(feature = "ch573-window-diag")]
            {
                use core::sync::atomic::Ordering::Relaxed;
                let first = !isr::WINDOW_DIAG_SEEN.swap(true, Relaxed);
                isr::WINDOW_DIAG_ACTIVE.store(first, Relaxed);
                if first {
                    isr::WINDOW_DIAG[0].store(window_half_us, Relaxed);
                    isr::WINDOW_DIAG[1].store(regs::read(LLE_BASE, LLE_COUNT), Relaxed);
                    isr::WINDOW_DIAG[2].store(now_ticks(), Relaxed);
                }
            }
        }

        // Arm only. Completion paths: `rx_poll`, or `ble_isr` when
        // `install_ble_irq` has routed the lines through the VTF slots.
        clock.delay_us(2);
        if isr::INSTALLED.load(core::sync::atomic::Ordering::Acquire) {
            isr::MODE.store(isr::RX, core::sync::atomic::Ordering::Release);
            // SAFETY: VTF slots were installed, so enabling the lines cannot
            // dispatch into an unconfigured vector.
            unsafe { unmask_ble_lines() };
        }
        #[cfg(feature = "ch573-window-diag")]
        {
            let spent = clock.now_us().wrapping_sub(entered);
            isr::LINK_ARM_MAX_US.fetch_max(spent, core::sync::atomic::Ordering::Relaxed);
            let arm_ticks = now_ticks();
            isr::LINK_ARM_TICKS.store(arm_ticks, core::sync::atomic::Ordering::Relaxed);
            if self.link_tx_pending {
                let kick = isr::TX_EXIT_TICKS.load(core::sync::atomic::Ordering::Relaxed);
                isr::LINK_TX_RX_MAX_TICKS.fetch_max(
                    kick.wrapping_sub(arm_ticks),
                    core::sync::atomic::Ordering::Relaxed,
                );
                isr::LINK_TX_RX_SAMPLES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
        }
        self.link_tx_pending = false;
        let _ = self.phy_rx;
        Ok(())
    }

    /// RSSI of the last packet reported by [`rx_poll`]/[`rx_isr_take`].
    ///
    /// This is the DMA RSSI byte, which the board shows to be
    /// `(BB+0x30 >> 15) as i8` (`bits[22:15]`, no calibration subtraction).
    /// Vendor `BLE_ReadRssi` in `bb.o` uses `>> 12` instead; that helper does
    /// not match the received status byte on this part.
    fn rssi(&self) -> i8 {
        isr::RSSI.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// CRC verdict of the last packet (vendor `ble_ll_chkcrc` bit5 test).
    fn crc_ok(&self) -> bool {
        isr::CRC_OK.load(core::sync::atomic::Ordering::Relaxed)
    }
}

// Test-only snapshots are written outside the polling loop. The first sample
// still adds MMIO reads after arming, so this image requires an uninstrumented
// control and must never be treated as a zero-overhead measurement.
#[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
const P4_SNAPSHOT_CAP: usize = if cfg!(feature = "ch573-poll-gap") {
    1
} else {
    2
};
#[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
#[no_mangle]
pub static mut P4_MISS_SNAPSHOT: [[u32; 22]; P4_SNAPSHOT_CAP] = [[0; 22]; P4_SNAPSHOT_CAP];
#[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
static mut P4_MISS_SLOT: usize = P4_SNAPSHOT_CAP;
#[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
static mut P4_MISS_NEXT: usize = 0;

#[cfg(all(feature = "ch573-poll-gap", target_arch = "riscv32"))]
#[no_mangle]
pub static mut P4_POLL_GAP: [[u32; 2]; 1] = [[0; 2]; 1];

#[cfg(all(feature = "ch573-poll-gap", target_arch = "riscv32"))]
#[inline(never)]
fn p4_save_poll_gap(max_gap: u32, samples: u32) {
    unsafe {
        let slot = P4_MISS_SLOT;
        if slot < P4_SNAPSHOT_CAP {
            P4_POLL_GAP[slot] = [max_gap, samples];
        }
    }
}

#[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
#[inline(never)]
#[link_section = ".highcode"]
fn p4_miss_snapshot(second: bool) {
    unsafe {
        let slot = P4_MISS_SLOT;
        if slot >= P4_SNAPSHOT_CAP {
            return;
        }
        let offset = if second { 11 } else { 0 };
        let dst = core::ptr::addr_of_mut!(P4_MISS_SNAPSHOT)
            .cast::<u32>()
            .add(slot * 22 + offset);
        let values = [
            regs::read(0xE000_F004, 0),
            regs::read(LLE_BASE, 0x60),
            regs::read(LLE_BASE, lle::CMD),
            regs::read(LLE_BASE, lle::MODE),
            regs::read(LLE_BASE, lle::IRQSTAT),
            regs::read(BB_BASE, bb::IRQSTAT),
            regs::read(RFEND_BASE, rfend::FECTRL),
            regs::read(BB_BASE, bb::RFCTRL),
            regs::read(BB_BASE, bb::ACCESSADDR),
            regs::read(BB_BASE, bb::CRCINIT),
            regs::read(BB_BASE, bb::RXCFG18),
        ];
        for (i, value) in values.into_iter().enumerate() {
            dst.add(i).write_volatile(value);
        }
    }
}

/// Connection-event primitives for the shared `ll::link` loop.
///
/// The polling path ([`Ch573Radio::rx_poll`]) consumes a frame; these methods
/// only observe, so the shared loop can arm, extend on capture and stop with
/// its own timing. Do not mix both on one window.
impl LinkRadio for Ch573Radio {
    #[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
    fn diag_begin_snapshot(&mut self, first: bool) {
        unsafe { P4_MISS_SLOT = if first { P4_MISS_NEXT } else { P4_SNAPSHOT_CAP } }
    }

    #[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
    fn diag_end_snapshot(&mut self) {
        unsafe {
            if P4_MISS_SLOT < P4_SNAPSHOT_CAP {
                P4_MISS_NEXT += 1;
            }
            P4_MISS_SLOT = P4_SNAPSHOT_CAP;
        }
    }

    #[cfg(all(feature = "ch573-miss-snapshot", target_arch = "riscv32"))]
    fn diag_snapshot(&mut self, second: bool) {
        p4_miss_snapshot(second);
    }

    #[cfg(all(feature = "ch573-poll-gap", target_arch = "riscv32"))]
    fn diag_snapshot_active(&mut self) -> bool {
        unsafe { P4_MISS_SLOT < P4_SNAPSHOT_CAP }
    }

    #[cfg(all(feature = "ch573-poll-gap", target_arch = "riscv32"))]
    fn diag_raw_ticks(&mut self) -> u32 {
        unsafe { regs::read(0xE000_F004, 0) }
    }

    #[cfg(all(feature = "ch573-poll-gap", target_arch = "riscv32"))]
    fn diag_save_poll_gap(&mut self, max_gap: u32, samples: u32) {
        p4_save_poll_gap(max_gap, samples);
    }

    #[cfg_attr(
        all(target_arch = "riscv32", not(feature = "small-ram")),
        link_section = ".highcode"
    )]
    #[inline(never)]
    fn clear_rx_status(&mut self) {
        // Upper LLE bits are plain R/W state; `clear_lle_irq` is RMW on purpose.
        Self::clear_lle_irq(0xffff);
        unsafe { regs::write(BB_BASE, bb::IRQSTAT, !BB_STALE_EVENTS) };
        self.link_reloaded = false;
    }

    #[cfg_attr(
        all(target_arch = "riscv32", not(feature = "small-ram")),
        link_section = ".highcode"
    )]
    #[cfg_attr(ch573_poll_ram, inline(always))]
    #[cfg_attr(not(ch573_poll_ram), inline(never))]
    fn rx_state(&mut self) -> RxState {
        let st = unsafe { regs::read(LLE_BASE, lle::IRQSTAT) };
        let done = st & (lle_irq::RX_DONE | lle_irq::RX_PKT) != 0;
        let mut bb = unsafe { regs::read(BB_BASE, bb::IRQSTAT) };
        #[cfg(feature = "ch573-window-diag")]
        {
            use core::sync::atomic::Ordering::Relaxed;
            if isr::WINDOW_DIAG_ACTIVE.load(Relaxed) {
                let count = unsafe { regs::read(LLE_BASE, LLE_COUNT) };
                // Diagnostic image runs at 60 MHz. Store count+1 so a
                // sampled zero is distinguishable from an unfilled slot.
                let elapsed = isr::WINDOW_DIAG[2].load(Relaxed).wrapping_sub(now_ticks());
                for (index, threshold) in [60_000u32, 120_000, 180_000, 300_000, 540_000]
                    .into_iter()
                    .enumerate()
                {
                    if elapsed >= threshold && isr::WINDOW_DIAG[6 + index].load(Relaxed) == 0 {
                        isr::WINDOW_DIAG[6 + index].store(count.wrapping_add(1), Relaxed);
                        isr::WINDOW_DIAG[11 + index].store(elapsed, Relaxed);
                        let base = 16 + index * 5;
                        unsafe {
                            isr::WINDOW_DIAG[base].store(regs::read(LLE_BASE, lle::MODE), Relaxed);
                            isr::WINDOW_DIAG[base + 1]
                                .store(regs::read(LLE_BASE, lle::CMD), Relaxed);
                            isr::WINDOW_DIAG[base + 2]
                                .store(regs::read(BB_BASE, bb::RFCTRL), Relaxed);
                            isr::WINDOW_DIAG[base + 3]
                                .store(regs::read(RFEND_BASE, rfend::FECTRL), Relaxed);
                            isr::WINDOW_DIAG[base + 4].store(bb, Relaxed);
                        }
                    }
                }
                if count == 0 && isr::WINDOW_DIAG[3].load(Relaxed) == 0 {
                    isr::WINDOW_DIAG[3].store(now_ticks(), Relaxed);
                    isr::WINDOW_DIAG[5].store(bb, Relaxed);
                }
                if bb & BB_TIMER1_EVENT != 0 && isr::WINDOW_DIAG[4].load(Relaxed) == 0 {
                    isr::WINDOW_DIAG[4].store(now_ticks(), Relaxed);
                }
            }
        }
        if done {
            // The frame may have completed between the two reads; the CRC bit
            // that matters is the one the RX_DONE frame left behind.
            bb = unsafe { regs::read(BB_BASE, bb::IRQSTAT) };
        }
        RxState {
            done,
            crc_ok: bb & BB_CRC_ERR == 0,
            captured: bb & BB_PAYLOAD_EVENT != 0,
        }
    }

    #[cfg_attr(
        all(target_arch = "riscv32", not(feature = "small-ram")),
        link_section = ".highcode"
    )]
    #[inline(never)]
    fn note_capture(&mut self, _now_us: u32) {
        // BB IRQ status is write-zero-to-clear: ones leave the other flags
        // alone. Reload once; a second call is a no-op.
        unsafe { regs::write(BB_BASE, bb::IRQSTAT, !BB_PAYLOAD_EVENT) };
        if !self.link_reloaded {
            unsafe {
                regs::write(LLE_BASE, LLE_COUNT, Self::rx_reload_count(self.rx_buf_len));
            }
            self.link_reloaded = true;
            isr::LINK_RELOADS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
    }

    #[cfg_attr(
        // finish_rx calls stop before the link layer can read a new PDU.
        any(ch573_poll_ram, all(target_arch = "riscv32", not(feature = "small-ram"))),
        link_section = ".highcode"
    )]
    #[inline(never)]
    fn stop<T: InstantUs>(&mut self, clock: &T) -> bool {
        let entered = clock.now_us();
        unsafe {
            regs::rmw(LLE_BASE, lle::MODE, lle_mode::DIR_MASK, 0);
            regs::rmw(LLE_BASE, lle::CMD, 0, lle_cmd::FORCE_STOP);
        }
        loop {
            let pending = unsafe { regs::read(LLE_BASE, lle::CMD) }
                & (lle_cmd::BUSY_MASK | lle_cmd::FORCE_STOP);
            if pending == 0 {
                break;
            }
            if clock.now_us().wrapping_sub(entered) >= 100 {
                // A later debugger read can miss the condition that timed out.
                isr::LINK_STOP_TIMEOUT_CMD.store(pending, core::sync::atomic::Ordering::Relaxed);
                return false;
            }
        }
        self.finish_shutdown();
        let spent = clock.now_us().wrapping_sub(entered);
        isr::LINK_STOP_MAX_US.fetch_max(spent, core::sync::atomic::Ordering::Relaxed);
        #[cfg(target_arch = "riscv32")]
        unsafe {
            core::arch::asm!("fence iorw, iorw", options(nostack));
        }
        true
    }

    fn connect_ind_exit_us(&self) -> u32 {
        // Worst-case `tx_window` + trailing `stop`: 120 us response lead + 10 us
        // late tolerance + 2,000 us pre-arm count drain + 500 us TX kick wait +
        // 2,000 us post-TX DMA drain + 100 us stop = 4,730 us, plus margin.
        5_000
    }
}

#[cfg(test)]
mod tests {
    use super::Ch573Radio;
    use crate::rf::LinkRadio;

    #[test]
    fn completion_guard_covers_long_1m_data_pdus() {
        for len in 0..=251 {
            let timeout = Ch573Radio::tx_done_timeout_us(len);
            if len <= 37 {
                assert_eq!(timeout, 500);
            }
            // The radio needs 80 us of framing plus 8 us per payload byte.
            assert!(timeout >= 80 + 8 * u32::from(len) + 124);
        }
    }

    #[test]
    fn connect_ind_exit_covers_full_tx_window_and_dma_drain() {
        let radio = Ch573Radio {
            channel: 37,
            phy_tx: super::PhyMode::Rate1m,
            phy_rx: super::PhyMode::Rate1m,
            whiten_disabled: false,
            encrypt: false,
            tx_power: super::TxPower::ZeroDbm,
            access_address: 0x8e89_bed6,
            crc_init: 0x55_5555,
            isr: super::IsrState::default(),
            rx_dma: core::ptr::null_mut(),
            rx_dma_len: 0,
            rx_buf: core::ptr::null_mut(),
            rx_buf_len: 0,
            rx_reloaded: false,
            link_reloaded: false,
            link_tx_pending: false,
            rx_filter_code: 0,
            rx_filter_ok: false,
        };
        let worst_case_us = radio.response_lead_us()
            + 10
            + 2_000
            + Ch573Radio::tx_done_timeout_us(34)
            + 2_000
            + 100;
        assert!(radio.connect_ind_exit_us() >= worst_case_us);
    }
}
