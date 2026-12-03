//! CH585 on-target RF verification — init, DevInit registers, ADV_NONCONN_IND TX, RX.
//!
//! HAL owns clocks / SysTick; `wchble` owns RF. Flash with
//! `wlink -d 1a86:8010:<SERIAL> flash <elf>` and then **power-cycle the
//! target** (`wlink -d <SERIAL> set-power disable3v3` / `enable3v3`, or replug
//! it): the Link's post-flash reset leaves the BLE block idle, so the
//! advertisement only appears after a real power cycle.
//!
//! The WCH-LinkE does not drain the debug data window on CH585 (`0xE000_0340`
//! reads `0xffff_ffff` from the probe side), so SDI print is unusable on this
//! die with the probes at hand. The example therefore mirrors its console into
//! a `#[no_mangle]` RAM buffer: the first four bytes hold the byte count, the
//! rest is UTF-8 text. Read it with `probe-rs` (`wlink dump` aliases CH585 RAM
//! reads to flash):
//!
//! ```text
//! probe-rs read --chip CH585 b32 <LOG address from nm> <words>
//! ```
//!
//! `probe-rs` leaves the core halted after it detaches, so power-cycle the
//! target again before watching it on air.
//!
//! Success markers:
//! - `rf init ok`
//! - `LLE …` / `RFEND …` / `BB …` (DevInit markers)
//! - `tx ch{37,38,39} ok`
//! - `rx listen hit|arm-clear` (arm path; a hit needs a nearby advertiser)
//! - `adv loop` (keeps ADV_NONCONN_IND and the RF_PHY reference frame on air)
//! - a macOS CoreBluetooth scan sees the local name `wch585`

#![no_std]
#![no_main]

use ch5xx_hal as hal;
use core::fmt::{self, Write};
use hal::rcc;
use hal::time::Hertz;
use qingke_rt::entry;
use static_cell::StaticCell;
use wchble::rf::family::ch585::{Ch585Radio, AES_BASE, BB_BASE, LLE_BASE, RFEND_BASE};
use wchble::rf::regs::{self, bb, lle, rfend};
use wchble::rf::txrx::{DmaBuf, RX_DMA_MIN};
use wchble::rf::{new_radio_with_dma, PhyMode, Radio};
use wchble::time::InstantUs;
use {panic_halt as _, portable_atomic as _};

/// Advertising access address / CRC init (Core Vol 6 Part B).
const ADV_AA: u32 = 0x8e89_bed6;
const ADV_CRC_INIT: u32 = 0x55_5555;

/// LLE `IRQSTAT` bits the vendor treats as RX completion (bits 0 and 2 —
/// see `lleIrqHandler` / `ll_rx_wait_finish` in `ip.o`).
const RX_DONE: u32 = 0x1 | 0x4;
/// `IRQSTAT` bit 17: RX arm cleared / window expired.
const ARM_CLEAR: u32 = 0x2_0000;
/// BB `IRQSTAT` sticky CRC-fail latch, cleared by writing it back.
const BB_CRC_ERR: u32 = 0x20;

/// LLE DMAs through `RXBUFPTR`, so the scratch must be word-aligned.
static RX_DMA: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();
static RX_LISTEN: StaticCell<DmaBuf<RX_DMA_MIN>> = StaticCell::new();

/// Cross-chip RX sweep (`rx-sweep`): per AA slot — windows armed, packets
/// synced, CRC-good packets, bitmask of the TX slots seen in the payload tag.
#[cfg(feature = "rx-sweep")]
#[no_mangle]
pub static mut RS_WINS: [u32; 6] = [0; 6];
#[cfg(feature = "rx-sweep")]
#[no_mangle]
pub static mut RS_ANY: [u32; 6] = [0; 6];
#[cfg(feature = "rx-sweep")]
#[no_mangle]
pub static mut RS_OK: [u32; 6] = [0; 6];
#[cfg(feature = "rx-sweep")]
#[no_mangle]
pub static mut RS_SRC: [u32; 6] = [0; 6];
#[cfg(feature = "rx-sweep")]
const RS_AAS: [(u32, u32); 6] = [
    (0x8e89_bed6, 0x55_5555), // adv AA, adv CRC init
    (0x8e89_bed6, 0x5a_1b2c), // adv AA, data CRC init
    (0x8a3f_1c2d, 0x55_5555), // data AA, adv CRC init
    (0x8a3f_1c2d, 0x5a_1b2c), // data AA, data CRC init
    (0x7176_4129, 0x55_5555), // vendor RF_PHY AA, adv CRC init
    (0x7176_4129, 0x5a_1b2c), // vendor RF_PHY AA, data CRC init
];

/// RAM console for `wlink dump`.
///
/// Layout: little-endian `u32` byte count at `[0..4]`, UTF-8 text after it.
/// A message that would overflow restarts the buffer, so a dump always shows
/// the most recent, complete messages.
#[no_mangle]
static mut LOG: [u8; 2048] = [0; 2048];

/// CH573 peer advertisement (`wch573`, ADV_NONCONN_IND on random AdvA).
#[cfg(feature = "peer-rx")]
const PEER_ADV: [u8; 19] = [
    0x42, 0x11, 0xc1, 0xff, 0xee, 0x00, 0x00, 0x73, 0x02, 0x01, 0x06, 0x07, 0x09, b'w',
    b'c', b'h', b'5', b'7', b'3',
];

/// Peer RX tally kept outside the ring log so a probe read still sees it after
/// the log wrapped: `u32` count, len, crc, crc failures, then the frame bytes.
#[no_mangle]
#[cfg(feature = "peer-rx")]
static mut PEER: [u8; 32] = [0; 32];

#[cfg(feature = "peer-rx")]
fn peer_note(buf: &[u8], len: usize, crc_ok: bool) {
    let n = 2 + len;
    if n > buf.len() || buf[..n] != PEER_ADV {
        return;
    }
    let p = core::ptr::addr_of_mut!(PEER).cast::<u8>();
    unsafe {
        let count = core::ptr::read_unaligned(p.cast::<u32>()).wrapping_add(1);
        core::ptr::write_unaligned(p.cast::<u32>(), count);
        *p.add(4) = len as u8;
        *p.add(5) = crc_ok as u8;
        *p.add(6) = (*p.add(6)).wrapping_add((!crc_ok) as u8);
        core::ptr::copy_nonoverlapping(buf.as_ptr(), p.add(8), n);
    }
}

const LOG_CAP: usize = 2048;
const LOG_TEXT: usize = LOG_CAP - 4;

struct Log;

impl fmt::Write for Log {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let base = core::ptr::addr_of_mut!(LOG).cast::<u8>();
        unsafe {
            let mut len = core::ptr::read_unaligned(base.cast::<u32>()) as usize;
            if len > LOG_TEXT || len + s.len() > LOG_TEXT {
                len = 0;
            }
            for b in s.bytes() {
                base.add(4 + len).write_volatile(b);
                len += 1;
            }
            core::ptr::write_unaligned(base.cast::<u32>(), len as u32);
        }
        Ok(())
    }
}

/// Free-running µs clock on the HAL's SysTick timebase.
struct UsClock {
    ticks_per_us: u32,
}

impl UsClock {
    fn start() -> Self {
        let hz = hal::delay::measured_sysclk().0.max(1_000_000);
        Self {
            ticks_per_us: (hz / 1_000_000).max(1),
        }
    }

    fn ticks(&self) -> u32 {
        hal::pac::SYSTICK.cntl().read().cntl()
    }
}

impl InstantUs for UsClock {
    fn now_us(&self) -> u32 {
        self.ticks() / self.ticks_per_us
    }

    fn delay_us(&self, us: u32) {
        let start = self.now_us();
        while self.now_us().wrapping_sub(start) < us {}
    }
}

fn mmio(base: usize, off: usize) -> u32 {
    unsafe { regs::read(base, off) }
}

fn dump_regs(out: &mut Log) {
    let ctrl06 = unsafe { core::ptr::read_volatile((LLE_BASE + 0x06) as *const u16) };
    let _ = writeln!(
        out,
        "LLE 06={:x} 14={:x} 2c={:x} 3c={:x} 50={:x} 54={:x} 0c={:x}",
        ctrl06,
        mmio(LLE_BASE, 0x14),
        mmio(LLE_BASE, 0x2c),
        mmio(LLE_BASE, 0x3c),
        mmio(LLE_BASE, 0x50),
        mmio(LLE_BASE, 0x54),
        mmio(LLE_BASE, 0x0c),
    );
    let _ = writeln!(
        out,
        "RFEND 28={:x} 30={:x} 3c={:x} 44={:x}",
        mmio(RFEND_BASE, 0x28),
        mmio(RFEND_BASE, 0x30),
        mmio(RFEND_BASE, 0x3c),
        mmio(RFEND_BASE, rfend::SYNTH),
    );
    let _ = writeln!(
        out,
        "BB 00={:x} 10={:x} 2c={:x} 34={:x} 38={:x}",
        mmio(BB_BASE, 0x00),
        mmio(BB_BASE, 0x10),
        mmio(BB_BASE, 0x2c),
        mmio(BB_BASE, 0x34),
        mmio(BB_BASE, 0x38),
    );
}

/// Minimal ADV_NONCONN_IND: header + AdvA + flags + complete local name "wch585".
fn build_adv_nonconn_ind(out: &mut [u8; 32]) -> usize {
    build_adv_name(out, b"wch585")
}

/// Same ADV_NONCONN_IND shape with a caller-chosen local name.
fn build_adv_name(out: &mut [u8; 32], name: &[u8]) -> usize {
    // Static random address C1:FF:EE:00:00:02, least-significant byte first.
    let adv_a = [0x02, 0x00, 0x00, 0xEE, 0xFF, 0xC1];
    let mut payload_len = 0usize;
    let mut buf = [0u8; 30];
    buf[payload_len..payload_len + 6].copy_from_slice(&adv_a);
    payload_len += 6;
    buf[payload_len] = 2;
    buf[payload_len + 1] = 0x01;
    buf[payload_len + 2] = 0x06;
    payload_len += 3;
    buf[payload_len] = (1 + name.len()) as u8;
    buf[payload_len + 1] = 0x09;
    buf[payload_len + 2..payload_len + 2 + name.len()].copy_from_slice(name);
    payload_len += 2 + name.len();

    // Random AdvA, non-connectable and non-scannable legacy advertising.
    out[0] = 0x42;
    out[1] = payload_len as u8;
    out[2..2 + payload_len].copy_from_slice(&buf[..payload_len]);
    2 + payload_len
}

/// `adv-seq`: append Manufacturer Specific Data `[05 ff ff ff seq_lo seq_hi]`
/// and return the new length plus the sequence byte offset.
///
/// One counter per advertising event; the same PDU goes to 37/38/39, so
/// `(seq, channel)` identifies a single air event.
#[cfg(feature = "adv-seq")]
fn append_seq_ad(out: &mut [u8; 32], n: usize) -> (usize, usize) {
    let off = n;
    out[off] = 5;
    out[off + 1] = 0xFF;
    out[off + 2] = 0xFF;
    out[off + 3] = 0xFF;
    out[off + 4] = 0;
    out[off + 5] = 0;
    (off + 6, off + 4)
}

/// Known-answer CRC test (`--features crc-test`): transmit `crcgood` with the
/// advertising CRC init and `crcbad!` with a one-bit-wrong init. Both payloads
/// are intact, so a receiver must report crc=true only for the first and
/// crc=false only for the second.
#[cfg(feature = "crc-test")]
fn crc_test_loop(radio: &mut Ch585Radio, clock: &UsClock) -> ! {
    let mut good = [0u8; 32];
    let mut bad = [0u8; 32];
    let good_n = build_adv_name(&mut good, b"crcgood");
    let bad_n = build_adv_name(&mut bad, b"crcbad!");
    // One init for the whole run (`crc-test-bad` flips it): every frame of
    // the named type has known ground truth, with no phase-boundary latch
    // question.
    let bad_run = cfg!(feature = "crc-test-bad");
    let (frame, init) = if bad_run {
        (&bad[..bad_n], ADV_CRC_INIT ^ 0x1)
    } else {
        (&good[..good_n], ADV_CRC_INIT)
    };
    let _ = radio.set_channel(37);
    radio.set_aa_crc(ADV_AA, init);
    clock.delay_us(1_000);
    loop {
        let _ = unsafe { radio.tx_basic(clock, frame, 0, None) };
        clock.delay_us(1_000);
    }
}

fn tx_burst(radio: &mut Ch585Radio, clock: &UsClock, out: &mut Log, frame: &[u8]) {
    for &ch in &[37u8, 38, 39] {
        if let Err(e) = radio.set_channel(ch) {
            let _ = writeln!(out, "set_channel {} err {:?}", ch, e);
            continue;
        }
        for i in 0u32..2 {
            let t0 = clock.now_us();
            // SAFETY: `tx_basic` completes the DMA, starts none on `Late`, or stops the
            // engine on error; `frame` only has to live for the call.
            match unsafe { radio.tx_basic(clock, frame, 0, None) } {
                Ok(()) => {
                    let us = clock.now_us().wrapping_sub(t0);
                    let st = mmio(LLE_BASE, lle::IRQSTAT);
                    let win = mmio(LLE_BASE, lle::WINDOW);
                    let _ = writeln!(
                        out,
                        "tx ch{} ok us={} st={:x} win={:x} #{}",
                        ch, us, st, win, i
                    );
                }
                Err(e) => {
                    let _ = writeln!(out, "tx ch{} err {:?} #{}", ch, e, i);
                    dump_regs(out);
                }
            }
            clock.delay_us(10_000);
        }
    }
}

/// Arm RX for `window_half_us` and poll `IRQSTAT` (no NVIC needed).
///
/// Returns the decoded length and CRC result when a packet completed, or
/// `None` on arm-clear / timeout (which still proves the arm path works).
fn rx_once(
    radio: &mut Ch585Radio,
    clock: &UsClock,
    rxbuf: &mut [u8],
    ch: u8,
    window_half_us: u32,
) -> Option<(usize, bool)> {
    if radio.set_channel(ch).is_err() {
        return None;
    }
    // Clear the sticky CRC-fail latch before arming so the flag read after
    // RX_DONE belongs to this packet.
    unsafe { regs::write(BB_BASE, bb::IRQSTAT, BB_CRC_ERR) };
    // SAFETY: this window is polled to completion and stopped before the
    // caller can reuse `rxbuf`.
    if unsafe { radio.rx_basic(clock, rxbuf, window_half_us) }.is_err() {
        return None;
    }

    let started = clock.now_us();
    let mut result = None;
    loop {
        let st = unsafe { regs::read(LLE_BASE, lle::IRQSTAT) };
        if st & RX_DONE != 0 {
            let crc_ok = mmio(BB_BASE, bb::IRQSTAT) & BB_CRC_ERR == 0;
            let len = usize::from(rxbuf[1]);
            #[cfg(feature = "peer-rx")]
            peer_note(rxbuf, len, crc_ok);
            result = Some((len, crc_ok));
            unsafe { regs::write(LLE_BASE, lle::IRQSTAT, RX_DONE) };
            break;
        }
        if st & ARM_CLEAR != 0 || mmio(LLE_BASE, lle::WINDOW) == 0 {
            unsafe { regs::write(LLE_BASE, lle::IRQSTAT, ARM_CLEAR) };
            break;
        }
        if clock.now_us().wrapping_sub(started) > 20_000 {
            break;
        }
    }
    radio.shut();
    result
}

/// Print the DMA RX frame as `[hdr][len][payload]` hex, same shape as the
/// CH573 `rx-smoke` log so a byte comparison needs no extra parsing.
fn dump_frame(out: &mut Log, buf: &[u8], len: usize) {
    let n = (2 + len).min(buf.len());
    let _ = write!(out, "rx buf");
    for b in &buf[..n] {
        let _ = write!(out, " {:02x}", b);
    }
    let _ = writeln!(out);
}

fn rx_listen(
    radio: &mut Ch585Radio,
    clock: &UsClock,
    out: &mut Log,
    rxbuf: &mut [u8],
    window_half_us: u32,
) {
    let _ = writeln!(out, "rx round window={}", window_half_us);
    match rx_once(radio, clock, rxbuf, 38, window_half_us) {
        Some((len, crc_ok)) => {
            let _ = writeln!(out, "rx listen hit len={} crc={}", len, crc_ok);
            #[cfg(feature = "peer-rx")]
            dump_frame(out, rxbuf, len);
        }
        None => {
            let _ = writeln!(out, "rx listen arm-clear");
        }
    }
}

/// Last trap state: `mcause`, `mepc`, `mtval`, `mstatus`.
///
/// Read it with `probe-rs read --chip CH585 b32 <address> 4`.
#[no_mangle]
static mut TRAP: [u32; 4] = [0; 4];

/// Bring-up hook: overrides qingke-rt's `ExceptionHandler` alias.
///
/// Records the trap CSRs into [`TRAP`] and parks; `wlink regs` cannot read the
/// GPRs on this die, but `probe-rs` reads the RAM copy.
#[no_mangle]
pub extern "C" fn ExceptionHandler() -> ! {
    let p = core::ptr::addr_of_mut!(TRAP).cast::<u32>();
    unsafe {
        core::arch::asm!(
            "csrr t1, mcause",
            "sw t1, 0(a0)",
            "csrr t1, mepc",
            "sw t1, 4(a0)",
            "csrr t1, mtval",
            "sw t1, 8(a0)",
            "csrr t1, mstatus",
            "sw t1, 12(a0)",
            "j .",
            in("a0") p,
            options(noreturn)
        )
    }
}

/// One-shot AES block KAT against the vendor `AES_DevAESEnc/Dec` sequence.
///
/// **Current status: negative.** The block is present and writable, but this
/// sequence does not produce AES output; the vendor LL uses the packet engine
/// `AES_DevPktEnc` instead. See `local-docs/research/ch585-aes-kat-results.md`.
/// Kept as a reproducible probe, not as a passing test.
///
/// The engine lives at [`AES_BASE`]. The vendor block writes `0x100` (then the
/// mode word) to `+0x00`, key to `+0x28..0x34`, input to `+0x18..0x24`, starts
/// through `+0x04` and polls `+0x04` bit 0.
#[cfg(feature = "aes-kat")]
fn le_word(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// AES-128 through the RF IP block, following the working ch32fun sequence
/// (`examples_ch5xx/aes/aes.c`): command `0x100`, mode, little-endian key and
/// data words, then `CFG |= 1` and poll `CFG` bit 0. The earlier probe used
/// big-endian words and a fixed delay, which cannot produce AES output.
#[cfg(feature = "aes-kat")]
fn aes_block(mode: u32, key: &[u8; 16], input: &[u8; 16], out: &mut [u8; 16]) -> bool {
    aes_block_step(true, true, mode, key, input, out)
}

/// One block with optional peripheral enable / mode / key loads, so repeated
/// blocks can measure where the per-block cost actually sits.
#[cfg(feature = "aes-kat")]
fn aes_block_step(
    enable: bool,
    load_key: bool,
    mode: u32,
    key: &[u8; 16],
    input: &[u8; 16],
    out: &mut [u8; 16],
) -> bool {
    unsafe {
        if enable {
            regs::write(AES_BASE, 0x00, 0x100);
            regs::write(AES_BASE, 0x00, mode);
        } else if load_key {
            regs::write(AES_BASE, 0x00, mode);
        }
        if load_key {
            for i in 0..4 {
                regs::write(AES_BASE, 0x28 + 4 * i, le_word(&key[4 * i..]));
            }
        }
        for i in 0..4 {
            regs::write(AES_BASE, 0x18 + 4 * i, le_word(&input[4 * i..]));
        }
        regs::write(AES_BASE, 0x00, regs::read(AES_BASE, 0x00) | 0x1);

        let mut spins = 0u32;
        while regs::read(AES_BASE, 0x00) & 0x1 != 0 {
            spins += 1;
            if spins > 200_000 {
                return false;
            }
            core::hint::spin_loop();
        }
        for i in 0..4 {
            let w = regs::read(AES_BASE, 0x18 + 4 * i);
            out[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
    }
    true
}

#[cfg(feature = "aes-kat")]
fn write_hex(out: &mut Log, b: &[u8; 16]) {
    for byte in b {
        let _ = write!(out, "{:02x}", byte);
    }
}

#[cfg(feature = "aes-kat")]
fn aes_kat(out: &mut Log, clock: &UsClock) {
    let _ = writeln!(
        out,
        "aes kat start pre ctrl={:08x} st={:08x} key0={:08x}",
        mmio(AES_BASE, 0x00),
        mmio(AES_BASE, 0x04),
        mmio(AES_BASE, 0x28)
    );
    let key = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    let pt = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    let ct = [
        0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4, 0xc5,
        0x5a,
    ];
    let zero = [0u8; 16];
    let zero_ct = [
        0x66, 0xe9, 0x4b, 0xd4, 0xef, 0x8a, 0x2c, 0x3b, 0x88, 0x4c, 0xfa, 0x59, 0xca, 0x34, 0x2b,
        0x2e,
    ];

    let mut got = [0u8; 16];
    let t0 = clock.now_us();
    if aes_block(0, &key, &pt, &mut got) {
        let dt = clock.now_us().wrapping_sub(t0);
        if got == ct {
            let _ = writeln!(out, "aes kat enc ok {}us", dt);
        } else {
            let _ = write!(out, "aes kat enc FAIL {}us got=", dt);
            write_hex(out, &got);
            let _ = writeln!(out);
        }
    } else {
        let dt = clock.now_us().wrapping_sub(t0);
        let _ = writeln!(
            out,
            "aes kat enc TIMEOUT {}us ctrl={:08x} st={:08x} o={:08x},{:08x},{:08x},{:08x}",
            dt,
            mmio(AES_BASE, 0x00),
            mmio(AES_BASE, 0x04),
            mmio(AES_BASE, 0x18),
            mmio(AES_BASE, 0x1c),
            mmio(AES_BASE, 0x20),
            mmio(AES_BASE, 0x24)
        );
    }

    if aes_block(0, &zero, &zero, &mut got) {
        if got == zero_ct {
            let _ = writeln!(out, "aes kat zero ok");
        } else {
            let _ = write!(out, "aes kat zero FAIL got=");
            write_hex(out, &got);
            let _ = writeln!(out);
        }
    } else {
        let _ = writeln!(out, "aes kat zero TIMEOUT");
    }

    if aes_block(2, &key, &ct, &mut got) {
        if got == pt {
            let _ = writeln!(out, "aes kat dec ok");
        } else {
            let _ = write!(out, "aes kat dec FAIL got=");
            write_hex(out, &got);
            let _ = writeln!(out);
        }
    } else {
        let _ = writeln!(out, "aes kat dec TIMEOUT");
    }

    // Repeated blocks: a BLE CCM operation needs several, and the per-block
    // command/key/data setup is part of the cost.
    let iters = 1000u32;
    let t0 = clock.now_us();
    for i in 0..iters {
        let mut block = pt;
        block[0] ^= i as u8;
        if !aes_block(0, &key, &block, &mut got) {
            let _ = writeln!(out, "aes kat loop TIMEOUT after {}", i);
            return;
        }
    }
    let dt = clock.now_us().wrapping_sub(t0);
    let _ = writeln!(
        out,
        "aes kat loop n={} us={} us/block={}",
        iters,
        dt,
        dt / iters
    );

    // Same loop without the 0x100 enable handshake per block.
    let t0 = clock.now_us();
    for i in 0..iters {
        let mut block = pt;
        block[0] ^= i as u8;
        if !aes_block_step(false, true, 0, &key, &block, &mut got) {
            let _ = writeln!(out, "aes kat loop-mk TIMEOUT after {}", i);
            return;
        }
    }
    let dt = clock.now_us().wrapping_sub(t0);
    let _ = writeln!(
        out,
        "aes kat loop-mode-key n={} us={} us/block={}",
        iters,
        dt,
        dt / iters
    );

    // Data + start + poll only: mode and key persist in the block.
    let t0 = clock.now_us();
    for i in 0..iters {
        let mut block = pt;
        block[0] ^= i as u8;
        if !aes_block_step(false, false, 0, &key, &block, &mut got) {
            let _ = writeln!(out, "aes kat loop-do TIMEOUT after {}", i);
            return;
        }
    }
    let dt = clock.now_us().wrapping_sub(t0);
    let _ = writeln!(
        out,
        "aes kat loop-data-only n={} us={} us/block={}",
        iters,
        dt,
        dt / iters
    );

    // S1 engine wrapper: key/mode loaded once, then blocks. Verify the first
    // block and a chained second block against known vectors.
    use wchble::crypto::AesEngine as _;
    let second = [
        0x4f, 0x63, 0x8c, 0x73, 0x5f, 0x61, 0x43, 0x01, 0x56, 0x78, 0x24, 0xb1, 0xa2, 0x1a, 0x4f,
        0x6a,
    ];
    let mut engine = wchble::rf::family::ch585::Ch585Aes::new(&key);
    let mut first_block = pt;
    let mut second_block = ct;
    let first_ok = engine.encrypt_block(&mut first_block).is_ok() && first_block == ct;
    let second_ok = engine.encrypt_block(&mut second_block).is_ok() && second_block == second;
    let _ = writeln!(
        out,
        "aes engine kat first={} second={}",
        first_ok, second_ok
    );

    let t0 = clock.now_us();
    let mut engine_ok = true;
    for i in 0..iters {
        let mut block = pt;
        block[0] ^= i as u8;
        if engine.encrypt_block(&mut block).is_err() {
            engine_ok = false;
            break;
        }
    }
    let dt = clock.now_us().wrapping_sub(t0);
    let _ = writeln!(
        out,
        "aes engine loop n={} ok={} us={} us/block={}",
        iters,
        engine_ok,
        dt,
        dt / iters
    );
}

/// TX power code from `CH585_RF_SMOKE_TX_POWER` at build time (default 0 dBm).
///
/// Codes are `LL_TX_POWEER_*` from `CH58xBLE_LIB.h`; CH585 stops at +4 dBm.
/// `Ch585Radio::set_tx_power` must be called before `init()`: the PA tune is
/// bound to the level.
fn tx_power_code() -> u8 {
    match option_env!("CH585_RF_SMOKE_TX_POWER") {
        Some("-20") => 0x01,
        Some("-15") => 0x03,
        Some("-10") => 0x05,
        Some("-8") => 0x07,
        Some("-5") => 0x0b,
        Some("-3") => 0x0f,
        Some("-1") => 0x13,
        Some("1") => 0x1b,
        Some("2") => 0x23,
        Some("3") => 0x2b,
        Some("4") => 0x3b,
        _ => 0x15,
    }
}

/// Deterministic Central for the CH573 P4 bring-up: sync on the CH573 ADV,
/// send a CONNECT_IND inside its chained listen window, then one
/// LL_VERSION_IND per connection event on a fixed CSA #1 schedule.
///
/// `FC` is a RAM counter array (`probe-rs read --chip CH585 b32 FC 16`):
/// 0 syncs, 1 CIs, 2 data PDUs, 3 TX errors, 4 responses, 5 last RX len,
/// 6 last RX header, 7 last RX CRC bad, 8 last event index.
#[cfg(any(feature = "fake-central", feature = "fake-data-ch37"))]
#[no_mangle]
static mut FC: [u32; 16] = [0; 16];

/// AA candidates for the CH573 data-RX sweep (adv control, FC, preamble
/// polarity variants, vendor RF-test AAs). LSB of each AA sets the on-air
/// preamble polarity.
#[cfg(feature = "fake-data-alt")]
#[no_mangle]
// Held for `ALT_BURST` frames each, so an RX that cycles the list per window
// is guaranteed many aligned windows per AA. One CRC init isolates the AA.
static AA_SWEEP: [(u32, u32); 6] = [
    (0x8e89_bed6, 0x55_5555), // adv AA control
    (0x7176_4129, 0x55_5555), // vendor RF_PHY AA control
    (0x8a3f_1c2d, 0x55_5555), // FC
    (0x8e89_bed7, 0x55_5555), // ADV+1
    (0x1726_7162, 0x55_5555), // LWNS example AA
    (0x2bb0_a107, 0x55_5555), // Android-chosen AA (s2-run34)
];
#[cfg(feature = "fake-data-alt")]
const ALT_BURST: u32 = 500;
#[cfg(feature = "fake-data-alt")]
#[no_mangle]
static mut TX_SENT: [u32; 6] = [0; 6];
#[cfg(feature = "fake-data-alt")]
#[no_mangle]
static mut TX_ERR: [u32; 6] = [0; 6];

/// CONNECT_IND peer identity and link parameters this fake Central offer.
#[cfg(any(feature = "fake-central", feature = "fake-data-ch37"))]
const FC_AA: u32 = 0x8a3f_1c2d;
#[cfg(any(feature = "fake-central", feature = "fake-data-ch37"))]
const FC_CRC_INIT: u32 = 0x00_5a_1b_2c;
#[cfg(feature = "fake-central")]
const FC_MAP: [u8; 5] = [0x84, 0x10, 0x02, 0x00, 0x00]; // {2, 7, 12, 17}
#[cfg(feature = "fake-central")]
const FC_HOP: u8 = 5;
#[cfg(feature = "fake-central")]
const FC_INTERVAL: u16 = 24;

/// CSA #1, seed 0 (the CONNECT_IND goes out on channel 37).
#[cfg(feature = "fake-central")]
fn fc_channel(event: u32) -> u8 {
    const USED: [u8; 4] = [2, 7, 12, 17];
    let unmapped = ((event + 1) * u32::from(FC_HOP)) % 37;
    if USED.contains(&(unmapped as u8)) {
        unmapped as u8
    } else {
        USED[(unmapped % 4) as usize]
    }
}

#[cfg(feature = "fake-central")]
fn fc_build_ci(out: &mut [u8; 36]) {
    out[0] = 0x85; // CONNECT_IND, ChSel=0 (CSA#1), TxAdd=0, RxAdd=1
    out[1] = 34;
    out[2..8].copy_from_slice(&[0x66, 0x55, 0x44, 0x33, 0x22, 0x11]); // InitA
    out[8..14].copy_from_slice(&[0x73, 0x00, 0x00, 0xee, 0xff, 0xc1]); // AdvA
    out[14..18].copy_from_slice(&FC_AA.to_le_bytes());
    out[18..21].copy_from_slice(&FC_CRC_INIT.to_le_bytes()[..3]);
    out[21] = 2; // WinSize 2.5 ms
    out[22..24].copy_from_slice(&4u16.to_le_bytes()); // WinOffset 5 ms
    out[24..26].copy_from_slice(&FC_INTERVAL.to_le_bytes());
    out[26..28].copy_from_slice(&0u16.to_le_bytes()); // latency
    out[28..30].copy_from_slice(&72u16.to_le_bytes()); // 720 ms
    out[30..35].copy_from_slice(&FC_MAP);
    out[35] = FC_HOP; // SCA 0
}

/// Poll one RX window to completion. Returns the CRC-ok flag on a packet.
#[cfg(feature = "fake-central")]
fn fc_rx(radio: &mut Ch585Radio, clock: &UsClock, buf: &mut [u8], ch: u8, window_half_us: u32) -> Option<bool> {
    if radio.set_channel(ch).is_err() {
        return None;
    }
    unsafe { regs::write(BB_BASE, bb::IRQSTAT, BB_CRC_ERR) };
    if unsafe { radio.rx_basic(clock, buf, window_half_us) }.is_err() {
        return None;
    }
    let started = clock.now_us();
    let mut hit = None;
    loop {
        let st = unsafe { regs::read(LLE_BASE, lle::IRQSTAT) };
        if st & RX_DONE != 0 {
            let crc_ok = mmio(BB_BASE, bb::IRQSTAT) & BB_CRC_ERR == 0;
            unsafe { regs::write(LLE_BASE, lle::IRQSTAT, RX_DONE) };
            hit = Some(crc_ok);
            break;
        }
        if st & ARM_CLEAR != 0 || mmio(LLE_BASE, lle::WINDOW) == 0 {
            unsafe { regs::write(LLE_BASE, lle::IRQSTAT, ARM_CLEAR) };
            break;
        }
        if clock.now_us().wrapping_sub(started) > 5_000 {
            break;
        }
    }
    radio.shut();
    hit
}

#[cfg(feature = "fake-central")]
fn fake_central(radio: &mut Ch585Radio, clock: &UsClock, rxbuf: &mut [u8], out: &mut Log) -> ! {
    let mut ci = [0u8; 36];
    fc_build_ci(&mut ci);
    // LL_VERSION_IND: LLID 3, NESN 1, SN 0; version 5.4, WCH, subversion 0.
    let data = [0x07u8, 0x06, 0x0c, 0x09, 0x00, 0x00, 0x00, 0x00];
    let _ = writeln!(out, "fake central up aa={:08x} hop={}", FC_AA, FC_HOP);
    loop {
        // 1. Sync on the CH573 ADV_IND (channel 37, random AdvA 73 00 00 ee ff c1).
        radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
        radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
        if fc_rx(radio, clock, rxbuf, 37, 8_000).is_none() {
            continue;
        }
        // ADV_IND: [hdr][len][AdvA 6][AD data].
        if rxbuf[0] & 0x0f != 0 || rxbuf[2..8] != [0x73, 0x00, 0x00, 0xee, 0xff, 0xc1] {
            continue;
        }
        unsafe { FC[0] += 1 };
        // 2. CONNECT_IND inside the CH573 chained listen window.
        radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
        let _ = radio.set_channel(37);
        let ci_rc = unsafe { radio.tx_basic(clock, &ci, 0, None) };
        let ci_end = clock.now_us();
        if ci_rc.is_err() {
            unsafe { FC[3] += 1 };
            continue;
        }
        unsafe { FC[1] += 1 };
        // 3. One LL_VERSION_IND per connection event at the CSA #1 anchor.
        radio.set_aa_crc(FC_AA, FC_CRC_INIT);
        let first_anchor = ci_end
            .wrapping_add(1_250)
            .wrapping_add(4 * 1_250);
        for k in 0..8u32 {
            let anchor = first_anchor.wrapping_add(k * 30_000);
            let ch = fc_channel(k);
            if radio.set_channel(ch).is_err() {
                unsafe { FC[3] += 1 };
                continue;
            }
            // `tx_basic` programs the channel/AA and then waits for the
            // absolute start, so pass the anchor without waiting here: an
            // external spin leaves the prepare past its 10 us late limit.
            if unsafe { radio.tx_basic(clock, &data, 0, Some(anchor)) }.is_err() {
                unsafe { FC[3] += 1 };
            } else {
                unsafe { FC[2] += 1 };
            }
            unsafe { FC[8] = k };
            // 4. Listen where the peripheral must answer (T_IFS after our PDU).
            if let Some(crc_ok) = fc_rx(radio, clock, rxbuf, ch, 2_000) {
                unsafe {
                    FC[4] += 1;
                    FC[5] = u32::from(rxbuf[1]);
                    FC[6] = u32::from(rxbuf[0]);
                    if !crc_ok {
                        FC[7] += 1;
                    }
                }
            }
        }
    }
}

#[entry]
fn main() -> ! {
    let _p = hal::init(rcc::Config::hse_nearest(Hertz(60_000_000)).into());

    let mut out = Log;
    let _ = writeln!(
        out,
        "wchble ch585 rf-smoke sysclk={} measured={}",
        rcc::clocks().sysclk.0,
        hal::delay::measured_sysclk().0
    );

    let clock = UsClock::start();
    let rx_dma = RX_DMA.init(DmaBuf::zeroed());
    let rx_listen_buf = RX_LISTEN.init(DmaBuf::zeroed());

    let mut radio = match new_radio_with_dma(&mut rx_dma.0[..]) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(out, "radio new err {:?}", e);
            loop {}
        }
    };
    radio.set_tx_power(tx_power_code());
    let _ = writeln!(out, "tx_power code={:x}", tx_power_code());

    match radio.init(&clock) {
        Ok(()) => {
            let _ = writeln!(out, "rf init ok");
        }
        Err(e) => {
            let _ = writeln!(out, "rf init err {:?}", e);
            dump_regs(&mut out);
            loop {}
        }
    }

    #[cfg(feature = "aes-kat")]
    {
        // The AES block sits in the RF IP; keep its analog clock on while the
        // engine runs (no TX/RX is armed).
        unsafe {
            regs::rmw(RFEND_BASE, rfend::FECTRL, 0, rfend::FECTRL_RF_ON);
        }
        // The vendor runs AES while the RF window is active; arm a long RX
        // window (1 s) so the block has its clock while the KAT runs.
        let _ = radio.set_channel(37);
        // SAFETY: the listen buffer is static and the window is stopped by
        // `radio.shut()` in both arms below.
        match unsafe { radio.rx_basic(&clock, &mut rx_listen_buf.0[..], 2_000_000) } {
            Ok(()) => {
                let _ = writeln!(out, "aes kat entered");
                aes_kat(&mut out, &clock);
                radio.shut();
            }
            Err(e) => {
                let _ = writeln!(out, "aes kat rx arm err {:?}", e);
            }
        }
        unsafe {
            regs::rmw(RFEND_BASE, rfend::FECTRL, rfend::FECTRL_RF_ON, 0);
        }
        // RF stays off; park so the probe read is safe.
        loop {
            core::hint::spin_loop();
        }
    }

    dump_regs(&mut out);
    radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
    radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);

    #[cfg(feature = "fc-rx")]
    {
        // Cross-chip register diff: arm one long fixed-FC window and park so
        // the probe can read the armed state at leisure.
        radio.set_aa_crc(0x8a3f_1c2d, 0x005a_1b2c);
        let _ = radio.set_channel(7);
        // SAFETY: bounded window; no servicing is needed for a readback.
        let _ = unsafe { radio.rx_basic(&clock, &mut rx_listen_buf.0[..], 4_000_000) };
        loop {
            core::hint::spin_loop();
        }
    }

    #[cfg(feature = "oracle-tx")]
    {
        // One fixed AA the CH573 data path has never matched. Payload byte 2
        // tags the frame (0xa1) so the scanning receiver can confirm ownership.
        const ORACLE_AA: u32 = 0x8a3f_1c2d;
        const ORACLE_CRC: u32 = 0x55_5555;
        radio.set_aa_crc(ORACLE_AA, ORACLE_CRC);
        let _ = radio.set_channel(7);
        let data = [0x07u8, 0x06, 0xa1, 0x09, 0x00, 0x00, 0x00, 0x00];
        loop {
            let start = Some(clock.now_us().wrapping_add(500));
            let _ = unsafe { radio.tx_basic(&clock, &data, 0, start) };
            clock.delay_us(2_000);
        }
    }

    #[cfg(feature = "rx-sweep")]
    {
        // Cross-chip check: the CH573 `tx-sweep` transmits the same list.
        let run_end = clock.now_us().wrapping_add(120_000_000);
        let mut k = 0usize;
        while (clock.now_us().wrapping_sub(run_end) as i32) < 0 {
            radio.set_aa_crc(RS_AAS[k].0, RS_AAS[k].1);
            unsafe { RS_WINS[k] += 1 };
            match rx_once(&mut radio, &clock, &mut rx_listen_buf.0[..], 7, 72_000) {
                Some((len, crc_ok)) => unsafe {
                    RS_ANY[k] += 1;
                    if crc_ok {
                        RS_OK[k] += 1;
                        if len >= 1 && rx_listen_buf.0.len() > 2 {
                            RS_SRC[k] |= 1 << (rx_listen_buf.0[2] & 7);
                        }
                    }
                },
                None => {}
            }
            // Hold the slot for 36 ms: the TX cycle is ~29 ms.
            let end = clock.now_us().wrapping_add(36_000);
            while (clock.now_us().wrapping_sub(end) as i32) < 0 {
                core::hint::spin_loop();
            }
            k = (k + 1) % RS_AAS.len();
        }
        loop {
            core::hint::spin_loop();
        }
    }

    #[cfg(feature = "fake-data-ch37")]
    {
        // Loose channel-7 carrier with the same `tx_basic` call the link layer
        // uses; `fake-data-adv` swaps in the advertising AA for the control.
        // `crc-swap` crosses the CRC inits to rule out a CRC confound.
        #[cfg(feature = "crc-swap")]
        let (adv_crc, fc_crc) = (FC_CRC_INIT, ADV_CRC_INIT);
        #[cfg(not(feature = "crc-swap"))]
        let (adv_crc, fc_crc) = (ADV_CRC_INIT, FC_CRC_INIT);
        #[cfg(feature = "fake-data-adv")]
        radio.set_aa_crc(ADV_AA, adv_crc);
        #[cfg(feature = "fake-data-nadv")]
        radio.set_aa_crc(0x7176_4129, ADV_CRC_INIT);
        #[cfg(feature = "fake-data-lwns")]
        radio.set_aa_crc(0x1726_7162, ADV_CRC_INIT);
        #[cfg(feature = "fake-data-nfc")]
        radio.set_aa_crc(!FC_AA, ADV_CRC_INIT);
        #[cfg(not(any(
            feature = "fake-data-adv",
            feature = "fake-data-nadv",
            feature = "fake-data-lwns",
            feature = "fake-data-nfc"
        )))]
        radio.set_aa_crc(FC_AA, fc_crc);
        radio.set_phy(PhyMode::Rate1m, PhyMode::Rate1m);
        let _ = radio.set_channel(7);
        #[cfg(feature = "fake-data-alt")]
        let mut data = [0x07u8, 0x06, 0x0c, 0x09, 0x00, 0x00, 0x00, 0x00];
        #[cfg(not(feature = "fake-data-alt"))]
        let data = [0x07u8, 0x06, 0x0c, 0x09, 0x00, 0x00, 0x00, 0x00];

        // A/B: hold each AA for `ALT_BURST` frames so the receiver is bound
        // by the AA, not by loop-phase aliasing.
        #[cfg(feature = "fake-data-alt")]
        let mut k = 0usize;
        #[cfg(feature = "fake-data-alt")]
        let mut held = 0u32;

        loop {
            #[cfg(feature = "fake-data-alt")]
            {
                if held >= ALT_BURST {
                    k = (k + 1) % AA_SWEEP.len();
                    held = 0;
                }
                let slot = k;
                radio.set_aa_crc(AA_SWEEP[slot].0, AA_SWEEP[slot].1);
                // Tag the payload with the transmitter slot so the receiver
                // can tell which AA actually went on air.
                data[2] = 0xa0 | slot as u8;
            }
            #[cfg(feature = "fake-data-sched")]
            let start = Some(clock.now_us().wrapping_add(500));
            #[cfg(not(feature = "fake-data-sched"))]
            let start = None;
            let ok = unsafe { radio.tx_basic(&clock, &data, 0, start) }.is_ok();
            #[cfg(feature = "fake-data-alt")]
            unsafe {
                let slot = k;
                TX_SENT[slot] += 1;
                if !ok {
                    TX_ERR[slot] += 1;
                }
                held += 1;
            }
            #[cfg(not(feature = "fake-data-alt"))]
            if ok {
                unsafe { FC[2] += 1 };
            } else {
                unsafe { FC[3] += 1 };
            }
            #[cfg(feature = "fake-data-alt")]
            clock.delay_us(5_000);
            #[cfg(not(feature = "fake-data-alt"))]
            clock.delay_us(10_000);
        }
    }

    #[cfg(feature = "fake-central")]
    fake_central(
        &mut radio,
        &clock,
        &mut rx_listen_buf.0[..],
        &mut out,
    );

    #[cfg(feature = "crc-test")]
    crc_test_loop(&mut radio, &clock);

    let mut frame = [0u8; 32];
    let n = build_adv_nonconn_ind(&mut frame);
    #[cfg(feature = "adv-seq")]
    let (n, seq_off) = {
        let (nn, so) = append_seq_ad(&mut frame, n);
        frame[1] = (nn - 2) as u8;
        (nn, so)
    };
    let _ = writeln!(out, "adv len {}", n);
    tx_burst(&mut radio, &clock, &mut out, &frame[..n]);
    for window_half_us in [2_000u32, 10_000] {
        rx_listen(
            &mut radio,
            &clock,
            &mut out,
            &mut rx_listen_buf.0[..],
            window_half_us,
        );
    }

    // Keep two signals on air for external observers:
    // - ADV_NONCONN_IND on 37/38/39 (real BLE AA/CRC) for a phone / Mac scanner;
    // - the CH585 SDK `RF_PHY` reference frame on channel 39 (AA 0x71764129 /
    //   CRC 0x555555) which a V208/CH592 reference receiver decodes.
    let _ = writeln!(out, "adv loop");
    let mut round = 0u32;
    #[cfg(feature = "adv-seq")]
    let mut seq = 1u16; // 0 is the uninitialised burst before the loop
    loop {
        #[cfg(feature = "adv-seq")]
        {
            let b = seq.to_le_bytes();
            frame[seq_off] = b[0];
            frame[seq_off + 1] = b[1];
            seq = seq.wrapping_add(1);
        }
        #[cfg(feature = "adv-ch37")]
        {
            radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
            if radio.set_channel(37).is_ok() {
                let _ = unsafe { radio.tx_basic(&clock, &frame[..n], 0, None) };
            }
            clock.delay_us(20_000);
            round = round.wrapping_add(1);
            continue;
        }
        radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
        for &ch in &[37u8, 38, 39] {
            if radio.set_channel(ch).is_ok() {
                if let Err(e) = unsafe { radio.tx_basic(&clock, &frame[..n], 0, None) } {
                    let _ = writeln!(out, "adv tx ch{} err {:?}", ch, e);
                }
            }
            clock.delay_us(2_000);
        }

        radio.set_aa_crc(0x7176_4129, 0x55_5555);
        if radio.set_channel(39).is_ok() {
            let rf_frame = [0x00u8, 0x0a, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0];
            let _ = unsafe { radio.tx_basic(&clock, &rf_frame, 0, None) };
        }

        // `peer-rx` listens on ch37 every round (CH573 -> CH585 interop) and
        // dumps hits; the default keeps the original periodic smoke listen.
        if cfg!(feature = "peer-rx") {
            radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
            if let Some((len, crc_ok)) =
                rx_once(&mut radio, &clock, &mut rx_listen_buf.0[..], 37, 20_000)
            {
                let _ = writeln!(out, "rx loop hit len={} crc={}", len, crc_ok);
                dump_frame(&mut out, &rx_listen_buf.0[..], len);
            }
        } else if round % 20 == 0 {
            radio.set_aa_crc(ADV_AA, ADV_CRC_INIT);
            if let Some((len, crc_ok)) =
                rx_once(&mut radio, &clock, &mut rx_listen_buf.0[..], 37, 10_000)
            {
                let _ = writeln!(out, "rx loop hit len={} crc={}", len, crc_ok);
            }
        }
        round = round.wrapping_add(1);

        clock.delay_us(100_000);
    }
}
